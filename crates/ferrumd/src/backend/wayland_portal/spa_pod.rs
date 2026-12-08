//! 100% pure-Rust PipeWire SPA POD binary builder and parser for negotiating raw video streams
//! (`BGRx`, `BGRA`, `RGBx`, `RGBA`) without depending on C `libspa` headers or bindgen.

use fdp_protocol::PixelFormat;

pub const SPA_TYPE_ID: u32 = 3;
pub const SPA_TYPE_INT: u32 = 4;
pub const SPA_TYPE_RECTANGLE: u32 = 10;
pub const SPA_TYPE_FRACTION: u32 = 11;
pub const SPA_TYPE_OBJECT: u32 = 15;
pub const SPA_TYPE_CHOICE: u32 = 19;

pub const SPA_TYPE_OBJECT_FORMAT: u32 = 0x40003;
pub const SPA_TYPE_OBJECT_PARAM_BUFFERS: u32 = 0x40004;
pub const SPA_PARAM_ENUM_FORMAT: u32 = 3;
pub const SPA_PARAM_FORMAT: u32 = 4;
pub const SPA_PARAM_BUFFERS: u32 = 5;

pub const SPA_PARAM_BUFFERS_BUFFERS: u32 = 1;
pub const SPA_PARAM_BUFFERS_BLOCKS: u32 = 2;
pub const SPA_PARAM_BUFFERS_DATA_TYPE: u32 = 6;

pub const SPA_FORMAT_MEDIA_TYPE: u32 = 1;
pub const SPA_FORMAT_MEDIA_SUBTYPE: u32 = 2;
pub const SPA_FORMAT_VIDEO_FORMAT: u32 = 0x20001;
pub const SPA_FORMAT_VIDEO_SIZE: u32 = 0x20003;
pub const SPA_FORMAT_VIDEO_FRAMERATE: u32 = 0x20004;
pub const SPA_FORMAT_VIDEO_MAX_FRAMERATE: u32 = 0x20005;

pub const SPA_MEDIA_TYPE_VIDEO: u32 = 2;
pub const SPA_MEDIA_SUBTYPE_RAW: u32 = 1;

pub const SPA_CHOICE_RANGE: u32 = 1;
pub const SPA_CHOICE_ENUM: u32 = 3;
pub const SPA_CHOICE_FLAGS: u32 = 4;

pub const SPA_VIDEO_FORMAT_RGBX: u32 = 7;
pub const SPA_VIDEO_FORMAT_BGRX: u32 = 8;
pub const SPA_VIDEO_FORMAT_RGBA: u32 = 11;
pub const SPA_VIDEO_FORMAT_BGRA: u32 = 12;

/// Parsed raw video format negotiated on a PipeWire stream via `param_changed(SPA_PARAM_Format)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedVideoFormat {
    pub width: u32,
    pub height: u32,
    pub pixel_format: PixelFormat,
}

/// 8-byte aligned SPA POD binary buffer.
#[derive(Debug, Clone)]
pub struct SpaPodBuffer {
    /// Stored as `u64` words to guarantee 8-byte pointer alignment required by PipeWire C APIs.
    words: Vec<u64>,
}

impl SpaPodBuffer {
    pub fn as_ptr(&self) -> *const u8 {
        self.words.as_ptr() as *const u8
    }

    #[cfg(test)]
    pub fn as_bytes(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.as_ptr(), self.words.len() * 8) }
    }

    fn from_bytes(mut bytes: Vec<u8>) -> Self {
        let rem = bytes.len() % 8;
        if rem != 0 {
            bytes.resize(bytes.len() + (8 - rem), 0);
        }
        let mut words = Vec::with_capacity(bytes.len() / 8);
        for chunk in bytes.as_chunks::<8>().0 {
            words.push(u64::from_ne_bytes(*chunk));
        }
        Self { words }
    }
}

fn pad8(buf: &mut Vec<u8>) {
    let rem = buf.len() % 8;
    if rem != 0 {
        buf.resize(buf.len() + (8 - rem), 0);
    }
}

fn push_u32(buf: &mut Vec<u8>, v: u32) {
    buf.extend_from_slice(&v.to_ne_bytes());
}

fn push_prop_id(buf: &mut Vec<u8>, key: u32, value: u32) {
    push_u32(buf, key);
    push_u32(buf, 0); // flags
                      // spa_pod header: size=4, type=SPA_TYPE_ID
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_ID);
    push_u32(buf, value);
    pad8(buf);
}

fn push_prop_choice_ids(
    buf: &mut Vec<u8>,
    key: u32,
    choice_type: u32,
    default_val: u32,
    alts: &[u32],
) {
    push_u32(buf, key);
    push_u32(buf, 0); // flags
    let pod_len_pos = buf.len();
    push_u32(buf, 0); // placeholder pod size
    push_u32(buf, SPA_TYPE_CHOICE);
    let body_start = buf.len();
    // spa_pod_choice_body: type, flags, child.size, child.type
    push_u32(buf, choice_type);
    push_u32(buf, 0);
    push_u32(buf, 4); // element size
    push_u32(buf, SPA_TYPE_ID);
    push_u32(buf, default_val);
    for &v in alts {
        push_u32(buf, v);
    }
    let body_len = (buf.len() - body_start) as u32;
    buf[pod_len_pos..pod_len_pos + 4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(buf);
}

fn push_prop_choice_rect_range(
    buf: &mut Vec<u8>,
    key: u32,
    def: (u32, u32),
    min: (u32, u32),
    max: (u32, u32),
) {
    push_u32(buf, key);
    push_u32(buf, 0);
    let pod_len_pos = buf.len();
    push_u32(buf, 0);
    push_u32(buf, SPA_TYPE_CHOICE);
    let body_start = buf.len();
    push_u32(buf, SPA_CHOICE_RANGE);
    push_u32(buf, 0);
    push_u32(buf, 8); // sizeof(spa_rectangle)
    push_u32(buf, SPA_TYPE_RECTANGLE);
    for (w, h) in [def, min, max] {
        push_u32(buf, w);
        push_u32(buf, h);
    }
    let body_len = (buf.len() - body_start) as u32;
    buf[pod_len_pos..pod_len_pos + 4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(buf);
}

fn push_prop_choice_frac_range(
    buf: &mut Vec<u8>,
    key: u32,
    def: (u32, u32),
    min: (u32, u32),
    max: (u32, u32),
) {
    push_u32(buf, key);
    push_u32(buf, 0);
    let pod_len_pos = buf.len();
    push_u32(buf, 0);
    push_u32(buf, SPA_TYPE_CHOICE);
    let body_start = buf.len();
    push_u32(buf, SPA_CHOICE_RANGE);
    push_u32(buf, 0);
    push_u32(buf, 8); // sizeof(spa_fraction)
    push_u32(buf, SPA_TYPE_FRACTION);
    for (n, d) in [def, min, max] {
        push_u32(buf, n);
        push_u32(buf, d);
    }
    let body_len = (buf.len() - body_start) as u32;
    buf[pod_len_pos..pod_len_pos + 4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(buf);
}

fn push_prop_int(buf: &mut Vec<u8>, key: u32, value: i32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_INT);
    buf.extend_from_slice(&value.to_ne_bytes());
    pad8(buf);
}

fn push_prop_choice_int_range(buf: &mut Vec<u8>, key: u32, def: i32, min: i32, max: i32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    let pod_len_pos = buf.len();
    push_u32(buf, 0);
    push_u32(buf, SPA_TYPE_CHOICE);
    let body_start = buf.len();
    push_u32(buf, SPA_CHOICE_RANGE);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_INT);
    for v in [def, min, max] {
        buf.extend_from_slice(&v.to_ne_bytes());
    }
    let body_len = (buf.len() - body_start) as u32;
    buf[pod_len_pos..pod_len_pos + 4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(buf);
}

fn push_prop_choice_int_flags(buf: &mut Vec<u8>, key: u32, mask: i32) {
    push_u32(buf, key);
    push_u32(buf, 0);
    let pod_len_pos = buf.len();
    push_u32(buf, 0);
    push_u32(buf, SPA_TYPE_CHOICE);
    let body_start = buf.len();
    push_u32(buf, SPA_CHOICE_FLAGS);
    push_u32(buf, 0);
    push_u32(buf, 4);
    push_u32(buf, SPA_TYPE_INT);
    // Per PipeWire `<spa/pod/vararg.h>`: `SPA_CHOICE_FLAGS(flags)` encodes 2 values:
    // `(default = flags, allowed_flags = flags)`. Emitting only 1 element causes
    // `spa_pod_filter_flags_value` to see n_vals < 2 and reject buffer negotiation!
    buf.extend_from_slice(&mask.to_ne_bytes());
    buf.extend_from_slice(&mask.to_ne_bytes());
    let body_len = (buf.len() - body_start) as u32;
    buf[pod_len_pos..pod_len_pos + 4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(buf);
}

/// Build an 8-byte-aligned `SPA_PARAM_Buffers` object requesting CPU-mappable `MemFd`/`MemPtr`
/// video buffers so GNOME Mutter / KDE KWin deliver readable pixel data instead of opaque tiled DMA-BUF.
///
/// Intentionally leaves `size` and `stride` unconstrained so Mutter/KWin can use hardware-aligned
/// row strides without failing PipeWire buffer negotiation!
pub fn build_video_buffers_param_pod() -> SpaPodBuffer {
    let data_type_mask = (1i32 << 1) | (1i32 << 2); // SPA_DATA_MemPtr | SPA_DATA_MemFd

    let mut buf = Vec::with_capacity(128);
    push_u32(&mut buf, 0);
    push_u32(&mut buf, SPA_TYPE_OBJECT);
    let body_start = buf.len();

    push_u32(&mut buf, SPA_TYPE_OBJECT_PARAM_BUFFERS);
    push_u32(&mut buf, SPA_PARAM_BUFFERS);

    push_prop_choice_int_range(&mut buf, SPA_PARAM_BUFFERS_BUFFERS, 4, 2, 16);
    push_prop_int(&mut buf, SPA_PARAM_BUFFERS_BLOCKS, 1);
    push_prop_choice_int_flags(&mut buf, SPA_PARAM_BUFFERS_DATA_TYPE, data_type_mask);

    let body_len = (buf.len() - body_start) as u32;
    buf[0..4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(&mut buf);
    SpaPodBuffer::from_bytes(buf)
}

/// Build an 8-byte-aligned `SPA_PARAM_EnumFormat` object requesting raw BGRx/BGRA/RGBx/RGBA video.
pub fn build_video_enum_format_pod(max_fps: u32) -> SpaPodBuffer {
    let mut buf = Vec::with_capacity(256);
    // Outer spa_pod header (Object)
    push_u32(&mut buf, 0); // size patched below
    push_u32(&mut buf, SPA_TYPE_OBJECT);
    let body_start = buf.len();

    // spa_pod_object_body
    push_u32(&mut buf, SPA_TYPE_OBJECT_FORMAT);
    push_u32(&mut buf, SPA_PARAM_ENUM_FORMAT);

    push_prop_id(&mut buf, SPA_FORMAT_MEDIA_TYPE, SPA_MEDIA_TYPE_VIDEO);
    push_prop_id(&mut buf, SPA_FORMAT_MEDIA_SUBTYPE, SPA_MEDIA_SUBTYPE_RAW);
    push_prop_choice_ids(
        &mut buf,
        SPA_FORMAT_VIDEO_FORMAT,
        SPA_CHOICE_ENUM,
        SPA_VIDEO_FORMAT_BGRX,
        &[
            SPA_VIDEO_FORMAT_BGRX,
            SPA_VIDEO_FORMAT_BGRA,
            SPA_VIDEO_FORMAT_RGBX,
            SPA_VIDEO_FORMAT_RGBA,
        ],
    );
    push_prop_choice_rect_range(
        &mut buf,
        SPA_FORMAT_VIDEO_SIZE,
        (1920, 1080),
        (1, 1),
        (8192, 8192),
    );
    let ceiling = u32::from(crate::config::MAX_FPS);
    let target_fps = max_fps.clamp(1, ceiling);
    push_prop_choice_frac_range(
        &mut buf,
        SPA_FORMAT_VIDEO_FRAMERATE,
        (target_fps, 1),
        (0, 1),
        (ceiling, 1),
    );
    // Compositors like GNOME Mutter advertise variable framerate (0/1) plus a separate
    // `maxFramerate` range whose default is often 60/1. Explicitly advertising
    // `SPA_FORMAT_VIDEO_MAX_FRAMERATE` (non-mandatory, flags=0) lets high-refresh monitors
    // (120/144/160/165 Hz) negotiate full refresh rate while remaining compatible with
    // compositors that do not expose `maxFramerate`.
    push_prop_choice_frac_range(
        &mut buf,
        SPA_FORMAT_VIDEO_MAX_FRAMERATE,
        (target_fps, 1),
        (0, 1),
        (ceiling, 1),
    );

    let body_len = (buf.len() - body_start) as u32;
    buf[0..4].copy_from_slice(&body_len.to_ne_bytes());
    pad8(&mut buf);
    SpaPodBuffer::from_bytes(buf)
}

fn read_u32(slice: &[u8], off: usize) -> Option<u32> {
    let bytes: [u8; 4] = slice.get(off..off + 4)?.try_into().ok()?;
    Some(u32::from_ne_bytes(bytes))
}

fn align8(n: usize) -> usize {
    (n + 7) & !7
}

/// Parse a `SPA_PARAM_Format` POD delivered to PipeWire's `param_changed` callback.
pub fn parse_video_format_pod(bytes: &[u8]) -> Option<NegotiatedVideoFormat> {
    if bytes.len() < 16 {
        return None;
    }
    let pod_size = read_u32(bytes, 0)? as usize;
    let pod_type = read_u32(bytes, 4)?;
    if pod_type != SPA_TYPE_OBJECT || 8 + pod_size > bytes.len() {
        return None;
    }

    let obj_type = read_u32(bytes, 8)?;
    if obj_type != SPA_TYPE_OBJECT_FORMAT {
        return None;
    }

    let mut width = 0u32;
    let mut height = 0u32;
    let mut pixel_format = PixelFormat::Bgrx8888;

    let mut pos = 16; // after pod header (8) + object body header (8)
    let end = 8 + pod_size;

    while pos + 16 <= end {
        let key = read_u32(bytes, pos)?;
        let _flags = read_u32(bytes, pos + 4)?;
        let val_size = read_u32(bytes, pos + 8)? as usize;
        let val_type = read_u32(bytes, pos + 12)?;
        let val_start = pos + 16;
        if val_start + val_size > end {
            break;
        }

        match key {
            SPA_FORMAT_VIDEO_FORMAT => {
                let raw_fmt = if val_type == SPA_TYPE_ID && val_size >= 4 {
                    read_u32(bytes, val_start)
                } else if val_type == SPA_TYPE_CHOICE && val_size >= 20 {
                    // choice header (16 bytes) + first default element
                    read_u32(bytes, val_start + 16)
                } else {
                    None
                };
                if let Some(f) = raw_fmt {
                    pixel_format = match f {
                        SPA_VIDEO_FORMAT_BGRA => PixelFormat::Bgra8888,
                        SPA_VIDEO_FORMAT_BGRX => PixelFormat::Bgrx8888,
                        SPA_VIDEO_FORMAT_RGBA => PixelFormat::Rgba8888,
                        SPA_VIDEO_FORMAT_RGBX => PixelFormat::Rgbx8888,
                        _ => PixelFormat::Bgrx8888,
                    };
                }
            }
            SPA_FORMAT_VIDEO_SIZE => {
                if val_type == SPA_TYPE_RECTANGLE && val_size >= 8 {
                    width = read_u32(bytes, val_start)?;
                    height = read_u32(bytes, val_start + 4)?;
                } else if val_type == SPA_TYPE_CHOICE && val_size >= 24 {
                    width = read_u32(bytes, val_start + 16)?;
                    height = read_u32(bytes, val_start + 20)?;
                }
            }
            _ => {}
        }

        pos = align8(val_start + val_size);
    }

    if width > 0 && height > 0 {
        Some(NegotiatedVideoFormat {
            width,
            height,
            pixel_format,
        })
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spa_pod_roundtrip_parses_default_format() {
        let pod = build_video_enum_format_pod(160);
        assert_eq!(pod.as_ptr() as usize % 8, 0);
        let parsed = parse_video_format_pod(pod.as_bytes()).expect("valid SPA format pod");
        assert_eq!(parsed.width, 1920);
        assert_eq!(parsed.height, 1080);
        assert_eq!(parsed.pixel_format, PixelFormat::Bgrx8888);

        let bytes = pod.as_bytes();
        let obj_size = read_u32(bytes, 0).unwrap() as usize;
        let mut pos = 16;
        let end = 8 + obj_size;
        let mut found_fr = None;
        let mut found_max_fr = None;
        while pos + 16 <= end {
            let key = read_u32(bytes, pos).unwrap();
            let val_size = read_u32(bytes, pos + 8).unwrap() as usize;
            let val_type = read_u32(bytes, pos + 12).unwrap();
            let val_start = pos + 16;
            if (key == SPA_FORMAT_VIDEO_FRAMERATE || key == SPA_FORMAT_VIDEO_MAX_FRAMERATE)
                && val_type == SPA_TYPE_CHOICE
                && val_size >= 40
            {
                let def_num = read_u32(bytes, val_start + 16).unwrap();
                let min_num = read_u32(bytes, val_start + 24).unwrap();
                let max_num = read_u32(bytes, val_start + 32).unwrap();
                if key == SPA_FORMAT_VIDEO_FRAMERATE {
                    found_fr = Some((def_num, min_num, max_num));
                } else {
                    found_max_fr = Some((def_num, min_num, max_num));
                }
            }
            pos = align8(val_start + val_size);
        }
        let max_fps = u32::from(crate::config::MAX_FPS);
        assert_eq!(found_fr, Some((160, 0, max_fps)));
        assert_eq!(found_max_fr, Some((160, 0, max_fps)));
    }

    #[test]
    fn spa_buffers_pod_encodes_two_element_choice_flags() {
        let pod = build_video_buffers_param_pod();
        assert_eq!(pod.as_ptr() as usize % 8, 0);
        let bytes = pod.as_bytes();
        let obj_size = read_u32(bytes, 0).unwrap() as usize;
        assert_eq!(read_u32(bytes, 4), Some(SPA_TYPE_OBJECT));
        assert_eq!(read_u32(bytes, 8), Some(SPA_TYPE_OBJECT_PARAM_BUFFERS));
        assert_eq!(read_u32(bytes, 12), Some(SPA_PARAM_BUFFERS));

        let mut pos = 16;
        let end = 8 + obj_size;
        let mut found_data_type = false;
        while pos + 16 <= end {
            let key = read_u32(bytes, pos).unwrap();
            let val_size = read_u32(bytes, pos + 8).unwrap() as usize;
            let val_type = read_u32(bytes, pos + 12).unwrap();
            let val_start = pos + 16;
            if key == SPA_PARAM_BUFFERS_DATA_TYPE {
                assert_eq!(val_type, SPA_TYPE_CHOICE);
                assert_eq!(read_u32(bytes, val_start), Some(SPA_CHOICE_FLAGS));
                // 16-byte choice header + 2 * 4-byte i32 (default, flags) = 24 bytes
                assert_eq!(val_size, 24);
                let expected_mask = (1u32 << 1) | (1u32 << 2);
                assert_eq!(read_u32(bytes, val_start + 16), Some(expected_mask));
                assert_eq!(read_u32(bytes, val_start + 20), Some(expected_mask));
                found_data_type = true;
            }
            pos = align8(val_start + val_size);
        }
        assert!(found_data_type, "SPA_PARAM_BUFFERS_DATA_TYPE missing");
    }
}
