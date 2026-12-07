pub mod keymap;

use std::ffi::CString;
use std::os::fd::{AsFd, FromRawFd, OwnedFd};
use std::ptr;
use std::time::Instant;

use anyhow::{bail, Context, Result};
use fdp_protocol::codec::Rect;
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, Modifiers, MouseButton, PixelFormat, PointerButton,
    PointerMove, PointerScroll,
};
use tracing::{debug, warn};
use wayland_client::protocol::{
    wl_buffer, wl_keyboard, wl_output, wl_pointer, wl_registry, wl_seat, wl_shm, wl_shm_pool,
};
use wayland_client::{Connection, Dispatch, EventQueue, Proxy, QueueHandle};
use wayland_protocols::xdg::xdg_output::zv1::client::{zxdg_output_manager_v1, zxdg_output_v1};
use wayland_protocols_misc::zwp_virtual_keyboard_v1::client::{
    zwp_virtual_keyboard_manager_v1, zwp_virtual_keyboard_v1,
};
use wayland_protocols_wlr::screencopy::v1::client::{
    zwlr_screencopy_frame_v1, zwlr_screencopy_manager_v1,
};
use wayland_protocols_wlr::virtual_pointer::v1::client::{
    zwlr_virtual_pointer_manager_v1, zwlr_virtual_pointer_v1,
};

use crate::backend::clipboard_cli::{read_clipboard_via_cli, write_clipboard_via_cli};
use crate::backend::wayland_wlr::keymap::MINIMAL_US_XKB_KEYMAP;
use crate::backend::{CapturedFrame, DesktopBackend};
use crate::session::SessionContext;

/// An anonymous Linux `memfd_create` shared memory mapping used for zero-disk-I/O `wl_shm` frames.
struct MemFdBuffer {
    fd: OwnedFd,
    ptr: *mut u8,
    size: usize,
    width: u32,
    height: u32,
    stride: u32,
    format: wl_shm::Format,
    wl_buffer: wl_buffer::WlBuffer,
    _pool: wl_shm_pool::WlShmPool,
}

unsafe impl Send for MemFdBuffer {}

impl MemFdBuffer {
    fn create(
        shm: &wl_shm::WlShm,
        qh: &QueueHandle<WlrState>,
        width: u32,
        height: u32,
        stride: u32,
        format: wl_shm::Format,
    ) -> Result<Self> {
        let size = (stride as usize) * (height as usize);
        let fd = create_memfd("ferrumd-wlr-frame", size)?;
        let ptr = unsafe {
            libc::mmap(
                ptr::null_mut(),
                size.max(4096),
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED,
                fd.as_fd().as_raw_fd(),
                0,
            )
        };
        if ptr == libc::MAP_FAILED {
            bail!("mmap(memfd) failed: {}", std::io::Error::last_os_error());
        }
        let pool = shm.create_pool(fd.as_fd(), size as i32, qh, ());
        let wl_buffer = pool.create_buffer(
            0,
            width as i32,
            height as i32,
            stride as i32,
            format,
            qh,
            (),
        );
        Ok(Self {
            fd,
            ptr: ptr as *mut u8,
            size,
            width,
            height,
            stride,
            format,
            wl_buffer,
            _pool: pool,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }
}

impl Drop for MemFdBuffer {
    fn drop(&mut self) {
        self.wl_buffer.destroy();
        self._pool.destroy();
        unsafe {
            libc::munmap(self.ptr as *mut libc::c_void, self.size.max(4096));
        }
        let _ = &self.fd;
    }
}

use std::os::fd::AsRawFd;

fn create_memfd(name: &str, size: usize) -> Result<OwnedFd> {
    let cname = CString::new(name)?;
    let raw_fd = unsafe { libc::memfd_create(cname.as_ptr(), libc::MFD_CLOEXEC) };
    if raw_fd < 0 {
        bail!("memfd_create failed: {}", std::io::Error::last_os_error());
    }
    let fd = unsafe { OwnedFd::from_raw_fd(raw_fd) };
    let rc = unsafe { libc::ftruncate(fd.as_raw_fd(), size.max(1) as libc::off_t) };
    if rc != 0 {
        bail!(
            "ftruncate(memfd) failed: {}",
            std::io::Error::last_os_error()
        );
    }
    Ok(fd)
}

#[derive(Clone)]
struct OutputEntry {
    wl_output: wl_output::WlOutput,
    xdg_output: Option<zxdg_output_v1::ZxdgOutputV1>,
    name: String,
    x: i32,
    y: i32,
    width: u16,
    height: u16,
    scale: i32,
    refresh_mhz: u32,
}

#[derive(Default)]
struct FrameCaptureState {
    buffer_info: Option<(wl_shm::Format, u32, u32, u32)>,
    y_invert: bool,
    damage: Vec<Rect>,
    done: bool,
    failed: bool,
    copy_requested: bool,
}

#[derive(Default)]
struct WlrState {
    shm: Option<wl_shm::WlShm>,
    seat: Option<wl_seat::WlSeat>,
    xdg_output_mgr: Option<zxdg_output_manager_v1::ZxdgOutputManagerV1>,
    screencopy_mgr: Option<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1>,
    vptr_mgr: Option<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1>,
    vkbd_mgr: Option<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1>,
    outputs: Vec<OutputEntry>,
    frame_state: FrameCaptureState,
    shm_buf: Option<MemFdBuffer>,
}

/// 100% pure-Rust Wayland wlroots direct backend (Sway, Hyprland, LabWC, Wayfire, River)
/// using `wayland-client`'s pure-Rust wire backend with ZERO `libwayland-client.so` link deps.
pub struct WaylandWlrBackend {
    _conn: Connection,
    queue: EventQueue<WlrState>,
    state: WlrState,
    vptr: Option<zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1>,
    vkbd: Option<zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1>,
    start_time: Instant,
    last_clipboard: Option<String>,
}

impl WaylandWlrBackend {
    pub fn connect(_ctx: &SessionContext) -> Result<Self> {
        let conn = Connection::connect_to_env()
            .context("failed to connect to Wayland compositor socket")?;
        let display = conn.display();
        let mut queue: EventQueue<WlrState> = conn.new_event_queue();
        let qh = queue.handle();
        let mut state = WlrState::default();

        let _registry = display.get_registry(&qh, ());
        queue
            .roundtrip(&mut state)
            .context("Wayland registry roundtrip failed")?;

        // Bind xdg_output objects for accurate logical geometry and monitor names
        if let Some(ref xdg_mgr) = state.xdg_output_mgr {
            for (idx, out) in state.outputs.iter_mut().enumerate() {
                let xo = xdg_mgr.get_xdg_output(&out.wl_output, &qh, idx);
                out.xdg_output = Some(xo);
            }
            queue.roundtrip(&mut state)?;
        }

        if state.screencopy_mgr.is_none() {
            bail!(
                "compositor does not advertise zwlr_screencopy_manager_v1 \
                 (not a wlroots compositor; will try Wayland XDG Desktop Portal instead)"
            );
        }
        if state.shm.is_none() {
            bail!("compositor did not advertise wl_shm");
        }
        if state.outputs.is_empty() {
            bail!("Wayland compositor reported zero outputs");
        }

        let vptr = state
            .vptr_mgr
            .as_ref()
            .map(|mgr| mgr.create_virtual_pointer(state.seat.as_ref(), &qh, ()));

        let vkbd = match (state.vkbd_mgr.as_ref(), state.seat.as_ref()) {
            (Some(mgr), Some(seat)) => {
                let kb = mgr.create_virtual_keyboard(seat, &qh, ());
                if let Err(e) = upload_xkb_keymap(&kb) {
                    warn!("failed to upload XKB keymap to zwp_virtual_keyboard_v1: {e:#}");
                }
                Some(kb)
            }
            _ => None,
        };

        queue.roundtrip(&mut state)?;
        debug!(
            "Wayland wlroots backend connected: outputs={} vptr={} vkbd={}",
            state.outputs.len(),
            vptr.is_some(),
            vkbd.is_some()
        );

        Ok(Self {
            _conn: conn,
            queue,
            state,
            vptr,
            vkbd,
            start_time: Instant::now(),
            last_clipboard: None,
        })
    }

    fn elapsed_ms(&self) -> u32 {
        self.start_time.elapsed().as_millis() as u32
    }
}

fn upload_xkb_keymap(vkbd: &zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1) -> Result<()> {
    let bytes = MINIMAL_US_XKB_KEYMAP.as_bytes();
    let total = bytes.len() + 1; // NUL-terminated per Wayland keymap spec
    let fd = create_memfd("ferrumd-xkb-keymap", total)?;
    unsafe {
        let ptr = libc::mmap(
            ptr::null_mut(),
            total,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            fd.as_raw_fd(),
            0,
        );
        if ptr == libc::MAP_FAILED {
            bail!("mmap(keymap) failed");
        }
        ptr::copy_nonoverlapping(bytes.as_ptr(), ptr as *mut u8, bytes.len());
        *(ptr as *mut u8).add(bytes.len()) = 0;
        libc::munmap(ptr, total);
    }
    vkbd.keymap(
        wl_keyboard::KeymapFormat::XkbV1.into(),
        fd.as_fd(),
        total as u32,
    );
    Ok(())
}

impl DesktopBackend for WaylandWlrBackend {
    fn name(&self) -> &'static str {
        "wayland-wlr"
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::all_standard();
        caps = Capabilities(caps.0 & !Capabilities::DYNAMIC_RESIZE);
        caps
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        Ok(self
            .state
            .outputs
            .iter()
            .enumerate()
            .map(|(idx, o)| DisplayInfo {
                id: idx as u32,
                name: if o.name.is_empty() {
                    format!("WL-Output-{idx}")
                } else {
                    o.name.clone()
                },
                x: o.x,
                y: o.y,
                width: o.width.max(1),
                height: o.height.max(1),
                scale_millifactor: (o.scale.max(1) as u32) * 1000,
                refresh_mhz: o.refresh_mhz,
                is_primary: idx == 0,
            })
            .collect())
    }

    fn capture_frame(&mut self, display_id: Option<u32>) -> Result<Option<CapturedFrame>> {
        let idx = display_id.unwrap_or(0) as usize;
        let output = self
            .state
            .outputs
            .get(idx)
            .or_else(|| self.state.outputs.first())
            .context("no Wayland output available")?
            .wl_output
            .clone();

        let mgr = self
            .state
            .screencopy_mgr
            .as_ref()
            .context("screencopy manager missing")?
            .clone();

        self.state.frame_state = FrameCaptureState::default();
        let qh = self.queue.handle();
        let frame = mgr.capture_output(1, &output, &qh, ());

        while !self.state.frame_state.done && !self.state.frame_state.failed {
            self.queue.blocking_dispatch(&mut self.state)?;
        }
        frame.destroy();

        if self.state.frame_state.failed {
            return Ok(None);
        }

        let Some(ref buf) = self.state.shm_buf else {
            return Ok(None);
        };
        let format = match buf.format {
            wl_shm::Format::Argb8888 => PixelFormat::Bgra8888,
            wl_shm::Format::Xrgb8888 => PixelFormat::Bgrx8888,
            wl_shm::Format::Abgr8888 => PixelFormat::Rgba8888,
            wl_shm::Format::Xbgr8888 => PixelFormat::Rgbx8888,
            _ => PixelFormat::Bgrx8888,
        };

        let raw = buf.as_slice();
        let stride = buf.stride as usize;
        let h = buf.height as usize;
        let pixels = if self.state.frame_state.y_invert {
            let mut flipped = vec![0u8; raw.len()];
            for y in 0..h {
                let src_row = (h - 1 - y) * stride;
                let dst_row = y * stride;
                flipped[dst_row..dst_row + stride].copy_from_slice(&raw[src_row..src_row + stride]);
            }
            flipped
        } else {
            raw.to_vec()
        };

        let damage_rects = if self.state.frame_state.damage.is_empty() {
            None
        } else {
            Some(self.state.frame_state.damage.clone())
        };

        Ok(Some(CapturedFrame {
            display_id: idx as u32,
            width: buf.width as u16,
            height: buf.height as u16,
            stride_bytes: stride,
            format,
            pixels,
            damage_rects,
        }))
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        if let Some(ref vptr) = self.vptr {
            let t = self.elapsed_ms();
            vptr.motion_absolute(
                t,
                u32::from(ev.normalized_x),
                u32::from(ev.normalized_y),
                65535,
                65535,
            );
            vptr.frame();
            self.queue.flush()?;
        }
        Ok(())
    }

    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        if let Some(ref vptr) = self.vptr {
            let code = match ev.button {
                MouseButton::Left => 0x110,    // BTN_LEFT
                MouseButton::Right => 0x111,   // BTN_RIGHT
                MouseButton::Middle => 0x112,  // BTN_MIDDLE
                MouseButton::Back => 0x113,    // BTN_SIDE
                MouseButton::Forward => 0x114, // BTN_EXTRA
            };
            let state = if ev.pressed {
                wl_pointer::ButtonState::Pressed
            } else {
                wl_pointer::ButtonState::Released
            };
            vptr.button(self.elapsed_ms(), code, state);
            vptr.frame();
            self.queue.flush()?;
        }
        Ok(())
    }

    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        if let Some(ref vptr) = self.vptr {
            let t = self.elapsed_ms();
            vptr.axis_source(wl_pointer::AxisSource::Wheel);
            if ev.dy != 0 {
                // Wayland vertical axis: positive = down, whereas FDP/Win32 dy > 0 = scroll up
                let steps = (-i32::from(ev.dy) / 120).clamp(-10, 10);
                let steps = if steps == 0 {
                    -(ev.dy.signum() as i32)
                } else {
                    steps
                };
                vptr.axis_discrete(
                    t,
                    wl_pointer::Axis::VerticalScroll,
                    f64::from(steps) * 15.0,
                    steps,
                );
            }
            if ev.dx != 0 {
                let steps = (i32::from(ev.dx) / 120).clamp(-10, 10);
                let steps = if steps == 0 {
                    ev.dx.signum() as i32
                } else {
                    steps
                };
                vptr.axis_discrete(
                    t,
                    wl_pointer::Axis::HorizontalScroll,
                    f64::from(steps) * 15.0,
                    steps,
                );
            }
            vptr.frame();
            self.queue.flush()?;
        }
        Ok(())
    }

    fn inject_key(&mut self, ev: KeyEvent) -> Result<()> {
        if let Some(ref vkbd) = self.vkbd {
            let evdev = if ev.evdev_keycode != 0 {
                ev.evdev_keycode
            } else {
                fdp_protocol::keysym::keysym_to_evdev(ev.keysym).unwrap_or(0)
            };
            if evdev != 0 {
                let state = if ev.pressed { 1u32 } else { 0u32 };
                vkbd.key(self.elapsed_ms(), evdev, state);

                // Sync XKB modifier bitmask (Shift=1, Lock=2, Ctrl=4, Mod1/Alt=8, Mod4/Super=64)
                let mut depressed = 0u32;
                if ev.modifiers.contains(Modifiers::SHIFT) {
                    depressed |= 1;
                }
                if ev.modifiers.contains(Modifiers::CTRL) {
                    depressed |= 4;
                }
                if ev.modifiers.contains(Modifiers::ALT) {
                    depressed |= 8;
                }
                if ev.modifiers.contains(Modifiers::SUPER) {
                    depressed |= 64;
                }
                let locked = if ev.modifiers.contains(Modifiers::CAPS_LOCK) {
                    2
                } else {
                    0
                };
                vkbd.modifiers(depressed, 0, locked, 0);
                self.queue.flush()?;
            }
        }
        Ok(())
    }

    fn read_clipboard_text(&mut self) -> Result<Option<String>> {
        let text = read_clipboard_via_cli(true)?;
        if let Some(ref t) = text {
            if self.last_clipboard.as_deref() == Some(t.as_str()) {
                return Ok(None);
            }
        }
        Ok(text)
    }

    fn write_clipboard_text(&mut self, text: &str) -> Result<()> {
        self.last_clipboard = Some(text.to_string());
        write_clipboard_via_cli(text, true)
    }
}

// --- Wayland Protocol Event Dispatchers ---

impl Dispatch<wl_registry::WlRegistry, ()> for WlrState {
    fn event(
        state: &mut Self,
        registry: &wl_registry::WlRegistry,
        event: wl_registry::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        if let wl_registry::Event::Global {
            name,
            interface,
            version,
        } = event
        {
            match interface.as_str() {
                "wl_shm" => {
                    state.shm =
                        Some(registry.bind::<wl_shm::WlShm, _, _>(name, version.min(1), qh, ()));
                }
                "wl_seat" if state.seat.is_none() => {
                    state.seat =
                        Some(registry.bind::<wl_seat::WlSeat, _, _>(name, version.min(5), qh, ()));
                }
                "wl_output" => {
                    let idx = state.outputs.len();
                    let out =
                        registry.bind::<wl_output::WlOutput, _, _>(name, version.min(4), qh, idx);
                    state.outputs.push(OutputEntry {
                        wl_output: out,
                        xdg_output: None,
                        name: String::new(),
                        x: 0,
                        y: 0,
                        width: 0,
                        height: 0,
                        scale: 1,
                        refresh_mhz: 60000,
                    });
                }
                "zxdg_output_manager_v1" => {
                    state.xdg_output_mgr = Some(
                        registry.bind::<zxdg_output_manager_v1::ZxdgOutputManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                }
                "zwlr_screencopy_manager_v1" => {
                    state.screencopy_mgr = Some(
                        registry.bind::<zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1, _, _>(
                            name,
                            version.min(3),
                            qh,
                            (),
                        ),
                    );
                }
                "zwlr_virtual_pointer_manager_v1" => {
                    state.vptr_mgr = Some(
                        registry
                            .bind::<zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1, _, _>(
                                name,
                                version.min(2),
                                qh,
                                (),
                            ),
                    );
                }
                "zwp_virtual_keyboard_manager_v1" => {
                    state.vkbd_mgr = Some(
                        registry
                            .bind::<zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1, _, _>(
                                name,
                                version.min(1),
                                qh,
                                (),
                            ),
                    );
                }
                _ => {}
            }
        }
    }
}

impl Dispatch<wl_output::WlOutput, usize> for WlrState {
    fn event(
        state: &mut Self,
        _: &wl_output::WlOutput,
        event: wl_output::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            wl_output::Event::Mode {
                width,
                height,
                refresh,
                ..
            } => {
                if entry.width == 0 {
                    entry.width = width.max(0) as u16;
                    entry.height = height.max(0) as u16;
                }
                if refresh > 0 {
                    entry.refresh_mhz = refresh as u32;
                }
            }
            wl_output::Event::Scale { factor } => {
                entry.scale = factor.max(1);
            }
            wl_output::Event::Name { name } => {
                entry.name = name;
            }
            _ => {}
        }
    }
}

impl Dispatch<zxdg_output_v1::ZxdgOutputV1, usize> for WlrState {
    fn event(
        state: &mut Self,
        _: &zxdg_output_v1::ZxdgOutputV1,
        event: zxdg_output_v1::Event,
        &idx: &usize,
        _: &Connection,
        _: &QueueHandle<Self>,
    ) {
        let Some(entry) = state.outputs.get_mut(idx) else {
            return;
        };
        match event {
            zxdg_output_v1::Event::LogicalPosition { x, y } => {
                entry.x = x;
                entry.y = y;
            }
            zxdg_output_v1::Event::LogicalSize { width, height } => {
                if width > 0 && height > 0 {
                    entry.width = width as u16;
                    entry.height = height as u16;
                }
            }
            zxdg_output_v1::Event::Name { name } => {
                entry.name = name;
            }
            _ => {}
        }
    }
}

impl Dispatch<zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1, ()> for WlrState {
    fn event(
        state: &mut Self,
        frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
        event: zwlr_screencopy_frame_v1::Event,
        _: &(),
        _: &Connection,
        qh: &QueueHandle<Self>,
    ) {
        match event {
            zwlr_screencopy_frame_v1::Event::Buffer {
                format,
                width,
                height,
                stride,
            } => {
                let wl_client_fmt = match format {
                    wayland_client::WEnum::Value(f) => f,
                    _ => return,
                };
                // Prefer standard 32-bit XRGB/ARGB/XBGR/ABGR formats
                let supported = matches!(
                    wl_client_fmt,
                    wl_shm::Format::Xrgb8888
                        | wl_shm::Format::Argb8888
                        | wl_shm::Format::Xbgr8888
                        | wl_shm::Format::Abgr8888
                );
                if supported || state.frame_state.buffer_info.is_none() {
                    state.frame_state.buffer_info = Some((wl_client_fmt, width, height, stride));
                }
                // Version 1/2 compositors do not send BufferDone, so trigger copy on v1-v2 immediately
                if frame.version() < 3 && !state.frame_state.copy_requested {
                    trigger_screencopy(state, frame, qh);
                }
            }
            zwlr_screencopy_frame_v1::Event::BufferDone => {
                if !state.frame_state.copy_requested {
                    trigger_screencopy(state, frame, qh);
                }
            }
            zwlr_screencopy_frame_v1::Event::Flags {
                flags: wayland_client::WEnum::Value(f),
            } => {
                state.frame_state.y_invert = f.contains(zwlr_screencopy_frame_v1::Flags::YInvert);
            }
            zwlr_screencopy_frame_v1::Event::Damage {
                x,
                y,
                width,
                height,
            } => {
                if width > 0 && height > 0 {
                    state.frame_state.damage.push(Rect {
                        x: x as u16,
                        y: y as u16,
                        width: width as u16,
                        height: height as u16,
                    });
                }
            }
            zwlr_screencopy_frame_v1::Event::Ready { .. } => {
                state.frame_state.done = true;
            }
            zwlr_screencopy_frame_v1::Event::Failed => {
                state.frame_state.failed = true;
            }
            _ => {}
        }
    }
}

fn trigger_screencopy(
    state: &mut WlrState,
    frame: &zwlr_screencopy_frame_v1::ZwlrScreencopyFrameV1,
    qh: &QueueHandle<WlrState>,
) {
    let Some((fmt, w, h, stride)) = state.frame_state.buffer_info else {
        state.frame_state.failed = true;
        return;
    };
    let Some(ref shm) = state.shm else {
        state.frame_state.failed = true;
        return;
    };

    let needs_realloc = state
        .shm_buf
        .as_ref()
        .is_none_or(|b| b.width != w || b.height != h || b.stride != stride || b.format != fmt);
    if needs_realloc {
        match MemFdBuffer::create(shm, qh, w, h, stride, fmt) {
            Ok(buf) => state.shm_buf = Some(buf),
            Err(e) => {
                warn!("failed to allocate Wayland shm buffer: {e:#}");
                state.frame_state.failed = true;
                return;
            }
        }
    }

    if let Some(ref buf) = state.shm_buf {
        state.frame_state.copy_requested = true;
        frame.copy(&buf.wl_buffer);
    }
}

wayland_client::delegate_noop!(WlrState: ignore wl_shm::WlShm);
wayland_client::delegate_noop!(WlrState: ignore wl_shm_pool::WlShmPool);
wayland_client::delegate_noop!(WlrState: ignore wl_buffer::WlBuffer);
wayland_client::delegate_noop!(WlrState: ignore wl_seat::WlSeat);
wayland_client::delegate_noop!(WlrState: ignore zxdg_output_manager_v1::ZxdgOutputManagerV1);
wayland_client::delegate_noop!(WlrState: ignore zwlr_screencopy_manager_v1::ZwlrScreencopyManagerV1);
wayland_client::delegate_noop!(WlrState: ignore zwlr_virtual_pointer_manager_v1::ZwlrVirtualPointerManagerV1);
wayland_client::delegate_noop!(WlrState: ignore zwlr_virtual_pointer_v1::ZwlrVirtualPointerV1);
wayland_client::delegate_noop!(WlrState: ignore zwp_virtual_keyboard_manager_v1::ZwpVirtualKeyboardManagerV1);
wayland_client::delegate_noop!(WlrState: ignore zwp_virtual_keyboard_v1::ZwpVirtualKeyboardV1);
