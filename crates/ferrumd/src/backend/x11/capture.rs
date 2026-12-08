use std::ptr;

use anyhow::{Context, Result};
use fdp_protocol::codec::Rect;
use fdp_protocol::{DisplayInfo, PixelFormat};
use tracing::{debug, warn};
use x11rb::connection::Connection;
use x11rb::protocol::damage::{ConnectionExt as DamageExt, ReportLevel};
use x11rb::protocol::randr::{self, ConnectionExt as RandrExt};
use x11rb::protocol::shm::ConnectionExt as ShmExt;
use x11rb::protocol::xfixes::ConnectionExt as XfixesExt;
use x11rb::protocol::xproto::{ChangeWindowAttributesAux, ConnectionExt as XprotoExt, ImageFormat};
use x11rb::protocol::Event;
use x11rb::rust_connection::RustConnection;
use xxhash_rust::xxh3::xxh3_64;

use crate::backend::{CapturedFrame, CursorSnapshot};

/// RAII wrapper around a Linux SysV shared memory segment attached to the X11 server via MIT-SHM.
///
/// Marks the segment `IPC_RMID` immediately after attaching so the kernel guarantees zero SHM
/// leaks even if `ferrumd` is killed with `SIGKILL`.
struct ShmSegment {
    seg_id: u32,
    ptr: *mut u8,
    size: usize,
    width: u16,
    height: u16,
}

unsafe impl Send for ShmSegment {}

impl ShmSegment {
    fn create(conn: &RustConnection, width: u16, height: u16) -> Result<Self> {
        let size = usize::from(width) * usize::from(height) * 4;
        let shmid =
            unsafe { libc::shmget(libc::IPC_PRIVATE, size.max(4096), libc::IPC_CREAT | 0o600) };
        if shmid < 0 {
            anyhow::bail!("shmget failed: {}", std::io::Error::last_os_error());
        }

        let ptr = unsafe { libc::shmat(shmid, ptr::null(), 0) };
        if ptr == (-1isize) as *mut libc::c_void {
            unsafe {
                libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
            }
            anyhow::bail!("shmat failed: {}", std::io::Error::last_os_error());
        }

        let seg_id = conn.generate_id()?;
        let attach_res = conn
            .shm_attach(seg_id, shmid as u32, false)
            .map_err(anyhow::Error::from)
            .and_then(|c| c.check().map_err(anyhow::Error::from));

        // Mark IPC_RMID right after X server attaches so cleanup is kernel-guaranteed.
        unsafe {
            libc::shmctl(shmid, libc::IPC_RMID, ptr::null_mut());
        }

        if let Err(e) = attach_res {
            unsafe {
                libc::shmdt(ptr);
            }
            return Err(e).context("X11 MIT-SHM attach failed");
        }

        Ok(Self {
            seg_id,
            ptr: ptr as *mut u8,
            size,
            width,
            height,
        })
    }

    fn as_slice(&self) -> &[u8] {
        unsafe { std::slice::from_raw_parts(self.ptr, self.size) }
    }

    fn detach(self, conn: &RustConnection) {
        let _ = conn.shm_detach(self.seg_id);
        let _ = conn.flush();
        unsafe {
            libc::shmdt(self.ptr as *const libc::c_void);
        }
    }
}

/// X11 screen capture engine supporting MIT-SHM, XDamage, XRandR multi-monitor/resize, and XFixes cursor.
pub struct X11Capturer {
    pub root: u32,
    pub root_width: u16,
    pub root_height: u16,
    pub has_shm: bool,
    pub has_randr: bool,
    pub has_xfixes: bool,
    damage_id: Option<u32>,
    shm: Option<ShmSegment>,
    pending_damage: Vec<Rect>,
    force_full_damage: bool,
    frames_since_full_scan: u32,
}

impl X11Capturer {
    pub fn init(conn: &RustConnection, screen_num: usize) -> Result<Self> {
        let screen = &conn.setup().roots[screen_num];
        let root = screen.root;
        let root_depth = screen.root_depth;
        let root_width = screen.width_in_pixels;
        let root_height = screen.height_in_pixels;

        let has_shm = conn
            .shm_query_version()
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let has_damage = conn
            .damage_query_version(1, 1)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let has_randr = conn
            .randr_query_version(1, 4)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let has_xfixes = conn
            .xfixes_query_version(4, 0)
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some();

        let mut damage_id = None;
        if has_damage {
            if let Ok(id) = conn.generate_id() {
                if let Ok(cookie) = conn.damage_create(id, root, ReportLevel::RAW_RECTANGLES) {
                    if cookie.check().is_ok() {
                        damage_id = Some(id);
                    }
                }
            }
        }

        let shm = if has_shm {
            match ShmSegment::create(conn, root_width, root_height) {
                Ok(seg) => Some(seg),
                Err(e) => {
                    warn!("MIT-SHM creation failed (falling back to XGetImage): {e:#}");
                    None
                }
            }
        } else {
            None
        };

        debug!(
            "X11 capturer initialized: root={}x{} depth={} shm={} damage={} randr={} xfixes={}",
            root_width,
            root_height,
            root_depth,
            shm.is_some(),
            damage_id.is_some(),
            has_randr,
            has_xfixes
        );

        Ok(Self {
            root,
            root_width,
            root_height,
            has_shm: shm.is_some(),
            has_randr,
            has_xfixes,
            damage_id,
            shm,
            pending_damage: Vec::new(),
            force_full_damage: true,
            frames_since_full_scan: 0,
        })
    }

    /// Detect whether this X11 display is actually Xwayland (whose root window returns
    /// all-zero black pixels on Wayland compositors while XFixes still returns a cursor).
    pub fn is_xwayland(&self, conn: &RustConnection, displays: &[DisplayInfo]) -> bool {
        if displays
            .iter()
            .any(|d| d.name.to_ascii_uppercase().starts_with("XWAYLAND"))
        {
            return true;
        }
        conn.query_extension(b"XWAYLAND")
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.present)
    }

    /// Paint a solid RGB background on the root window (used for headless virtual sessions
    /// so bare Xvfb / bare WMs never appear indistinguishable from a black-screen error).
    pub fn paint_solid_background(&mut self, conn: &RustConnection, rgb_pixel: u32) {
        let aux = ChangeWindowAttributesAux::new().background_pixel(rgb_pixel);
        if conn.change_window_attributes(self.root, &aux).is_ok() {
            let _ = conn.clear_area(false, self.root, 0, 0, 0, 0);
            let _ = conn.flush();
            self.force_full_damage = true;
        }
    }

    pub fn backend_label(&self) -> &'static str {
        if self.shm.is_some() {
            "x11-shm"
        } else {
            "x11-getimage"
        }
    }

    /// Query active monitors via XRandR, falling back to the single X11 root screen.
    pub fn query_displays(&mut self, conn: &RustConnection) -> Result<Vec<DisplayInfo>> {
        if let Ok(geom) = conn.get_geometry(self.root)?.reply() {
            if geom.width != self.root_width || geom.height != self.root_height {
                self.root_width = geom.width;
                self.root_height = geom.height;
                self.force_full_damage = true;
            }
        }

        if self.has_randr {
            if let Ok(list) = self.query_randr_displays(conn) {
                if !list.is_empty() {
                    return Ok(list);
                }
            }
        }

        Ok(vec![DisplayInfo {
            id: 0,
            name: "X11-Root".to_string(),
            x: 0,
            y: 0,
            width: self.root_width,
            height: self.root_height,
            scale_millifactor: 1000,
            refresh_mhz: 60000,
            is_primary: true,
        }])
    }

    fn query_randr_displays(&self, conn: &RustConnection) -> Result<Vec<DisplayInfo>> {
        let res = conn
            .randr_get_screen_resources_current(self.root)?
            .reply()?;
        let primary_output = conn
            .randr_get_output_primary(self.root)
            .ok()
            .and_then(|c| c.reply().ok())
            .map(|r| r.output)
            .unwrap_or(0);

        let mut displays = Vec::new();
        for (idx, &output) in res.outputs.iter().enumerate() {
            let Ok(info) = conn
                .randr_get_output_info(output, res.config_timestamp)?
                .reply()
            else {
                continue;
            };
            if info.crtc == 0 || info.connection != randr::Connection::CONNECTED {
                continue;
            }
            let Ok(crtc) = conn
                .randr_get_crtc_info(info.crtc, res.config_timestamp)?
                .reply()
            else {
                continue;
            };
            if crtc.width == 0 || crtc.height == 0 {
                continue;
            }
            let name = String::from_utf8_lossy(&info.name).into_owned();
            let refresh_mhz = res
                .modes
                .iter()
                .find(|m| m.id == crtc.mode)
                .map(|m| {
                    let pixels = u64::from(m.htotal) * u64::from(m.vtotal);
                    (u64::from(m.dot_clock) * 1000)
                        .checked_div(pixels)
                        .map(|v| v as u32)
                        .unwrap_or(60000)
                })
                .unwrap_or(60000);

            displays.push(DisplayInfo {
                id: idx as u32,
                name,
                x: i32::from(crtc.x),
                y: i32::from(crtc.y),
                width: crtc.width,
                height: crtc.height,
                scale_millifactor: 1000,
                refresh_mhz,
                is_primary: output == primary_output || displays.is_empty(),
            });
        }
        Ok(displays)
    }

    /// Drain pending X11 events (accumulating XDamage dirty rectangles).
    pub fn drain_events(&mut self, conn: &RustConnection) {
        while let Ok(Some(ev)) = conn.poll_for_event() {
            match ev {
                Event::DamageNotify(d) => {
                    let x = d.area.x.max(0) as u16;
                    let y = d.area.y.max(0) as u16;
                    let width = d.area.width.min(self.root_width.saturating_sub(x));
                    let height = d.area.height.min(self.root_height.saturating_sub(y));
                    if width > 0 && height > 0 {
                        self.pending_damage.push(Rect {
                            x,
                            y,
                            width,
                            height,
                        });
                    }
                }
                Event::RandrScreenChangeNotify(sc) => {
                    self.root_width = sc.width;
                    self.root_height = sc.height;
                    self.force_full_damage = true;
                }
                _ => {}
            }
        }
        if let Some(dmg_id) = self.damage_id {
            if !self.pending_damage.is_empty() {
                let _ = conn.damage_subtract(dmg_id, 0u32, 0u32);
            }
        }
    }

    /// Capture a rectangular display (or the entire root screen) into a [`CapturedFrame`].
    pub fn capture(
        &mut self,
        conn: &RustConnection,
        target: &DisplayInfo,
    ) -> Result<CapturedFrame> {
        self.drain_events(conn);

        let cap_x = target.x.max(0) as i16;
        let cap_y = target.y.max(0) as i16;
        let cap_w = target.width;
        let cap_h = target.height;

        // Reallocate SHM segment if target dimensions changed
        if self.has_shm {
            let needs_realloc = self
                .shm
                .as_ref()
                .is_none_or(|s| s.width != cap_w || s.height != cap_h);
            if needs_realloc {
                if let Some(old) = self.shm.take() {
                    old.detach(conn);
                }
                match ShmSegment::create(conn, cap_w, cap_h) {
                    Ok(seg) => self.shm = Some(seg),
                    Err(e) => {
                        warn!("MIT-SHM resize fallback to XGetImage: {e:#}");
                        self.has_shm = false;
                    }
                }
            }
        }

        let pixels = if let Some(ref seg) = self.shm {
            let reply = conn
                .shm_get_image(
                    self.root,
                    cap_x,
                    cap_y,
                    cap_w,
                    cap_h,
                    !0u32,
                    ImageFormat::Z_PIXMAP.into(),
                    seg.seg_id,
                    0,
                )?
                .reply()?;
            let expected = usize::from(cap_w) * usize::from(cap_h) * 4;
            let raw = seg.as_slice();
            if reply.size as usize >= expected && raw.len() >= expected {
                raw[..expected].to_vec()
            } else {
                self.fallback_get_image(conn, cap_x, cap_y, cap_w, cap_h)?
            }
        } else {
            self.fallback_get_image(conn, cap_x, cap_y, cap_w, cap_h)?
        };

        // Periodically run a full XXH3 tile scan (every 10 frames or whenever XDamage reports
        // nothing). HybridTileEncoder skips unchanged tiles via XXH3-64 (~0.4ms for 1080p, 0 wire
        // bytes when static), guaranteeing redirected compositor overlays and late-starting
        // virtual WMs can never freeze on an initial black frame!
        self.frames_since_full_scan = self.frames_since_full_scan.saturating_add(1);
        let damage_rects = if self.force_full_damage
            || self.damage_id.is_none()
            || self.pending_damage.is_empty()
            || self.frames_since_full_scan >= 10
        {
            self.force_full_damage = false;
            self.frames_since_full_scan = 0;
            self.pending_damage.clear();
            None
        } else {
            let mut mapped = Vec::new();
            for r in self.pending_damage.drain(..) {
                let rx = i32::from(r.x) - target.x;
                let ry = i32::from(r.y) - target.y;
                if rx < i32::from(cap_w)
                    && ry < i32::from(cap_h)
                    && rx + i32::from(r.width) > 0
                    && ry + i32::from(r.height) > 0
                {
                    let clamped_x = rx.max(0) as u16;
                    let clamped_y = ry.max(0) as u16;
                    let right = (rx + i32::from(r.width)).min(i32::from(cap_w)) as u16;
                    let bottom = (ry + i32::from(r.height)).min(i32::from(cap_h)) as u16;
                    if right > clamped_x && bottom > clamped_y {
                        mapped.push(Rect {
                            x: clamped_x,
                            y: clamped_y,
                            width: right - clamped_x,
                            height: bottom - clamped_y,
                        });
                    }
                }
            }
            if mapped.is_empty() {
                None
            } else {
                Some(mapped)
            }
        };

        Ok(CapturedFrame {
            display_id: target.id,
            width: cap_w,
            height: cap_h,
            stride_bytes: usize::from(cap_w) * 4,
            format: PixelFormat::Bgrx8888,
            pixels,
            damage_rects,
        })
    }

    fn fallback_get_image(
        &self,
        conn: &RustConnection,
        x: i16,
        y: i16,
        width: u16,
        height: u16,
    ) -> Result<Vec<u8>> {
        let reply = conn
            .get_image(ImageFormat::Z_PIXMAP, self.root, x, y, width, height, !0u32)?
            .reply()?;
        Ok(reply.data)
    }

    /// Capture current X11 cursor bitmap and hotspot via XFixes.
    pub fn capture_cursor(&self, conn: &RustConnection) -> Result<Option<CursorSnapshot>> {
        if !self.has_xfixes {
            return Ok(None);
        }
        let reply = conn.xfixes_get_cursor_image()?.reply()?;
        let mut rgba = Vec::with_capacity(reply.cursor_image.len() * 4);
        for &argb in &reply.cursor_image {
            let a = ((argb >> 24) & 0xFF) as u8;
            let r = ((argb >> 16) & 0xFF) as u8;
            let g = ((argb >> 8) & 0xFF) as u8;
            let b = (argb & 0xFF) as u8;
            // Un-premultiply alpha cleanly for standard straight RGBA clients
            let (ur, ug, ub) = if a > 0 && a < 255 {
                let af = f32::from(a) / 255.0;
                (
                    (f32::from(r) / af).min(255.0) as u8,
                    (f32::from(g) / af).min(255.0) as u8,
                    (f32::from(b) / af).min(255.0) as u8,
                )
            } else {
                (r, g, b)
            };
            rgba.extend_from_slice(&[ur, ug, ub, a]);
        }
        let hash = xxh3_64(&rgba);
        Ok(Some(CursorSnapshot {
            visible: reply.width > 0 && reply.height > 0,
            hash,
            x: reply.x,
            y: reply.y,
            width: reply.width,
            height: reply.height,
            hotspot_x: reply.xhot,
            hotspot_y: reply.yhot,
            rgba,
        }))
    }

    /// Dynamically switch monitor resolution using XRandR (matches existing mode or registers
    /// a new synthetic mode for virtual / Xvfb / dummy outputs).
    ///
    /// Preserves the previous CRTC configuration and rolls back cleanly if mode application fails,
    /// and always refreshes `config_timestamp` after disabling CRTC to avoid `INVALID_CONFIG_TIME`
    /// blank screens!
    pub fn resize_display(
        &mut self,
        conn: &RustConnection,
        width: u16,
        height: u16,
    ) -> Result<bool> {
        if !self.has_randr || width < 320 || height < 240 {
            return Ok(false);
        }
        if width == self.root_width && height == self.root_height {
            return Ok(false);
        }

        let res = conn
            .randr_get_screen_resources_current(self.root)?
            .reply()?;
        let Some(&output) = res.outputs.first() else {
            return Ok(false);
        };
        let out_info = conn
            .randr_get_output_info(output, res.config_timestamp)?
            .reply()?;
        let crtc_id = if out_info.crtc != 0 {
            out_info.crtc
        } else if let Some(&c) = res.crtcs.first() {
            c
        } else {
            return Ok(false);
        };

        // Snapshot previous CRTC & screen state so we can rollback cleanly on any failure
        let prev_crtc = conn
            .randr_get_crtc_info(crtc_id, res.config_timestamp)
            .ok()
            .and_then(|c| c.reply().ok());
        let prev_root_w = self.root_width;
        let prev_root_h = self.root_height;

        // Find existing mode matching requested width x height, or create a synthetic mode.
        let mode_id = if let Some(m) = res
            .modes
            .iter()
            .find(|m| m.width == width && m.height == height)
        {
            m.id
        } else {
            let mode_name = format!("FDP_{width}x{height}");
            let htotal = width.saturating_add(160);
            let vtotal = height.saturating_add(40);
            let dot_clock = u32::from(htotal) * u32::from(vtotal) * 60;
            let mode_info = randr::ModeInfo {
                id: 0,
                width,
                height,
                dot_clock,
                hsync_start: width.saturating_add(48),
                hsync_end: width.saturating_add(96),
                htotal,
                hskew: 0,
                vsync_start: height.saturating_add(3),
                vsync_end: height.saturating_add(10),
                vtotal,
                name_len: mode_name.len() as u16,
                mode_flags: randr::ModeFlag::HSYNC_POSITIVE | randr::ModeFlag::VSYNC_POSITIVE,
            };
            let created = conn
                .randr_create_mode(self.root, mode_info, mode_name.as_bytes())?
                .reply()?;
            if let Ok(cookie) = conn.randr_add_output_mode(output, created.mode) {
                let _ = cookie.check();
            }
            created.mode
        };

        let mm_w = ((u32::from(width) * 254) / 960).max(1);
        let mm_h = ((u32::from(height) * 254) / 960).max(1);

        // Refresh config_timestamp before disabling CRTC (mode creation updates config_timestamp!)
        let res_pre = conn
            .randr_get_screen_resources_current(self.root)?
            .reply()?;

        // Temporarily disable CRTC so RRSetScreenSize can shrink or grow freely
        let _ = conn
            .randr_set_crtc_config(
                crtc_id,
                x11rb::CURRENT_TIME,
                res_pre.config_timestamp,
                0,
                0,
                0,
                randr::Rotation::ROTATE0,
                &[],
            )?
            .reply();

        let screen_ok = conn
            .randr_set_screen_size(self.root, width, height, mm_w, mm_h)
            .ok()
            .and_then(|c| c.check().ok())
            .is_some();

        // CRITICAL: Re-fetch fresh config_timestamp after CRTC disable + SetScreenSize!
        // Reusing stale config_timestamp fails with SetConfig::INVALID_CONFIG_TIME and leaves
        // the monitor CRTC turned OFF (black screen)!
        let res_post = conn
            .randr_get_screen_resources_current(self.root)?
            .reply()?;

        let apply_ok = if screen_ok {
            conn.randr_set_crtc_config(
                crtc_id,
                x11rb::CURRENT_TIME,
                res_post.config_timestamp,
                0,
                0,
                mode_id,
                randr::Rotation::ROTATE0,
                &[output],
            )
            .ok()
            .and_then(|c| c.reply().ok())
            .is_some_and(|r| r.status == randr::SetConfig::SUCCESS)
        } else {
            false
        };

        if apply_ok {
            self.root_width = width;
            self.root_height = height;
            self.force_full_damage = true;
            debug!("XRandR resized display to {width}x{height}");
            return Ok(true);
        }

        // Rollback to previous CRTC configuration so we NEVER leave a disabled/black display!
        warn!(
            "XRandR resize to {width}x{height} rejected by server; restoring {}x{}",
            prev_root_w, prev_root_h
        );
        let prev_mm_w = ((u32::from(prev_root_w) * 254) / 960).max(1);
        let prev_mm_h = ((u32::from(prev_root_h) * 254) / 960).max(1);
        if let Ok(cookie) =
            conn.randr_set_screen_size(self.root, prev_root_w, prev_root_h, prev_mm_w, prev_mm_h)
        {
            let _ = cookie.check();
        }
        if let Some(prev) = prev_crtc {
            if prev.mode != 0 && !prev.outputs.is_empty() {
                if let Some(res_rb) = conn
                    .randr_get_screen_resources_current(self.root)
                    .ok()
                    .and_then(|c| c.reply().ok())
                {
                    let _ = conn.randr_set_crtc_config(
                        crtc_id,
                        x11rb::CURRENT_TIME,
                        res_rb.config_timestamp,
                        prev.x,
                        prev.y,
                        prev.mode,
                        prev.rotation,
                        &prev.outputs,
                    );
                    let _ = conn.flush();
                }
            }
        }
        self.force_full_damage = true;
        Ok(false)
    }

    pub fn cleanup(mut self, conn: &RustConnection) {
        if let Some(seg) = self.shm.take() {
            seg.detach(conn);
        }
        if let Some(dmg_id) = self.damage_id.take() {
            let _ = conn.damage_destroy(dmg_id);
        }
    }
}
