pub mod pipewire;
pub mod portal;
pub mod spa_pod;

use std::time::Duration;

use anyhow::{Context, Result};
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, PointerButton, PointerMove, PointerScroll,
};

use crate::backend::clipboard_cli::{read_clipboard_via_cli, write_clipboard_via_cli};
use crate::backend::wayland_portal::pipewire::{PipeWireApi, PipeWireReceiver};
use crate::backend::wayland_portal::portal::PortalSession;
use crate::backend::{CapturedFrame, DesktopBackend};
use crate::session::SessionContext;

/// Wayland XDG Desktop Portal + runtime-loaded PipeWire backend.
///
/// Works seamlessly across GNOME (Mutter), KDE Plasma (KWin), COSMIC, Ubuntu Wayland,
/// Fedora Wayland, Debian Wayland, and other freedesktop portal compositors with zero
/// compile-time `libdbus` or `libpipewire` link dependencies.
/// Kernel uinput injection is usable only when both the creator node and the evdev consumer side
/// exist. WSL2 exposes `/dev/uinput` but has no `/dev/input/event*`, so it must not be preferred.
pub(crate) fn uinput_available() -> bool {
    let evdev_present = std::fs::read_dir("/dev/input")
        .map(|entries| {
            entries.flatten().any(|e| {
                e.file_name()
                    .to_str()
                    .is_some_and(|n| n.starts_with("event"))
            })
        })
        .unwrap_or(false);
    evdev_present
        && std::fs::OpenOptions::new()
            .write(true)
            .open("/dev/uinput")
            .is_ok()
}

pub struct WaylandPortalBackend {
    portal: PortalSession,
    receiver: PipeWireReceiver,
    /// Kernel-level injector used when the portal session is ScreenCast-only (no portal input).
    uinput: Option<crate::backend::drm_kms::uinput::UinputDevice>,
    last_frame: Option<CapturedFrame>,
    last_clipboard: Option<String>,
}

impl WaylandPortalBackend {
    pub fn connect(_ctx: &SessionContext) -> Result<Self> {
        // Pre-load PipeWire BEFORE triggering the interactive XDG Desktop Portal dialog so
        // static-musl builds or hosts missing `libpipewire-0.3.so.0` fail immediately with
        // a clear actionable message instead of prompting the user first.
        let pw_api = PipeWireApi::load()?;
        let (portal, pw_fd) = PortalSession::open()?;
        let primary = portal
            .streams
            .first()
            .context("Portal session did not expose any monitor stream")?;
        let receiver = PipeWireReceiver::connect_with_api(
            pw_api,
            pw_fd,
            primary.node_id,
            primary.display.id,
            u32::from(crate::config::MAX_FPS),
        )?;

        // ScreenCast-only sessions carry no portal input channel; drive the desktop through
        // kernel uinput instead (physical-device semantics, lock-screen capable).
        let uinput = if portal.has_input {
            None
        } else {
            crate::backend::drm_kms::uinput::UinputDevice::open().ok()
        };

        Ok(Self {
            portal,
            receiver,
            uinput,
            last_frame: None,
            last_clipboard: None,
        })
    }
}

impl DesktopBackend for WaylandPortalBackend {
    fn name(&self) -> &'static str {
        "wayland-portal-pipewire"
    }

    fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::all_standard();
        caps = Capabilities(caps.0 & !Capabilities::DYNAMIC_RESIZE);
        caps
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        let mut displays: Vec<DisplayInfo> = self
            .portal
            .streams
            .iter()
            .map(|s| s.display.clone())
            .collect();
        // Update reported geometry once PipeWire delivers negotiated stream dimensions
        if let Some(ref frame) = self.last_frame {
            if let Some(d) = displays.first_mut() {
                d.width = frame.width;
                d.height = frame.height;
            }
        }
        Ok(displays)
    }

    fn capture_frame(&mut self, _display_id: Option<u32>) -> Result<Option<CapturedFrame>> {
        if let Some(frame) = self.receiver.take_latest_frame() {
            self.portal
                .update_stream_pixel_size(frame.display_id, frame.width, frame.height);
            self.last_frame = Some(frame.clone());
            return Ok(Some(frame));
        }
        Ok(None)
    }

    fn wait_for_frame(&mut self, timeout: Duration) -> bool {
        self.receiver.wait_for_frame(timeout)
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_move(ev);
        }
        self.portal.notify_pointer_move(ev)
    }

    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_button(ev);
        }
        self.portal.notify_pointer_button(ev)
    }

    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.pointer_scroll(ev);
        }
        self.portal.notify_pointer_scroll(ev)
    }

    fn inject_key(&mut self, ev: KeyEvent) -> Result<()> {
        if let Some(ref mut u) = self.uinput {
            return u.key_event(ev);
        }
        self.portal.notify_key(ev)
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
