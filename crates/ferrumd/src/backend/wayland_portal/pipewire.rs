//! Zero-link-dependency dynamic PipeWire video stream receiver loaded at runtime via
//! `dlopen("libpipewire-0.3.so.0")`.
//!
//! Because `ferrumd` never links `libpipewire` at compile time, the single binary runs cleanly
//! on minimal servers or X11-only machines that do not have PipeWire installed, while unlocking
//! high-refresh (up to 165 FPS) PipeWire ScreenCast streaming on GNOME (Mutter), KDE Plasma (KWin), and COSMIC!

use std::ffi::{c_char, c_int, c_uint, c_void, CString};
use std::os::fd::{IntoRawFd, OwnedFd};
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use libloading::{Library, Symbol};
use tracing::{debug, info, warn};

use crate::backend::wayland_portal::spa_pod::{
    build_video_buffers_param_pod, build_video_enum_format_pod, parse_video_format_pod,
    NegotiatedVideoFormat, SPA_PARAM_FORMAT,
};
use crate::backend::CapturedFrame;

const PW_VERSION_STREAM_EVENTS: u32 = 2;
const PW_DIRECTION_INPUT: c_int = 0;
const PW_STREAM_FLAG_AUTOCONNECT: c_uint = 1 << 0;
const PW_STREAM_FLAG_MAP_BUFFERS: c_uint = 1 << 2;

const SPA_DATA_MEMPTR: u32 = 1;
const SPA_DATA_MEMFD: u32 = 2;
const SPA_DATA_DMABUF: u32 = 3;

/// Recycled full-frame buffers kept between PipeWire callbacks. Three cover the frame being
/// encoded, its successor and one arriving while the server is busy; more only wastes memory
/// (a 4K frame is 31 MiB).
const MAX_SPARE_BUFFERS: usize = 3;

#[repr(C)]
struct SpaList {
    next: *mut SpaList,
    prev: *mut SpaList,
}

#[repr(C)]
struct SpaCallbacks {
    funcs: *const c_void,
    data: *mut c_void,
}

#[repr(C)]
struct SpaHook {
    link: SpaList,
    cb: SpaCallbacks,
    removed: Option<unsafe extern "C" fn(*mut SpaHook)>,
    priv_: *mut c_void,
}

#[repr(C)]
struct SpaPodHeader {
    size: u32,
    type_: u32,
}

#[repr(C)]
struct SpaChunk {
    offset: u32,
    size: u32,
    stride: i32,
    flags: i32,
}

#[repr(C)]
struct SpaData {
    type_: u32,
    flags: u32,
    fd: i64,
    mapoffset: u32,
    maxsize: u32,
    data: *mut c_void,
    chunk: *mut SpaChunk,
}

#[repr(C)]
struct SpaBuffer {
    n_metas: u32,
    n_datas: u32,
    metas: *mut c_void,
    datas: *mut SpaData,
}

#[repr(C)]
struct PwBuffer {
    buffer: *mut SpaBuffer,
    user_data: *mut c_void,
    size: u64,
    requested: u64,
    time: u64,
}

#[repr(C)]
struct PwStreamEvents {
    version: u32,
    destroy: Option<unsafe extern "C" fn(*mut c_void)>,
    state_changed: Option<unsafe extern "C" fn(*mut c_void, c_int, c_int, *const c_char)>,
    control_info: Option<unsafe extern "C" fn(*mut c_void, u32, *const c_void)>,
    io_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *mut c_void, u32)>,
    param_changed: Option<unsafe extern "C" fn(*mut c_void, u32, *const SpaPodHeader)>,
    add_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    remove_buffer: Option<unsafe extern "C" fn(*mut c_void, *mut PwBuffer)>,
    process: Option<unsafe extern "C" fn(*mut c_void)>,
    drained: Option<unsafe extern "C" fn(*mut c_void)>,
    command: Option<unsafe extern "C" fn(*mut c_void, *const c_void)>,
    trigger_done: Option<unsafe extern "C" fn(*mut c_void)>,
}

type FnPwInit = unsafe extern "C" fn(*mut c_int, *mut *mut *mut c_char);
type FnPwThreadLoopNew = unsafe extern "C" fn(*const c_char, *const c_void) -> *mut c_void;
type FnPwThreadLoopDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopStart = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnPwThreadLoopStop = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopLock = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopUnlock = unsafe extern "C" fn(*mut c_void);
type FnPwThreadLoopGetLoop = unsafe extern "C" fn(*mut c_void) -> *mut c_void;
type FnPwContextNew = unsafe extern "C" fn(*mut c_void, *mut c_void, usize) -> *mut c_void;
type FnPwContextConnectFd =
    unsafe extern "C" fn(*mut c_void, c_int, *mut c_void, usize) -> *mut c_void;
type FnPwContextDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwCoreDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnPwPropertiesNew = unsafe extern "C" fn(*const c_char, ...) -> *mut c_void;
type FnPwStreamNew = unsafe extern "C" fn(*mut c_void, *const c_char, *mut c_void) -> *mut c_void;
type FnPwStreamAddListener =
    unsafe extern "C" fn(*mut c_void, *mut SpaHook, *const PwStreamEvents, *mut c_void);
type FnPwStreamConnect =
    unsafe extern "C" fn(*mut c_void, c_int, u32, c_uint, *mut *const SpaPodHeader, u32) -> c_int;
type FnPwStreamDisconnect = unsafe extern "C" fn(*mut c_void) -> c_int;
type FnPwStreamDestroy = unsafe extern "C" fn(*mut c_void);
type FnPwStreamUpdateParams =
    unsafe extern "C" fn(*mut c_void, *mut *const SpaPodHeader, u32) -> c_int;
type FnPwStreamDequeueBuffer = unsafe extern "C" fn(*mut c_void) -> *mut PwBuffer;
type FnPwStreamQueueBuffer = unsafe extern "C" fn(*mut c_void, *mut PwBuffer) -> c_int;

pub(crate) struct PipeWireApi {
    _lib: Library,
    pw_init: FnPwInit,
    pw_thread_loop_new: FnPwThreadLoopNew,
    pw_thread_loop_destroy: FnPwThreadLoopDestroy,
    pw_thread_loop_start: FnPwThreadLoopStart,
    pw_thread_loop_stop: FnPwThreadLoopStop,
    pw_thread_loop_lock: FnPwThreadLoopLock,
    pw_thread_loop_unlock: FnPwThreadLoopUnlock,
    pw_thread_loop_get_loop: FnPwThreadLoopGetLoop,
    pw_context_new: FnPwContextNew,
    pw_context_connect_fd: FnPwContextConnectFd,
    pw_context_destroy: FnPwContextDestroy,
    pw_core_disconnect: FnPwCoreDisconnect,
    pw_properties_new: FnPwPropertiesNew,
    pw_stream_new: FnPwStreamNew,
    pw_stream_add_listener: FnPwStreamAddListener,
    pw_stream_connect: FnPwStreamConnect,
    pw_stream_disconnect: FnPwStreamDisconnect,
    pw_stream_destroy: FnPwStreamDestroy,
    pw_stream_update_params: FnPwStreamUpdateParams,
    pw_stream_dequeue_buffer: FnPwStreamDequeueBuffer,
    pw_stream_queue_buffer: FnPwStreamQueueBuffer,
}

impl PipeWireApi {
    pub(crate) fn load() -> Result<Self> {
        unsafe {
            let lib = Library::new("libpipewire-0.3.so.0").context(
                "failed to dlopen libpipewire-0.3.so.0 \
                 (Wayland GNOME/KDE capture requires the GNU binary `ferrumd-linux-x86_64`, \
                 NOT the static `-musl` build, plus `libpipewire-0.3-0` installed on the host)",
            )?;
            macro_rules! sym {
                ($name:literal, $ty:ty) => {{
                    let s: Symbol<$ty> = lib
                        .get($name)
                        .with_context(|| format!("missing PipeWire symbol {:?}", $name))?;
                    *s
                }};
            }
            Ok(Self {
                pw_init: sym!(b"pw_init\0", FnPwInit),
                pw_thread_loop_new: sym!(b"pw_thread_loop_new\0", FnPwThreadLoopNew),
                pw_thread_loop_destroy: sym!(b"pw_thread_loop_destroy\0", FnPwThreadLoopDestroy),
                pw_thread_loop_start: sym!(b"pw_thread_loop_start\0", FnPwThreadLoopStart),
                pw_thread_loop_stop: sym!(b"pw_thread_loop_stop\0", FnPwThreadLoopStop),
                pw_thread_loop_lock: sym!(b"pw_thread_loop_lock\0", FnPwThreadLoopLock),
                pw_thread_loop_unlock: sym!(b"pw_thread_loop_unlock\0", FnPwThreadLoopUnlock),
                pw_thread_loop_get_loop: sym!(b"pw_thread_loop_get_loop\0", FnPwThreadLoopGetLoop),
                pw_context_new: sym!(b"pw_context_new\0", FnPwContextNew),
                pw_context_connect_fd: sym!(b"pw_context_connect_fd\0", FnPwContextConnectFd),
                pw_context_destroy: sym!(b"pw_context_destroy\0", FnPwContextDestroy),
                pw_core_disconnect: sym!(b"pw_core_disconnect\0", FnPwCoreDisconnect),
                pw_properties_new: sym!(b"pw_properties_new\0", FnPwPropertiesNew),
                pw_stream_new: sym!(b"pw_stream_new\0", FnPwStreamNew),
                pw_stream_add_listener: sym!(b"pw_stream_add_listener\0", FnPwStreamAddListener),
                pw_stream_connect: sym!(b"pw_stream_connect\0", FnPwStreamConnect),
                pw_stream_disconnect: sym!(b"pw_stream_disconnect\0", FnPwStreamDisconnect),
                pw_stream_destroy: sym!(b"pw_stream_destroy\0", FnPwStreamDestroy),
                pw_stream_update_params: sym!(b"pw_stream_update_params\0", FnPwStreamUpdateParams),
                pw_stream_dequeue_buffer: sym!(
                    b"pw_stream_dequeue_buffer\0",
                    FnPwStreamDequeueBuffer
                ),
                pw_stream_queue_buffer: sym!(b"pw_stream_queue_buffer\0", FnPwStreamQueueBuffer),
                _lib: lib,
            })
        }
    }
}

struct StreamCallbackData {
    stream: *mut c_void,
    update_params_fn: FnPwStreamUpdateParams,
    dequeue_fn: FnPwStreamDequeueBuffer,
    queue_fn: FnPwStreamQueueBuffer,
    display_id: u32,
    logged_first_frame: AtomicBool,
    format: Mutex<Option<NegotiatedVideoFormat>>,
    latest_frame: Arc<(Mutex<Option<CapturedFrame>>, Condvar)>,
    /// Full-frame buffers recycled between callbacks, shared with `PipeWireReceiver`.
    spare_buffers: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl StreamCallbackData {
    /// Copy `src` into a recycled buffer. A fresh 31 MiB allocation per 4K frame costs several
    /// milliseconds of page faults on PipeWire's real-time thread.
    fn copy_into_spare(&self, src: &[u8]) -> Vec<u8> {
        let spare = self
            .spare_buffers
            .lock()
            .ok()
            .and_then(|mut pool| pool.pop());
        // A buffer too small for the current resolution is simply dropped: keeping it would
        // only pop it again on the next frame.
        match spare {
            Some(mut buffer) if buffer.capacity() >= src.len() => {
                buffer.extend_from_slice(src);
                buffer
            }
            _ => src.to_vec(),
        }
    }

    /// Return a buffer to the pool for reuse, unless the pool is already full.
    fn recycle_buffer(&self, buffer: Vec<u8>) {
        if let Ok(mut pool) = self.spare_buffers.lock() {
            if pool.len() < MAX_SPARE_BUFFERS {
                pool.push(buffer);
            }
        }
    }
}

unsafe impl Send for StreamCallbackData {}
unsafe impl Sync for StreamCallbackData {}

unsafe extern "C" fn on_state_changed(
    _data: *mut c_void,
    old: c_int,
    new: c_int,
    error: *const c_char,
) {
    let state_name = |s: c_int| match s {
        -1 => "error",
        0 => "unconnected",
        1 => "connecting",
        2 => "paused",
        3 => "streaming",
        _ => "unknown",
    };
    if !error.is_null() {
        let msg = std::ffi::CStr::from_ptr(error).to_string_lossy();
        warn!(
            "PipeWire stream state {} ({old}) -> {} ({new}): {msg}",
            state_name(old),
            state_name(new)
        );
    } else {
        info!(
            "PipeWire stream state {} ({old}) -> {} ({new})",
            state_name(old),
            state_name(new)
        );
    }
}

unsafe extern "C" fn on_param_changed(data: *mut c_void, id: u32, param: *const SpaPodHeader) {
    if id != SPA_PARAM_FORMAT || param.is_null() || data.is_null() {
        return;
    }
    let cb = &*(data as *const StreamCallbackData);
    let pod_size = (*param).size as usize;
    let total = 8usize.saturating_add(pod_size);
    if total > 64 * 1024 {
        return;
    }
    let slice = std::slice::from_raw_parts(param as *const u8, total);
    if let Some(fmt) = parse_video_format_pod(slice) {
        info!(
            "PipeWire negotiated video format: {}x{} {:?}",
            fmt.width, fmt.height, fmt.pixel_format
        );
        if let Ok(mut guard) = cb.format.lock() {
            *guard = Some(fmt);
        }
        // Advertise CPU-mappable MemFd/MemPtr buffers so GNOME/KDE compositors don't hand us
        // opaque GPU-tiled DMA-BUFs that read back as black/corrupted on CPU mmap!
        let buf_pod = build_video_buffers_param_pod();
        let mut params_ptr = buf_pod.as_ptr() as *const SpaPodHeader;
        let rc = (cb.update_params_fn)(cb.stream, &mut params_ptr, 1);
        if rc < 0 {
            warn!("pw_stream_update_params(SPA_PARAM_Buffers) returned {rc}");
        }
    }
}

unsafe extern "C" fn on_process(data: *mut c_void) {
    if data.is_null() {
        return;
    }
    let cb = &*(data as *const StreamCallbackData);
    let pw_buf = (cb.dequeue_fn)(cb.stream);
    if pw_buf.is_null() {
        return;
    }

    let spa_buf = (*pw_buf).buffer;
    if !spa_buf.is_null() && (*spa_buf).n_datas > 0 && !(*spa_buf).datas.is_null() {
        let d = &*(*spa_buf).datas;
        let fmt = cb.format.lock().ok().and_then(|g| *g);
        if let Some(fmt) = fmt {
            let chunk = if d.chunk.is_null() {
                None
            } else {
                Some(&*d.chunk)
            };
            // Skip corrupted or 0-byte empty frames (e.g. cursor-only metadata ticks from Mutter)
            if let Some(c) = chunk {
                if c.size == 0 || (c.flags & 1) != 0 {
                    (cb.queue_fn)(cb.stream, pw_buf);
                    return;
                }
            }
            let stride = chunk
                .and_then(|c| (c.stride > 0).then_some(c.stride as usize))
                .unwrap_or((fmt.width as usize) * 4);
            let offset = chunk.map(|c| c.offset as usize).unwrap_or(0);
            let expected = stride * (fmt.height as usize);
            let copy_size = chunk
                .map(|c| (c.size as usize).min(d.maxsize as usize))
                .unwrap_or(expected)
                .max(expected);

            let pixels_opt: Option<Vec<u8>> = if !d.data.is_null()
                && offset + expected <= d.maxsize as usize
            {
                let src = std::slice::from_raw_parts((d.data as *const u8).add(offset), expected);
                Some(cb.copy_into_spare(src))
            } else if matches!(d.type_, SPA_DATA_MEMFD | SPA_DATA_DMABUF | SPA_DATA_MEMPTR)
                && d.fd >= 0
                && d.maxsize > 0
            {
                let map_len = (d.mapoffset as usize) + (d.maxsize as usize);
                let mapped = libc::mmap(
                    ptr::null_mut(),
                    map_len,
                    libc::PROT_READ,
                    libc::MAP_SHARED,
                    d.fd as c_int,
                    0,
                );
                if mapped != libc::MAP_FAILED {
                    #[repr(C)]
                    struct DmaBufSync {
                        flags: u64,
                    }
                    const DMA_BUF_IOCTL_SYNC: libc::c_ulong = 0x4008_6200; // _IOW('b', 0, u64)
                    const DMA_BUF_SYNC_READ_START: u64 = 1;
                    const DMA_BUF_SYNC_READ_END: u64 = 1 | (1 << 2);

                    if d.type_ == SPA_DATA_DMABUF {
                        let s = DmaBufSync {
                            flags: DMA_BUF_SYNC_READ_START,
                        };
                        let _ = libc::ioctl(d.fd as c_int, DMA_BUF_IOCTL_SYNC as _, &s);
                    }
                    let base = (d.mapoffset as usize) + offset;
                    let res = if base + expected <= map_len && copy_size >= expected {
                        let src =
                            std::slice::from_raw_parts((mapped as *const u8).add(base), expected);
                        Some(cb.copy_into_spare(src))
                    } else {
                        None
                    };
                    if d.type_ == SPA_DATA_DMABUF {
                        let s = DmaBufSync {
                            flags: DMA_BUF_SYNC_READ_END,
                        };
                        let _ = libc::ioctl(d.fd as c_int, DMA_BUF_IOCTL_SYNC as _, &s);
                    }
                    libc::munmap(mapped, map_len);
                    res
                } else {
                    None
                }
            } else {
                None
            };

            if let Some(pixels) = pixels_opt {
                if !cb.logged_first_frame.swap(true, Ordering::Relaxed) {
                    info!(
                        "PipeWire first video frame received: {}x{} {:?} stride={} data_type={}",
                        fmt.width, fmt.height, fmt.pixel_format, stride, d.type_
                    );
                }
                if let Ok(mut guard) = cb.latest_frame.0.lock() {
                    let frame = CapturedFrame {
                        display_id: cb.display_id,
                        width: fmt.width as u16,
                        height: fmt.height as u16,
                        stride_bytes: stride,
                        format: fmt.pixel_format,
                        pixels,
                        damage_rects: None,
                    };
                    // A frame that arrived while the server was busy never gets encoded; its
                    // buffer goes straight back to the pool.
                    if let Some(superseded) = guard.replace(frame) {
                        cb.recycle_buffer(superseded.pixels);
                    }
                    cb.latest_frame.1.notify_one();
                }
            }
        }
    }

    (cb.queue_fn)(cb.stream, pw_buf);
}

/// Active PipeWire screencast stream receiving raw frames on PipeWire's dedicated thread loop.
pub struct PipeWireReceiver {
    api: PipeWireApi,
    thread_loop: *mut c_void,
    context: *mut c_void,
    core: *mut c_void,
    stream: *mut c_void,
    _hook: Box<SpaHook>,
    _events: Box<PwStreamEvents>,
    _cb_data: Box<StreamCallbackData>,
    latest_frame: Arc<(Mutex<Option<CapturedFrame>>, Condvar)>,
    spare_buffers: Arc<Mutex<Vec<Vec<u8>>>>,
}

unsafe impl Send for PipeWireReceiver {}

impl PipeWireReceiver {
    /// Connect to a Portal-provided PipeWire remote file descriptor and attach to `node_id`
    /// using an already-loaded `PipeWireApi` handle.
    pub(crate) fn connect_with_api(
        api: PipeWireApi,
        pipewire_fd: OwnedFd,
        node_id: u32,
        display_id: u32,
        max_fps: u32,
    ) -> Result<Self> {
        unsafe {
            (api.pw_init)(ptr::null_mut(), ptr::null_mut());

            let loop_name = CString::new("ferrumd-pw-loop")?;
            let thread_loop = (api.pw_thread_loop_new)(loop_name.as_ptr(), ptr::null());
            if thread_loop.is_null() {
                bail!("pw_thread_loop_new returned NULL");
            }

            let pw_loop = (api.pw_thread_loop_get_loop)(thread_loop);
            let context = (api.pw_context_new)(pw_loop, ptr::null_mut(), 0);
            if context.is_null() {
                (api.pw_thread_loop_destroy)(thread_loop);
                bail!("pw_context_new returned NULL");
            }

            // PipeWire takes ownership of the passed FD on success.
            let raw_fd = pipewire_fd.into_raw_fd();
            let core = (api.pw_context_connect_fd)(context, raw_fd, ptr::null_mut(), 0);
            if core.is_null() {
                libc::close(raw_fd);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
                bail!("pw_context_connect_fd failed");
            }

            let k_media_type = CString::new("media.type")?;
            let v_video = CString::new("Video")?;
            let k_media_cat = CString::new("media.category")?;
            let v_capture = CString::new("Capture")?;
            let k_media_role = CString::new("media.role")?;
            let v_screen = CString::new("Screen")?;
            let props = (api.pw_properties_new)(
                k_media_type.as_ptr(),
                v_video.as_ptr(),
                k_media_cat.as_ptr(),
                v_capture.as_ptr(),
                k_media_role.as_ptr(),
                v_screen.as_ptr(),
                ptr::null::<c_char>(),
            );

            let stream_name = CString::new("ferrumd-screencast")?;
            let stream = (api.pw_stream_new)(core, stream_name.as_ptr(), props);
            if stream.is_null() {
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
                bail!("pw_stream_new failed");
            }

            let latest_frame = Arc::new((Mutex::new(None), Condvar::new()));
            let spare_buffers = Arc::new(Mutex::new(Vec::new()));
            let mut cb_data = Box::new(StreamCallbackData {
                stream,
                update_params_fn: api.pw_stream_update_params,
                dequeue_fn: api.pw_stream_dequeue_buffer,
                queue_fn: api.pw_stream_queue_buffer,
                display_id,
                logged_first_frame: AtomicBool::new(false),
                format: Mutex::new(None),
                latest_frame: Arc::clone(&latest_frame),
                spare_buffers: Arc::clone(&spare_buffers),
            });

            let mut hook: Box<SpaHook> = Box::new(std::mem::zeroed());
            let events = Box::new(PwStreamEvents {
                version: PW_VERSION_STREAM_EVENTS,
                destroy: None,
                state_changed: Some(on_state_changed),
                control_info: None,
                io_changed: None,
                param_changed: Some(on_param_changed),
                add_buffer: None,
                remove_buffer: None,
                process: Some(on_process),
                drained: None,
                command: None,
                trigger_done: None,
            });

            (api.pw_stream_add_listener)(
                stream,
                hook.as_mut(),
                events.as_ref(),
                (cb_data.as_mut() as *mut StreamCallbackData) as *mut c_void,
            );

            let format_pod = build_video_enum_format_pod(max_fps);
            let mut params_ptr = format_pod.as_ptr() as *const SpaPodHeader;
            let rc = (api.pw_stream_connect)(
                stream,
                PW_DIRECTION_INPUT,
                node_id,
                PW_STREAM_FLAG_AUTOCONNECT | PW_STREAM_FLAG_MAP_BUFFERS,
                &mut params_ptr,
                1,
            );
            if rc < 0 {
                (api.pw_stream_destroy)(stream);
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
                bail!("pw_stream_connect(node_id={node_id}) failed with code {rc}");
            }

            if (api.pw_thread_loop_start)(thread_loop) != 0 {
                (api.pw_stream_disconnect)(stream);
                (api.pw_stream_destroy)(stream);
                (api.pw_core_disconnect)(core);
                (api.pw_context_destroy)(context);
                (api.pw_thread_loop_destroy)(thread_loop);
                bail!("pw_thread_loop_start failed");
            }

            debug!("PipeWire stream receiver started for node_id={node_id}");

            Ok(Self {
                api,
                thread_loop,
                context,
                core,
                stream,
                _hook: hook,
                _events: events,
                _cb_data: cb_data,
                latest_frame,
                spare_buffers,
            })
        }
    }

    /// Take the most recently delivered PipeWire video frame (if any).
    pub fn take_latest_frame(&self) -> Option<CapturedFrame> {
        self.latest_frame.0.lock().ok().and_then(|mut g| g.take())
    }

    /// Return an encoded frame's buffer so the next PipeWire callback copies into it instead of
    /// allocating 31 MiB at 4K.
    pub fn recycle_buffer(&self, buffer: Vec<u8>) {
        if let Ok(mut pool) = self.spare_buffers.lock() {
            if pool.len() < MAX_SPARE_BUFFERS {
                pool.push(buffer);
            }
        }
    }

    /// Block up to `timeout` until a PipeWire frame is ready in `latest_frame`.
    pub fn wait_for_frame(&self, timeout: Duration) -> bool {
        let Ok(guard) = self.latest_frame.0.lock() else {
            return false;
        };
        if guard.is_some() {
            return true;
        }
        match self
            .latest_frame
            .1
            .wait_timeout_while(guard, timeout, |slot| slot.is_none())
        {
            Ok((g, _)) => g.is_some(),
            Err(_) => false,
        }
    }
}

impl Drop for PipeWireReceiver {
    fn drop(&mut self) {
        unsafe {
            (self.api.pw_thread_loop_stop)(self.thread_loop);
            (self.api.pw_thread_loop_lock)(self.thread_loop);
            (self.api.pw_stream_disconnect)(self.stream);
            (self.api.pw_stream_destroy)(self.stream);
            (self.api.pw_core_disconnect)(self.core);
            (self.api.pw_context_destroy)(self.context);
            (self.api.pw_thread_loop_unlock)(self.thread_loop);
            (self.api.pw_thread_loop_destroy)(self.thread_loop);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dlopen_libpipewire_symbols_if_installed() {
        // On systems with libpipewire-0.3.so.0 installed (including Ubuntu 24.04),
        // verify every required C ABI symbol resolves cleanly with zero link-time deps.
        if unsafe { Library::new("libpipewire-0.3.so.0") }.is_ok() {
            let api = PipeWireApi::load().expect("all PipeWire symbols must resolve");
            let _ = api;
        }
    }
}
