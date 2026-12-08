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
    PointerScroll, QualityHint, ResizeRequest, ServerHello, FDP_VERSION_MAJOR, FDP_VERSION_MINOR,
};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::mpsc;
use tracing::{debug, info, warn};

use crate::backend::open_best_backend;
use crate::config::{CliArgs, MAX_FPS};
use crate::metrics::MetricsTracker;
use crate::session::SessionContext;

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
    type StartPayload = (HybridEncoderConfig, Capabilities, bool, u16);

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

            let Ok((encoder_config, negotiated_caps, use_ack_pacing, target_fps)) =
                start_rx.blocking_recv()
            else {
                return;
            };

            let mut encoder = HybridTileEncoder::new(encoder_config);
            let mut metrics = MetricsTracker::new();
            let mut active_display_id: Option<u32> = None;
            let mut current_fps = u64::from(target_fps.max(1));
            let mut frame_id = 0u64;
            let mut force_keyframe = true;
            let mut last_cursor_hash = 0u64;
            let mut last_cursor_pos = (i16::MIN, i16::MIN);
            let mut last_clipboard_sent: Option<String> = None;
            let mut clipboard_seq = 1u64;
            let mut last_clipboard_poll = Instant::now();
            let mut last_frame_sent_at = Instant::now();
            let mut next_frame_at = Instant::now();

            while !stop_worker.load(Ordering::Relaxed) {
                // Drain all pending input/control commands immediately for ultra-low latency
                while let Ok(cmd) = cmd_rx.try_recv() {
                    match cmd {
                        BackendCommand::PointerMove(ev) => {
                            let _ = backend.inject_pointer_move(ev);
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

                let target_interval = Duration::from_micros(1_000_000 / current_fps.max(1));
                let now = Instant::now();
                let frame_due = now >= next_frame_at;

                // Adaptive backpressure pacing: scale the in-flight window with target FPS
                // (3 frames at <=60 FPS, up to 8 frames at 160-165 FPS, ~50ms pipeline slack)
                // so high-refresh streaming isn't starved by RTT/decode turnaround.
                let max_in_flight = (current_fps / 20).clamp(3, 8);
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
                            let enc_start = Instant::now();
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
                            warn!("capture_frame error: {e:#}");
                            std::thread::sleep(Duration::from_millis(50));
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

                // Poll host clipboard at gentle interval (~600ms)
                if negotiated_caps.contains(Capabilities::CLIPBOARD_TEXT)
                    && last_clipboard_poll.elapsed() >= Duration::from_millis(600)
                {
                    last_clipboard_poll = Instant::now();
                    if let Ok(Some(text)) = backend.read_clipboard_text() {
                        if last_clipboard_sent.as_deref() != Some(text.as_str()) {
                            last_clipboard_sent = Some(text.clone());
                            clipboard_seq += 1;
                            let _ =
                                worker_tx.try_send(FdpMessage::ClipboardUpdate(ClipboardUpdate {
                                    mime_type: "text/plain;charset=utf-8".into(),
                                    sequence: clipboard_seq,
                                    data: text.into_bytes(),
                                }));
                        }
                    }
                }

                // Emit periodic server stats every 2 seconds
                if let Some(stats) = metrics.maybe_snapshot(Duration::from_secs(2), &backend_name) {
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

    let negotiated_caps = backend_caps.intersect(client_hello.capabilities);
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
    let _ = start_tx.send((encoder_config, negotiated_caps, use_ack_pacing, target_fps));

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
