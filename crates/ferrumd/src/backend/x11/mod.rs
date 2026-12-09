pub mod capture;
pub mod clipboard;
pub mod input;

use anyhow::{bail, Context, Result};
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, PointerButton, PointerMove, PointerScroll, ResizeRequest,
};
use x11rb::rust_connection::RustConnection;

use crate::backend::x11::capture::X11Capturer;
use crate::backend::x11::clipboard::X11Clipboard;
use crate::backend::x11::input::X11InputInjector;
use crate::backend::{CapturedFrame, CursorSnapshot, DesktopBackend};

/// 100% pure-Rust X11 backend (`x11rb`) with zero `libX11`/`libxcb` dynamic library dependencies.
///
/// Supports GNOME-X11, KDE Plasma-X11, XFCE, MATE, Cinnamon, LXQt, LXDE, i3, Openbox,
/// Deepin (DDE), UKUI (Kylin), Budgie, Unity, and virtual Xvfb sessions.
pub struct X11Backend {
    conn: RustConnection,
    capturer: Option<X11Capturer>,
    input: X11InputInjector,
    /// Kernel-level `/dev/uinput` injector (root/system-service mode): works on the lock screen
    /// and independently of XTest, exactly like a physical keyboard/mouse.
    uinput: Option<crate::backend::drm_kms::uinput::UinputDevice>,
    clipboard: X11Clipboard,
    cached_displays: Vec<DisplayInfo>,
}

impl X11Backend {
    pub fn connect_checked(display_name: Option<&str>, allow_xwayland: bool) -> Result<Self> {
        let (conn, screen_num) = RustConnection::connect(display_name)
            .with_context(|| format!("failed to connect to X11 display {:?}", display_name))?;
        let mut capturer = X11Capturer::init(&conn, screen_num)?;
        let cached_displays = capturer.query_displays(&conn)?;

        if !allow_xwayland && capturer.is_xwayland(&conn, &cached_displays) {
            capturer.cleanup(&conn);
            bail!(
                "X11 display {:?} is Xwayland (capturing Xwayland's root window produces a black screen on Wayland compositors); use wayland-portal, wayland-wlr, drm-kms, or --virtual-session instead",
                display_name
            );
        }

        let input = X11InputInjector::init(&conn, capturer.root)?;
        // Kernel uinput is only preferred when the evdev consumer side exists (real Linux with
        // /dev/input/event*). WSL2 exposes /dev/uinput but has no evdev handlers, so XTest must
        // remain the injector there. On real hardware uinput gives physical-device semantics
        // and lock-screen capability.
        let evdev_present = std::path::Path::new("/dev/input")
            .read_dir()
            .map(|mut d| {
                d.any(|e| {
                    e.ok().is_some_and(|e| {
                        e.file_name()
                            .to_str()
                            .is_some_and(|n| n.starts_with("event"))
                    })
                })
            })
            .unwrap_or(false);
        let uinput = if evdev_present {
            crate::backend::drm_kms::uinput::UinputDevice::open().ok()
        } else {
            None
        };

        Ok(Self {
            conn,
            capturer: Some(capturer),
            input,
            uinput,
            clipboard: X11Clipboard::new(),
            cached_displays,
        })
    }

    pub fn paint_virtual_backdrop(&mut self, rgb_pixel: u32) {
        if let Some(ref mut cap) = self.capturer {
            cap.paint_solid_background(&self.conn, rgb_pixel);
        }
    }
}

impl Drop for X11Backend {
    fn drop(&mut self) {
        if let Some(cap) = self.capturer.take() {
            cap.cleanup(&self.conn);
        }
    }
}

impl DesktopBackend for X11Backend {
    fn name(&self) -> &'static str {
        self.capturer
            .as_ref()
            .map(X11Capturer::backend_label)
            .unwrap_or("x11")
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::all_standard();
        if let Some(ref cap) = self.capturer {
            if !cap.has_randr {
                caps = Capabilities(caps.0 & !Capabilities::DYNAMIC_RESIZE);
            }
            if !cap.has_xfixes {
                caps = Capabilities(caps.0 & !Capabilities::CURSOR_SHAPE);
            }
        }
        caps
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        let conn = &self.conn;
        let list = self
            .capturer
            .as_mut()
            .expect("capturer alive")
            .query_displays(conn)?;
        self.cached_displays = list.clone();
        Ok(list)
    }

    fn capture_frame(&mut self, display_id: Option<u32>) -> Result<Option<CapturedFrame>> {
        if self.cached_displays.is_empty() {
            self.displays()?;
        }
        let target = match display_id {
            Some(id) => self
                .cached_displays
                .iter()
                .find(|d| d.id == id)
                .or_else(|| self.cached_displays.first())
                .cloned(),
            None => self.cached_displays.first().cloned(),
        };
        let Some(target) = target else {
            return Ok(None);
        };
        let conn = &self.conn;
        let frame = self
            .capturer
            .as_mut()
            .expect("capturer alive")
            .capture(conn, &target)?;
        Ok(Some(frame))
    }

    fn capture_cursor(&mut self) -> Result<Option<CursorSnapshot>> {
        let conn = &self.conn;
        self.capturer
            .as_ref()
            .expect("capturer alive")
            .capture_cursor(conn)
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_move(ev);
        }
        self.input
            .pointer_move(&self.conn, ev, &self.cached_displays)
    }

    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_button(ev);
        }
        self.input.pointer_button(&self.conn, ev)
    }

    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_scroll(ev);
        }
        self.input.pointer_scroll(&self.conn, ev)
    }

    fn inject_key(&mut self, ev: KeyEvent) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.key_event(ev);
        }
        self.input.key_event(&self.conn, ev)
    }

    fn resize_display(&mut self, req: ResizeRequest) -> Result<bool> {
        let conn = &self.conn;
        let cap = self.capturer.as_mut().expect("capturer alive");
        let ok = cap.resize_display(conn, req.width, req.height)?;
        if ok {
            self.cached_displays = cap.query_displays(conn)?;
        }
        Ok(ok)
    }

    fn read_clipboard_text(&mut self) -> Result<Option<String>> {
        self.clipboard.read_text()
    }

    fn write_clipboard_text(&mut self, text: &str) -> Result<()> {
        self.clipboard.write_text(text)
    }
}
