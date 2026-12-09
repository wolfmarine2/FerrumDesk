//! Whole-frame H.264 encoders on the runtime-loaded FFmpeg: `h264_nvenc`, `h264_vaapi` and
//! `libx264`.
//!
//! Hardware encoders are what make 4K at 60 FPS reachable: NVENC and VA-API encode a 4K frame in
//! single-digit milliseconds on their own silicon, where every software encoder (OpenH264 ≈ 40 ms,
//! x264 ≈ 20 ms per 4K frame) spends more than an entire 16.6 ms frame budget on the CPU.
//!
//! Every stream produced here is decoded by the client's OpenH264 decoder, so the encoders are
//! constrained to what it accepts: no B-frames (also what gives zero reordering delay), H.264
//! 4:2:0 8-bit, and SPS/PPS in front of every IDR so a keyframe alone re-syncs the picture.

use std::ffi::{c_int, c_void, CStr, CString};
use std::ptr;
use std::slice;

use anyhow::{bail, Context as _, Result};
use fdp_protocol::codec::EncodedVideoFrame;
use fdp_protocol::PixelFormat;
use rayon::prelude::*;
use rayon::slice::{ParallelSlice, ParallelSliceMut};
use tracing::debug;

use super::ffmpeg::{
    offsets, read_i32, read_ptr, write_i32, write_i64, write_ptr, AVRational, Ffmpeg, FfmpegApi,
    AVERROR_EOF,
};

/// `AVERROR(EAGAIN)` on Linux: "nothing ready yet", not a failure.
const EAGAIN: c_int = -11;
/// VA-API surfaces kept in the pool: one in flight, one being encoded, slack for the driver.
const HW_SURFACE_POOL: i32 = 4;
/// Upper bound on packets drained per submitted frame; encoders here emit one, or a short
/// burst after a stall.
const MAX_PACKETS_PER_FRAME: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EncoderKind {
    /// NVIDIA hardware encoder. Takes BGR0 directly, so no CPU colour conversion at all.
    Nvenc,
    /// Intel/AMD hardware encoder through VA-API.
    Vaapi,
    /// FFmpeg's software x264.
    Libx264,
}

impl EncoderKind {
    /// Preference order, best first.
    pub(crate) const PREFERRED_ORDER: [EncoderKind; 3] =
        [EncoderKind::Nvenc, EncoderKind::Vaapi, EncoderKind::Libx264];

    /// FFmpeg codec name, which is also what the diagnostics show.
    pub(crate) fn name(self) -> &'static str {
        match self {
            Self::Nvenc => "h264_nvenc",
            Self::Vaapi => "h264_vaapi",
            Self::Libx264 => "libx264",
        }
    }

    pub(crate) fn hardware(self) -> bool {
        self != Self::Libx264
    }
}

/// How captured pixels reach the encoder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Input {
    /// NVENC accepts BGR0 natively (every FFmpeg since 4.4), so the frame is copied row by row
    /// with no colour conversion on the CPU.
    Bgr,
    /// BGRA is converted to I420 on the CPU and handed over as `yuv420p`.
    I420,
    /// As [`Input::I420`], then uploaded to a VA-API surface.
    Vaapi,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Params {
    width: usize,
    height: usize,
    quality: u8,
    fps: u16,
}

impl Params {
    fn new(width: u16, height: u16, quality: u8, fps: u16) -> Result<Self> {
        if width < 16 || height < 16 {
            bail!("H.264 needs a display of at least 16x16, got {width}x{height}");
        }
        if !width.is_multiple_of(2) || !height.is_multiple_of(2) {
            bail!("H.264 I420 requires even dimensions, got {width}x{height}");
        }
        Ok(Self {
            width: usize::from(width),
            height: usize::from(height),
            quality: quality.clamp(10, 100),
            fps: fps.clamp(1, 165),
        })
    }

    /// Target bitrate from the quality hint: the same budget the OpenH264 path uses.
    fn target_bitrate(self) -> i64 {
        let pixels_per_sec = self.width as f64 * self.height as f64 * f64::from(self.fps);
        let scale = 0.5 + f64::from(self.quality) / 100.0;
        ((pixels_per_sec * 0.11 * scale) as i64).clamp(2_000_000, 80_000_000)
    }
}

/// Open encoder state. Every pointer is owned here and released by `Drop`.
struct Instance {
    /// Copy of the function table, so the instance can release itself in dependency order.
    api: FfmpegApi,
    ctx: *mut c_void,
    input: Input,
    /// Frame handed to `avcodec_send_frame`: the direct-BGR or I420 input, or the VA-API frame.
    frame: *mut c_void,
    /// I420 staging frame for the VA-API upload.
    sw_frame: *mut c_void,
    /// VA-API surface pool (`AVBufferRef *`), null for the other inputs.
    hw_frames: *mut c_void,
    pkt: *mut c_void,
    /// Offset of `AVFrame.pict_type` in the loaded libavutil. `None` on an unverified ABI, in
    /// which case keyframes are requested by reopening the encoder instead.
    pict_type: Option<usize>,
    pts: i64,
}

// Raw pointers are only reached from the single worker thread that drives the encoder.
unsafe impl Send for Instance {}

fn check(rc: c_int, ff: &Ffmpeg, what: &str) -> Result<()> {
    if rc < 0 {
        bail!("{what} rejected: {}", ff.err_text(rc));
    }
    Ok(())
}

/// Apply a codec-private integer option. These vary between FFmpeg versions, so a rejection is
/// worth a debug line but never a failure: the encoder runs with its default for that option.
///
/// # Safety
/// `obj` must be the live private options object of an encoder.
unsafe fn tune_int(ff: &Ffmpeg, obj: *mut c_void, name: &CStr, value: i64) {
    let rc = (ff.api.av_opt_set_int)(obj, name.as_ptr(), value, 0);
    if rc < 0 {
        debug!(
            "encoder option {}={} unavailable: {}",
            name.to_string_lossy(),
            value,
            ff.err_text(rc)
        );
    }
}

/// Apply a codec-private string option; see [`tune_int`].
///
/// # Safety
/// `obj` must be the live private options object of an encoder.
unsafe fn tune_str(ff: &Ffmpeg, obj: *mut c_void, name: &CStr, value: &CStr) {
    let rc = (ff.api.av_opt_set)(obj, name.as_ptr(), value.as_ptr(), 0);
    if rc < 0 {
        debug!(
            "encoder option {}={} unavailable: {}",
            name.to_string_lossy(),
            value.to_string_lossy(),
            ff.err_text(rc)
        );
    }
}

/// Whether the encoder lists `fmt` among its natively accepted input formats.
///
/// # Safety
/// `codec` must be a live `AVCodec` returned by `avcodec_find_encoder_by_name`.
unsafe fn accepts(codec: *const c_void, fmt: c_int) -> bool {
    use offsets::{AV_CODEC_PIX_FMTS, AV_PIX_FMT_NONE};
    let list = read_ptr(codec.cast_mut(), AV_CODEC_PIX_FMTS) as *const c_int;
    if list.is_null() || fmt < 0 {
        return false;
    }
    let mut i = 0usize;
    loop {
        // SAFETY: the list is `AV_PIX_FMT_NONE`-terminated and this stops at the terminator.
        let entry = unsafe { list.add(i).read_unaligned() };
        if entry == AV_PIX_FMT_NONE {
            return false;
        }
        if entry == fmt {
            return true;
        }
        i += 1;
    }
}

/// FFmpeg name of a capture format's byte layout. Encoders ignore the alpha/X byte, so BGRA and
/// BGRX share `bgr0`.
fn bgr_layout(format: PixelFormat) -> &'static CStr {
    match format {
        PixelFormat::Rgba8888 | PixelFormat::Rgbx8888 => c"rgb0",
        PixelFormat::Bgra8888 | PixelFormat::Bgrx8888 => c"bgr0",
    }
}

/// Copy BGR0 rows into the FFmpeg frame buffer. Rows are independent, so the copy is parallel.
///
/// # Safety
/// `frame` must be a live frame allocated by `av_frame_get_buffer` for `width`x`height` BGR0.
unsafe fn fill_bgr(frame: *mut c_void, pixels: &[u8], stride: usize, width: usize, height: usize) {
    use offsets::{FRAME_DATA, FRAME_LINESIZE};
    // SAFETY: `av_frame_get_buffer` sized the plane for `linesize * height` bytes.
    let (data, linesize) = unsafe {
        (
            read_ptr(frame, FRAME_DATA) as *mut u8,
            read_i32(frame, FRAME_LINESIZE) as usize,
        )
    };
    let row_bytes = width * 4;
    // SAFETY: as above; the plane is exclusively ours between frames.
    let dst = unsafe { slice::from_raw_parts_mut(data, linesize * height) };
    dst.par_chunks_exact_mut(linesize)
        .enumerate()
        .for_each(|(y, row)| {
            row[..row_bytes].copy_from_slice(&pixels[y * stride..y * stride + row_bytes]);
        });
}

/// Fill the I420 planes of `frame` from a BGRA/RGBA capture buffer.
///
/// # Safety
/// `frame` must be a live `yuv420p` frame allocated by `av_frame_get_buffer` for `params` size.
unsafe fn fill_i420(
    frame: *mut c_void,
    pixels: &[u8],
    stride: usize,
    format: PixelFormat,
    params: Params,
) -> Result<()> {
    use offsets::{FRAME_DATA, FRAME_LINESIZE};
    let Params { width, height, .. } = params;
    let chroma_h = height / 2;
    // SAFETY: `av_frame_get_buffer` sized each plane for its linesize times its plane height.
    let (plane, strides) = unsafe {
        let plane = |i: usize, rows: usize| {
            slice::from_raw_parts_mut(
                read_ptr(frame, FRAME_DATA + i * 8) as *mut u8,
                read_i32(frame, FRAME_LINESIZE + i * 4) as usize * rows,
            )
        };
        (
            [plane(0, height), plane(1, chroma_h), plane(2, chroma_h)],
            [
                read_i32(frame, FRAME_LINESIZE) as usize,
                read_i32(frame, FRAME_LINESIZE + 4) as usize,
                read_i32(frame, FRAME_LINESIZE + 8) as usize,
            ],
        )
    };
    let [y, u, v] = plane;
    let [y_stride, u_stride, v_stride] = strides;
    bgra_to_i420(
        pixels,
        stride,
        matches!(format, PixelFormat::Rgba8888 | PixelFormat::Rgbx8888),
        width,
        height,
        I420Planes {
            y,
            y_stride,
            u,
            u_stride,
            v,
            v_stride,
        },
    )
}

/// Destination planes of an I420 frame, each addressed with its own row stride.
pub(crate) struct I420Planes<'a> {
    pub y: &'a mut [u8],
    pub y_stride: usize,
    pub u: &'a mut [u8],
    pub u_stride: usize,
    pub v: &'a mut [u8],
    pub v_stride: usize,
}

/// BGRA/BGRX (or RGBA) → I420, BT.601 limited range: the matrix the client decoder inverts.
/// Chroma is the average of each 2×2 block. Row pairs are independent, so they run on rayon.
pub(crate) fn bgra_to_i420(
    src: &[u8],
    src_stride: usize,
    rgb: bool,
    width: usize,
    height: usize,
    planes: I420Planes<'_>,
) -> Result<()> {
    let I420Planes {
        y: y_plane,
        y_stride,
        u: u_plane,
        u_stride,
        v: v_plane,
        v_stride,
    } = planes;
    let chroma_w = width / 2;
    let chroma_h = height / 2;
    if chroma_w == 0 || chroma_h == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        bail!("I420 conversion needs even dimensions, got {width}x{height}");
    }
    if src.len() < src_stride * (height - 1) + width * 4 {
        bail!(
            "capture buffer too small: {} bytes for {width}x{height} stride {src_stride}",
            src.len()
        );
    }
    if y_plane.len() < y_stride * height
        || u_plane.len() < u_stride * chroma_h
        || v_plane.len() < v_stride * chroma_h
    {
        bail!("I420 destination plane too small");
    }

    let sample = |row: &[u8], o: usize| -> (i32, i32, i32) {
        let p = &row[o..o + 4];
        if rgb {
            (i32::from(p[0]), i32::from(p[1]), i32::from(p[2]))
        } else {
            (i32::from(p[2]), i32::from(p[1]), i32::from(p[0]))
        }
    };

    y_plane
        .par_chunks_exact_mut(y_stride * 2)
        .zip(u_plane.par_chunks_exact_mut(u_stride))
        .zip(v_plane.par_chunks_exact_mut(v_stride))
        .zip(src.par_chunks_exact(src_stride * 2))
        .for_each(|(((y_rows, u_row), v_row), s_rows)| {
            let (y0, y1) = y_rows.split_at_mut(y_stride);
            let (s0, s1) = s_rows.split_at(src_stride);
            for x in 0..chroma_w {
                let o = x * 8;
                let block = [
                    sample(s0, o),
                    sample(s0, o + 4),
                    sample(s1, o),
                    sample(s1, o + 4),
                ];
                for (i, (r, g, b)) in block.into_iter().enumerate() {
                    let luma = (((66 * r + 129 * g + 25 * b + 128) >> 8) + 16).clamp(0, 255);
                    match i {
                        0 => y0[o >> 2] = luma as u8,
                        1 => y0[(o >> 2) + 1] = luma as u8,
                        2 => y1[o >> 2] = luma as u8,
                        _ => y1[(o >> 2) + 1] = luma as u8,
                    }
                }
                let (rs, gs, bs) = block
                    .iter()
                    .fold((0, 0, 0), |(r, g, b), c| (r + c.0, g + c.1, b + c.2));
                u_row[x] =
                    (((-38 * rs - 74 * gs + 112 * bs + 512) >> 10) + 128).clamp(0, 255) as u8;
                v_row[x] = (((112 * rs - 94 * gs - 18 * bs + 512) >> 10) + 128).clamp(0, 255) as u8;
            }
        });
    Ok(())
}

impl Instance {
    fn open_with(
        ff: &Ffmpeg,
        kind: EncoderKind,
        params: Params,
        format: PixelFormat,
        direct_bgr_for_software: bool,
    ) -> Result<Self> {
        // SAFETY: `build` follows FFmpeg's documented encoder setup sequence, and every pointer
        // it stores is released by the instance's `Drop` on both the success and the failure path.
        unsafe {
            let api = &ff.api;
            let codec_name = CString::new(kind.name())?;
            let codec = (api.avcodec_find_encoder_by_name)(codec_name.as_ptr());
            if codec.is_null() {
                bail!("this libavcodec was built without {}", kind.name());
            }
            let ctx = (api.avcodec_alloc_context3)(codec);
            if ctx.is_null() {
                bail!("avcodec_alloc_context3 returned NULL");
            }
            let mut inst = Self {
                api: *api,
                ctx,
                input: Input::I420,
                frame: ptr::null_mut(),
                sw_frame: ptr::null_mut(),
                hw_frames: ptr::null_mut(),
                pkt: ptr::null_mut(),
                pict_type: ff.frame_pict_type_offset(),
                pts: 0,
            };
            // On failure the half-built instance releases everything it allocated so far.
            Self::build(
                &mut inst,
                ff,
                codec,
                kind,
                params,
                format,
                direct_bgr_for_software,
            )?;
            Ok(inst)
        }
    }

    /// Configure and open the encoder, then allocate its frame and packet.
    ///
    /// # Safety
    /// `inst.ctx` must be a fresh context for `codec`; `inst` must hold no other resources.
    unsafe fn build(
        inst: &mut Instance,
        ff: &Ffmpeg,
        codec: *const c_void,
        kind: EncoderKind,
        params: Params,
        format: PixelFormat,
        direct_bgr_for_software: bool,
    ) -> Result<()> {
        let api = &ff.api;
        let ctx = inst.ctx;
        let Params {
            width, height, fps, ..
        } = params;

        let bgr_fmt = ff.pix_fmt(bgr_layout(format));
        let i420 = ff.pix_fmt(c"yuv420p");
        // NVENC takes RGB input natively on every FFmpeg that ships it, which leaves no colour
        // conversion on the CPU at all. The I420 path is the fallback for custom builds.
        let want_bgr = match kind {
            EncoderKind::Nvenc => true,
            EncoderKind::Libx264 => direct_bgr_for_software,
            EncoderKind::Vaapi => false,
        };
        let (input, encoder_fmt) = match kind {
            _ if want_bgr && accepts(codec, bgr_fmt) => (Input::Bgr, bgr_fmt),
            EncoderKind::Vaapi => (Input::Vaapi, ff.pix_fmt(c"vaapi")),
            EncoderKind::Nvenc | EncoderKind::Libx264 => (Input::I420, i420),
        };
        if i420 < 0 || encoder_fmt < 0 {
            bail!("libavutil does not know the required pixel formats");
        }
        inst.input = input;

        // Generic AVCodecContext options: they exist under these names in every version.
        let opt_int = |name: &CStr, value: i64| (api.av_opt_set_int)(ctx, name.as_ptr(), value, 0);
        let size = CString::new(format!("{width}x{height}"))?;
        check(
            (api.av_opt_set)(ctx, c"video_size".as_ptr(), size.as_ptr(), 0),
            ff,
            "video_size",
        )?;
        check(
            opt_int(c"pixel_format", i64::from(encoder_fmt)),
            ff,
            "pixel_format",
        )?;
        check(
            (api.av_opt_set_q)(
                ctx,
                c"time_base".as_ptr(),
                AVRational {
                    num: 1,
                    den: i32::from(fps),
                },
                0,
            ),
            ff,
            "time_base",
        )?;
        // One keyframe every 10 seconds keeps late joiners and loss recovery cheap without
        // spending bits on refreshing a static desktop.
        check(opt_int(c"g", i64::from(fps) * 10), ff, "g")?;
        // No B-frames: the client decoder must not reorder, and every frame must leave the
        // encoder on the tick it was submitted.
        check(opt_int(c"bf", 0), ff, "bf")?;
        let bitrate = params.target_bitrate();
        check(opt_int(c"b", bitrate), ff, "b")?;
        let maxrate = bitrate * 3 / 2;
        check(opt_int(c"maxrate", maxrate), ff, "maxrate")?;
        check(
            opt_int(c"bufsize", maxrate / i64::from(fps) * 4),
            ff,
            "bufsize",
        )?;

        // `framerate` has no AVOption. It sets NVENC's bits-per-frame budget and the VUI timing,
        // so it is written directly — but only on a loaded library whose layout is verified.
        if let Some(layout) = ff.ctx_layout(ctx) {
            write_i32(ctx, layout.framerate, i32::from(fps));
            write_i32(ctx, layout.framerate + 4, 1);
        }

        // Codec-private options live on the codec's own object, not on the context.
        let priv_data = read_ptr(ctx, offsets::CTX_PRIV_DATA);
        if priv_data.is_null() {
            bail!("{} has no private options object", kind.name());
        }
        match kind {
            EncoderKind::Nvenc => {
                let preset = if params.quality >= 60 { c"p4" } else { c"p2" };
                tune_str(ff, priv_data, c"preset", preset);
                tune_str(ff, priv_data, c"tune", c"ll");
                tune_str(ff, priv_data, c"rc", c"vbr");
                // Requested keyframes must be IDRs, not plain I-frames.
                tune_int(ff, priv_data, c"forced-idr", 1);
                // Zero pipeline delay and no lookahead: each frame returns on the same tick.
                tune_int(ff, priv_data, c"delay", 0);
                tune_int(ff, priv_data, c"rc-lookahead", 0);
            }
            EncoderKind::Vaapi => {
                tune_int(ff, priv_data, c"b_depth", 0);
            }
            EncoderKind::Libx264 => {
                // x264 threads itself; `threads=0` leaves the count to it.
                check(opt_int(c"threads", 0), ff, "threads")?;
                tune_str(ff, priv_data, c"preset", c"ultrafast");
                // zerolatency: no lookahead, no reordering, output on the same call.
                tune_str(ff, priv_data, c"tune", c"zerolatency");
                let crf = CString::new((34 - i32::from(params.quality) * 14 / 100).to_string())?;
                tune_str(ff, priv_data, c"crf", &crf);
                tune_int(ff, priv_data, c"forced-idr", 1);
            }
        }

        // A VA-API encoder reads from a surface pool that must exist before it is opened.
        if input == Input::Vaapi {
            inst.hw_frames = create_vaapi_frames(ff, ctx, params)?;
        }
        check(
            (api.avcodec_open2)(ctx, codec, ptr::null_mut()),
            ff,
            &format!("avcodec_open2({})", kind.name()),
        )?;

        if input == Input::Vaapi {
            // The staging frame holds I420 on the CPU; the encoder frame is filled from the pool.
            inst.sw_frame = (api.av_frame_alloc)();
            alloc_frame(api, ff, inst.sw_frame, width, height, i420)
                .context("VA-API staging frame")?;
            inst.frame = (api.av_frame_alloc)();
            if inst.frame.is_null() {
                bail!("av_frame_alloc returned NULL");
            }
        } else {
            inst.frame = (api.av_frame_alloc)();
            alloc_frame(api, ff, inst.frame, width, height, encoder_fmt)?;
        }
        inst.pkt = (api.av_packet_alloc)();
        if inst.pkt.is_null() {
            bail!("av_packet_alloc returned NULL");
        }
        Ok(())
    }

    /// Encode one frame, returning every packet the encoder produced for it (normally one).
    ///
    /// # Safety
    /// `pixels` must hold `height` rows of `stride` bytes in `format`.
    unsafe fn encode(
        &mut self,
        ff: &Ffmpeg,
        params: Params,
        pixels: &[u8],
        stride: usize,
        format: PixelFormat,
        keyframe: bool,
    ) -> Result<Vec<EncodedVideoFrame>> {
        let api = &ff.api;
        let Params { width, height, .. } = params;
        if pixels.len() < stride * (height - 1) + width * 4 {
            bail!(
                "capture buffer too small: {} bytes for {width}x{height} stride {stride}",
                pixels.len()
            );
        }

        let submit = match self.input {
            Input::Bgr => {
                fill_bgr(self.frame, pixels, stride, width, height);
                self.frame
            }
            Input::I420 => {
                fill_i420(self.frame, pixels, stride, format, params)?;
                self.frame
            }
            Input::Vaapi => {
                fill_i420(self.sw_frame, pixels, stride, format, params)?;
                check(
                    (api.av_hwframe_get_buffer)(self.hw_frames, self.frame, 0),
                    ff,
                    "av_hwframe_get_buffer",
                )?;
                let uploaded = (api.av_hwframe_transfer_data)(self.frame, self.sw_frame, 0);
                if uploaded < 0 {
                    (api.av_frame_unref)(self.frame);
                    check(uploaded, ff, "VA-API frame upload")?;
                }
                self.frame
            }
        };
        write_i64(submit, offsets::FRAME_PTS, self.pts);
        // Mark the frame as an I-picture; the encoders turn that into an IDR (`forced-idr`).
        if let Some(offset) = self.pict_type.filter(|_| keyframe) {
            write_i32(submit, offset, offsets::AV_PICTURE_TYPE_I);
        }

        let mut out = Vec::new();
        let mut rc = (api.avcodec_send_frame)(self.ctx, submit);
        if self.input == Input::Vaapi {
            // The encoder holds its own reference now; ours goes back to the surface pool.
            (api.av_frame_unref)(self.frame);
        }
        if rc == EAGAIN {
            // The encoder still holds the previous frame: take what it finished and retry once.
            self.drain(ff, &mut out)?;
            rc = (api.avcodec_send_frame)(self.ctx, submit);
        }
        check(rc, ff, "avcodec_send_frame")?;
        self.drain(ff, &mut out)?;
        self.pts += 1;
        Ok(out)
    }

    /// Collect every pending packet into `out`. Stops at "nothing ready" or a hard error.
    ///
    /// # Safety
    /// `self.ctx` and `self.pkt` must be live.
    unsafe fn drain(&mut self, ff: &Ffmpeg, out: &mut Vec<EncodedVideoFrame>) -> Result<()> {
        let api = &ff.api;
        for _ in 0..MAX_PACKETS_PER_FRAME {
            let rc = (api.avcodec_receive_packet)(self.ctx, self.pkt);
            if rc == EAGAIN {
                return Ok(());
            }
            if rc == AVERROR_EOF {
                // Encoders only report EOF after a flush was requested, which never happens on
                // a live stream: treat it as a failure rather than silently dropping frames.
                bail!("encoder unexpectedly flushed");
            }
            check(rc, ff, "avcodec_receive_packet")?;
            // SAFETY: a successfully received packet owns `size` readable bytes until unref.
            let data = unsafe {
                slice::from_raw_parts(
                    read_ptr(self.pkt, offsets::PACKET_DATA) as *const u8,
                    read_i32(self.pkt, offsets::PACKET_SIZE) as usize,
                )
            }
            .to_vec();
            let keyframe =
                read_i32(self.pkt, offsets::PACKET_FLAGS) & offsets::AV_PKT_FLAG_KEY != 0;
            (api.av_packet_unref)(self.pkt);
            out.push(EncodedVideoFrame { data, keyframe });
        }
        Ok(())
    }
}

impl Drop for Instance {
    fn drop(&mut self) {
        let api = &self.api;
        // SAFETY: the pointers are either null or owned by this instance, and this runs once.
        unsafe {
            if !self.pkt.is_null() {
                (api.av_packet_free)(&mut self.pkt);
            }
            if !self.frame.is_null() {
                (api.av_frame_free)(&mut self.frame);
            }
            if !self.sw_frame.is_null() {
                (api.av_frame_free)(&mut self.sw_frame);
            }
            // The encoder must close before the surface pool it encodes from disappears.
            (api.avcodec_free_context)(&mut self.ctx);
            if !self.hw_frames.is_null() {
                (api.av_buffer_unref)(&mut self.hw_frames);
            }
        }
    }
}

/// Give `frame` a refcounted buffer for one picture. The buffer is reused for every subsequent
/// frame: the encoders here consume a frame before `avcodec_receive_packet` returns.
///
/// # Safety
/// `frame` must be a fresh `av_frame_alloc` result.
unsafe fn alloc_frame(
    api: &FfmpegApi,
    ff: &Ffmpeg,
    frame: *mut c_void,
    width: usize,
    height: usize,
    fmt: c_int,
) -> Result<()> {
    use offsets::{FRAME_FORMAT, FRAME_HEIGHT, FRAME_WIDTH};
    if frame.is_null() {
        bail!("av_frame_alloc returned NULL");
    }
    write_i32(frame, FRAME_WIDTH, width as i32);
    write_i32(frame, FRAME_HEIGHT, height as i32);
    write_i32(frame, FRAME_FORMAT, fmt);
    check(
        (api.av_frame_get_buffer)(frame, 0),
        ff,
        "av_frame_get_buffer",
    )
}

/// Create the VA-API device and surface pool for an encoder, and attach the pool to the context.
/// Tries the default render node, then the two conventional ones.
///
/// # Safety
/// `ctx` must be a live `AVCodecContext` for a VA-API encoder that has not been opened yet.
unsafe fn create_vaapi_frames(
    ff: &Ffmpeg,
    ctx: *mut c_void,
    params: Params,
) -> Result<*mut c_void> {
    let api = &ff.api;
    let layout = ff
        .ctx_layout(ctx)
        .context("unsupported libavcodec ABI: refusing VA-API")?;
    let hw = ff
        .hwframes_layout()
        .context("unsupported libavutil ABI: refusing VA-API")?;
    // `AV_HWDEVICE_TYPE_NONE` means this libavutil was built without VA-API at all.
    if (api.av_hwdevice_find_type_by_name)(c"vaapi".as_ptr()) == 0 {
        bail!("this libavutil was built without VA-API support");
    }
    let vaapi = ff.pix_fmt(c"vaapi");
    let i420 = ff.pix_fmt(c"yuv420p");
    if vaapi < 0 || i420 < 0 {
        bail!("libavutil does not know the VA-API pixel formats");
    }

    let mut failures = Vec::new();
    for device in [
        None,
        Some(c"/dev/dri/renderD128"),
        Some(c"/dev/dri/renderD129"),
    ] {
        let mut dev: *mut c_void = ptr::null_mut();
        let created = (api.av_hwdevice_ctx_create)(
            &mut dev,
            (api.av_hwdevice_find_type_by_name)(c"vaapi".as_ptr()),
            device.map_or(ptr::null(), CStr::as_ptr),
            ptr::null_mut(),
            0,
        );
        if created < 0 {
            let which = match device {
                None => "default device".to_string(),
                Some(d) => d.to_string_lossy().into_owned(),
            };
            failures.push(format!("{which}: {}", ff.err_text(created)));
            continue;
        }
        let mut frames = (api.av_hwframe_ctx_alloc)(dev);
        // The frames context keeps its own reference to the device.
        (api.av_buffer_unref)(&mut dev);
        if frames.is_null() {
            failures.push("av_hwframe_ctx_alloc failed".into());
            continue;
        }
        let cfg = read_ptr(frames, offsets::AV_BUFFER_REF_DATA);
        write_i32(cfg, hw.format, vaapi);
        write_i32(cfg, hw.sw_format, i420);
        write_i32(cfg, hw.width, params.width as i32);
        write_i32(cfg, hw.height, params.height as i32);
        write_i32(cfg, hw.initial_pool_size, HW_SURFACE_POOL);
        let inited = (api.av_hwframe_ctx_init)(frames);
        if inited < 0 {
            failures.push(format!("VA-API surface pool: {}", ff.err_text(inited)));
            (api.av_buffer_unref)(&mut frames);
            continue;
        }
        let attached = (api.av_buffer_ref)(frames);
        if attached.is_null() {
            (api.av_buffer_unref)(&mut frames);
            bail!("av_buffer_ref failed for the VA-API surface pool");
        }
        write_ptr(ctx, layout.hw_frames_ctx, attached);
        return Ok(frames);
    }
    bail!("no usable VA-API encode device ({})", failures.join("; "))
}

/// One whole-frame H.264 encoder on the runtime-loaded FFmpeg. `instance` is declared before
/// `ff` so the encoder context is always released before the libraries are unloaded.
pub(crate) struct FfmpegEncoder {
    instance: Option<Instance>,
    ff: Ffmpeg,
    kind: EncoderKind,
    params: Params,
    /// Capture pixel format the open instance was configured for.
    format: PixelFormat,
    /// Test hook: feed a software encoder through the direct-BGR path NVENC uses.
    direct_bgr_for_software: bool,
}

impl FfmpegEncoder {
    /// Try to open `kind`. On success the encoder takes the FFmpeg handle out of `slot`; on
    /// failure the handle stays there so the caller can try the next encoder.
    pub(crate) fn try_open(
        slot: &mut Option<Ffmpeg>,
        kind: EncoderKind,
        width: u16,
        height: u16,
        format: PixelFormat,
        quality: u8,
        fps: u16,
    ) -> Result<Self> {
        Self::open_with(slot, kind, width, height, format, quality, fps)
    }

    /// A software encoder on the direct-BGR input path, so tests can exercise the path NVENC
    /// uses on hosts without a GPU.
    #[cfg(test)]
    fn open_testing_direct_bgr(
        slot: &mut Option<Ffmpeg>,
        kind: EncoderKind,
        width: u16,
        height: u16,
        format: PixelFormat,
        quality: u8,
        fps: u16,
    ) -> Result<Self> {
        let mut encoder = Self::open_with(slot, kind, width, height, format, quality, fps)?;
        encoder.direct_bgr_for_software = true;
        encoder.reopen()?;
        Ok(encoder)
    }

    fn open_with(
        slot: &mut Option<Ffmpeg>,
        kind: EncoderKind,
        width: u16,
        height: u16,
        format: PixelFormat,
        quality: u8,
        fps: u16,
    ) -> Result<Self> {
        let ff = slot.as_ref().expect("caller provides a loaded FFmpeg");
        let params = Params::new(width, height, quality, fps)?;
        let instance = Instance::open_with(ff, kind, params, format, false)?;
        Ok(Self {
            instance: Some(instance),
            ff: slot.take().expect("present a moment ago"),
            kind,
            params,
            format,
            direct_bgr_for_software: false,
        })
    }

    /// Close the encoder and hand the FFmpeg handle back (`--probe` tries several encoders).
    pub(crate) fn into_ffmpeg(mut self) -> Ffmpeg {
        self.close();
        self.ff
    }

    pub(crate) fn name(&self) -> &'static str {
        self.kind.name()
    }

    pub(crate) fn hardware(&self) -> bool {
        self.kind.hardware()
    }

    pub(crate) fn dimensions(&self) -> (u16, u16) {
        (self.params.width as u16, self.params.height as u16)
    }

    /// Encode one captured frame into zero or more access units.
    pub(crate) fn encode(
        &mut self,
        pixels: &[u8],
        stride: usize,
        format: PixelFormat,
        keyframe: bool,
    ) -> Result<Vec<EncodedVideoFrame>> {
        // An encoder cannot switch pixel format, and a keyframe cannot be marked on an
        // unverified AVFrame layout. Both are served by a fresh instance, whose first packet is
        // always an IDR.
        let reopened = if self.instance.is_none()
            || format != self.format
            || (keyframe
                && self
                    .instance
                    .as_ref()
                    .is_some_and(|i| i.pict_type.is_none()))
        {
            self.format = format;
            self.reopen()?;
            true
        } else {
            false
        };
        let instance = self.instance.as_mut().expect("reopened above");
        // SAFETY: `pixels` is length-checked against the instance geometry inside.
        unsafe {
            instance.encode(
                &self.ff,
                self.params,
                pixels,
                stride,
                format,
                keyframe && !reopened,
            )
        }
    }

    /// Apply a live quality/FPS change. The encoder is rebuilt, so the next frame is an IDR.
    pub(crate) fn set_quality(&mut self, quality: u8, fps: u16) -> Result<()> {
        let params = Params::new(
            self.params.width as u16,
            self.params.height as u16,
            quality,
            fps,
        )?;
        if params == self.params {
            return Ok(());
        }
        self.params = params;
        self.reopen()
    }

    fn reopen(&mut self) -> Result<()> {
        // Release the old instance first: NVENC session slots are scarce on GeForce cards.
        self.close();
        let instance = Instance::open_with(
            &self.ff,
            self.kind,
            self.params,
            self.format,
            self.direct_bgr_for_software,
        )?;
        self.instance = Some(instance);
        Ok(())
    }

    fn close(&mut self) {
        self.instance = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fdp_protocol::codec::H264Decoder;

    /// Desktop-like BGRX test frame: a dark gradient with bright text lines and a window that
    /// moves with `phase`, so consecutive frames differ the way real screen content does.
    fn pattern(width: usize, height: usize, phase: usize) -> Vec<u8> {
        let mut px = vec![0u8; width * height * 4];
        for y in 0..height {
            for x in 0..width {
                let o = (y * width + x) * 4;
                let base = (24 + x * 40 / width) as u8;
                // Text line every 18 rows: 2 px tall, dashes 7 of 11 px wide.
                let glyph = y % 18 < 2 && x % 11 < 7;
                px[o..o + 3].copy_from_slice(&[base, base + 2, if glyph { 235 } else { base + 6 }]);
            }
        }
        let (bx, by) = (phase * 11 % (width / 2), phase * 7 % (height / 2));
        for y in by..(by + height / 4).min(height) {
            for x in bx..(bx + width / 4).min(width) {
                let o = (y * width + x) * 4;
                px[o..o + 3].copy_from_slice(&[40, 120, 200]);
            }
        }
        px
    }

    /// Destination planes for a conversion test.
    fn planes<'a>(
        y: &'a mut [u8],
        y_stride: usize,
        u: &'a mut [u8],
        u_stride: usize,
        v: &'a mut [u8],
        v_stride: usize,
    ) -> I420Planes<'a> {
        I420Planes {
            y,
            y_stride,
            u,
            u_stride,
            v,
            v_stride,
        }
    }

    /// Pure-Rust colour conversion, independent of FFmpeg: known colours map to their BT.601
    /// limited-range values.
    #[test]
    fn i420_conversion_matches_bt601_reference() {
        let (w, h) = (4usize, 2usize);
        let mut src = vec![0u8; w * h * 4];
        for y in 0..h {
            for x in 0..w {
                let o = (y * w + x) * 4;
                // Left half pure blue (BGR), right half white.
                let bgr = if x < w / 2 {
                    [255, 0, 0]
                } else {
                    [255, 255, 255]
                };
                src[o..o + 3].copy_from_slice(&bgr);
            }
        }
        let (mut y, mut u, mut v) = (vec![0u8; w * h], vec![0u8; 2], vec![0u8; 2]);
        bgra_to_i420(
            &src,
            w * 4,
            false,
            w,
            h,
            planes(&mut y, w, &mut u, 2, &mut v, 2),
        )
        .unwrap();
        assert_eq!((y[0], u[0], v[0]), (41, 240, 110), "pure blue");
        assert_eq!((y[2], u[1], v[1]), (235, 128, 128), "white");
    }

    /// RGBA input must be read with swapped channels; a stride wider than the image honoured.
    #[test]
    fn i420_conversion_handles_rgba_and_padded_stride() {
        let (w, h, stride) = (4usize, 2usize, 6 * 4);
        let mut src = vec![0u8; stride * h];
        for y in 0..h {
            for x in 0..w {
                let o = y * stride + x * 4;
                src[o..o + 3].copy_from_slice(&[0, 0, 255]); // RGB: pure blue
            }
        }
        let (mut y, mut u, mut v) = (vec![0u8; w * h], vec![0u8; 2], vec![0u8; 2]);
        bgra_to_i420(
            &src,
            stride,
            true,
            w,
            h,
            planes(&mut y, w, &mut u, 2, &mut v, 2),
        )
        .unwrap();
        assert_eq!((y[0], u[0], v[0]), (41, 240, 110));
    }

    #[test]
    fn i420_conversion_rejects_short_buffers_and_odd_sizes() {
        let src = vec![0u8; 4 * 4 * 4];
        let (mut y, mut u, mut v) = (vec![0u8; 16], vec![0u8; 4], vec![0u8; 4]);
        assert!(bgra_to_i420(
            &src[..8],
            16,
            false,
            4,
            4,
            planes(&mut y, 4, &mut u, 2, &mut v, 2)
        )
        .is_err());
        assert!(bgra_to_i420(
            &src,
            16,
            false,
            3,
            4,
            planes(&mut y, 4, &mut u, 2, &mut v, 2)
        )
        .is_err());
    }

    /// Encode 12 frames through `enc`, decode every packet with the client's OpenH264 decoder,
    /// and return the worst picture's PSNR against its source. A keyframe is requested on
    /// frame 8; it must come back flagged as one.
    fn round_trip_through_openh264(enc: &mut FfmpegEncoder) -> f64 {
        let (w, h) = (320usize, 192usize);
        let mut decoder = H264Decoder::new();
        let mut sources: std::collections::VecDeque<Vec<u8>> = Default::default();
        let (mut decoded, mut worst_psnr) = (0usize, f64::MAX);
        let mut forced_keyframe_seen = false;
        for i in 0..12usize {
            let frame = pattern(w, h, i);
            sources.push_back(frame.clone());
            for packet in enc
                .encode(&frame, w * 4, PixelFormat::Bgrx8888, i == 8)
                .unwrap()
            {
                if i == 8 && packet.keyframe {
                    forced_keyframe_seen = true;
                }
                let Ok(Some((dw, dh, rgba))) = decoder.decode(&packet.data) else {
                    continue;
                };
                assert_eq!((usize::from(dw), usize::from(dh)), (w, h));
                let Some(source) = sources.pop_front() else {
                    panic!("decoded more pictures than were encoded");
                };
                let (mut squared_error, mut samples) = (0u64, 0usize);
                for (px, s) in rgba
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .zip(source.as_chunks::<4>().0)
                {
                    // Source is BGRX, decoded is RGBA.
                    for (a, b) in [(px[0], s[2]), (px[1], s[1]), (px[2], s[0])] {
                        squared_error += (i32::from(a) - i32::from(b)).unsigned_abs().pow(2) as u64;
                    }
                    samples += 3;
                }
                let mse = squared_error as f64 / samples as f64;
                let psnr = 10.0 * (255.0 * 255.0 / mse.max(1e-9)).log10();
                worst_psnr = worst_psnr.min(psnr);
                decoded += 1;
            }
        }
        assert!(decoded >= 11, "only {decoded} pictures decoded");
        assert!(forced_keyframe_seen, "requested keyframe was not emitted");
        worst_psnr
    }

    /// Through the real libavcodec: an x264 stream must decode with the client's OpenH264
    /// decoder into pictures that match the source, and a requested keyframe must arrive as an
    /// IDR. Skipped silently on hosts without FFmpeg + libx264 (the loader has its own test).
    #[test]
    fn libx264_stream_decodes_with_openh264() {
        let Ok(ff) = Ffmpeg::load() else {
            return;
        };
        let mut slot = Some(ff);
        let Ok(mut enc) = FfmpegEncoder::try_open(
            &mut slot,
            EncoderKind::Libx264,
            320,
            192,
            PixelFormat::Bgrx8888,
            82,
            60,
        ) else {
            return;
        };
        let worst_psnr = round_trip_through_openh264(&mut enc);
        assert!(
            worst_psnr >= 26.0,
            "pictures deviate too much from the source (worst PSNR {worst_psnr:.1} dB)"
        );
    }

    /// The direct-BGR input path NVENC is fed through (no CPU colour conversion): rows, strides
    /// and reuse of the frame buffer between encodes must all survive a real encoder. x264 also
    /// accepts BGR0, so it stands in for the GPU on hosts without one.
    #[test]
    fn direct_bgr_input_path_encodes_correct_frames() {
        let Ok(ff) = Ffmpeg::load() else {
            return;
        };
        let mut slot = Some(ff);
        let Ok(mut enc) = FfmpegEncoder::open_testing_direct_bgr(
            &mut slot,
            EncoderKind::Libx264,
            320,
            192,
            PixelFormat::Bgrx8888,
            82,
            60,
        ) else {
            return;
        };
        let worst_psnr = round_trip_through_openh264(&mut enc);
        assert!(
            worst_psnr >= 26.0,
            "direct-BGR pictures deviate too much (worst PSNR {worst_psnr:.1} dB)"
        );
    }

    /// Without a hardware device the hardware encoders must fail cleanly; with one present they
    /// must produce a keyframe. Both outcomes are accepted, so the test is meaningful on any host.
    #[test]
    fn hardware_encoders_open_or_fail_cleanly() {
        let Ok(ff) = Ffmpeg::load() else {
            return;
        };
        let mut slot = Some(ff);
        for kind in [EncoderKind::Nvenc, EncoderKind::Vaapi] {
            if let Ok(mut enc) =
                FfmpegEncoder::try_open(&mut slot, kind, 320, 192, PixelFormat::Bgrx8888, 82, 60)
            {
                let frame = pattern(320, 192, 0);
                let packets = enc
                    .encode(&frame, 320 * 4, PixelFormat::Bgrx8888, false)
                    .expect("hardware encode of the first frame");
                assert!(!packets.is_empty() && packets[0].keyframe);
                return;
            }
            assert!(slot.is_some(), "a failed open must leave the handle behind");
        }
    }
}
