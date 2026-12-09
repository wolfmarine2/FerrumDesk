use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{bail, Result};
use clap::{Parser, Subcommand};
use fdp_client::{ClientConfig, ClientEvent, ClientFramebuffer, FdpClient};
use fdp_protocol::codec::H264Decoder;
use tokio::io::{AsyncRead, AsyncWrite};
use tracing_subscriber::EnvFilter;

#[derive(Debug, Parser)]
#[command(
    name = "fdp-cli",
    version,
    about = "Ferrum Desktop Protocol (FDP) diagnostic, screenshot, and benchmark CLI client"
)]
struct Cli {
    /// Connect to a TCP `ferrumd --listen` endpoint (e.g. `127.0.0.1:14900`).
    #[arg(long, global = true)]
    tcp: Option<String>,

    /// Spawn a command speaking FDP on stdio (e.g. `--stdio "ferrumd --stdio --virtual-session"`).
    #[arg(long, global = true, value_name = "CMD")]
    stdio: Option<String>,

    /// Optional shared authentication token for BLAKE3 challenge-response auth.
    #[arg(long, global = true, env = "FERRUMD_AUTH_TOKEN")]
    auth_token: Option<String>,

    /// Preferred frame rate.
    #[arg(long, global = true, default_value_t = 30)]
    fps: u16,

    /// Preferred quality (10..=100).
    #[arg(long, global = true, default_value_t = 82)]
    quality: u8,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    /// Perform handshake and print server desktop environment, backend, and monitor topology.
    Info,
    /// Capture one full decoded desktop frame and save it as a PNG screenshot.
    Screenshot {
        /// Output PNG path.
        #[arg(short, long, default_value = "screenshot.png")]
        out: PathBuf,
    },
    /// Stream frames for N seconds and report real FPS, dirty tile counts, and bandwidth.
    Bench {
        /// Benchmark duration in seconds.
        #[arg(short, long, default_value_t = 3)]
        seconds: u64,
    },
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_writer(std::io::stderr)
        .with_env_filter(EnvFilter::from_default_env())
        .compact()
        .init();

    let cli = Cli::parse();
    let cfg = ClientConfig {
        client_name: format!("fdp-cli/{}", env!("CARGO_PKG_VERSION")),
        preferred_fps: cli.fps,
        preferred_quality: cli.quality,
        auth_token: cli.auth_token.clone(),
        ..Default::default()
    };

    if let Some(ref addr) = cli.tcp {
        let client = FdpClient::connect_tcp(addr, cfg).await?;
        run_command(client, cli.command).await
    } else if let Some(ref cmd_line) = cli.stdio {
        let parts: Vec<String> = cmd_line.split_whitespace().map(str::to_string).collect();
        let Some((prog, rest)) = parts.split_first() else {
            bail!("--stdio command cannot be empty");
        };
        let client = FdpClient::connect_child_stdio(prog, rest, cfg).await?;
        run_command(client, cli.command).await
    } else {
        bail!("specify either --tcp <ADDR> or --stdio <CMD>");
    }
}

async fn run_command<S: AsyncRead + AsyncWrite + Unpin + Send + 'static>(
    mut client: FdpClient<S>,
    cmd: Commands,
) -> Result<()> {
    match cmd {
        Commands::Info => {
            println!("{}", serde_json::to_string_pretty(&client.server_hello)?);
            client.disconnect("info complete").await?;
        }
        Commands::Screenshot { out } => {
            let mut fb = ClientFramebuffer::new();
            let mut h264 = H264Decoder::new();
            let deadline = Instant::now() + Duration::from_secs(10);
            let mut captured = false;
            while Instant::now() < deadline {
                match client.next_event().await? {
                    ClientEvent::Frame(frame) => {
                        let dirty = client.decode_and_ack(&frame, &mut fb).await?;
                        if fb.width > 0 && fb.height > 0 && !dirty.is_empty() {
                            fb.save_png(&out)?;
                            println!(
                                "Saved {}x{} screenshot ({} tiles) -> {}",
                                fb.width,
                                fb.height,
                                dirty.len(),
                                out.display()
                            );
                            captured = true;
                            break;
                        }
                    }
                    ClientEvent::Video(video) => {
                        if client
                            .decode_video_and_ack(&video, &mut fb, &mut h264)
                            .await?
                            && fb.width > 0
                            && fb.height > 0
                        {
                            fb.save_png(&out)?;
                            println!(
                                "Saved {}x{} screenshot (H.264) -> {}",
                                fb.width,
                                fb.height,
                                out.display()
                            );
                            captured = true;
                            break;
                        }
                    }
                    ClientEvent::Disconnected(r) => bail!("disconnected before frame: {r}"),
                    _ => {}
                }
            }
            client.disconnect("screenshot complete").await?;
            if !captured {
                bail!("timed out waiting for first FDP frame");
            }
        }
        Commands::Bench { seconds } => {
            let mut fb = ClientFramebuffer::new();
            let mut h264 = H264Decoder::new();
            let start = Instant::now();
            let duration = Duration::from_secs(seconds.max(1));
            let mut frames = 0u64;
            let mut tiles = 0u64;
            let mut bytes = 0u64;

            while start.elapsed() < duration {
                let remaining = duration.saturating_sub(start.elapsed());
                let ev = tokio::time::timeout(remaining, client.next_event()).await;
                match ev {
                    Ok(Ok(ClientEvent::Frame(frame))) => {
                        frames += 1;
                        tiles += frame.tiles.len() as u64;
                        bytes += frame.tiles.iter().map(|t| t.data.len() as u64).sum::<u64>();
                        client.decode_and_ack(&frame, &mut fb).await?;
                    }
                    Ok(Ok(ClientEvent::Video(video))) => {
                        frames += 1;
                        tiles += 1;
                        bytes += video.data.len() as u64;
                        client
                            .decode_video_and_ack(&video, &mut fb, &mut h264)
                            .await?;
                    }
                    Ok(Ok(ClientEvent::Disconnected(_))) => break,
                    Ok(Ok(ClientEvent::Stats(s))) => {
                        // Surface the server's own capture/encode split so a low frame rate can be
                        // attributed instead of guessed at.
                        let encoder = if s.encoder_name.is_empty() {
                            "tiles"
                        } else {
                            s.encoder_name.as_str()
                        };
                        eprintln!(
                            "  server: {:.1} fps | capture {:.2} ms | encode {:.2} ms | dirty {}% | encoder {}",
                            f64::from(s.fps_x10) / 10.0,
                            f64::from(s.capture_us) / 1000.0,
                            f64::from(s.encode_us) / 1000.0,
                            s.dirty_tile_ratio_pct,
                            encoder
                        );
                    }
                    Ok(Ok(_)) => {}
                    Ok(Err(e)) => return Err(e),
                    Err(_) => break,
                }
            }

            let elapsed = start.elapsed().as_secs_f64().max(0.001);
            println!(
                "Benchmark complete ({:.2}s): backend={} desktop={} res={}x{} frames={} ({:.1} fps) tiles={} payload={:.1} KiB ({:.1} kbps)",
                elapsed,
                client.server_hello.backend_name,
                client.server_hello.desktop_env,
                fb.width,
                fb.height,
                frames,
                frames as f64 / elapsed,
                tiles,
                bytes as f64 / 1024.0,
                (bytes as f64 * 8.0) / 1000.0 / elapsed
            );
            client.disconnect("benchmark complete").await?;
        }
    }
    Ok(())
}
