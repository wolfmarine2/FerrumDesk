pub mod transport;

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{bail, Context, Result};
use fdp_protocol::auth::{generate_nonce, verify_auth_mac};
use fdp_protocol::codec::{HybridEncoderConfig, HybridTileEncoder};
use fdp_protocol::wire::{read_message, write_message};
use fdp_protocol::{
    AuthChallenge, AuthResult, Capabilities, ClipboardUpdate, CodecId, CursorUpdate,
    DisplayTopology, ErrorNotice, FdpMessage, FrameUpdate, KeyEvent, PointerButton, PointerMove,
    PointerScroll, QualityHint, ResizeRequest, ServerHello, VideoFrame, FDP_VERSION_MAJOR,
    FDP_VERSION_MINOR,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::backend::open_best_backend;
use crate::config::{CliArgs, MAX_FPS};
use crate::metrics::MetricsTracker;
use crate::session::SessionContext;
use crate::video::StreamEncoder;

/// Consecutive capture failures before abandoning a backend that opened but cannot deliver frames.
const MAX_CONSECUTIVE_CAPTURE_ERRORS: u32 = 20;

/// Non-fatal notice telling the client which video encoder serves the session.
const NOTICE_VIDEO_ENCODER: u32 = 102;

/// Where a session is in the H.264 encoder chain: the configured preference (hardware first),
/// then the always-available software encoder, then giving up on whole-frame video for tiles.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VideoStage {
    Preferred,
    Software,
    Off,
}

impl VideoStage {
    /// Demote after the current encoder failed mid-stream. A failed encoder is never retried
    /// within the session: re-probing hardware on every frame would spin the worker.
    fn demote(self) -> Self {
        match self {
            Self::Preferred => Self::Software,
            Self::Software | Self::Off => Self::Off,
        }
    }
}

/// Commands dispatched from the async FDP reader task into the synchronous desktop backend thread.
enum BackendCommand {
    PointerMove(PointerMove),
    PointerButton(PointerButton),
    PointerScroll(PointerScroll),
    KeyEvent(KeyEvent),
    TextInput(String),
    SelectDisplay(Option<u32>),
    Resize(ResizeRequest),
    QualityHint(QualityHint),
    ClipboardWrite(String),
    Shutdown,
}

/// Run one complete FDP v1 server session over any bidirectional async stream (Stdio, TCP, Unix).
pub async fn serve_session<S>(stream: S, ctx: SessionContext, args: CliArgs) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (mut reader, mut writer) = tokio::io::split(stream);

    // 1. Handshake: expect ClientHello
    let first_msg = read_message(&mut reader)
        .await
        .context("failed to read ClientHello")?;
    let client_hello = match first_msg {
        FdpMessage::ClientHello(h) => h,
        other => bail!(
            "expected ClientHello as first frame, got {:?}",
            other.msg_type()
        ),
    };

    if client_hello.protocol_major != FDP_VERSION_MAJOR {
        let notice = ErrorNotice {
            code: 400,
            fatal: true,
            message: format!(
                "incompatible FDP major version: client={} server={}",
                client_hello.protocol_major, FDP_VERSION_MAJOR
            ),
        };
        let _ = write_message(&mut writer, &FdpMessage::ErrorNotice(notice)).await;
        bail!(
            "incompatible client protocol major version {}",
            client_hello.protocol_major
        );
    }

    info!(
        "FDP handshake from '{}' (v{}.{}, pref_fps={}, quality={}, tile={})",
        client_hello.client_name,
        client_hello.protocol_major,
        client_hello.protocol_minor,
        client_hello.preferred_fps,
        client_hello.preferred_quality,
        client_hello.tile_size
    );

    // 2. Spawn dedicated long-lived OS thread for the desktop backend.
    //    Opening the backend directly on this thread guarantees Linux PR_SET_PDEATHSIG on
    //    child processes (such as Xvfb / virtual WMs) remains bound to the full session
    //    lifetime rather than an ephemeral Tokio blocking-pool thread!
    type InitPayload = Result<(
        String,
        Capabilities,
        Vec<fdp_protocol::DisplayInfo>,
        Vec<String>,
    )>;
    type StartPayload = (HybridEncoderConfig, Capabilities, bool, u16, bool);

    let (init_tx, init_rx) = tokio::sync::oneshot::channel::<InitPayload>();
    let (start_tx, start_rx) = tokio::sync::oneshot::channel::<StartPayload>();
    let (out_tx, mut out_rx) = mpsc::channel::<FdpMessage>(32);
    let (cmd_tx, mut cmd_rx) = mpsc::channel::<BackendCommand>(256);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let last_acked_frame = Arc::new(AtomicU64::new(0));

    let ctx_worker = ctx.clone();
    let args_worker = args.clone();
    let req_init_w = client_hello.initial_width;
    let req_init_h = client_hello.initial_height;
    let stop_worker = Arc::clone(&stop_flag);
    let acked_worker = Arc::clone(&last_acked_frame);
    let worker_tx = out_tx.clone();

    let worker_handle = std::thread::Builder::new()
        .name("ferrumd-backend".into())
        .spawn(move || {
            let (mut backend, fallback_notes) = match open_best_backend(&ctx_worker, &args_worker) {
                Ok(pair) => pair,
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };

            if req_init_w >= 320
                && req_init_h >= 240
                && backend
                    .capabilities()
                    .contains(Capabilities::VIRTUAL_DISPLAY)
            {
                let _ = backend.resize_display(ResizeRequest {
                    display_id: 0,
                    width: req_init_w,
                    height: req_init_h,
                    scale_millifactor: 1000,
                });
            }

            let displays = match backend.displays() {
                Ok(d) => d,
                Err(e) => {
                    let _ = init_tx.send(Err(e));
                    return;
                }
            };
            let backend_name = backend.name().to_string();
            let backend_caps = backend.capabilities();
            if init_tx
                .send(Ok((
                    backend_name.clone(),
                    backend_caps,
                    displays,
                    fallback_notes,
                )))
                .is_err()
            {
                return;
            }

            let Ok((encoder_config, negotiated_caps, use_ack_pacing, target_fps, use_h264)) =
                start_rx.blocking_recv()
            else {
                return;
            };

            let mut encoder = HybridTileEncoder::new(encoder_config.clone());
            let mut h264_encoder: Option<StreamEncoder> = None;
            let mut use_h264 = use_h264;
            let mut video_stage = VideoStage::Preferred;
            let encoder_choice = args_worker.video_encoder;
            // Short encoder name reported to the client's status line.
            let mut encoder_name = String::new();
            let mut h264_quality = encoder_config.quality;
            let mut metrics = MetricsTracker::new();
            let mut active_display_id: Option<u32> = None;
            let mut current_fps = u64::from(target_fps.max(1));
            let mut frame_id = 0u64;
            let mut force_keyframe = true;
            let mut last_cursor_hash = 0u64;
            let mut last_cursor_pos = (i16::MIN, i16::MIN);
            let mut last_clipboard_sent: Option<String> = None;
            let mut clipboard_seq = 1u64;
            let mut last_clipboard_poll = Instant::now() - Duration::from_millis(600);
            let mut last_frame_sent_at = Instant::now();
            let mut clipboard_pending: Option<
                std::sync::mpsc::Receiver<anyhow::Result<Option<String>>>,
            > = None;
            let mut next_frame_at = Instant::now();
            let mut consecutive_capture_errors = 0u32;

            while !stop_worker.load(Ordering::Relaxed) {
                // Pointer motion is a latest-value stream. Collapse motion queued during an
                // expensive capture/encode, but preserve every button, key and scroll command.
                let mut pending_motion: Option<PointerMove> = None;
                // Drain all pending input/control commands immediately for ultra-low latency
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        BackendCommand::PointerMove(ev) => {
                            pending_motion = Some(ev);
                        }
                        BackendCommand::PointerButton(ev) => {
                            let _ = backend.inject_pointer_button(ev);
                        }
                        BackendCommand::PointerScroll(ev) => {
                            let _ = backend.inject_pointer_scroll(ev);
                        }
                        BackendCommand::KeyEvent(ev) => {
                            let _ = backend.inject_key(ev);
                        }
                        BackendCommand::TextInput(text) => {
                            let _ = backend.inject_text(&text);
                        }
                        BackendCommand::SelectDisplay(id) => {
                            active_display_id = id;
                            encoder.invalidate();
                            force_keyframe = true;
                        }
                        BackendCommand::Resize(req) => match backend.resize_display(req) {
                            Ok(true) => {
                                encoder.invalidate();
                                force_keyframe = true;
                                if let Ok(displays) = backend.displays() {
                                    let _ = worker_tx.blocking_send(FdpMessage::DisplayTopology(
                                        DisplayTopology {
                                            displays,
                                            active_display_id,
                                        },
                                    ));
                                }
                            }
                            Ok(false) => debug!("resize request unsupported by active backend"),
                            Err(e) => warn!("resize_display failed: {e:#}"),
                        },
                        BackendCommand::QualityHint(q) => {
                            if q.target_fps > 0 {
                                current_fps = u64::from(q.target_fps.clamp(1, MAX_FPS));
                                next_frame_at = Instant::now();
                            }
                            encoder.update_config(q.quality, q.lossless_text);
                            h264_quality = q.quality;
                            if let Some(ref mut h264) = h264_encoder {
                                if let Err(e) = h264.set_quality(q.quality, current_fps as u16) {
                                    warn!(
                                        "H.264 encoder {} cannot apply the new quality: {e:#}",
                                        h264.name()
                                    );
                                    // The current frame goes out as a tile keyframe instead.
                                    h264_encoder = None;
                                    video_stage = video_stage.demote();
                                    encoder.invalidate();
                                    force_keyframe = true;
                                }
                            }
                            if q.request_keyframe {
                                encoder.invalidate();
                                force_keyframe = true;
                            }
                        }
                        BackendCommand::ClipboardWrite(text) => {
                            last_clipboard_sent = Some(text.clone());
                            if let Err(e) = backend.write_clipboard_text(&text) {
                                debug!("write_clipboard_text failed: {e:#}");
                            }
                        }
                        BackendCommand::Shutdown => {
                            stop_worker.store(true, Ordering::Relaxed);
                            break;
                        }
                    }
                }

                if stop_worker.load(Ordering::Relaxed) {
                    break;
                }
                if let Some(ev) = pending_motion {
                    let _ = backend.inject_pointer_move(ev);
                }

                let target_interval = Duration::from_micros(1_000_000 / current_fps.max(1));
                let now = Instant::now();
                let frame_due = now >= next_frame_at;

                // Adaptive backpressure pacing: scale the in-flight window with target FPS
                // (3 frames at <=60 FPS, up to 8 frames at 160-165 FPS, ~50ms pipeline slack)
                // so high-refresh streaming isn't starved by RTT/decode turnaround.
                // H.264 frames are large and every one must be decoded before it can be acked;
                // a 3-frame window serializes the pipeline and caps the visible frame rate well
                // below the encoder's capability, so video mode gets a wider window.
                let max_in_flight = if use_h264 {
                    (current_fps / 10).clamp(6, 12)
                } else {
                    (current_fps / 20).clamp(3, 8)
                };
                let acked = acked_worker.load(Ordering::Relaxed);
                let in_flight = frame_id.saturating_sub(acked);
                let pacing_ok = !use_ack_pacing
                    || in_flight < max_in_flight
                    || last_frame_sent_at.elapsed() > Duration::from_millis(250);

                let mut got_frame = false;
                if frame_due && pacing_ok {
                    let cap_start = Instant::now();
                    match backend.capture_frame(active_display_id) {
                        Ok(Some(captured)) => {
                            got_frame = true;
                            let capture_us = cap_start.elapsed().as_micros() as u64;
                            consecutive_capture_errors = 0;
                            let enc_start = Instant::now();

                            // H.264 whole-frame path when negotiated; tile fallback on any error.
                            // `encoded` means the video encoder consumed this frame (sent, or
                            // buffered inside a pipelined encoder), so the tile path must skip it.
                            let mut encoded = false;
                            if use_h264 {
                                if video_stage == VideoStage::Off {
                                    use_h264 = false;
                                } else if h264_encoder.as_ref().is_some_and(|enc| {
                                    enc.dimensions() != (captured.width, captured.height)
                                }) {
                                    // An H.264 encoder is fixed to one geometry: reopen it.
                                    h264_encoder = None;
                                    force_keyframe = true;
                                }
                                if use_h264 && h264_encoder.is_none() {
                                    let opened = match video_stage {
                                        VideoStage::Preferred => StreamEncoder::open(
                                            captured.width,
                                            captured.height,
                                            captured.format,
                                            h264_quality,
                                            target_fps,
                                            encoder_choice,
                                        ),
                                        VideoStage::Software => {
                                            StreamEncoder::open_software(
                                                captured.width,
                                                captured.height,
                                                h264_quality,
                                                target_fps,
                                            )
                                            .map(|enc| (enc, Vec::new()))
                                            .map_err(|e| format!("{e:#}"))
                                        }
                                        VideoStage::Off => unreachable!("handled above"),
                                    };
                                    match opened {
                                        Ok((enc, skipped)) => {
                                            info!(
                                                "H.264 video encoder: {}{}",
                                                enc.describe(),
                                                if skipped.is_empty() {
                                                    String::new()
                                                } else {
                                                    format!(" (skipped: {})", skipped.join("; "))
                                                }
                                            );
                                            let mut message =
                                                format!("视频编码器: {}", enc.describe());
                                            if !enc.hardware() && !skipped.is_empty() {
                                                message.push_str(&format!(
                                                    "；更高优先级的编码器不可用：{}",
                                                    skipped.join("；")
                                                ));
                                            }
                                            encoder_name = enc.name().to_string();
                                            let _ = worker_tx.try_send(FdpMessage::ErrorNotice(
                                                ErrorNotice {
                                                    code: NOTICE_VIDEO_ENCODER,
                                                    fatal: false,
                                                    message: message.chars().take(480).collect(),
                                                },
                                            ));
                                            h264_encoder = Some(enc);
                                        }
                                        Err(reason) => {
                                            warn!(
                                                "no H.264 encoder available, streaming tiles: {reason}"
                                            );
                                            let _ = worker_tx.try_send(FdpMessage::ErrorNotice(
                                                ErrorNotice {
                                                    code: NOTICE_VIDEO_ENCODER,
                                                    fatal: false,
                                                    message: format!(
                                                        "未找到可用的 H.264 编码器，改用瓦片模式：{reason}"
                                                    )
                                                    .chars()
                                                    .take(480)
                                                    .collect(),
                                                },
                                            ));
                                            video_stage = VideoStage::Off;
                                            use_h264 = false;
                                        }
                                    }
                                }
                                if let Some(enc) = h264_encoder.as_mut() {
                                    match enc.encode(
                                        &captured.pixels,
                                        captured.stride_bytes,
                                        captured.format,
                                        force_keyframe,
                                    ) {
                                        Ok(packets) => {
                                            encoded = true;
                                            force_keyframe = false;
                                            last_frame_sent_at = Instant::now();
                                            let encode_us = enc_start.elapsed().as_micros() as u64;
                                            let mut bytes = 0usize;
                                            let mut writer_open = true;
                                            for packet in packets {
                                                frame_id += 1;
                                                bytes += packet.data.len();
                                                let vf = VideoFrame {
                                                    frame_id,
                                                    timestamp_us: now_unix_us(),
                                                    display_id: captured.display_id,
                                                    width: captured.width,
                                                    height: captured.height,
                                                    keyframe: packet.keyframe,
                                                    data: packet.data,
                                                };
                                                if worker_tx
                                                    .blocking_send(FdpMessage::VideoFrame(vf))
                                                    .is_err()
                                                {
                                                    writer_open = false;
                                                    break;
                                                }
                                            }
                                            metrics.record_frame(capture_us, encode_us, bytes, 1, 1);
                                            if !writer_open {
                                                break;
                                            }
                                        }
                                        Err(e) => {
                                            warn!(
                                                "H.264 encoder {} failed, demoting: {e:#}",
                                                enc.name()
                                            );
                                            h264_encoder = None;
                                            video_stage = video_stage.demote();
                                            if video_stage == VideoStage::Off {
                                                use_h264 = false;
                                            }
                                            force_keyframe = true;
                                            encoder.invalidate();
                                        }
                                    }
                                }
                            }

                            if !encoded {
                                match encoder.encode_frame(
                                    &captured.pixels,
                                    captured.width,
                                    captured.height,
                                    captured.stride_bytes,
                                    captured.format,
                                    captured.damage_rects.as_deref(),
                                    force_keyframe,
                                ) {
                                    Ok((tiles, full_frame, summary)) => {
                                        let encode_us = enc_start.elapsed().as_micros() as u64;
                                        if !tiles.is_empty() || full_frame {
                                            frame_id += 1;
                                            force_keyframe = false;
                                            last_frame_sent_at = Instant::now();
                                            metrics.record_frame(
                                                capture_us,
                                                encode_us,
                                                summary.encoded_bytes,
                                                summary.dirty_tiles,
                                                summary.total_tiles,
                                            );
                                            let update = FrameUpdate {
                                                frame_id,
                                                timestamp_us: now_unix_us(),
                                                display_id: captured.display_id,
                                                width: captured.width,
                                                height: captured.height,
                                                full_frame,
                                                tiles,
                                            };
                                            if worker_tx
                                                .blocking_send(FdpMessage::FrameUpdate(update))
                                                .is_err()
                                            {
                                                break;
                                            }
                                        }
                                    }
                                    Err(e) => warn!("tile encoding error: {e:#}"),
                                }
                            }
                            // The pixels are no longer needed: let the backend reuse the buffer.
                            backend.recycle_frame(captured);
                            let base =
                                if now.saturating_duration_since(next_frame_at) > target_interval {
                                    now
                                } else {
                                    next_frame_at
                                };
                            next_frame_at = (base + target_interval).max(Instant::now());
                        }
                        Ok(None) => {}
                        Err(e) => {
                            consecutive_capture_errors += 1;
                            warn!(
                                "capture_frame error ({consecutive_capture_errors}/{}): {e:#}",
                                MAX_CONSECUTIVE_CAPTURE_ERRORS
                            );
                            // A backend that opened but can never deliver a frame (e.g. DRM/KMS
                            // while a compositor holds DRM master) must not be retried forever:
                            // that streams zero frames for the whole session. Try the next
                            // candidate in the chain instead.
                            if consecutive_capture_errors >= MAX_CONSECUTIVE_CAPTURE_ERRORS {
                                match crate::backend::open_fallback_backend(
                                    &ctx_worker,
                                    &args_worker,
                                    backend.name(),
                                ) {
                                    Ok(Some((next, note))) => {
                                        warn!(
                                            "backend '{}' produced no frames; switching to '{}' ({note})",
                                            backend.name(),
                                            next.name()
                                        );
                                        let _ = worker_tx.try_send(FdpMessage::ErrorNotice(
                                            ErrorNotice {
                                                code: 101,
                                                fatal: false,
                                                message: format!(
                                                    "捕获后端 {} 无法出帧，已自动切换到 {}：{note}",
                                                    backend.name(),
                                                    next.name()
                                                ),
                                            },
                                        ));
                                        backend = next;
                                        encoder.invalidate();
                                        force_keyframe = true;
                                        consecutive_capture_errors = 0;
                                        if let Ok(displays) = backend.displays() {
                                            let _ = worker_tx.try_send(
                                                FdpMessage::DisplayTopology(DisplayTopology {
                                                    displays,
                                                    active_display_id,
                                                }),
                                            );
                                        }
                                    }
                                    Ok(None) => {
                                        consecutive_capture_errors = 0;
                                        debug!("no alternative capture backend available");
                                    }
                                    Err(e2) => {
                                        consecutive_capture_errors = 0;
                                        warn!("capture backend fallback failed: {e2:#}");
                                    }
                                }
                            }
                            std::thread::sleep(Duration::from_millis(5));
                            next_frame_at = Instant::now();
                        }
                    }
                }

                // Poll cursor updates (send pixel data only on shape hash change)
                if frame_due && negotiated_caps.contains(Capabilities::CURSOR_SHAPE) {
                    if let Ok(Some(cur)) = backend.capture_cursor() {
                        let shape_changed = cur.hash != last_cursor_hash;
                        let pos_changed = (cur.x, cur.y) != last_cursor_pos;
                        if shape_changed || pos_changed {
                            last_cursor_pos = (cur.x, cur.y);
                            let rgba = if shape_changed {
                                last_cursor_hash = cur.hash;
                                cur.rgba
                            } else {
                                Vec::new()
                            };
                            let _ = worker_tx.try_send(FdpMessage::CursorUpdate(CursorUpdate {
                                visible: cur.visible,
                                hash: cur.hash,
                                x: cur.x,
                                y: cur.y,
                                width: cur.width,
                                height: cur.height,
                                hotspot_x: cur.hotspot_x,
                                hotspot_y: cur.hotspot_y,
                                rgba,
                            }));
                        }
                    }
                }

                // Clipboard helpers are blocking external processes. Run at most one detached
                // poll on the blocking pool and never let a clipboard manager stall capture/input.
                if negotiated_caps.contains(Capabilities::CLIPBOARD_TEXT) {
                    if let Some(rx) = clipboard_pending.take() {
                        match rx.try_recv() {
                            Ok(Ok(Some(text))) => {
                                if last_clipboard_sent.as_deref() != Some(text.as_str()) {
                                    last_clipboard_sent = Some(text.clone());
                                    clipboard_seq += 1;
                                    let _ = worker_tx.try_send(FdpMessage::ClipboardUpdate(
                                        ClipboardUpdate {
                                            mime_type: "text/plain;charset=utf-8".into(),
                                            sequence: clipboard_seq,
                                            data: text.into_bytes(),
                                        },
                                    ));
                                }
                            }
                            Ok(Ok(None)) => {}
                            Ok(Err(e)) => debug!("clipboard poll failed: {e:#}"),
                            Err(std::sync::mpsc::TryRecvError::Empty) => {
                                clipboard_pending = Some(rx);
                            }
                            Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
                        }
                    }
                    if clipboard_pending.is_none()
                        && last_clipboard_poll.elapsed() >= Duration::from_millis(600)
                    {
                        last_clipboard_poll = Instant::now();
                        let prefer_wayland = backend.name().starts_with("wayland");
                        let (tx, rx) = std::sync::mpsc::sync_channel(1);
                        // This worker is a bare std::thread, NOT inside a Tokio runtime context,
                        // so spawn_blocking would panic ("no reactor running"). Use a dedicated
                        // short-lived std thread + std channel for the blocking clipboard call.
                        clipboard_pending = Some(rx);
                        if let Err(e) = std::thread::Builder::new()
                            .name("ferrumd-clipboard".into())
                            .spawn(move || {
                                let result = crate::backend::clipboard_cli::read_clipboard_via_cli(
                                    prefer_wayland,
                                );
                                let _ = tx.send(result);
                            })
                        {
                            clipboard_pending = None;
                            warn!("failed to spawn clipboard poll: {e}");
                        }
                    }
                }

                // Emit periodic server stats every 2 seconds
                if let Some(mut stats) =
                    metrics.maybe_snapshot(Duration::from_secs(2), &backend_name)
                {
                    stats.encoder_name = encoder_name.clone();
                    let _ = worker_tx.try_send(FdpMessage::ServerStats(stats));
                }

                // Wait cleanly for the next frame slot (or immediate PipeWire wake-up)
                // using bounded slices so incoming input commands are always dispatched promptly.
                let max_input_slice = if current_fps >= 60 {
                    Duration::from_millis(4)
                } else {
                    Duration::from_millis(8)
                };
                if frame_due && pacing_ok && !got_frame {
                    backend.wait_for_frame(max_input_slice);
                } else {
                    let wait = if !pacing_ok {
                        Duration::from_millis(2)
                    } else {
                        next_frame_at.saturating_duration_since(Instant::now())
                    };
                    if !wait.is_zero() {
                        std::thread::sleep(wait.min(max_input_slice));
                    }
                }
            }
            debug!("backend capture/input worker exited cleanly");
        })?;

    let (backend_name, backend_caps, displays, fallback_notes) = match init_rx.await {
        Ok(Ok(payload)) => payload,
        Ok(Err(e)) => {
            let notice = ErrorNotice {
                code: 500,
                fatal: true,
                message: format!("{e:#}"),
            };
            let _ = write_message(&mut writer, &FdpMessage::ErrorNotice(notice)).await;
            let _ = tokio::io::AsyncWriteExt::flush(&mut writer).await;
            let _ = tokio::task::spawn_blocking(move || worker_handle.join()).await;
            return Err(e);
        }
        Err(_) => {
            let notice = ErrorNotice {
                code: 500,
                fatal: true,
                message: "backend initialization thread exited unexpectedly".into(),
            };
            let _ = write_message(&mut writer, &FdpMessage::ErrorNotice(notice)).await;
            let _ = tokio::io::AsyncWriteExt::flush(&mut writer).await;
            let _ = tokio::task::spawn_blocking(move || worker_handle.join()).await;
            bail!("backend initialization thread exited unexpectedly");
        }
    };

    let server_codecs = CodecId::default_pure_rust();
    let negotiated_codecs: Vec<CodecId> = server_codecs
        .iter()
        .copied()
        .filter(|c| client_hello.supported_codecs.contains(c))
        .collect();
    let negotiated_codecs = if negotiated_codecs.is_empty() {
        vec![CodecId::Raw]
    } else {
        negotiated_codecs
    };

    let mut negotiated_caps = backend_caps.intersect(client_hello.capabilities);
    // Whole-frame H.264 is the default video mode. Which encoder serves it is decided when the
    // first frame arrives (it depends on the capture format and size): hardware when the host
    // has NVENC/VA-API, otherwise software, with the tile path behind all of them.
    let use_h264 = args.video == crate::config::VideoMode::H264
        && negotiated_caps.contains(Capabilities::VIDEO_STREAM_H264)
        && negotiated_codecs.contains(&CodecId::H264);
    if !use_h264 {
        // Never advertise video capability when the server will not stream video, so clients
        // can rely on the negotiated capability set to pick their render path.
        negotiated_caps = Capabilities(negotiated_caps.0 & !Capabilities::VIDEO_STREAM_H264);
    }
    let tile_size = client_hello.tile_size.clamp(16, 256);
    let target_fps = client_hello
        .preferred_fps
        .clamp(1, args.fps.clamp(1, MAX_FPS));
    let auth_required = args.auth_token.is_some();

    let server_hello = ServerHello {
        protocol_major: FDP_VERSION_MAJOR,
        protocol_minor: FDP_VERSION_MINOR,
        server_name: format!("ferrumd/{}", env!("CARGO_PKG_VERSION")),
        backend_name,
        desktop_env: ctx.desktop_env.to_string(),
        display_server: ctx.display_server.to_string(),
        hostname: ctx.hostname.clone(),
        os_pretty_name: ctx.os_pretty_name.clone(),
        negotiated_codecs: negotiated_codecs.clone(),
        negotiated_capabilities: negotiated_caps,
        tile_size,
        displays,
        auth_required,
    };

    write_message(&mut writer, &FdpMessage::ServerHello(server_hello)).await?;

    // 3. Optional BLAKE3 challenge-response authentication
    if let Some(ref token) = args.auth_token {
        let nonce = generate_nonce();
        write_message(
            &mut writer,
            &FdpMessage::AuthChallenge(AuthChallenge {
                nonce,
                realm: ctx.hostname.clone(),
            }),
        )
        .await?;

        let resp = read_message(&mut reader).await?;
        let mac = match resp {
            FdpMessage::AuthResponse(r) => r.mac,
            _ => {
                let _ = write_message(
                    &mut writer,
                    &FdpMessage::AuthResult(AuthResult {
                        accepted: false,
                        reason: "expected AuthResponse".into(),
                    }),
                )
                .await;
                drop(start_tx);
                let _ = tokio::task::spawn_blocking(move || worker_handle.join()).await;
                bail!("authentication protocol violation");
            }
        };

        if !verify_auth_mac(token, &nonce, &mac) {
            let _ = write_message(
                &mut writer,
                &FdpMessage::AuthResult(AuthResult {
                    accepted: false,
                    reason: "invalid authentication token".into(),
                }),
            )
            .await;
            drop(start_tx);
            let _ = tokio::task::spawn_blocking(move || worker_handle.join()).await;
            bail!("client authentication rejected");
        }

        write_message(
            &mut writer,
            &FdpMessage::AuthResult(AuthResult {
                accepted: true,
                reason: "ok".into(),
            }),
        )
        .await?;
        info!("client authenticated via BLAKE3 challenge-response");
    }

    // 4. Signal the dedicated backend thread to begin streaming frames
    if !fallback_notes.is_empty() {
        let notice = ErrorNotice {
            code: 100,
            fatal: false,
            message: format!(
                "已切换到可用后端；此前尝试的后端回退原因:\n  - {}",
                fallback_notes.join("\n  - ")
            ),
        };
        let _ = write_message(&mut writer, &FdpMessage::ErrorNotice(notice)).await;
    }

    let use_ack_pacing = negotiated_caps.contains(Capabilities::FRAME_ACK_PACING);
    let encoder_config = HybridEncoderConfig {
        tile_size,
        quality: client_hello.preferred_quality.clamp(10, 100),
        lossless_text: true,
        prefer_zstd: args.prefer_zstd,
        allowed_codecs: negotiated_codecs,
    };
    if use_h264 {
        info!(
            "H.264 video stream enabled (encoder preference: {:?}, tile fallback on error)",
            args.video_encoder
        );
    }
    let _ = start_tx.send((
        encoder_config,
        negotiated_caps,
        use_ack_pacing,
        target_fps,
        use_h264,
    ));

    // Async writer task
    let writer_task = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            if let Err(e) = write_message(&mut writer, &msg).await {
                debug!("FDP writer stopped: {e}");
                break;
            }
        }
    });

    // Async reader loop (handles input, acks, clipboard, resize, keep-alive pings)
    loop {
        match read_message(&mut reader).await {
            Ok(msg) => match msg {
                FdpMessage::FrameAck(ack) => {
                    last_acked_frame.fetch_max(ack.frame_id, Ordering::Relaxed);
                }
                FdpMessage::PointerMove(ev) => {
                    let _ = cmd_tx.try_send(BackendCommand::PointerMove(ev));
                }
                FdpMessage::PointerButton(ev) => {
                    let _ = cmd_tx.send(BackendCommand::PointerButton(ev)).await;
                }
                FdpMessage::PointerScroll(ev) => {
                    let _ = cmd_tx.send(BackendCommand::PointerScroll(ev)).await;
                }
                FdpMessage::KeyEvent(ev) => {
                    let _ = cmd_tx.send(BackendCommand::KeyEvent(ev)).await;
                }
                FdpMessage::TextInput(ti) => {
                    let _ = cmd_tx.send(BackendCommand::TextInput(ti.text)).await;
                }
                FdpMessage::SelectDisplay(sel) => {
                    let _ = cmd_tx
                        .send(BackendCommand::SelectDisplay(sel.display_id))
                        .await;
                }
                FdpMessage::ResizeRequest(req) => {
                    let _ = cmd_tx.send(BackendCommand::Resize(req)).await;
                }
                FdpMessage::QualityHint(q) => {
                    let _ = cmd_tx.send(BackendCommand::QualityHint(q)).await;
                }
                FdpMessage::ClipboardUpdate(cb) => {
                    if cb.mime_type.starts_with("text/") {
                        let text = String::from_utf8_lossy(&cb.data).into_owned();
                        let _ = cmd_tx.send(BackendCommand::ClipboardWrite(text)).await;
                    }
                }
                FdpMessage::Ping(p) => {
                    let _ = out_tx.send(FdpMessage::Pong(p)).await;
                }
                FdpMessage::Disconnect { reason } => {
                    info!("client disconnected cleanly: {reason}");
                    break;
                }
                _ => {}
            },
            Err(fdp_protocol::ProtocolError::ConnectionClosed) => {
                info!("client closed FDP stream");
                break;
            }
            Err(e) => {
                warn!("FDP reader error: {e}");
                break;
            }
        }
    }

    stop_flag.store(true, Ordering::Relaxed);
    let _ = cmd_tx.try_send(BackendCommand::Shutdown);
    drop(out_tx);
    let _ = writer_task.await;
    let _ = tokio::task::spawn_blocking(move || worker_handle.join()).await;
    Ok(())
}

fn now_unix_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros() as u64)
        .unwrap_or(0)
}
