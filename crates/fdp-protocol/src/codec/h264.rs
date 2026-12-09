//! Pure-Rust low-latency H.264 video path.
//!
//! Video access units are whole frames, not independently coded FDP tiles. Both encoder and
//! decoder live in `fdp-protocol` so the FerrumTerm Windows client can reuse the same codec
//! implementation. The I420 conversion uses integer BT.601 limited-range coefficients.

use crate::error::{ProtocolError, Result};
use crate::messages::PixelFormat;
use rusty_h264_common::YuvFrame;
use rusty_h264_encoder::{Encoder, EncoderConfig};

/// Encoded H.264 access unit in Annex-B format.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedVideoFrame {
    pub data: Vec<u8>,
    pub keyframe: bool,
}

/// Low-latency H.264 encoder: no B-frames, no lookahead, one reference frame.
pub struct H264Encoder {
    inner: Encoder,
    width: usize,
    height: usize,
    yuv: YuvFrame,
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
        let mut config = EncoderConfig::baseline(width, height);
        config.qp = quality_to_qp(quality);
        config.gop_size = u32::from(fps.clamp(1, 165)) * 2;
        config.min_keyint = 1;
        config.framerate = f32::from(fps.max(1));
        config.bitrate = target_bitrate(width, height, quality, fps);
        let inner = Encoder::new(config).map_err(|e| {
            ProtocolError::InvalidParameter(format!("H.264 encoder configuration: {e:?}"))
        })?;
        Ok(Self {
            inner,
            width,
            height,
            yuv: YuvFrame::black(width, height),
            quality,
            fps,
            needs_idr: true,
            packet_count: 0,
        })
    }

    /// Encode a complete captured frame. Any quality/FPS change forces a fresh IDR.
    pub fn encode(
        &mut self,
        pixels: &[u8],
        stride_bytes: usize,
        format: PixelFormat,
        force_idr: bool,
    ) -> Result<EncodedVideoFrame> {
        bgra_to_i420(
            pixels,
            stride_bytes,
            self.width,
            self.height,
            format,
            &mut self.yuv,
        );
        if force_idr || self.needs_idr {
            self.inner.request_keyframe();
            self.needs_idr = false;
        }
        let data = self.inner.encode(&self.yuv);
        if data.is_empty() {
            return Err(ProtocolError::Codec {
                codec: "h264",
                detail: "zero-latency encoder unexpectedly buffered a frame".into(),
            });
        }
        let keyframe = self.packet_count == 0 || contains_idr(&data);
        self.packet_count += 1;
        Ok(EncodedVideoFrame { data, keyframe })
    }

    pub fn request_keyframe(&mut self) {
        self.needs_idr = true;
    }

    pub fn set_quality(&mut self, quality: u8, fps: u16) {
        let quality = quality.clamp(10, 100);
        let fps = fps.clamp(1, 165);
        if quality != self.quality || fps != self.fps {
            self.quality = quality;
            self.fps = fps;
            let mut config = EncoderConfig::baseline(self.width, self.height);
            config.qp = quality_to_qp(quality);
            config.gop_size = u32::from(fps) * 2;
            config.min_keyint = 1;
            config.framerate = f32::from(fps);
            config.bitrate = target_bitrate(self.width, self.height, quality, fps);
            if let Ok(encoder) = Encoder::new(config) {
                self.inner = encoder;
                self.needs_idr = true;
            }
        }
    }
}

/// H.264 decoder producing cropped, display-size I420 pictures.
#[derive(Default)]
pub struct H264Decoder {
    inner: rusty_h264_decoder::Decoder,
    rgba: Vec<u8>,
}

impl H264Decoder {
    pub fn new() -> Self {
        Self::default()
    }

    /// Decode one access unit. The returned RGBA buffer is valid until the next call.
    pub fn decode(&mut self, access_unit: &[u8]) -> Result<Option<(u16, u16, &[u8])>> {
        let frame = self
            .inner
            .decode(access_unit)
            .map_err(|e| ProtocolError::Codec {
                codec: "h264",
                detail: format!("decode failed: {e:?}"),
            })?;
        let Some(frame) = frame else {
            return Ok(None);
        };
        let width = u16::try_from(frame.width)
            .map_err(|_| ProtocolError::InvalidParameter("H.264 width overflow".into()))?;
        let height = u16::try_from(frame.height)
            .map_err(|_| ProtocolError::InvalidParameter("H.264 height overflow".into()))?;
        i420_to_rgba(&frame, &mut self.rgba);
        Ok(Some((width, height, &self.rgba)))
    }
}

fn quality_to_qp(quality: u8) -> u8 {
    // UI quality 100 maps to visually sharp QP 16; lower values trade detail for bandwidth.
    (51 - (u16::from(quality.clamp(1, 100)) * 35 / 100)) as u8
}

fn target_bitrate(width: usize, height: usize, quality: u8, fps: u16) -> u32 {
    let pixels_per_second = width as u64 * height as u64 * u64::from(fps.max(1));
    let quality_scale = 0.5 + f64::from(quality) / 100.0;
    (pixels_per_second as f64 * 0.075 * quality_scale).clamp(400_000.0, 80_000_000.0) as u32
}

fn bgra_to_i420(
    pixels: &[u8],
    stride: usize,
    width: usize,
    height: usize,
    format: PixelFormat,
    out: &mut YuvFrame,
) {
    let cw = width / 2;
    for y in 0..height {
        let row = &pixels[y * stride..y * stride + width * 4];
        for x in 0..width {
            let (r, g, b) = rgb_at(row, x, format);
            out.y[y * width + x] = rgb_to_y(r, g, b);
        }
    }
    for cy in 0..height / 2 {
        for cx in 0..cw {
            let mut u_acc = 0i32;
            let mut v_acc = 0i32;
            for (dy, dx) in [(0, 0), (0, 1), (1, 0), (1, 1)] {
                let (r, g, b) = rgb_at(&pixels[(cy * 2 + dy) * stride..], cx * 2 + dx, format);
                u_acc += rgb_to_u(r, g, b);
                v_acc += rgb_to_v(r, g, b);
            }
            out.u[cy * cw + cx] = (u_acc / 4) as u8;
            out.v[cy * cw + cx] = (v_acc / 4) as u8;
        }
    }
}

fn rgb_at(row: &[u8], x: usize, format: PixelFormat) -> (i32, i32, i32) {
    let px = &row[x * 4..x * 4 + 4];
    match format {
        PixelFormat::Bgra8888 | PixelFormat::Bgrx8888 => {
            (i32::from(px[2]), i32::from(px[1]), i32::from(px[0]))
        }
        PixelFormat::Rgba8888 | PixelFormat::Rgbx8888 => {
            (i32::from(px[0]), i32::from(px[1]), i32::from(px[2]))
        }
    }
}

fn rgb_to_y(r: i32, g: i32, b: i32) -> u8 {
    (16 + ((66 * r + 129 * g + 25 * b + 128) >> 8)).clamp(0, 255) as u8
}

fn rgb_to_u(r: i32, g: i32, b: i32) -> i32 {
    128 + ((-38 * r - 74 * g + 112 * b + 128) >> 8)
}

fn rgb_to_v(r: i32, g: i32, b: i32) -> i32 {
    128 + ((112 * r - 94 * g - 18 * b + 128) >> 8)
}

fn i420_to_rgba(frame: &YuvFrame, out: &mut Vec<u8>) {
    let (w, h, cw) = (frame.width, frame.height, frame.chroma_width());
    out.resize(w * h * 4, 255);
    for y in 0..h {
        for x in 0..w {
            let luma = i32::from(frame.y[y * w + x]).saturating_sub(16).max(0);
            let u = i32::from(frame.u[(y / 2) * cw + x / 2]) - 128;
            let v = i32::from(frame.v[(y / 2) * cw + x / 2]) - 128;
            let c = 298 * luma + 128;
            let r = ((c + 409 * v) >> 8).clamp(0, 255) as u8;
            let g = ((c - 100 * u - 208 * v) >> 8).clamp(0, 255) as u8;
            let b = ((c + 516 * u) >> 8).clamp(0, 255) as u8;
            out[(y * w + x) * 4..(y * w + x) * 4 + 4].copy_from_slice(&[r, g, b, 255]);
        }
    }
}

/// Detect an IDR NAL without interpreting the payload. Annex-B start codes are unambiguous.
pub fn contains_idr(annex_b: &[u8]) -> bool {
    let mut i = 0usize;
    while i + 4 <= annex_b.len() {
        if annex_b[i] == 0 && annex_b[i + 1] == 0 {
            let (start, next) = if annex_b[i + 2] == 1 {
                (i + 3, i + 3)
            } else if i + 4 < annex_b.len() && annex_b[i + 2] == 0 && annex_b[i + 3] == 1 {
                (i + 4, i + 4)
            } else {
                i += 1;
                continue;
            };
            if start < annex_b.len() && annex_b[start] & 0x1f == 5 {
                return true;
            }
            i = next;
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
    fn h264_zero_latency_encode_decode_and_forced_recovery() {
        let (w, h) = (128, 96);
        let mut encoder = H264Encoder::new(w, h, 82, 60).unwrap();
        let mut decoder = H264Decoder::new();
        for i in 0..4u8 {
            let pixels = gradient(w, h, i);
            let packet = encoder
                .encode(&pixels, usize::from(w) * 4, PixelFormat::Bgrx8888, false)
                .unwrap();
            assert!(!packet.data.is_empty());
            assert_eq!(packet.keyframe, i == 0);
            let decoded = decoder.decode(&packet.data).unwrap().unwrap();
            assert_eq!((decoded.0, decoded.1), (w, h));
            assert_eq!(decoded.2.len(), usize::from(w) * usize::from(h) * 4);
        }
        encoder.request_keyframe();
        let packet = encoder
            .encode(
                &gradient(w, h, 9),
                usize::from(w) * 4,
                PixelFormat::Bgrx8888,
                true,
            )
            .unwrap();
        assert!(packet.keyframe);
        assert!(decoder.decode(&packet.data).unwrap().is_some());
    }

    #[test]
    fn odd_dimensions_are_rejected_without_panicking() {
        assert!(H264Encoder::new(127, 96, 82, 60).is_err());
    }

    #[test]
    fn idr_parser_handles_three_and_four_byte_start_codes() {
        assert!(contains_idr(&[0, 0, 0, 1, 0x65, 1]));
        assert!(contains_idr(&[0, 0, 1, 0x65, 1]));
        assert!(!contains_idr(&[0, 0, 0, 1, 0x41, 1]));
    }
}
