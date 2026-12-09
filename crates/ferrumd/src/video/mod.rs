//! Whole-frame H.264 video: which encoder serves a session, and the encoders themselves.
//!
//! Selection mirrors what RustDesk and CrossDesk do: use the GPU when the host has one. NVENC
//! comes first, then VA-API, then FFmpeg's libx264; the built-in OpenH264 encoder is always
//! available as the last resort, and the tile path remains behind that.

pub(crate) mod encoder;
pub(crate) mod ffmpeg;

use anyhow::Result;
use fdp_protocol::codec::{EncodedVideoFrame, H264Encoder};
use fdp_protocol::PixelFormat;

use crate::video::encoder::{EncoderKind, FfmpegEncoder};
use crate::video::ffmpeg::Ffmpeg;

/// Which H.264 encoder a session should use (`--video-encoder`).
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum, serde::Serialize, serde::Deserialize,
)]
pub(crate) enum EncoderChoice {
    /// Hardware first (NVENC, then VA-API), libx264, then the built-in OpenH264.
    Auto,
    /// NVIDIA NVENC only.
    Nvenc,
    /// VA-API (Intel / AMD) only.
    Vaapi,
    /// FFmpeg libx264 software encoder only.
    Libx264,
    /// Built-in OpenH264 software encoder only.
    Openh264,
}

impl EncoderChoice {
    fn candidates(self) -> &'static [EncoderKind] {
        match self {
            Self::Auto => &EncoderKind::PREFERRED_ORDER,
            Self::Nvenc => &[EncoderKind::Nvenc],
            Self::Vaapi => &[EncoderKind::Vaapi],
            Self::Libx264 => &[EncoderKind::Libx264],
            Self::Openh264 => &[],
        }
    }
}

/// The whole-frame H.264 encoder actually serving a session.
pub(crate) enum StreamEncoder {
    Ffmpeg(Box<FfmpegEncoder>),
    Open264(Box<H264Encoder>),
}

impl StreamEncoder {
    /// Open the best encoder available for `choice`.
    ///
    /// Returns the encoder plus a plain-language reason for every encoder that was preferred
    /// over it but could not be used, so a session that ends up on software encoding can say
    /// why. `Err` means no whole-frame encoder can run at all and the caller must use tiles.
    pub(crate) fn open(
        width: u16,
        height: u16,
        format: PixelFormat,
        quality: u8,
        fps: u16,
        choice: EncoderChoice,
    ) -> std::result::Result<(Self, Vec<String>), String> {
        let mut skipped = Vec::new();
        if !choice.candidates().is_empty() {
            match Ffmpeg::load() {
                Ok(ff) => {
                    let mut slot = Some(ff);
                    for kind in choice.candidates() {
                        match FfmpegEncoder::try_open(
                            &mut slot, *kind, width, height, format, quality, fps,
                        ) {
                            Ok(enc) => return Ok((Self::Ffmpeg(Box::new(enc)), skipped)),
                            Err(err) => skipped.push(format!("{}: {err:#}", kind.name())),
                        }
                    }
                }
                Err(err) => skipped.push(format!("FFmpeg 运行库不可用 ({err:#})")),
            }
        }
        match H264Encoder::new(width, height, quality, fps) {
            Ok(enc) => Ok((Self::Open264(Box::new(enc)), skipped)),
            Err(err) => {
                let mut reason = format!("OpenH264 无法启动: {err:#}");
                if let Some(first) = skipped.first() {
                    reason.push('；');
                    reason.push_str(first);
                }
                Err(reason)
            }
        }
    }

    /// The always-available software encoder, used when a preferred encoder fails mid-stream.
    pub(crate) fn open_software(width: u16, height: u16, quality: u8, fps: u16) -> Result<Self> {
        Ok(Self::Open264(Box::new(H264Encoder::new(
            width, height, quality, fps,
        )?)))
    }

    /// Short encoder name for the status line, e.g. `h264_nvenc`.
    pub(crate) fn name(&self) -> &'static str {
        match self {
            Self::Ffmpeg(enc) => enc.name(),
            Self::Open264(_) => "openh264",
        }
    }

    /// One-line, user-facing description.
    pub(crate) fn describe(&self) -> String {
        match self {
            Self::Ffmpeg(enc) => match enc.name() {
                "h264_nvenc" => "h264_nvenc（NVIDIA 硬件编码）".into(),
                "h264_vaapi" => "h264_vaapi（VA-API 硬件编码）".into(),
                other => format!("{other}（x264 软件编码）"),
            },
            Self::Open264(_) => "OpenH264（软件编码）".into(),
        }
    }

    pub(crate) fn hardware(&self) -> bool {
        match self {
            Self::Ffmpeg(enc) => enc.hardware(),
            Self::Open264(_) => false,
        }
    }

    pub(crate) fn dimensions(&self) -> (u16, u16) {
        match self {
            Self::Ffmpeg(enc) => enc.dimensions(),
            Self::Open264(enc) => enc.dimensions(),
        }
    }

    /// Encode one captured frame into zero or more access units.
    pub(crate) fn encode(
        &mut self,
        pixels: &[u8],
        stride: usize,
        format: PixelFormat,
        keyframe: bool,
    ) -> Result<Vec<EncodedVideoFrame>> {
        match self {
            Self::Ffmpeg(enc) => enc.encode(pixels, stride, format, keyframe),
            Self::Open264(enc) => {
                let frame = enc.encode(pixels, stride, format, keyframe)?;
                Ok(vec![frame])
            }
        }
    }

    /// Apply a live quality/FPS change.
    pub(crate) fn set_quality(&mut self, quality: u8, fps: u16) -> Result<()> {
        match self {
            Self::Ffmpeg(enc) => enc.set_quality(quality, fps),
            Self::Open264(enc) => {
                enc.set_quality(quality, fps);
                Ok(())
            }
        }
    }
}

/// Outcome of trying one encoder for `ferrumd --probe`.
#[derive(Debug, serde::Serialize)]
pub struct EncoderProbe {
    pub name: &'static str,
    pub hardware: bool,
    /// `Ok("3840x2160@60")` with the geometry that opened, `Err` with the reason.
    pub status: std::result::Result<String, String>,
}

/// Try every encoder at 4K60 and, if that fails, at 1080p60. Opening an encoder is the only
/// reliable test: NVENC loads the driver and VA-API needs a render node, and neither is visible
/// from the library's symbol table.
pub(crate) fn probe_encoders() -> Vec<EncoderProbe> {
    let mut slot = match Ffmpeg::load() {
        Ok(ff) => Some(ff),
        Err(err) => {
            return EncoderKind::PREFERRED_ORDER
                .iter()
                .map(|kind| EncoderProbe {
                    name: kind.name(),
                    hardware: kind.hardware(),
                    status: Err(format!("{err:#}")),
                })
                .collect();
        }
    };
    let mut out = Vec::new();
    for kind in EncoderKind::PREFERRED_ORDER {
        let mut status = Err(String::new());
        for (w, h) in [(3840u16, 2160u16), (1920, 1080)] {
            match FfmpegEncoder::try_open(&mut slot, kind, w, h, PixelFormat::Bgrx8888, 82, 60) {
                Ok(enc) => {
                    slot = Some(enc.into_ffmpeg());
                    status = Ok(format!("{w}x{h}@60"));
                    break;
                }
                Err(err) => status = Err(format!("{err:#}")),
            }
        }
        out.push(EncoderProbe {
            name: kind.name(),
            hardware: kind.hardware(),
            status,
        });
    }
    out
}
