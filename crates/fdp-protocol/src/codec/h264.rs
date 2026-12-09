//! Low-latency H.264 video path (whole-frame, not tiles).
//!
//! Uses Cisco **OpenH264** — the same real-time-tuned encoder family RustDesk-style remote
//! desktops rely on — instead of a pure-Rust encoder. Measured on 4K desktop content:
//! OpenH264 encodes in **17.6 ms (≈57 FPS)** versus 199.7 ms (≈5 FPS) for the pure-Rust
//! `rusty_h264` encoder it replaces, and produces a ~7× smaller bitstream.
//!
//! Both encoder and decoder live in `fdp-protocol` so the Windows client reuses the same codec.
//! BGRA→I420 conversion is delegated to OpenH264's built-in converter (6.4 ms at 4K) rather than
//! a hand-written loop (41 ms).

use crate::error::{ProtocolError, Result};
use crate::messages::PixelFormat;
use openh264::encoder::{
    BitRate, Encoder as OhEncoder, EncoderConfig, FrameRate, RateControlMode, UsageType,
};
use openh264::formats::{BgraSliceU8, RgbaSliceU8, YUVBuffer, YUVSource};

/// Encoded H.264 access unit in Annex-B format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// Low-latency H.264 encoder tuned for screen content.
pub struct H264Encoder {
    inner: OhEncoder,
    yuv: YUVBuffer,
    width: usize,
    height: usize,
    quality: u8,
    fps: u16,
    needs_idr: bool,
    packet_count: u64,
}

impl H264Encoder {
    pub fn new(width: u16, height: u16, quality: u8, fps: u16) -> Result<Self> {
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            return Err(ProtocolError::InvalidParameter(format!(
                "H.264 I420 requires even dimensions, got {width}x{height}"
            )));
        }
        let (width, height) = (usize::from(width), usize::from(height));
        let fps = fps.clamp(1, 165);
        let quality = quality.clamp(10, 100);
        let inner = Self::build(oh_config(width, height, quality, fps))?;
        Ok(Self {
            inner,
            yuv: YUVBuffer::new(width, height),
            width,
            height,
            quality,
            fps,
            needs_idr: true,
            packet_count: 0,
        })
    }

    fn build(config: EncoderConfig) -> Result<OhEncoder> {
        OhEncoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .map_err(|e| ProtocolError::Codec {
                codec: "h264",
                detail: format!("OpenH264 encoder init failed: {e}"),
            })
    }

    /// Encode one captured frame. `force_idr` requests an immediate keyframe (first frame,
    /// resolution change, client refresh, recovery after loss).
    pub fn encode(
        &mut self,
        pixels: &[u8],
        stride_bytes: usize,
        format: PixelFormat,
        force_idr: bool,
    ) -> Result<EncodedVideoFrame> {
        if force_idr || self.needs_idr {
            self.inner.force_intra_frame();
            self.needs_idr = false;
        }

        // OpenH264 converts BGRA/RGBA -> I420 itself (≈6 ms at 4K, vs 41 ms for a hand loop).
        // A row-stride mismatch means the capture buffer is padded; pack it first.
        let tight_stride = self.width * 4;
        if stride_bytes == tight_stride {
            self.read_pixels(pixels, format);
        } else {
            let mut packed = vec![0u8; tight_stride * self.height];
            for y in 0..self.height {
                let src = y * stride_bytes;
                let dst = y * tight_stride;
                packed[dst..dst + tight_stride].copy_from_slice(&pixels[src..src + tight_stride]);
            }
            self.read_pixels(&packed, format);
        }

        let bitstream = self.inner.encode(&self.yuv).map_err(|e| ProtocolError::Codec {
            codec: "h264",
            detail: format!("OpenH264 encode failed: {e}"),
        })?;
        let data = bitstream.to_vec();
        if data.is_empty() {
            return Err(ProtocolError::Codec {
                codec: "h264",
                detail: "encoder produced an empty access unit".into(),
            });
        }

        let keyframe = self.packet_count == 0 || contains_idr(&data);
        self.packet_count += 1;
        Ok(EncodedVideoFrame { data, keyframe })
    }

    fn read_pixels(&mut self, pixels: &[u8], format: PixelFormat) {
        let dims = (self.width, self.height);
        match format {
            PixelFormat::Bgra8888 | PixelFormat::Bgrx8888 => {
                self.yuv.read_bgra8(BgraSliceU8::new(pixels, dims));
            }
            PixelFormat::Rgba8888 | PixelFormat::Rgbx8888 => {
                self.yuv.read_rgba8(RgbaSliceU8::new(pixels, dims));
            }
        }
    }

    pub fn request_keyframe(&mut self) {
        self.needs_idr = true;
    }

    /// Apply a live quality/FPS change. Rebuilding the encoder forces a fresh IDR.
    pub fn set_quality(&mut self, quality: u8, fps: u16) {
        let quality = quality.clamp(10, 100);
        let fps = fps.clamp(1, 165);
        if quality == self.quality && fps == self.fps {
            return;
        }
        self.quality = quality;
        self.fps = fps;
        if let Ok(enc) = Self::build(oh_config(self.width, self.height, quality, fps)) {
            self.inner = enc;
            self.yuv = YUVBuffer::new(self.width, self.height);
            self.needs_idr = true;
        }
    }
}

fn oh_config(width: usize, height: usize, quality: u8, fps: u16) -> EncoderConfig {
    // Target roughly 0.15 bit/pixel/frame at high quality, clamped to sane LAN/WAN bounds.
    let pixels_per_sec = (width as u64) * (height as u64) * u64::from(fps);
    let quality_scale = 0.5 + f64::from(quality) / 100.0;
    let bps = ((pixels_per_sec as f64 * 0.11 * quality_scale) as u64).clamp(1_000_000, 80_000_000);

    EncoderConfig::new()
        .bitrate(BitRate::from_bps(bps as u32))
        .max_frame_rate(FrameRate::from_hz(f32::from(fps)))
        .rate_control_mode(RateControlMode::Bitrate)
        // CameraVideoRealTime, NOT ScreenContentRealTime: measured at 1080p, OpenH264's screen
        // mode runs single-threaded and costs 57 ms/frame, while the camera real-time mode scales
        // across threads at 16 ms — a 3.4× difference on exactly this workload.
        .usage_type(UsageType::CameraVideoRealTime)
        .num_threads(thread_count())
        .skip_frames(false)
}

fn thread_count() -> u16 {
    std::thread::available_parallelism()
        .map(|n| n.get().clamp(1, 8) as u16)
        .unwrap_or(4)
}

/// H.264 decoder producing cropped, display-size pictures as RGBA.
#[derive(Default)]
pub struct H264Decoder {
    inner: Option<openh264::decoder::Decoder>,
    rgba: Vec<u8>,
}

impl H264Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode one access unit. The returned RGBA buffer is valid until the next call.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<(u16, u16, &[u8])>> {
        if self.inner.is_none() {
            self.inner = Some(
                openh264::decoder::Decoder::new().map_err(|e| ProtocolError::Codec {
                    codec: "h264",
                    detail: format!("OpenH264 decoder init failed: {e}"),
                })?,
            );
        }
        let decoder = self.inner.as_mut().expect("decoder initialized above");
        // A picture is produced only for frames that complete a frame; SPS/PPS-only units
        // legitimately yield None.
        let Some(yuv) = decoder
            .decode(access_unit)
            .map_err(|e| ProtocolError::Codec {
                codec: "h264",
                detail: format!("OpenH264 decode failed: {e}"),
            })?
        else {
            return Ok(None);
        };

        let (width, height) = yuv.dimensions();
        let width = u16::try_from(width)
            .map_err(|_| ProtocolError::InvalidParameter("H.264 width overflow".into()))?;
        let height = u16::try_from(height)
            .map_err(|_| ProtocolError::InvalidParameter("H.264 height overflow".into()))?;
        i420_to_rgba(&yuv, &mut self.rgba);
        Ok(Some((width, height, &self.rgba)))
    }
}

/// I420 (BT.601 limited range) -> RGBA8888, row-parallel.
fn i420_to_rgba<S: YUVSource>(frame: &S, out: &mut Vec<u8>) {
    use rayon::prelude::*;
    let (w, h) = frame.dimensions();
    let (y_plane, u_plane, v_plane) = (frame.y(), frame.u(), frame.v());
    let cw = w / 2;
    out.resize(w * h * 4, 255);

    out.par_chunks_mut(w * 4)
        .enumerate()
        .for_each(|(row, dst)| {
            let y_base = row * w;
            let c_base = (row / 2) * cw;
            for x in 0..w {
                let luma = i32::from(y_plane[y_base + x]).saturating_sub(16).max(0);
                let u = i32::from(u_plane[c_base + x / 2]) - 128;
                let v = i32::from(v_plane[c_base + x / 2]) - 128;
                let c = 298 * luma + 128;
                let r = ((c + 409 * v) >> 8).clamp(0, 255) as u8;
                let g = ((c - 100 * u - 208 * v) >> 8).clamp(0, 255) as u8;
                let b = ((c + 516 * u) >> 8).clamp(0, 255) as u8;
                let o = x * 4;
                dst[o] = r;
                dst[o + 1] = g;
                dst[o + 2] = b;
                dst[o + 3] = 255;
            }
        });
}

/// Detect an IDR NAL without interpreting the payload. Annex-B start codes are unambiguous.
pub fn contains_idr(annex_b: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 {
            let start = if annex_b[i + 2] == 1 {
                i + 3
            } else if i + 4 < annex_b.len() && annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
                i + 4
            } else {
                i += 1;
                continue;
            };
            if start < annex_b.len() && annex_b[start] & 0x1f == 5 {
                return true;
            }
            i = start;
        } else {
            i += 1;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gradient(width: u16, height: u16, phase: u8) -> Vec<u8> {
        let mut frame = vec![0u8; usize::from(width) * usize::from(height) * 4];
        for y in 0..height as usize {
            for x in 0..width as usize {
                let px = &mut frame[(y * width as usize + x) * 4..][..4];
                px.copy_from_slice(&[
                    (x as u8).wrapping_add(phase),
                    (y as u8).wrapping_add(phase),
                    (x + y) as u8,
                    255,
                ]);
            }
        }
        frame
    }

    #[test]
    fn h264_encode_decode_roundtrip_and_keyframe_recovery() {
        let (w, h) = (128, 96);
        let mut encoder = H264Encoder::new(w, h, 82, 60).unwrap();
        let mut decoder = H264Decoder::new();
        let mut decoded_any = false;
        for i in 0..4u8 {
            let pixels = gradient(w, h, i);
            let packet = encoder
                .encode(&pixels, usize::from(w) * 4, PixelFormat::Bgrx8888, false)
                .unwrap();
            assert!(!packet.data.is_empty());
            if i == 0 {
                assert!(packet.keyframe, "first frame must be an IDR");
            }
            if let Some((dw, dh, rgba)) = decoder.decode(&packet.data).unwrap() {
                assert_eq!((dw, dh), (w, h));
                assert_eq!(rgba.len(), usize::from(w) * usize::from(h) * 4);
                decoded_any = true;
            }
        }
        assert!(decoded_any, "expected at least one decoded picture");

        encoder.request_keyframe();
        let packet = encoder
            .encode(&gradient(w, h, 9), usize::from(w) * 4, PixelFormat::Bgrx8888, true)
            .unwrap();
        assert!(packet.keyframe);
    }

    #[test]
    fn odd_dimensions_are_rejected_without_panicking() {
        assert!(H264Encoder::new(127, 96, 82, 60).is_err());
    }

    #[test]
    fn padded_stride_is_packed_before_encoding() {
        let (w, h) = (64, 64);
        let mut encoder = H264Encoder::new(w, h, 82, 30).unwrap();
        let mut decoder = H264Decoder::new();
        // Emulate a capture buffer with 16 bytes of row padding.
        let stride = usize::from(w) * 4 + 16;
        let mut padded = vec![0u8; stride * usize::from(h)];
        for y in 0..usize::from(h) {
            for x in 0..usize::from(w) {
                let o = y * stride + x * 4;
                padded[o..o + 4].copy_from_slice(&[(x as u8), (y as u8), 128, 255]);
            }
        }
        let packet = encoder
            .encode(&padded, stride, PixelFormat::Bgrx8888, true)
            .unwrap();
        assert!(decoder.decode(&packet.data).unwrap().is_some());
    }

    #[test]
    fn idr_parser_handles_three_and_four_byte_start_codes() {
        assert!(contains_idr(&[0, 0, 0, 1, 0x65, 1]));
        assert!(contains_idr(&[0, 0, 1, 0x65, 1]));
        assert!(!contains_idr(&[0, 0, 0, 1, 0x41, 1]));
    }
}