use bytes::{Buf, BufMut, BytesMut};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

use crate::error::{ProtocolError, Result};
use crate::messages::{
    frame_flags, AuthChallenge, AuthResponse, AuthResult, ClientHello, ClipboardUpdate, CodecId,
    CursorUpdate, DisplayTopology, EncodedTile, ErrorNotice, FdpMessage, FrameAck, FrameUpdate,
    KeyEvent, MessageType, Modifiers, MouseButton, PingPong, PointerButton, PointerMove,
    PointerScroll, QualityHint, ResizeRequest, SelectDisplay, ServerHello, ServerStats, TextInput,
    VideoFrame, FDP_HEADER_LEN, FDP_MAGIC, FDP_MAX_PAYLOAD_LEN,
};

/// Encode a single [`FdpMessage`] into a framed wire buffer (12-byte header + payload).
pub fn encode_message(msg: &FdpMessage, out: &mut BytesMut) -> Result<()> {
    let msg_type = msg.msg_type();
    let channel = msg_type.channel() as u16;
    let flags = match msg {
        FdpMessage::FrameUpdate(f) if f.full_frame => frame_flags::KEYFRAME,
        FdpMessage::VideoFrame(v) if v.keyframe => frame_flags::KEYFRAME,
        FdpMessage::PointerMove(_)
        | FdpMessage::PointerButton(_)
        | FdpMessage::PointerScroll(_)
        | FdpMessage::KeyEvent(_) => frame_flags::URGENT,
        _ => frame_flags::NONE,
    };

    let start_pos = out.len();
    // Reserve 12-byte header space; we backfill payload length after encoding payload.
    out.put_slice(&FDP_MAGIC);
    out.put_u8(msg_type as u8);
    out.put_u8(flags);
    out.put_u16_le(channel);
    out.put_u32_le(0);

    let payload_start = out.len();
    encode_payload(msg, out)?;
    let payload_len = out.len() - payload_start;

    if payload_len > FDP_MAX_PAYLOAD_LEN {
        out.truncate(start_pos);
        return Err(ProtocolError::FrameTooLarge {
            size: payload_len,
            max: FDP_MAX_PAYLOAD_LEN,
        });
    }

    let len_bytes = (payload_len as u32).to_le_bytes();
    out[start_pos + 8..start_pos + 12].copy_from_slice(&len_bytes);
    Ok(())
}

/// Write a framed [`FdpMessage`] asynchronously to any `AsyncWrite`.
pub async fn write_message<W: AsyncWrite + Unpin>(writer: &mut W, msg: &FdpMessage) -> Result<()> {
    let mut buf = BytesMut::with_capacity(256);
    encode_message(msg, &mut buf)?;
    writer.write_all(&buf).await?;
    writer.flush().await?;
    Ok(())
}

/// Read a single framed [`FdpMessage`] asynchronously from any `AsyncRead`.
pub async fn read_message<R: AsyncRead + Unpin>(reader: &mut R) -> Result<FdpMessage> {
    let mut header = [0u8; FDP_HEADER_LEN];
    match reader.read_exact(&mut header).await {
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => {
            return Err(ProtocolError::ConnectionClosed);
        }
        Err(e) => return Err(ProtocolError::Io(e)),
    }

    let magic = [header[0], header[1], header[2], header[3]];
    if magic != FDP_MAGIC {
        return Err(ProtocolError::InvalidMagic {
            expected: FDP_MAGIC,
            actual: magic,
        });
    }

    let msg_type =
        MessageType::from_u8(header[4]).ok_or(ProtocolError::UnknownMessageType(header[4]))?;
    let _flags = header[5];
    let _channel = u16::from_le_bytes([header[6], header[7]]);
    let payload_len = u32::from_le_bytes([header[8], header[9], header[10], header[11]]) as usize;

    if payload_len > FDP_MAX_PAYLOAD_LEN {
        return Err(ProtocolError::FrameTooLarge {
            size: payload_len,
            max: FDP_MAX_PAYLOAD_LEN,
        });
    }

    let mut payload = vec![0u8; payload_len];
    if payload_len > 0 {
        reader.read_exact(&mut payload).await?;
    }

    decode_payload(msg_type, &payload)
}

/// Decode a complete wire frame (header + payload) from an in-memory byte slice.
pub fn decode_frame(bytes: &[u8]) -> Result<(FdpMessage, usize)> {
    if bytes.len() < FDP_HEADER_LEN {
        return Err(ProtocolError::TruncatedPayload {
            context: "frame header",
        });
    }
    let magic = [bytes[0], bytes[1], bytes[2], bytes[3]];
    if magic != FDP_MAGIC {
        return Err(ProtocolError::InvalidMagic {
            expected: FDP_MAGIC,
            actual: magic,
        });
    }
    let msg_type =
        MessageType::from_u8(bytes[4]).ok_or(ProtocolError::UnknownMessageType(bytes[4]))?;
    let payload_len = u32::from_le_bytes([bytes[8], bytes[9], bytes[10], bytes[11]]) as usize;
    if payload_len > FDP_MAX_PAYLOAD_LEN {
        return Err(ProtocolError::FrameTooLarge {
            size: payload_len,
            max: FDP_MAX_PAYLOAD_LEN,
        });
    }
    let total = FDP_HEADER_LEN + payload_len;
    if bytes.len() < total {
        return Err(ProtocolError::TruncatedPayload {
            context: "frame payload",
        });
    }
    let msg = decode_payload(msg_type, &bytes[FDP_HEADER_LEN..total])?;
    Ok((msg, total))
}

fn encode_payload(msg: &FdpMessage, out: &mut BytesMut) -> Result<()> {
    match msg {
        // Hot-path compact binary messages
        FdpMessage::FrameUpdate(f) => {
            out.put_u64_le(f.frame_id);
            out.put_u64_le(f.timestamp_us);
            out.put_u32_le(f.display_id);
            out.put_u16_le(f.width);
            out.put_u16_le(f.height);
            out.put_u8(u8::from(f.full_frame));
            out.put_u32_le(f.tiles.len() as u32);
            for tile in &f.tiles {
                out.put_u16_le(tile.x);
                out.put_u16_le(tile.y);
                out.put_u16_le(tile.width);
                out.put_u16_le(tile.height);
                out.put_u8(tile.codec as u8);
                out.put_u32_le(tile.data.len() as u32);
                out.put_slice(&tile.data);
            }
        }
        FdpMessage::FrameAck(a) => {
            out.put_u64_le(a.frame_id);
            out.put_u32_le(a.decode_time_us);
        }
        FdpMessage::VideoFrame(v) => {
            out.put_u64_le(v.frame_id);
            out.put_u64_le(v.timestamp_us);
            out.put_u32_le(v.display_id);
            out.put_u16_le(v.width);
            out.put_u16_le(v.height);
            out.put_u8(u8::from(v.keyframe));
            out.put_u32_le(v.data.len() as u32);
            out.put_slice(&v.data);
        }
        FdpMessage::CursorUpdate(c) => {
            out.put_u8(u8::from(c.visible));
            out.put_u64_le(c.hash);
            out.put_i16_le(c.x);
            out.put_i16_le(c.y);
            out.put_u16_le(c.width);
            out.put_u16_le(c.height);
            out.put_u16_le(c.hotspot_x);
            out.put_u16_le(c.hotspot_y);
            out.put_u32_le(c.rgba.len() as u32);
            out.put_slice(&c.rgba);
        }
        FdpMessage::PointerMove(p) => {
            out.put_u32_le(p.display_id);
            out.put_i16_le(p.x);
            out.put_i16_le(p.y);
            out.put_u16_le(p.normalized_x);
            out.put_u16_le(p.normalized_y);
        }
        FdpMessage::PointerButton(b) => {
            out.put_u8(b.button as u8);
            out.put_u8(u8::from(b.pressed));
        }
        FdpMessage::PointerScroll(s) => {
            out.put_i16_le(s.dx);
            out.put_i16_le(s.dy);
            out.put_u8(u8::from(s.smooth));
        }
        FdpMessage::KeyEvent(k) => {
            out.put_u32_le(k.keysym);
            out.put_u32_le(k.evdev_keycode);
            out.put_u8(u8::from(k.pressed));
            out.put_u16_le(k.modifiers.0);
        }
        FdpMessage::ClipboardUpdate(cb) => {
            let mime = cb.mime_type.as_bytes();
            out.put_u16_le(mime.len() as u16);
            out.put_slice(mime);
            out.put_u64_le(cb.sequence);
            out.put_u32_le(cb.data.len() as u32);
            out.put_slice(&cb.data);
        }
        FdpMessage::Ping(p) | FdpMessage::Pong(p) => {
            out.put_u64_le(p.nonce);
            out.put_u64_le(p.timestamp_us);
        }

        // Extensible JSON control messages
        FdpMessage::ClientHello(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::ServerHello(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::AuthChallenge(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::AuthResponse(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::AuthResult(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::DisplayTopology(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::SelectDisplay(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::ResizeRequest(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::QualityHint(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::TextInput(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::ServerStats(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::ErrorNotice(v) => out.put_slice(&serde_json::to_vec(v)?),
        FdpMessage::Disconnect { reason } => {
            out.put_slice(&serde_json::to_vec(
                &serde_json::json!({ "reason": reason }),
            )?);
        }
    }
    Ok(())
}

fn ensure_remaining(buf: &[u8], needed: usize, context: &'static str) -> Result<()> {
    if buf.len() < needed {
        return Err(ProtocolError::TruncatedPayload { context });
    }
    Ok(())
}

fn decode_payload(msg_type: MessageType, mut payload: &[u8]) -> Result<FdpMessage> {
    match msg_type {
        MessageType::FrameUpdate => {
            ensure_remaining(payload, 29, "FrameUpdate header")?;
            let frame_id = payload.get_u64_le();
            let timestamp_us = payload.get_u64_le();
            let display_id = payload.get_u32_le();
            let width = payload.get_u16_le();
            let height = payload.get_u16_le();
            let full_frame = payload.get_u8() != 0;
            let tile_count = payload.get_u32_le() as usize;

            if tile_count > 65_536 {
                return Err(ProtocolError::InvalidParameter(format!(
                    "excessive tile_count: {tile_count}"
                )));
            }

            let mut tiles = Vec::with_capacity(tile_count.min(1024));
            for _ in 0..tile_count {
                ensure_remaining(payload, 13, "EncodedTile header")?;
                let x = payload.get_u16_le();
                let y = payload.get_u16_le();
                let tw = payload.get_u16_le();
                let th = payload.get_u16_le();
                let codec_raw = payload.get_u8();
                let codec = CodecId::from_u8(codec_raw)
                    .ok_or(ProtocolError::UnsupportedCodec(codec_raw))?;
                let data_len = payload.get_u32_le() as usize;
                ensure_remaining(payload, data_len, "EncodedTile data")?;
                let data = payload[..data_len].to_vec();
                payload.advance(data_len);
                tiles.push(EncodedTile {
                    x,
                    y,
                    width: tw,
                    height: th,
                    codec,
                    data,
                });
            }

            Ok(FdpMessage::FrameUpdate(FrameUpdate {
                frame_id,
                timestamp_us,
                display_id,
                width,
                height,
                full_frame,
                tiles,
            }))
        }
        MessageType::FrameAck => {
            ensure_remaining(payload, 12, "FrameAck")?;
            Ok(FdpMessage::FrameAck(FrameAck {
                frame_id: payload.get_u64_le(),
                decode_time_us: payload.get_u32_le(),
            }))
        }
        MessageType::VideoFrame => {
            ensure_remaining(payload, 27, "VideoFrame header")?;
            let frame_id = payload.get_u64_le();
            let timestamp_us = payload.get_u64_le();
            let display_id = payload.get_u32_le();
            let width = payload.get_u16_le();
            let height = payload.get_u16_le();
            let keyframe = payload.get_u8() != 0;
            let data_len = payload.get_u32_le() as usize;
            ensure_remaining(payload, data_len, "VideoFrame data")?;
            let data = payload[..data_len].to_vec();
            Ok(FdpMessage::VideoFrame(VideoFrame {
                frame_id,
                timestamp_us,
                display_id,
                width,
                height,
                keyframe,
                data,
            }))
        }
        MessageType::CursorUpdate => {
            ensure_remaining(payload, 25, "CursorUpdate header")?;
            let visible = payload.get_u8() != 0;
            let hash = payload.get_u64_le();
            let x = payload.get_i16_le();
            let y = payload.get_i16_le();
            let width = payload.get_u16_le();
            let height = payload.get_u16_le();
            let hotspot_x = payload.get_u16_le();
            let hotspot_y = payload.get_u16_le();
            let rgba_len = payload.get_u32_le() as usize;
            ensure_remaining(payload, rgba_len, "CursorUpdate rgba")?;
            let rgba = payload[..rgba_len].to_vec();
            Ok(FdpMessage::CursorUpdate(CursorUpdate {
                visible,
                hash,
                x,
                y,
                width,
                height,
                hotspot_x,
                hotspot_y,
                rgba,
            }))
        }
        MessageType::PointerMove => {
            ensure_remaining(payload, 12, "PointerMove")?;
            Ok(FdpMessage::PointerMove(PointerMove {
                display_id: payload.get_u32_le(),
                x: payload.get_i16_le(),
                y: payload.get_i16_le(),
                normalized_x: payload.get_u16_le(),
                normalized_y: payload.get_u16_le(),
            }))
        }
        MessageType::PointerButton => {
            ensure_remaining(payload, 2, "PointerButton")?;
            let btn_raw = payload.get_u8();
            let button = MouseButton::from_u8(btn_raw).ok_or_else(|| {
                ProtocolError::InvalidParameter(format!("unknown mouse button {btn_raw}"))
            })?;
            let pressed = payload.get_u8() != 0;
            Ok(FdpMessage::PointerButton(PointerButton { button, pressed }))
        }
        MessageType::PointerScroll => {
            ensure_remaining(payload, 5, "PointerScroll")?;
            Ok(FdpMessage::PointerScroll(PointerScroll {
                dx: payload.get_i16_le(),
                dy: payload.get_i16_le(),
                smooth: payload.get_u8() != 0,
            }))
        }
        MessageType::KeyEvent => {
            ensure_remaining(payload, 11, "KeyEvent")?;
            Ok(FdpMessage::KeyEvent(KeyEvent {
                keysym: payload.get_u32_le(),
                evdev_keycode: payload.get_u32_le(),
                pressed: payload.get_u8() != 0,
                modifiers: Modifiers(payload.get_u16_le()),
            }))
        }
        MessageType::ClipboardUpdate => {
            ensure_remaining(payload, 2, "ClipboardUpdate mime len")?;
            let mime_len = payload.get_u16_le() as usize;
            ensure_remaining(payload, mime_len + 12, "ClipboardUpdate body")?;
            let mime_type = String::from_utf8_lossy(&payload[..mime_len]).into_owned();
            payload.advance(mime_len);
            let sequence = payload.get_u64_le();
            let data_len = payload.get_u32_le() as usize;
            ensure_remaining(payload, data_len, "ClipboardUpdate data")?;
            let data = payload[..data_len].to_vec();
            Ok(FdpMessage::ClipboardUpdate(ClipboardUpdate {
                mime_type,
                sequence,
                data,
            }))
        }
        MessageType::Ping => {
            ensure_remaining(payload, 16, "Ping")?;
            Ok(FdpMessage::Ping(PingPong {
                nonce: payload.get_u64_le(),
                timestamp_us: payload.get_u64_le(),
            }))
        }
        MessageType::Pong => {
            ensure_remaining(payload, 16, "Pong")?;
            Ok(FdpMessage::Pong(PingPong {
                nonce: payload.get_u64_le(),
                timestamp_us: payload.get_u64_le(),
            }))
        }
        MessageType::ClientHello => Ok(FdpMessage::ClientHello(serde_json::from_slice::<
            ClientHello,
        >(payload)?)),
        MessageType::ServerHello => Ok(FdpMessage::ServerHello(serde_json::from_slice::<
            ServerHello,
        >(payload)?)),
        MessageType::AuthChallenge => Ok(FdpMessage::AuthChallenge(serde_json::from_slice::<
            AuthChallenge,
        >(payload)?)),
        MessageType::AuthResponse => Ok(FdpMessage::AuthResponse(serde_json::from_slice::<
            AuthResponse,
        >(payload)?)),
        MessageType::AuthResult => Ok(FdpMessage::AuthResult(
            serde_json::from_slice::<AuthResult>(payload)?,
        )),
        MessageType::DisplayTopology => Ok(FdpMessage::DisplayTopology(serde_json::from_slice::<
            DisplayTopology,
        >(payload)?)),
        MessageType::SelectDisplay => Ok(FdpMessage::SelectDisplay(serde_json::from_slice::<
            SelectDisplay,
        >(payload)?)),
        MessageType::ResizeRequest => Ok(FdpMessage::ResizeRequest(serde_json::from_slice::<
            ResizeRequest,
        >(payload)?)),
        MessageType::QualityHint => Ok(FdpMessage::QualityHint(serde_json::from_slice::<
            QualityHint,
        >(payload)?)),
        MessageType::TextInput => Ok(FdpMessage::TextInput(serde_json::from_slice::<TextInput>(
            payload,
        )?)),
        MessageType::ServerStats => Ok(FdpMessage::ServerStats(serde_json::from_slice::<
            ServerStats,
        >(payload)?)),
        MessageType::ErrorNotice => Ok(FdpMessage::ErrorNotice(serde_json::from_slice::<
            ErrorNotice,
        >(payload)?)),
        MessageType::Disconnect => {
            #[derive(serde::Deserialize)]
            struct DisconnectBody {
                reason: String,
            }
            let body: DisconnectBody = serde_json::from_slice(payload)?;
            Ok(FdpMessage::Disconnect {
                reason: body.reason,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::messages::{Capabilities, DisplayInfo};

    #[test]
    fn roundtrip_control_and_hotpath_messages() {
        let samples = vec![
            FdpMessage::ClientHello(ClientHello::default()),
            FdpMessage::ServerHello(ServerHello {
                protocol_major: 1,
                protocol_minor: 0,
                server_name: "ferrumd/0.1.0".into(),
                backend_name: "x11-shm".into(),
                desktop_env: "XFCE".into(),
                display_server: "X11".into(),
                hostname: "devbox".into(),
                os_pretty_name: "Ubuntu 24.04".into(),
                negotiated_codecs: CodecId::default_pure_rust(),
                negotiated_capabilities: Capabilities::all_standard(),
                tile_size: 64,
                displays: vec![DisplayInfo {
                    id: 0,
                    name: "HDMI-1".into(),
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    scale_millifactor: 1000,
                    refresh_mhz: 60000,
                    is_primary: true,
                }],
                auth_required: false,
            }),
            FdpMessage::FrameUpdate(FrameUpdate {
                frame_id: 42,
                timestamp_us: 1_234_567,
                display_id: 0,
                width: 1280,
                height: 720,
                full_frame: true,
                tiles: vec![
                    EncodedTile {
                        x: 0,
                        y: 0,
                        width: 64,
                        height: 64,
                        codec: CodecId::SolidFill,
                        data: vec![0x10, 0x20, 0x30, 0xFF],
                    },
                    EncodedTile {
                        x: 64,
                        y: 0,
                        width: 64,
                        height: 64,
                        codec: CodecId::Qoi,
                        data: vec![1, 2, 3, 4, 5],
                    },
                ],
            }),
            FdpMessage::VideoFrame(VideoFrame {
                frame_id: 99,
                timestamp_us: 5_000_000,
                display_id: 0,
                width: 1920,
                height: 1080,
                keyframe: true,
                data: vec![0, 0, 0, 1, 0x67, 0x42],
            }),
            FdpMessage::PointerMove(PointerMove {
                display_id: 0,
                x: 640,
                y: 360,
                normalized_x: 32768,
                normalized_y: 32768,
            }),
            FdpMessage::KeyEvent(KeyEvent {
                keysym: 0x0061,
                evdev_keycode: 30,
                pressed: true,
                modifiers: Modifiers(Modifiers::CTRL),
            }),
            FdpMessage::ClipboardUpdate(ClipboardUpdate {
                mime_type: "text/plain;charset=utf-8".into(),
                sequence: 7,
                data: "你好 FerrumDesk!".as_bytes().to_vec(),
            }),
        ];

        for msg in samples {
            let mut buf = BytesMut::new();
            encode_message(&msg, &mut buf).unwrap();
            let (decoded, consumed) = decode_frame(&buf).unwrap();
            assert_eq!(consumed, buf.len());
            assert_eq!(decoded, msg);
        }
    }
}
