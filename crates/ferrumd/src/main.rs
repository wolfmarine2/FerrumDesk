mod backend;
mod config;
mod metrics;
mod server;
mod session;
mod video;
mod watchdog;

use std::time::Duration;

use anyhow::{bail, Context, Result};
use clap::Parser;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;

use crate::config::CliArgs;
use crate::server::serve_session;
use crate::server::transport::{bind_tcp, bind_unix, StdioStream};
use crate::session::discover::discover_session;
use crate::session::probe::run_probe;

#[tokio::main]
async fn main() -> Result<()> {
    let mut args = CliArgs::parse();

    // Resolve --auth-token-file before any session starts so the secret never hits `ps`.
    if let Some(ref path) = args.auth_token_file {
        match std::fs::read_to_string(path) {
            Ok(token) => {
                let token = token.trim().to_string();
                if token.is_empty() {
                    bail!("auth token file {} is empty", path.display());
                }
                args.auth_token = Some(token);
            }
            Err(e) => bail!("failed to read auth token file {}: {e}", path.display()),
        }
    }

    // Route all diagnostic logging strictly to stderr so stdout stays 100% clean for
    // `--stdio` binary FDP framing and `--probe --json` structured output.
    let filter = EnvFilter::try_new(&args.log_level).unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(filter)
        .with_target(false)
        .compact()
        .init();

    watchdog::install_parent_death_guard();

    let ctx = discover_session(&args);

    if args.probe {
        return run_probe(&ctx, &args);
    }

    let result = run_server(ctx, args.clone()).await;
    watchdog::maybe_self_cleanup(args.self_cleanup);
    result
}

async fn run_server(ctx: session::SessionContext, args: CliArgs) -> Result<()> {
    let mut shutdown = Shutdown::listen()?;
    if args.stdio {
        info!(
            "starting ferrumd v{} in --stdio mode (detected: {} on {})",
            env!("CARGO_PKG_VERSION"),
            ctx.desktop_env,
            ctx.display_server
        );
        let stream = StdioStream::new();
        match serve_until_shutdown(stream, ctx, args, &mut shutdown).await {
            SessionEnd::Closed(res) => res,
            SessionEnd::Shutdown => {
                info!("received shutdown signal, exiting --stdio session");
                Ok(())
            }
        }
    } else if let Some(ref unix_path) = args.unix {
        let listener = bind_unix(unix_path, args.json).await?;
        let idle = (args.idle_timeout > 0).then(|| Duration::from_secs(args.idle_timeout));
        loop {
            let accept_fut = listener.accept();
            let stream = tokio::select! {
                res = accept_fut => res?.0,
                _ = shutdown.received() => {
                    info!("received shutdown signal");
                    break;
                }
                _ = async {
                    if let Some(d) = idle {
                        tokio::time::sleep(d).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!("idle timeout reached, shutting down");
                    break;
                }
            };
            // Re-discover the live desktop environment per incoming connection so a long-running
            // daemon always reflects recent GUI logins, unlocks, or Wayland/D-Bus restarts.
            let fresh_ctx = discover_session(&args);
            match serve_until_shutdown(stream, fresh_ctx, args.clone(), &mut shutdown).await {
                SessionEnd::Closed(Err(e)) => warn!("FDP Unix session ended with error: {e:#}"),
                SessionEnd::Shutdown => {
                    info!("received shutdown signal, dropping the active session");
                    break;
                }
                SessionEnd::Closed(Ok(())) => {}
            }
            if args.once {
                break;
            }
        }
        let _ = std::fs::remove_file(unix_path);
        Ok(())
    } else if let Some(ref addr) = args.listen {
        let listener = bind_tcp(addr, args.json).await?;
        let idle = (args.idle_timeout > 0).then(|| Duration::from_secs(args.idle_timeout));
        loop {
            let accept_fut = listener.accept();
            let (stream, peer) = tokio::select! {
                res = accept_fut => res?,
                _ = shutdown.received() => {
                    info!("received shutdown signal");
                    break;
                }
                _ = async {
                    if let Some(d) = idle {
                        tokio::time::sleep(d).await;
                    } else {
                        std::future::pending::<()>().await;
                    }
                } => {
                    info!("idle timeout reached, shutting down");
                    break;
                }
            };
            let _ = stream.set_nodelay(true);
            info!("accepted FDP TCP connection from {peer}");
            // Re-discover the live desktop environment per incoming connection so a long-running
            // daemon always reflects recent GUI logins, unlocks, or Wayland/D-Bus restarts.
            let fresh_ctx = discover_session(&args);
            match serve_until_shutdown(stream, fresh_ctx, args.clone(), &mut shutdown).await {
                SessionEnd::Closed(Err(e)) => error!("FDP TCP session ({peer}) ended: {e:#}"),
                SessionEnd::Shutdown => {
                    info!("received shutdown signal, dropping the session with {peer}");
                    break;
                }
                SessionEnd::Closed(Ok(())) => {}
            }
            if args.once {
                break;
            }
        }
        Ok(())
    } else {
        bail!(
            "specify one transport mode: --stdio (for SSH tunneling), --listen <ADDR>, --unix <PATH>, or --probe"
        );
    }
}

/// SIGINT / SIGTERM, registered once for the lifetime of the process.
///
/// tokio hands a signal only to streams that were registered before it arrived, so the stream
/// has to outlive every `select!` that polls it. Registering a fresh one per call swallowed all
/// signals that came while nothing was polling (i.e. for the whole duration of a session): a
/// daemon with an active client ignored `kill` and `systemctl stop` for good.
struct Shutdown {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
}

impl Shutdown {
    fn listen() -> Result<Self> {
        use tokio::signal::unix::{signal, SignalKind};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt()).context("cannot listen for SIGINT")?,
            terminate: signal(SignalKind::terminate()).context("cannot listen for SIGTERM")?,
        })
    }

    /// Resolves as soon as SIGINT or SIGTERM has been received, whenever that was.
    async fn received(&mut self) {
        tokio::select! {
            _ = self.interrupt.recv() => {},
            _ = self.terminate.recv() => {},
        }
    }
}

/// How a served connection ended.
enum SessionEnd {
    /// The client disconnected, or the session failed.
    Closed(Result<()>),
    /// SIGINT / SIGTERM arrived while the session was running.
    Shutdown,
}

/// Serve one connection until it ends or a shutdown signal arrives.
async fn serve_until_shutdown<S>(
    stream: S,
    ctx: session::SessionContext,
    args: CliArgs,
    shutdown: &mut Shutdown,
) -> SessionEnd
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    tokio::select! {
        res = serve_session(stream, ctx, args) => SessionEnd::Closed(res),
        _ = shutdown.received() => SessionEnd::Shutdown,
    }
}
