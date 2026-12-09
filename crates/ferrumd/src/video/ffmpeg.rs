//! Runtime-loaded FFmpeg (`libavcodec` + `libavutil`).
//!
//! `ferrumd` never links FFmpeg at build time. The shared libraries are `dlopen`ed when the host
//! has them, exactly like PipeWire, so the same single binary keeps working on hosts without
//! them. This is what makes the hardware H.264 encoders available — `h264_nvenc` (NVIDIA) and
//! `h264_vaapi` (Intel/AMD) — plus `libx264`, the encoder family RustDesk and CrossDesk rely on
//! for high-refresh 4K streaming.
//!
//! ## ABI strategy
//! FFmpeg does not keep struct layouts stable across major versions, so this module touches only
//! fields whose offsets were verified by compiling `offsetof` against the released headers of
//! 4.4, 5.1, 6.1, 7.1 and 8.0 (libavcodec 58..=62 / libavutil 56..=60):
//!
//! * `AVFrame.data/linesize/width/height/format/pts` and `AVPacket.data/size/flags` are identical
//!   in every one of those versions.
//! * Everything configurable on `AVCodecContext` goes through its AVOptions (`video_size`,
//!   `pixel_format`, `time_base`, `g`, ...), which exist under the same names in all versions.
//! * The few fields without an option (`framerate`, `hw_frames_ctx`, and the geometry of an
//!   `AVHWFramesContext`) are looked up per major in a table, and the table is only trusted after
//!   checking it against the offsets AVOptions report at runtime ([`Ffmpeg::ctx_layout`]). An
//!   unknown or mismatched library is refused rather than guessed at.
//! * Pixel formats are resolved by name, because their numeric values differ between versions.

use std::ffi::CStr;
use std::os::raw::{c_char, c_int, c_uint, c_void};
use std::ptr;

use anyhow::{bail, Context as _, Result};

/// `AV_LOG_ERROR`: encoder failures stay visible, FFmpeg's informational chatter does not.
const AV_LOG_ERROR: c_int = 16;
/// `AVERROR_EOF` (`FFERRTAG('E','O','F',' ')`), returned by a drained encoder.
pub(crate) const AVERROR_EOF: c_int = -541_478_725;

/// Field offsets that are identical in every supported version.
pub(crate) mod offsets {
    use std::os::raw::c_int;

    /// `AVFrame.data[8]` (`uint8_t *`), followed by `linesize[8]` (`int`).
    pub(crate) const FRAME_DATA: usize = 0;
    pub(crate) const FRAME_LINESIZE: usize = 64;
    pub(crate) const FRAME_WIDTH: usize = 104;
    pub(crate) const FRAME_HEIGHT: usize = 108;
    pub(crate) const FRAME_FORMAT: usize = 116;
    pub(crate) const FRAME_PTS: usize = 136;
    /// `AVCodecContext.priv_data` — the codec's private options object.
    pub(crate) const CTX_PRIV_DATA: usize = 32;
    pub(crate) const PACKET_DATA: usize = 24;
    pub(crate) const PACKET_SIZE: usize = 32;
    pub(crate) const PACKET_FLAGS: usize = 40;
    pub(crate) const AV_PKT_FLAG_KEY: c_int = 0x0001;
    pub(crate) const AV_PICTURE_TYPE_I: i32 = 1;
    /// `AVBufferRef.data` — the pointer to the refcounted object.
    pub(crate) const AV_BUFFER_REF_DATA: usize = 8;
    /// `AVCodec.pix_fmts` — `const enum AVPixelFormat *`, terminated by `AV_PIX_FMT_NONE`.
    pub(crate) const AV_CODEC_PIX_FMTS: usize = 40;
    /// `AVOption.offset` — byte offset of the option's field inside its object.
    pub(crate) const AV_OPTION_NAME: usize = 0;
    pub(crate) const AV_OPTION_OFFSET: usize = 16;
    pub(crate) const AV_PIX_FMT_NONE: c_int = -1;
}

/// `AVRational`, passed by value in one register on every ABI we ship.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub(crate) struct AVRational {
    pub num: c_int,
    pub den: c_int,
}

/// Read an `i32` field of an FFmpeg object at a verified offset.
///
/// # Safety
/// `base` must point to a live FFmpeg object at least `offset + 4` bytes long.
#[inline]
pub(crate) unsafe fn read_i32(base: *mut c_void, offset: usize) -> i32 {
    (base as *const u8)
        .add(offset)
        .cast::<i32>()
        .read_unaligned()
}

/// Write an `i32` field of an FFmpeg object at a verified offset.
///
/// # Safety
/// `base` must point to a live FFmpeg object at least `offset + 4` bytes long.
#[inline]
pub(crate) unsafe fn write_i32(base: *mut c_void, offset: usize, value: i32) {
    (base as *mut u8)
        .add(offset)
        .cast::<i32>()
        .write_unaligned(value);
}

/// Write an `i64` field of an FFmpeg object at a verified offset.
///
/// # Safety
/// `base` must point to a live FFmpeg object at least `offset + 8` bytes long.
#[inline]
pub(crate) unsafe fn write_i64(base: *mut c_void, offset: usize, value: i64) {
    (base as *mut u8)
        .add(offset)
        .cast::<i64>()
        .write_unaligned(value);
}

/// Read a pointer field of an FFmpeg object at a verified offset.
///
/// # Safety
/// `base` must point to a live FFmpeg object at least `offset + 8` bytes long.
#[inline]
pub(crate) unsafe fn read_ptr(base: *mut c_void, offset: usize) -> *mut c_void {
    (base as *const u8)
        .add(offset)
        .cast::<*mut c_void>()
        .read_unaligned()
}

/// Write a pointer field of an FFmpeg object at a verified offset.
///
/// # Safety
/// `base` must point to a live FFmpeg object at least `offset + 8` bytes long.
#[inline]
pub(crate) unsafe fn write_ptr(base: *mut c_void, offset: usize, value: *mut c_void) {
    (base as *mut u8)
        .add(offset)
        .cast::<*mut c_void>()
        .write_unaligned(value);
}

/// Layout of the `AVCodecContext` fields that have no AVOption, for one libavcodec major.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CtxLayout {
    /// `AVRational framerate` — drives NVENC's bits-per-frame budget and VUI timing.
    pub framerate: usize,
    /// `AVBufferRef *hw_frames_ctx` — the surface pool a VA-API encoder encodes from.
    pub hw_frames_ctx: usize,
}

/// Layout of the `AVHWFramesContext` fields that have no AVOption, for one libavutil major.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HwFramesLayout {
    pub format: usize,
    pub sw_format: usize,
    pub width: usize,
    pub height: usize,
    pub initial_pool_size: usize,
}

/// Verified `AVCodecContext` layout per libavcodec major: the unoptioned fields, plus the
/// offsets of four option-backed fields that identify the layout.
struct CtxLayoutEntry {
    major: u32,
    time_base: usize,
    gop_size: usize,
    max_b_frames: usize,
    thread_count: usize,
    layout: CtxLayout,
}

const CTX_LAYOUTS: [CtxLayoutEntry; 5] = [
    CtxLayoutEntry {
        major: 62,
        time_base: 84,
        gop_size: 332,
        max_b_frames: 200,
        thread_count: 656,
        layout: CtxLayout {
            framerate: 100,
            hw_frames_ctx: 552,
        },
    },
    CtxLayoutEntry {
        major: 61,
        time_base: 84,
        gop_size: 332,
        max_b_frames: 200,
        thread_count: 656,
        layout: CtxLayout {
            framerate: 100,
            hw_frames_ctx: 552,
        },
    },
    CtxLayoutEntry {
        major: 60,
        time_base: 100,
        gop_size: 132,
        max_b_frames: 160,
        thread_count: 636,
        layout: CtxLayout {
            framerate: 704,
            hw_frames_ctx: 840,
        },
    },
    CtxLayoutEntry {
        major: 59,
        time_base: 100,
        gop_size: 132,
        max_b_frames: 160,
        thread_count: 636,
        layout: CtxLayout {
            framerate: 712,
            hw_frames_ctx: 848,
        },
    },
    CtxLayoutEntry {
        major: 58,
        time_base: 100,
        gop_size: 132,
        max_b_frames: 160,
        thread_count: 784,
        layout: CtxLayout {
            framerate: 872,
            hw_frames_ctx: 1008,
        },
    },
];

/// Offset of `AVFrame.pict_type` per libavutil major (`key_frame` was removed in libavutil 60,
/// shifting everything below it by four bytes).
fn frame_pict_type_offset(avutil_major: u32) -> Option<usize> {
    match avutil_major {
        56..=59 => Some(124),
        60 => Some(120),
        _ => None,
    }
}

fn hwframes_layout(avutil_major: u32) -> Option<HwFramesLayout> {
    match avutil_major {
        56..=58 => Some(HwFramesLayout {
            format: 68,
            sw_format: 72,
            width: 76,
            height: 80,
            initial_pool_size: 64,
        }),
        59..=60 => Some(HwFramesLayout {
            format: 60,
            sw_format: 64,
            width: 68,
            height: 72,
            initial_pool_size: 56,
        }),
        _ => None,
    }
}

/// Matched (libavcodec, libavutil) sonames to try, newest first.
const SONAMES: [(&str, &str, u32, u32); 5] = [
    ("libavcodec.so.62", "libavutil.so.60", 62, 60),
    ("libavcodec.so.61", "libavutil.so.59", 61, 59),
    ("libavcodec.so.60", "libavutil.so.58", 60, 58),
    ("libavcodec.so.59", "libavutil.so.57", 59, 57),
    ("libavcodec.so.58", "libavutil.so.56", 58, 56),
];

type FnVersion = unsafe extern "C" fn() -> c_uint;
type FnSetLogLevel = unsafe extern "C" fn(c_int);
type FnStrerror = unsafe extern "C" fn(c_int, *mut c_char, usize) -> c_int;
type FnGetPixFmt = unsafe extern "C" fn(*const c_char) -> c_int;
type FnOptNext = unsafe extern "C" fn(*mut c_void, *const c_void) -> *const c_void;
type FnOptSet = unsafe extern "C" fn(*mut c_void, *const c_char, *const c_char, c_int) -> c_int;
type FnOptSetInt = unsafe extern "C" fn(*mut c_void, *const c_char, i64, c_int) -> c_int;
type FnOptSetQ = unsafe extern "C" fn(*mut c_void, *const c_char, AVRational, c_int) -> c_int;
type FnFrameAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnFrameFree = unsafe extern "C" fn(*mut *mut c_void);
type FnFrameGetBuffer = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type FnFrameUnref = unsafe extern "C" fn(*mut c_void);
type FnBufferRef = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnBufferUnref = unsafe extern "C" fn(*mut *mut c_void);
type FnHwdeviceCtxCreate =
    unsafe extern "C" fn(*mut *mut c_void, c_int, *const c_char, *mut c_void, c_int) -> c_int;
type FnHwdeviceFindType = unsafe extern "C" fn(*const c_char) -> c_int;
type FnHwframeCtxAlloc = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnHwframeCtxInit = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnHwframeGetBuffer = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int;
type FnHwframeTransferData = unsafe extern "C" fn(*mut c_void, *mut c_void, c_int) -> c_int;
type FnFindEncoderByName = unsafe extern "C" fn(*const c_char) -> *const c_void;
type FnAllocContext3 = unsafe extern "C" fn(*const c_void) -> *mut c_void;
type FnFreeContext = unsafe extern "C" fn(*mut *mut c_void);
type FnOpen2 = unsafe extern "C" fn(*mut c_void, *const c_void, *mut *mut c_void) -> c_int;
type FnSendFrame = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type FnReceivePacket = unsafe extern "C" fn(*mut c_void, *mut c_void) -> c_int;
type FnPacketAlloc = unsafe extern "C" fn() -> *mut c_void;
type FnPacketFree = unsafe extern "C" fn(*mut *mut c_void);
type FnPacketUnref = unsafe extern "C" fn(*mut c_void);

/// Loaded FFmpeg function table. Safe to call only while the enclosing [`Ffmpeg`] is alive.
#[derive(Clone, Copy)]
pub(crate) struct FfmpegApi {
    pub(crate) av_strerror: FnStrerror,
    pub(crate) av_get_pix_fmt: FnGetPixFmt,
    pub(crate) av_opt_next: FnOptNext,
    pub(crate) av_opt_set: FnOptSet,
    pub(crate) av_opt_set_int: FnOptSetInt,
    pub(crate) av_opt_set_q: FnOptSetQ,
    pub(crate) av_frame_alloc: FnFrameAlloc,
    pub(crate) av_frame_free: FnFrameFree,
    pub(crate) av_frame_get_buffer: FnFrameGetBuffer,
    pub(crate) av_frame_unref: FnFrameUnref,
    pub(crate) av_buffer_ref: FnBufferRef,
    pub(crate) av_buffer_unref: FnBufferUnref,
    pub(crate) av_hwdevice_ctx_create: FnHwdeviceCtxCreate,
    pub(crate) av_hwdevice_find_type_by_name: FnHwdeviceFindType,
    pub(crate) av_hwframe_ctx_alloc: FnHwframeCtxAlloc,
    pub(crate) av_hwframe_ctx_init: FnHwframeCtxInit,
    pub(crate) av_hwframe_get_buffer: FnHwframeGetBuffer,
    pub(crate) av_hwframe_transfer_data: FnHwframeTransferData,
    pub(crate) avcodec_find_encoder_by_name: FnFindEncoderByName,
    pub(crate) avcodec_alloc_context3: FnAllocContext3,
    pub(crate) avcodec_free_context: FnFreeContext,
    pub(crate) avcodec_open2: FnOpen2,
    pub(crate) avcodec_send_frame: FnSendFrame,
    pub(crate) avcodec_receive_packet: FnReceivePacket,
    pub(crate) av_packet_alloc: FnPacketAlloc,
    pub(crate) av_packet_free: FnPacketFree,
    pub(crate) av_packet_unref: FnPacketUnref,
}

/// A loaded FFmpeg (libavcodec + libavutil of a matching major pair).
pub(crate) struct Ffmpeg {
    pub(crate) api: FfmpegApi,
    pub(crate) avcodec_major: u32,
    avutil_major: u32,
    /// Kept alive for as long as this handle lives. Declared last so it is dropped after
    /// `api`; encoders built from this handle own it and release their contexts first.
    _libs: Vec<libloading::Library>,
}

// `Library` is `Send`, and nothing here is shared between threads while an encoder runs.
unsafe impl Send for Ffmpeg {}

macro_rules! sym {
    ($lib:expr, $name:literal, $ty:ty) => {{
        // SAFETY: the symbol is looked up by its exact C name and only dereferenced while the
        // enclosing `Ffmpeg` owns the library.
        let symbol: libloading::Symbol<$ty> = unsafe { $lib.get(concat!($name, "\0").as_bytes()) }
            .with_context(|| format!("missing FFmpeg symbol {}", $name))?;
        *symbol
    }};
}

impl Ffmpeg {
    /// Load the newest installed FFmpeg whose ABI passes the self-check, or explain why none is
    /// usable. The explanation is meant for the diagnostics drawer, not just the log.
    pub(crate) fn load() -> Result<Self> {
        let mut reasons = Vec::new();
        for (avcodec, avutil, codec_major, util_major) in SONAMES {
            match Self::load_pair(avcodec, avutil, codec_major, util_major) {
                Ok(ff) => return Ok(ff),
                Err(reason) => reasons.push(reason),
            }
        }
        let reasons: Vec<String> = reasons.iter().map(|r| format!("{r:#}")).collect();
        bail!(
            "no usable FFmpeg runtime library found ({})",
            reasons.join("; ")
        )
    }

    fn load_pair(avcodec: &str, avutil: &str, codec_major: u32, util_major: u32) -> Result<Self> {
        let codec_lib = unsafe { libloading::Library::new(avcodec) }
            .with_context(|| format!("{avcodec} not loadable"))?;
        let util_lib = unsafe { libloading::Library::new(avutil) }
            .with_context(|| format!("{avutil} not loadable"))?;

        // Version macros identify the ABI independently of distro soname quirks.
        let codec_version: FnVersion = unsafe { *codec_lib.get(b"avcodec_version\0")? };
        let util_version: FnVersion = unsafe { *util_lib.get(b"avutil_version\0")? };
        let found_codec = unsafe { codec_version() >> 16 } & 0xff;
        let found_util = unsafe { util_version() >> 16 } & 0xff;
        if (found_codec, found_util) != (codec_major, util_major) {
            bail!(
                "{avcodec}/{avutil} report majors {found_codec}/{found_util}, expected \
                 {codec_major}/{util_major}"
            );
        }

        let set_log_level: FnSetLogLevel = unsafe { *util_lib.get(b"av_log_set_level\0")? };
        unsafe { set_log_level(AV_LOG_ERROR) };

        let api = FfmpegApi {
            av_strerror: sym!(util_lib, "av_strerror", FnStrerror),
            av_get_pix_fmt: sym!(util_lib, "av_get_pix_fmt", FnGetPixFmt),
            av_opt_next: sym!(util_lib, "av_opt_next", FnOptNext),
            av_opt_set: sym!(util_lib, "av_opt_set", FnOptSet),
            av_opt_set_int: sym!(util_lib, "av_opt_set_int", FnOptSetInt),
            av_opt_set_q: sym!(util_lib, "av_opt_set_q", FnOptSetQ),
            av_frame_alloc: sym!(util_lib, "av_frame_alloc", FnFrameAlloc),
            av_frame_free: sym!(util_lib, "av_frame_free", FnFrameFree),
            av_frame_get_buffer: sym!(util_lib, "av_frame_get_buffer", FnFrameGetBuffer),
            av_frame_unref: sym!(util_lib, "av_frame_unref", FnFrameUnref),
            av_buffer_ref: sym!(util_lib, "av_buffer_ref", FnBufferRef),
            av_buffer_unref: sym!(util_lib, "av_buffer_unref", FnBufferUnref),
            av_hwdevice_ctx_create: sym!(util_lib, "av_hwdevice_ctx_create", FnHwdeviceCtxCreate),
            av_hwdevice_find_type_by_name: sym!(
                util_lib,
                "av_hwdevice_find_type_by_name",
                FnHwdeviceFindType
            ),
            av_hwframe_ctx_alloc: sym!(util_lib, "av_hwframe_ctx_alloc", FnHwframeCtxAlloc),
            av_hwframe_ctx_init: sym!(util_lib, "av_hwframe_ctx_init", FnHwframeCtxInit),
            av_hwframe_get_buffer: sym!(util_lib, "av_hwframe_get_buffer", FnHwframeGetBuffer),
            av_hwframe_transfer_data: sym!(
                util_lib,
                "av_hwframe_transfer_data",
                FnHwframeTransferData
            ),
            avcodec_find_encoder_by_name: sym!(
                codec_lib,
                "avcodec_find_encoder_by_name",
                FnFindEncoderByName
            ),
            avcodec_alloc_context3: sym!(codec_lib, "avcodec_alloc_context3", FnAllocContext3),
            avcodec_free_context: sym!(codec_lib, "avcodec_free_context", FnFreeContext),
            avcodec_open2: sym!(codec_lib, "avcodec_open2", FnOpen2),
            avcodec_send_frame: sym!(codec_lib, "avcodec_send_frame", FnSendFrame),
            avcodec_receive_packet: sym!(codec_lib, "avcodec_receive_packet", FnReceivePacket),
            av_packet_alloc: sym!(codec_lib, "av_packet_alloc", FnPacketAlloc),
            av_packet_free: sym!(codec_lib, "av_packet_free", FnPacketFree),
            av_packet_unref: sym!(codec_lib, "av_packet_unref", FnPacketUnref),
        };

        Ok(Self {
            api,
            avcodec_major: codec_major,
            avutil_major: util_major,
            _libs: vec![util_lib, codec_lib],
        })
    }

    /// Human-readable description of an FFmpeg error code.
    pub(crate) fn err_text(&self, code: c_int) -> String {
        if code == AVERROR_EOF {
            return "encoder flushed (AVERROR_EOF)".into();
        }
        let mut buf = [0 as c_char; 128];
        // SAFETY: `av_strerror` writes at most the buffer length and NUL-terminates on success.
        let rc = unsafe { (self.api.av_strerror)(code, buf.as_mut_ptr(), buf.len()) };
        if rc >= 0 {
            // SAFETY: `av_strerror` NUL-terminates on success.
            let text = unsafe { CStr::from_ptr(buf.as_ptr()) }
                .to_string_lossy()
                .into_owned();
            if !text.is_empty() {
                return text;
            }
        }
        format!("FFmpeg error {code}")
    }

    /// Resolve a pixel format by name (`AV_PIX_FMT_NONE` when unknown).
    pub(crate) fn pix_fmt(&self, name: &CStr) -> c_int {
        // SAFETY: `name` is a valid C string that outlives the call.
        unsafe { (self.api.av_get_pix_fmt)(name.as_ptr()) }
    }

    /// Offset of a named AVOption's field inside `obj`, or `None` when the option is absent.
    ///
    /// # Safety
    /// `obj` must point to a live FFmpeg object whose first member is its `AVClass`.
    pub(crate) unsafe fn option_offset(&self, obj: *mut c_void, name: &CStr) -> Option<usize> {
        use offsets::{AV_OPTION_NAME, AV_OPTION_OFFSET};
        let mut prev: *const c_void = ptr::null();
        loop {
            // SAFETY: `av_opt_next` is iterated exactly as documented (NULL starts the walk,
            // the previous return value continues it) on a live object.
            let opt = unsafe { (self.api.av_opt_next)(obj, prev) };
            if opt.is_null() {
                return None;
            }
            // SAFETY: `opt` is a live `AVOption` owned by the library; `name` is a C string.
            let (opt_name, offset) = unsafe {
                (
                    CStr::from_ptr(read_ptr(opt as *mut c_void, AV_OPTION_NAME) as *const c_char),
                    read_i32(opt as *mut c_void, AV_OPTION_OFFSET),
                )
            };
            if opt_name == name {
                return (offset >= 0).then_some(offset as usize);
            }
            prev = opt;
        }
    }

    /// Layout of the unoptioned `AVCodecContext` fields, verified against the option offsets the
    /// loaded library reports for `ctx`. `None` means "unknown ABI": callers must not touch any
    /// field that has no AVOption.
    ///
    /// # Safety
    /// `ctx` must be a live `AVCodecContext`.
    pub(crate) unsafe fn ctx_layout(&self, ctx: *mut c_void) -> Option<CtxLayout> {
        let entry = CTX_LAYOUTS.iter().find(|e| e.major == self.avcodec_major)?;
        let checks = [
            (c"time_base", entry.time_base),
            (c"g", entry.gop_size),
            (c"bf", entry.max_b_frames),
            (c"threads", entry.thread_count),
        ];
        let matched = checks
            .iter()
            .all(|(name, expected)| self.option_offset(ctx, name) == Some(*expected));
        matched.then_some(entry.layout)
    }

    /// Offset of `AVFrame.pict_type` when the loaded libavutil's layout is known.
    pub(crate) fn frame_pict_type_offset(&self) -> Option<usize> {
        frame_pict_type_offset(self.avutil_major)
    }

    /// Layout of the unoptioned `AVHWFramesContext` fields for the loaded libavutil.
    pub(crate) fn hwframes_layout(&self) -> Option<HwFramesLayout> {
        hwframes_layout(self.avutil_major)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The per-major tables must stay keyed by the majors they claim, in descending order.
    #[test]
    fn layout_tables_are_complete_and_ordered() {
        for pair in CTX_LAYOUTS.windows(2) {
            assert!(pair[0].major > pair[1].major);
        }
        let majors: Vec<u32> = CTX_LAYOUTS.iter().map(|e| e.major).collect();
        assert_eq!(majors, vec![62, 61, 60, 59, 58]);
        for (.., codec_major, util_major) in SONAMES {
            assert!(
                majors.contains(&codec_major),
                "no CtxLayout for {codec_major}"
            );
            assert!(
                frame_pict_type_offset(util_major).is_some()
                    && hwframes_layout(util_major).is_some(),
                "no libavutil {util_major} layout"
            );
        }
    }

    /// Loading must never panic whether or not FFmpeg is installed, and a successful load must
    /// pass its own ABI self-check.
    #[test]
    fn load_is_panic_free_and_self_consistent() {
        let Ok(ff) = Ffmpeg::load() else {
            return; // no FFmpeg on this host: the caller falls back to OpenH264
        };
        assert!(ff.frame_pict_type_offset().is_some());
        assert!(ff.hwframes_layout().is_some());

        let name = std::ffi::CString::new("libx264").unwrap();
        // SAFETY: valid C string; the returned codec is only inspected.
        let codec = unsafe { (ff.api.avcodec_find_encoder_by_name)(name.as_ptr()) };
        if codec.is_null() {
            return; // libx264 not compiled in on this host
        }
        // SAFETY: fresh codec context owned by this test and freed before the library.
        unsafe {
            let ctx = (ff.api.avcodec_alloc_context3)(codec);
            assert!(!ctx.is_null());
            let layout = ff.ctx_layout(ctx);
            (ff.api.avcodec_free_context)(&mut ctx.cast());
            assert!(
                layout.is_some(),
                "fingerprint must match the supported major"
            );
        }
    }

    /// `AVERROR_EOF` is the tag FFERRTAG('E','O','F',' ') negated; a wrong value would make a
    /// drained encoder look like a hard failure.
    #[test]
    fn averror_eof_matches_the_fferrtag_encoding() {
        let tag = i32::from_le_bytes(*b"EOF ");
        assert_eq!(AVERROR_EOF, -tag);
    }
}
