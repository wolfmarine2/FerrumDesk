pub mod discover;
pub mod probe;

use std::fmt;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// Detected Linux display server protocol.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisplayServerKind {
    X11,
    Wayland,
    Headless,
}

impl fmt::Display for DisplayServerKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::X11 => write!(f, "X11"),
            Self::Wayland => write!(f, "Wayland"),
            Self::Headless => write!(f, "Headless"),
        }
    }
}

/// Detected Linux desktop environment or window manager / compositor.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DesktopEnvironment {
    Gnome,
    KdePlasma,
    Xfce,
    Mate,
    Cinnamon,
    Lxqt,
    Lxde,
    Sway,
    Hyprland,
    Labwc,
    Wayfire,
    River,
    Cosmic,
    Weston,
    I3,
    Openbox,
    DeepinDde,
    UkuiKylin,
    Budgie,
    Unity,
    GenericX11,
    GenericWayland,
    Headless,
}

impl DesktopEnvironment {
    /// Returns true if this compositor is wlroots-based and supports `zwlr_screencopy_manager_v1`
    /// plus `zwlr_virtual_pointer_manager_v1` directly without needing a Portal popup.
    pub fn is_wlroots_family(self) -> bool {
        matches!(
            self,
            Self::Sway | Self::Hyprland | Self::Labwc | Self::Wayfire | Self::River
        )
    }
}

impl fmt::Display for DesktopEnvironment {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Gnome => "GNOME",
            Self::KdePlasma => "KDE Plasma",
            Self::Xfce => "XFCE",
            Self::Mate => "MATE",
            Self::Cinnamon => "Cinnamon",
            Self::Lxqt => "LXQt",
            Self::Lxde => "LXDE",
            Self::Sway => "Sway",
            Self::Hyprland => "Hyprland",
            Self::Labwc => "LabWC",
            Self::Wayfire => "Wayfire",
            Self::River => "River",
            Self::Cosmic => "COSMIC",
            Self::Weston => "Weston",
            Self::I3 => "i3",
            Self::Openbox => "Openbox",
            Self::DeepinDde => "Deepin (DDE)",
            Self::UkuiKylin => "UKUI (Kylin)",
            Self::Budgie => "Budgie",
            Self::Unity => "Unity",
            Self::GenericX11 => "X11 Session",
            Self::GenericWayland => "Wayland Session",
            Self::Headless => "Headless / Server",
        };
        write!(f, "{label}")
    }
}

/// Discovered environment context for connecting to the target graphical desktop —
/// works reliably even when `ferrumd` is spawned from an SSH exec shell where `DISPLAY`,
/// `WAYLAND_DISPLAY`, `XAUTHORITY`, and `DBUS_SESSION_BUS_ADDRESS` are initially unset!
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionContext {
    pub uid: u32,
    pub hostname: String,
    pub os_pretty_name: String,
    pub display_server: DisplayServerKind,
    pub desktop_env: DesktopEnvironment,
    pub raw_xdg_current_desktop: Option<String>,
    pub raw_xdg_session_type: Option<String>,
    pub display: Option<String>,
    pub xauthority: Option<PathBuf>,
    pub wayland_display: Option<String>,
    pub xdg_runtime_dir: Option<PathBuf>,
    pub dbus_session_bus_address: Option<String>,
    pub has_pipewire_socket: bool,
    pub has_libpipewire: bool,
    pub has_drm_device: bool,
    pub has_uinput_write: bool,
    pub has_xvfb: bool,
    pub discovery_notes: Vec<String>,
}

impl SessionContext {
    /// Apply discovered graphical environment variables into the current process environment
    /// so `x11rb`, `wayland-client`, `zbus`, and clipboard helpers all reach the active session.
    pub fn apply_to_process_env(&self) {
        if let Some(ref d) = self.display {
            std::env::set_var("DISPLAY", d);
        }
        if let Some(ref xa) = self.xauthority {
            std::env::set_var("XAUTHORITY", xa);
        }
        if let Some(ref wd) = self.wayland_display {
            std::env::set_var("WAYLAND_DISPLAY", wd);
        }
        if let Some(ref xrd) = self.xdg_runtime_dir {
            std::env::set_var("XDG_RUNTIME_DIR", xrd);
        }
        if let Some(ref dbus) = self.dbus_session_bus_address {
            std::env::set_var("DBUS_SESSION_BUS_ADDRESS", dbus);
        }
        if let Some(ref raw_de) = self.raw_xdg_current_desktop {
            std::env::set_var("XDG_CURRENT_DESKTOP", raw_de);
        }
        if let Some(ref raw_st) = self.raw_xdg_session_type {
            std::env::set_var("XDG_SESSION_TYPE", raw_st);
        }
    }
}

/// Read human-readable distribution name from `/etc/os-release`.
pub fn read_os_pretty_name() -> String {
    if let Ok(content) = std::fs::read_to_string("/etc/os-release") {
        for line in content.lines() {
            if let Some(rest) = line.strip_prefix("PRETTY_NAME=") {
                return rest.trim_matches('"').to_string();
            }
        }
    }
    "Linux".to_string()
}

/// Read local machine hostname.
pub fn read_hostname() -> String {
    if let Ok(h) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = h.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    std::env::var("HOSTNAME").unwrap_or_else(|_| "linux-host".to_string())
}
