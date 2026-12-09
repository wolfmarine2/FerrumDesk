//! # Ferrum Desktop Protocol Client (`fdp-client`)
//!
//! 100% pure-Rust cross-platform async client library for **FerrumDesk** (`ferrumd`).
//! Designed to embed cleanly inside **FerrumTerm** on Windows over a `russh::ChannelStream`
//! (`FdpClient::connect_stream`), TCP (`FdpClient::connect_tcp`), or local child stdio.

pub mod framebuffer;

use std::pin::Pin;
use std::process::Stdio;
use std::task::{Context as TaskContext, Poll};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use fdp_protocol::auth::compute_auth_mac;
use fdp_protocol::keysym::from_windows_vk;
use fdp_protocol::wire::{read_message, write_message};
use fdp_protocol::{
    AuthResponse, Capabilities, ClientHello, ClipboardUpdate, CodecId, CursorUpdate,
    DisplayTopology, ErrorNotice, FdpMessage, FrameAck, FrameUpdate, KeyEvent, Modifiers,
    MouseButton, PingPong, PointerButton, PointerMove, PointerScroll, QualityHint, ResizeRequest,
    SelectDisplay, ServerHello, ServerStats, TextInput, VideoFrame, DEFAULT_TILE_SIZE,
    FDP_VERSION_MAJOR, FDP_VERSION_MINOR,
};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf, ReadHalf, WriteHalf};
use tokio::net::TcpStream;
use tokio::process::{Child, ChildStdin, ChildStdout, Command};

pub use framebuffer::{ClientFramebuffer, CursorState};

/// Client connection and handshake preferences.
#[derive(Debug, Clone)]
pub struct ClientConfig {
    pub client_name: String,
    pub preferred_fps: u16,
    pub preferred_quality: u8,
    pub tile_size: u16,
    pub initial_width: u16,
    pub initial_height: u16,
    pub auth_token: Option<String>,
    pub supported_codecs: Vec<CodecId>,
    pub capabilities: Capabilities,
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            client_name: format!("fdp-client/{}", env!("CARGO_PKG_VERSION")),
            preferred_fps: 30,
            preferred_quality: 82,
            tile_size: DEFAULT_TILE_SIZE,
            initial_width: 0,
            initial_height: 0,
            auth_token: None,
            supported_codecs: CodecId::default_pure_rust(),
            capabilities: Capabilities::all_standard(),
        }
    }
}

/// High-level events received from `ferrumd`.
#[derive(Debug, Clone)]
pub enum ClientEvent {
    Frame(FrameUpdate),
    Video(VideoFrame),
    Cursor(CursorUpdate),
    Topology(DisplayTopology),
    Clipboard(ClipboardUpdate),
    Stats(ServerStats),
    Pong(PingPong),
    Error(ErrorNotice),
    Disconnected(String),
}

/// Bidirectional stream wrapping a spawned child process (`ferrumd --stdio`).
pub struct ChildStdioStream {
    _child: Child,
    stdout: ChildStdout,
    stdin: ChildStdin,
}

impl AsyncRead for ChildStdioStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdout).poll_read(cx, buf)
    }
}

impl AsyncWrite for ChildStdioStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stdin).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stdin).poll_shutdown(cx)
    }
}

/// Active FDP v1 client connection.
pub struct FdpClient<S> {
    reader: ReadHalf<S>,
    writer: WriteHalf<S>,
    pub server_hello: ServerHello,
    clipboard_seq: u64,
}

impl FdpClient<TcpStream> {
    /// Connect to a `ferrumd --listen` TCP endpoint.
    pub async fn connect_tcp(addr: &str, config: ClientConfig) -> Result<Self> {
        let stream = TcpStream::connect(addr)
            .await
            .with_context(|| format!("failed to connect to FDP server at {addr}"))?;
        let _ = stream.set_nodelay(true);
        Self::connect_stream(stream, config).await
    }
}

impl FdpClient<ChildStdioStream> {
    /// Spawn a local or SSH-tunneled command (such as `ferrumd --stdio`) and speak FDP over its stdin/stdout.
    pub async fn connect_child_stdio(
        program: &str,
        args: &[String],
        config: ClientConfig,
    ) -> Result<Self> {
        let mut child = Command::new(program)
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to spawn '{program}'"))?;

        let stdin = child.stdin.take().context("child stdin unavailable")?;
        let stdout = child.stdout.take().context("child stdout unavailable")?;
        let stream = ChildStdioStream {
            _child: child,
            stdout,
            stdin,
        };
        Self::connect_stream(stream, config).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> FdpClient<S> {
    /// Perform the FDP v1 handshake (and optional BLAKE3 auth) over any `AsyncRead + AsyncWrite`
    /// stream — including a `russh::ChannelStream` inside FerrumTerm!
    pub async fn connect_stream(stream: S, config: ClientConfig) -> Result<Self> {
        let (mut reader, mut writer) = tokio::io::split(stream);

        let hello = ClientHello {
            protocol_major: FDP_VERSION_MAJOR,
            protocol_minor: FDP_VERSION_MINOR,
            client_name: config.client_name,
            supported_codecs: config.supported_codecs,
            capabilities: config.capabilities,
            preferred_fps: config.preferred_fps,
            preferred_quality: config.preferred_quality,
            tile_size: config.tile_size,
            initial_width: config.initial_width,
            initial_height: config.initial_height,
        };
        write_message(&mut writer, &FdpMessage::ClientHello(hello)).await?;

        let server_hello = match read_message(&mut reader).await? {
            FdpMessage::ServerHello(sh) => sh,
            FdpMessage::ErrorNotice(err) => {
                bail!("server rejected handshake ({}): {}", err.code, err.message);
            }
            other => bail!("expected ServerHello, got {:?}", other.msg_type()),
        };

        if server_hello.auth_required {
            let token = config
                .auth_token
                .as_deref()
                .context("server requires an auth token, but none was provided")?;
            let challenge = match read_message(&mut reader).await? {
                FdpMessage::AuthChallenge(c) => c,
                other => bail!("expected AuthChallenge, got {:?}", other.msg_type()),
            };
            let mac = compute_auth_mac(token, &challenge.nonce);
            write_message(&mut writer, &FdpMessage::AuthResponse(AuthResponse { mac })).await?;
            match read_message(&mut reader).await? {
                FdpMessage::AuthResult(res) if res.accepted => {}
                FdpMessage::AuthResult(res) => {
                    bail!("FDP authentication failed: {}", res.reason);
                }
                other => bail!("expected AuthResult, got {:?}", other.msg_type()),
            }
        }

        Ok(Self {
            reader,
            writer,
            server_hello,
            clipboard_seq: 0,
        })
    }

    /// Receive the next event from `ferrumd`.
    pub async fn next_event(&mut self) -> Result<ClientEvent> {
        loop {
            match read_message(&mut self.reader).await {
                Ok(FdpMessage::FrameUpdate(f)) => return Ok(ClientEvent::Frame(f)),
                Ok(FdpMessage::VideoFrame(v)) => return Ok(ClientEvent::Video(v)),
                Ok(FdpMessage::CursorUpdate(c)) => return Ok(ClientEvent::Cursor(c)),
                Ok(FdpMessage::DisplayTopology(t)) => return Ok(ClientEvent::Topology(t)),
                Ok(FdpMessage::ClipboardUpdate(cb)) => return Ok(ClientEvent::Clipboard(cb)),
                Ok(FdpMessage::ServerStats(s)) => return Ok(ClientEvent::Stats(s)),
                Ok(FdpMessage::Pong(p)) => return Ok(ClientEvent::Pong(p)),
                Ok(FdpMessage::ErrorNotice(e)) => return Ok(ClientEvent::Error(e)),
                Ok(FdpMessage::Disconnect { reason }) => {
                    return Ok(ClientEvent::Disconnected(reason))
                }
                Ok(FdpMessage::Ping(p)) => {
                    let _ = write_message(&mut self.writer, &FdpMessage::Pong(p)).await;
                }
                Ok(_) => continue,
                Err(fdp_protocol::ProtocolError::ConnectionClosed) => {
                    return Ok(ClientEvent::Disconnected("EOF".into()));
                }
                Err(e) => return Err(e.into()),
            }
        }
    }

    /// Apply a frame update to `fb` and automatically send a paced [`FrameAck`] back to `ferrumd`.
    pub async fn decode_and_ack(
        &mut self,
        update: &FrameUpdate,
        fb: &mut ClientFramebuffer,
    ) -> Result<Vec<fdp_protocol::codec::Rect>> {
        let start = Instant::now();
        let dirty = fb.apply_frame_update(update)?;
        let decode_us = start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        self.send_frame_ack(update.frame_id, decode_us).await?;
        Ok(dirty)
    }

    /// Decode an H.264 video frame into `fb` and send a paced [`FrameAck`].
    pub async fn decode_video_and_ack(
        &mut self,
        video: &VideoFrame,
        fb: &mut ClientFramebuffer,
        decoder: &mut fdp_protocol::codec::H264Decoder,
    ) -> Result<bool> {
        let start = Instant::now();
        let decoded = decoder.decode(&video.data)?;
        let decode_us = start.elapsed().as_micros().min(u128::from(u32::MAX)) as u32;
        self.send_frame_ack(video.frame_id, decode_us).await?;
        if let Some((w, h, rgba)) = decoded {
            let target_len = usize::from(w) * usize::from(h) * 4;
            if fb.width != w || fb.height != h || fb.rgba.len() != target_len {
                fb.width = w;
                fb.height = h;
                fb.rgba.resize(target_len, 0);
            }
            fb.display_id = video.display_id;
            fb.last_frame_id = video.frame_id;
            fb.rgba.copy_from_slice(rgba);
            Ok(true)
        } else {
            Ok(false)
        }
    }

    pub async fn send_frame_ack(&mut self, frame_id: u64, decode_time_us: u32) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::FrameAck(FrameAck {
                frame_id,
                decode_time_us,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_pointer_move(
        &mut self,
        display_id: u32,
        x: i16,
        y: i16,
        display_width: u16,
        display_height: u16,
    ) -> Result<()> {
        let norm_x = if display_width > 1 {
            ((u32::from(x.max(0) as u16) * 65535) / u32::from(display_width - 1)).min(65535) as u16
        } else {
            0
        };
        let norm_y = if display_height > 1 {
            ((u32::from(y.max(0) as u16) * 65535) / u32::from(display_height - 1)).min(65535) as u16
        } else {
            0
        };
        write_message(
            &mut self.writer,
            &FdpMessage::PointerMove(PointerMove {
                display_id,
                x,
                y,
                normalized_x: norm_x,
                normalized_y: norm_y,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_pointer_button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::PointerButton(PointerButton { button, pressed }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_pointer_scroll(&mut self, dx: i16, dy: i16, smooth: bool) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::PointerScroll(PointerScroll { dx, dy, smooth }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_key(&mut self, event: KeyEvent) -> Result<()> {
        write_message(&mut self.writer, &FdpMessage::KeyEvent(event)).await?;
        Ok(())
    }

    /// Helper specifically designed for **FerrumTerm** on Windows: translates a Win32 `VK_*`
    /// key event into both X11 KeySym and Linux evdev keycode and transmits it over FDP.
    pub async fn send_windows_vk(
        &mut self,
        win_vk: u16,
        pressed: bool,
        modifiers: Modifiers,
    ) -> Result<()> {
        let shifted = modifiers.contains(Modifiers::SHIFT);
        if let Some((keysym, evdev_keycode)) = from_windows_vk(win_vk, shifted) {
            self.send_key(KeyEvent {
                keysym,
                evdev_keycode,
                pressed,
                modifiers,
            })
            .await?;
        }
        Ok(())
    }

    pub async fn send_text(&mut self, text: impl Into<String>) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::TextInput(TextInput { text: text.into() }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_resize(&mut self, display_id: u32, width: u16, height: u16) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::ResizeRequest(ResizeRequest {
                display_id,
                width,
                height,
                scale_millifactor: 1000,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_select_display(&mut self, display_id: Option<u32>) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::SelectDisplay(SelectDisplay { display_id }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_quality_hint(&mut self, hint: QualityHint) -> Result<()> {
        write_message(&mut self.writer, &FdpMessage::QualityHint(hint)).await?;
        Ok(())
    }

    pub async fn send_clipboard_text(&mut self, text: &str) -> Result<()> {
        self.clipboard_seq += 1;
        write_message(
            &mut self.writer,
            &FdpMessage::ClipboardUpdate(ClipboardUpdate {
                mime_type: "text/plain;charset=utf-8".into(),
                sequence: self.clipboard_seq,
                data: text.as_bytes().to_vec(),
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn send_ping(&mut self, nonce: u64) -> Result<()> {
        let timestamp_us = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_micros() as u64)
            .unwrap_or(0);
        write_message(
            &mut self.writer,
            &FdpMessage::Ping(PingPong {
                nonce,
                timestamp_us,
            }),
        )
        .await?;
        Ok(())
    }

    pub async fn disconnect(&mut self, reason: impl Into<String>) -> Result<()> {
        write_message(
            &mut self.writer,
            &FdpMessage::Disconnect {
                reason: reason.into(),
            },
        )
        .await?;
        Ok(())
    }
}
