use std::path::Path;
use std::pin::Pin;
use std::task::{Context, Poll};

use anyhow::{Context as _, Result};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, Stdin, Stdout};
use tokio::net::{TcpListener, UnixListener};
use tracing::info;

/// Bidirectional async stream wrapping stdin + stdout for `--stdio` SSH exec tunneling.
pub struct StdioStream {
    stdin: Stdin,
    stdout: Stdout,
}

impl StdioStream {
    pub fn new() -> Self {
        Self {
            stdin: tokio::io::stdin(),
            stdout: tokio::io::stdout(),
        }
    }
}

impl Default for StdioStream {
    fn default() -> Self {
        Self::new()
    }
}

impl AsyncRead for StdioStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_read(cx, buf)
    }
}

impl AsyncWrite for StdioStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdout).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_shutdown(cx)
    }
}

/// Bind a TCP listener and optionally emit a JSON ready banner for FerrumTerm SSH automation.
pub async fn bind_tcp(addr: &str, emit_json: bool) -> Result<TcpListener> {
    let listener = TcpListener::bind(addr)
        .await
        .with_context(|| format!("failed to bind TCP listener on {addr}"))?;
    let local_addr = listener.local_addr()?;
    info!("ferrumd listening on tcp://{local_addr}");
    if emit_json {
        println!(
            "{}",
            serde_json::json!({
                "event": "ready",
                "transport": "tcp",
                "address": local_addr.to_string(),
                "port": local_addr.port(),
                "protocol": "FDP1",
                "version": env!("CARGO_PKG_VERSION"),
            })
        );
    }
    Ok(listener)
}

/// Bind a Unix domain socket listener (removing any stale socket file first).
pub async fn bind_unix(path: &Path, emit_json: bool) -> Result<UnixListener> {
    if path.exists() {
        let _ = std::fs::remove_file(path);
    }
    let listener = UnixListener::bind(path)
        .with_context(|| format!("failed to bind Unix socket at {}", path.display()))?;
    info!("ferrumd listening on unix://{}", path.display());
    if emit_json {
        println!(
            "{}",
            serde_json::json!({
                "event": "ready",
                "transport": "unix",
                "path": path.display().to_string(),
                "protocol": "FDP1",
                "version": env!("CARGO_PKG_VERSION"),
            })
        );
    }
    Ok(listener)
}
