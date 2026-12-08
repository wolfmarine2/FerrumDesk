pub mod clipboard_cli;
pub mod drm_kms;
pub mod virtual_session;
pub mod wayland_portal;
pub mod wayland_wlr;
pub mod x11;

use anyhow::{bail, Result};
use fdp_protocol::codec::Rect;
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, PixelFormat, PointerButton, PointerMove, PointerScroll,
    ResizeRequest,
};
use tracing::{info, warn};

use crate::config::{BackendChoice, CliArgs};
use crate::session::{DisplayServerKind, SessionContext};

/// Concrete backend implementation identifier.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackendKind {
    X11,
    WaylandWlr,
    WaylandPortal,
    DrmKms,
    Virtual,
}

impl BackendKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::X11 => "x11",
            Self::WaylandWlr => "wayland-wlr",
            Self::WaylandPortal => "wayland-portal",
            Self::DrmKms => "drm-kms",
            Self::Virtual => "virtual",
        }
    }
}

/// Raw frame captured from a Linux desktop backend.
#[derive(Debug, Clone)]
pub struct CapturedFrame {
    pub display_id: u32,
    pub width: u16,
    pub height: u16,
    pub stride_bytes: usize,
    pub format: PixelFormat,
    pub pixels: Vec<u8>,
    /// Optional dirty damage regions (from XDamage or Wayland screencopy) to accelerate tile hashing.
    pub damage_rects: Option<Vec<Rect>>,
}

/// Captured pointer cursor bitmap & hotspot.
#[derive(Debug, Clone)]
pub struct CursorSnapshot {
    pub visible: bool,
    pub hash: u64,
    pub x: i16,
    pub y: i16,
    pub width: u16,
    pub height: u16,
    pub hotspot_x: u16,
    pub hotspot_y: u16,
    pub rgba: Vec<u8>,
}

/// Unified abstraction over every supported Linux desktop environment backend.
pub trait DesktopBackend: Send {
    /// Human-readable backend label reported in `ServerHello` and `ServerStats`.
    fn name(&self) -> &'static str;

    /// Supported FDP feature capabilities for this backend.
    fn capabilities(&self) -> Capabilities;

    /// Return current monitor topology.
    fn displays(&mut self) -> Result<Vec<DisplayInfo>>;

    /// Capture one frame for the requested display (or primary/virtual combined screen if `None`).
    /// Returns `Ok(None)` if no new frame is ready yet (e.g. non-blocking PipeWire/Wayland poll).
    fn capture_frame(&mut self, display_id: Option<u32>) -> Result<Option<CapturedFrame>>;

    /// Poll current cursor image and position if supported.
    fn capture_cursor(&mut self) -> Result<Option<CursorSnapshot>> {
        Ok(None)
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()>;
    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()>;
    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()>;
    fn inject_key(&mut self, ev: KeyEvent) -> Result<()>;

    /// Inject UTF-8 text (e.g. CJK IME text). Default implementation decomposes into KeySym presses.
    fn inject_text(&mut self, text: &str) -> Result<()> {
        for ch in text.chars() {
            let keysym = fdp_protocol::keysym::char_to_keysym(ch);
            let evdev = fdp_protocol::keysym::keysym_to_evdev(keysym).unwrap_or(0);
            self.inject_key(KeyEvent {
                keysym,
                evdev_keycode: evdev,
                pressed: true,
                modifiers: Default::default(),
            })?;
            self.inject_key(KeyEvent {
                keysym,
                evdev_keycode: evdev,
                pressed: false,
                modifiers: Default::default(),
            })?;
        }
        Ok(())
    }

    /// Attempt to dynamically resize the target display; returns `Ok(true)` if resized.
    fn resize_display(&mut self, _req: ResizeRequest) -> Result<bool> {
        Ok(false)
    }

    /// Poll system clipboard UTF-8 text if available.
    fn read_clipboard_text(&mut self) -> Result<Option<String>> {
        Ok(None)
    }

    /// Update system clipboard UTF-8 text.
    fn write_clipboard_text(&mut self, _text: &str) -> Result<()> {
        Ok(())
    }
}

/// Compute the deterministic ordered list of backends to attempt for a given Linux environment.
pub fn ordered_backend_candidates(
    ctx: &SessionContext,
    choice: BackendChoice,
    fallback_virtual: bool,
) -> Vec<BackendKind> {
    match choice {
        BackendChoice::X11 => return vec![BackendKind::X11],
        BackendChoice::WaylandWlr => return vec![BackendKind::WaylandWlr],
        BackendChoice::WaylandPortal => return vec![BackendKind::WaylandPortal],
        BackendChoice::DrmKms => return vec![BackendKind::DrmKms],
        BackendChoice::Virtual => return vec![BackendKind::Virtual],
        BackendChoice::Auto => {}
    }

    let mut chain = Vec::new();
    match ctx.display_server {
        DisplayServerKind::X11 => {
            chain.push(BackendKind::X11);
            if ctx.has_drm_device {
                chain.push(BackendKind::DrmKms);
            }
            if fallback_virtual && ctx.has_xvfb {
                chain.push(BackendKind::Virtual);
            }
        }
        DisplayServerKind::Wayland => {
            if ctx.uid == 0 && ctx.has_drm_device {
                // Root SSH sessions typically cannot interactively approve a user's Wayland Portal
                // dialog, whereas root has CAP_SYS_ADMIN for zero-prompt DRM/KMS scanout capture!
                chain.push(BackendKind::DrmKms);
            }
            if ctx.desktop_env.is_wlroots_family() {
                chain.push(BackendKind::WaylandWlr);
                if ctx.dbus_session_bus_address.is_some() && ctx.has_libpipewire {
                    chain.push(BackendKind::WaylandPortal);
                }
            } else {
                // GNOME (Mutter), KDE Plasma (KWin), COSMIC, Deepin, UKUI, Generic Wayland
                if ctx.dbus_session_bus_address.is_some() {
                    chain.push(BackendKind::WaylandPortal);
                }
                chain.push(BackendKind::WaylandWlr);
            }
            if ctx.uid != 0 && ctx.has_drm_device {
                chain.push(BackendKind::DrmKms);
            }
            if fallback_virtual && ctx.has_xvfb {
                chain.push(BackendKind::Virtual);
            }
        }
        DisplayServerKind::Headless => {
            if fallback_virtual && ctx.has_xvfb {
                chain.push(BackendKind::Virtual);
            }
            if ctx.has_drm_device {
                chain.push(BackendKind::DrmKms);
            }
        }
    }

    chain
}

/// Attempt each backend in priority order until one initializes cleanly.
pub fn open_best_backend(ctx: &SessionContext, args: &CliArgs) -> Result<Box<dyn DesktopBackend>> {
    ctx.apply_to_process_env();
    let chain = ordered_backend_candidates(ctx, args.effective_backend(), args.fallback_virtual);
    if chain.is_empty() {
        bail!(
            "no compatible Linux desktop backend available (display_server={}, desktop_env={}, xvfb={}, drm={}). \
             Install Xvfb for headless virtual sessions or specify --display / --wayland-display.",
            ctx.display_server,
            ctx.desktop_env,
            ctx.has_xvfb,
            ctx.has_drm_device
        );
    }

    let mut errors = Vec::new();
    for kind in chain {
        info!(
            "attempting desktop backend '{}' (detected: {} on {})",
            kind.as_str(),
            ctx.desktop_env,
            ctx.display_server
        );
        let allow_xwayland = args.effective_backend() == BackendChoice::X11;
        let attempt: Result<Box<dyn DesktopBackend>> = match kind {
            BackendKind::X11 => {
                x11::X11Backend::connect_checked(ctx.display.as_deref(), allow_xwayland)
                    .map(|b| Box::new(b) as Box<dyn DesktopBackend>)
            }
            BackendKind::WaylandWlr => wayland_wlr::WaylandWlrBackend::connect(ctx)
                .map(|b| Box::new(b) as Box<dyn DesktopBackend>),
            BackendKind::WaylandPortal => wayland_portal::WaylandPortalBackend::connect(ctx)
                .map(|b| Box::new(b) as Box<dyn DesktopBackend>),
            BackendKind::DrmKms => {
                drm_kms::DrmKmsBackend::open().map(|b| Box::new(b) as Box<dyn DesktopBackend>)
            }
            BackendKind::Virtual => virtual_session::VirtualSessionBackend::launch(args)
                .map(|b| Box::new(b) as Box<dyn DesktopBackend>),
        };

        match attempt {
            Ok(backend) => {
                info!("initialized desktop backend '{}'", backend.name());
                return Ok(backend);
            }
            Err(err) => {
                warn!("backend '{}' unavailable: {err:#}", kind.as_str());
                errors.push(format!("{}: {err:#}", kind.as_str()));
            }
        }
    }

    bail!(
        "all desktop backends failed to initialize:\n  - {}",
        errors.join("\n  - ")
    )
}
