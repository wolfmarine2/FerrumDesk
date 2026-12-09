pub mod clipboard_cli;
pub mod drm_kms;
pub mod virtual_session;
pub mod wayland_portal;
pub mod wayland_wlr;
pub mod x11;

use std::time::Duration;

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

    /// Hand a frame back once it has been encoded. Backends that copy every frame into a fresh
    /// buffer reuse it for the next capture instead of allocating again (a 4K frame is 31 MiB);
    /// the default simply drops it.
    fn recycle_frame(&mut self, _frame: CapturedFrame) {}

    /// Block up to `timeout` waiting for the backend to produce a new frame.
    ///
    /// Event-driven backends (such as Wayland PipeWire) override this with a condition variable
    /// so the server wakes immediately on compositor frame delivery without sleep-loop aliasing.
    fn wait_for_frame(&mut self, timeout: Duration) -> bool {
        std::thread::sleep(timeout);
        false
    }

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
    ///
    /// The live server polls the clipboard off-thread via `clipboard_cli::read_clipboard_via_cli`
    /// (see `server::serve_session`) so a slow clipboard manager never stalls capture/input;
    /// this trait hook is retained for backends that may expose a native clipboard source.
    #[allow(dead_code)]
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
        }
        DisplayServerKind::Wayland => {
            // Zero-prompt DRM/KMS scanout capture first whenever a CRTC is actually lit and we
            // can read it (root, or `video` group / logind session). This is how RustDesk and
            // CrossDesk avoid the portal dialog on Wayland: reading the scanout needs no user
            // authorization and also works on the lock screen. Portal stays as the fallback for
            // unprivileged sessions or when nothing is scanning out.
            if ctx.has_drm_device && crate::backend::drm_kms::has_active_scanout() {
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
            if ctx.has_drm_device && !chain.contains(&BackendKind::DrmKms) {
                chain.push(BackendKind::DrmKms);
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
/// Returns the initialized backend along with any skipped/failed higher-priority backend errors
/// so the FDP server can surface transparent diagnostics to the client (even over TCP).
pub fn open_best_backend(
    ctx: &SessionContext,
    args: &CliArgs,
) -> Result<(Box<dyn DesktopBackend>, Vec<String>)> {
    ctx.apply_to_process_env();
    let chain = ordered_backend_candidates(ctx, args.effective_backend(), args.fallback_virtual);
    if chain.is_empty() {
        bail!(
            "no compatible Linux desktop backend available (display_server={}, desktop_env={}, dbus={}, libpipewire={}, xvfb={}, drm={}). \
             For an active GNOME/KDE Wayland desktop, run ferrumd as the logged-in desktop user with D-Bus session access; \
             for a separate virtual desktop, pass --virtual-session.",
            ctx.display_server,
            ctx.desktop_env,
            ctx.dbus_session_bus_address.is_some(),
            ctx.has_libpipewire,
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
        let attempt: Result<Box<dyn DesktopBackend>> = match kind {
            BackendKind::X11 => x11::X11Backend::connect_checked(ctx.display.as_deref(), false)
                .map(|b| Box::new(b) as Box<dyn DesktopBackend>),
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
                return Ok((backend, errors));
            }
            Err(err) => {
                warn!("backend '{}' unavailable: {err:#}", kind.as_str());
                errors.push(format!("{}: {err:#}", kind.as_str()));
            }
        }
    }

    let hint = match ctx.display_server {
        DisplayServerKind::Wayland => {
            "\n\n提示 (Ubuntu / GNOME / KDE Wayland 当前桌面捕获)：\n\
             1) 确保使用 GNU 版 `ferrumd-linux-x86_64`（不要使用 `-musl` 静态版，musl 无法动态加载 libpipewire-0.3.so.0）；\n\
             2) 以当前桌面登录用户运行 ferrumd，确保桌面未锁屏，且已安装 `libpipewire-0.3-0` 与 `xdg-desktop-portal-gnome`；\n\
             3) 首次连接时请在 Ubuntu 屏幕点击「共享 / 允许」授权（记住后后续连接将免弹窗）；\n\
             4) 如需单独启动虚拟桌面而非当前桌面，请显式传入 `--virtual-session`。"
        }
        DisplayServerKind::X11 => {
            "\n\n提示 (X11 当前桌面捕获)：请确认 DISPLAY 与 XAUTHORITY 权限有效，或以桌面登录用户运行 ferrumd。"
        }
        DisplayServerKind::Headless => {
            "\n\n提示 (无头服务器)：请安装 Xvfb 以启用虚拟桌面会话。"
        }
    };

    bail!(
        "无法连接当前 {} ({}) 桌面，所有实时捕获后端均失败：\n  - {}{hint}",
        ctx.desktop_env,
        ctx.display_server,
        errors.join("\n  - ")
    )
}

/// Open an alternative backend after the current one opened but could not deliver frames.
///
/// `failed_name` is the concrete backend label (e.g. `drm-kms`); every candidate producing that
/// same label is skipped so we never re-select the broken path. Returns `Ok(None)` when the chain
/// offers no different backend. An explicit `--backend` pin is honoured: no silent switching.
pub fn open_fallback_backend(
    ctx: &SessionContext,
    args: &CliArgs,
    failed_name: &str,
) -> Result<Option<(Box<dyn DesktopBackend>, String)>> {
    if args.effective_backend() != BackendChoice::Auto {
        return Ok(None);
    }
    ctx.apply_to_process_env();
    let chain = ordered_backend_candidates(ctx, BackendChoice::Auto, args.fallback_virtual);
    let mut errors = Vec::new();
    for kind in chain {
        if kind.as_str() == failed_name
            || matches!(kind, BackendKind::DrmKms) && failed_name == "drm-kms"
        {
            continue;
        }
        let attempt: Result<Box<dyn DesktopBackend>> = match kind {
            BackendKind::X11 => x11::X11Backend::connect_checked(ctx.display.as_deref(), false)
                .map(|b| Box::new(b) as Box<dyn DesktopBackend>),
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
                if backend.name() == failed_name {
                    continue;
                }
                let name = backend.name().to_string();
                info!("fallback capture backend '{name}' initialized");
                return Ok(Some((
                    backend,
                    format!("原后端 {failed_name} 持续无法出帧"),
                )));
            }
            Err(err) => errors.push(format!("{}: {err:#}", kind.as_str())),
        }
    }
    if errors.is_empty() {
        Ok(None)
    } else {
        bail!("所有替代捕获后端均失败:\n  - {}", errors.join("\n  - "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::DesktopEnvironment;

    fn sample_ctx(
        display_server: DisplayServerKind,
        desktop_env: DesktopEnvironment,
    ) -> SessionContext {
        SessionContext {
            uid: 1000,
            hostname: "test-host".into(),
            os_pretty_name: "Ubuntu 26.04 LTS".into(),
            display_server,
            desktop_env,
            raw_xdg_current_desktop: Some("ubuntu:GNOME".into()),
            raw_xdg_session_type: None,
            display: Some(":0".into()),
            xauthority: None,
            wayland_display: (display_server == DisplayServerKind::Wayland)
                .then(|| "wayland-0".into()),
            xdg_runtime_dir: None,
            dbus_session_bus_address: Some("unix:path=/run/user/1000/bus".into()),
            has_pipewire_socket: true,
            has_libpipewire: true,
            has_drm_device: true,
            has_uinput_write: false,
            has_xvfb: true,
            discovery_notes: Vec::new(),
        }
    }

    #[test]
    fn active_wayland_desktop_never_silently_falls_back_to_virtual_xvfb() {
        let ctx = sample_ctx(DisplayServerKind::Wayland, DesktopEnvironment::Gnome);
        let chain = ordered_backend_candidates(&ctx, BackendChoice::Auto, true);
        // DRM scanout capture is preferred when a CRTC is actually lit (zero portal prompt);
        // otherwise the portal leads. Either way an active desktop must never be hijacked by Xvfb.
        let first = chain.first().copied();
        assert!(
            first == Some(BackendKind::WaylandPortal) || first == Some(BackendKind::DrmKms),
            "active Wayland desktop must lead with portal or DRM scanout, got {chain:?}"
        );
        assert!(
            !chain.contains(&BackendKind::Virtual),
            "active Wayland desktop must not silently fall back to virtual-xvfb: {chain:?}"
        );
    }

    #[test]
    fn wayland_chain_keeps_drm_as_zero_prompt_fallback() {
        // Even with no lit CRTC (headless CI / no monitor), DRM must remain reachable in the chain
        // so a later hotplug or compositor wake can be captured without a portal dialog.
        let ctx = sample_ctx(DisplayServerKind::Wayland, DesktopEnvironment::Gnome);
        let chain = ordered_backend_candidates(&ctx, BackendChoice::Auto, true);
        assert!(
            chain.contains(&BackendKind::DrmKms),
            "DRM must stay in the Wayland fallback chain: {chain:?}"
        );
    }

    #[test]
    fn headless_host_falls_back_to_virtual_xvfb() {
        let ctx = sample_ctx(DisplayServerKind::Headless, DesktopEnvironment::Headless);
        let chain = ordered_backend_candidates(&ctx, BackendChoice::Auto, true);
        assert_eq!(chain.first(), Some(&BackendKind::Virtual));
    }

    #[test]
    fn explicit_virtual_choice_still_selects_virtual() {
        let ctx = sample_ctx(DisplayServerKind::Wayland, DesktopEnvironment::Gnome);
        let chain = ordered_backend_candidates(&ctx, BackendChoice::Virtual, true);
        assert_eq!(chain, vec![BackendKind::Virtual]);
    }
}
