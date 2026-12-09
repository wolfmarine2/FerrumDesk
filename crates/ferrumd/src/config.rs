use std::path::PathBuf;

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};

use crate::video::EncoderChoice;

/// Maximum supported FDP frame rate (covers 144 / 160 / 165 Hz high-refresh monitors).
pub const MAX_FPS: u16 = 165;

/// Video streaming mode selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum VideoMode {
    /// Whole-frame H.264 (default): high frame rate on large displays.
    H264,
    /// Tile streaming (SolidFill/QOI/LZ4/JPEG): pixel-perfect text, minimal bandwidth.
    Tiles,
}

/// Transport mode for `ferrumd`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
pub enum BackendChoice {
    /// Automatically detect the active Linux desktop environment and pick the best backend
    /// with graceful fallback across X11, Wayland wlroots, Wayland XDG Portal, DRM/KMS,
    /// and headless virtual sessions.
    Auto,
    /// Pure-Rust X11 backend (MIT-SHM + XDamage + XRandR + XFixes + XTest).
    X11,
    /// Pure-Rust Wayland wlroots direct backend (Sway, Hyprland, LabWC, Wayfire, River).
    WaylandWlr,
    /// Pure-Rust XDG Desktop Portal + dynamic PipeWire backend (GNOME, KDE Plasma, COSMIC).
    WaylandPortal,
    /// Direct Linux DRM/KMS framebuffer capture + `/dev/uinput` injection.
    DrmKms,
    /// Headless virtual display session (`Xvfb` / dummy Xorg + optional lightweight WM/DE).
    Virtual,
}

/// Command-line interface for `ferrumd`.
#[derive(Debug, Clone, Parser)]
#[command(
    name = "ferrumd",
    version,
    about = "FerrumDesk Linux remote desktop daemon (FDP v1) — companion server for FerrumTerm",
    long_about = "Single-binary pure-Rust Linux remote desktop server speaking the Ferrum Desktop Protocol (FDP).\n\
                  Supports SSH stdin/stdout tunneling (--stdio), TCP/Unix daemon modes, automatic graphical\n\
                  session discovery, and multi-DE compatibility across X11, GNOME/KDE Wayland, wlroots,\n\
                  DRM/KMS, and headless virtual sessions."
)]
pub struct CliArgs {
    /// Run a single FDP session directly over stdin/stdout (ideal for FerrumTerm SSH exec:
    /// `/tmp/ferrumd --stdio`). All logs are routed exclusively to stderr.
    #[arg(long)]
    pub stdio: bool,

    /// Listen for TCP FDP connections (e.g. `127.0.0.1:0` for ephemeral SSH -L forwarding,
    /// or `0.0.0.0:14900` for standalone daemon mode).
    #[arg(long, value_name = "ADDR")]
    pub listen: Option<String>,

    /// Listen on a Unix domain socket path (e.g. `/tmp/ferrumd.sock`).
    #[arg(long, value_name = "PATH")]
    pub unix: Option<PathBuf>,

    /// Probe the host's Linux desktop environment, display server, sockets, and available
    /// backends, then print a diagnostic report and exit.
    #[arg(long)]
    pub probe: bool,

    /// Emit machine-readable JSON output for `--probe` or ready banners.
    #[arg(long)]
    pub json: bool,

    /// Force a specific desktop capture/input backend instead of auto-detection.
    #[arg(long, value_enum, default_value_t = BackendChoice::Auto)]
    pub backend: BackendChoice,

    /// Automatically fall back to a headless virtual session (Xvfb) if no active physical
    /// X11/Wayland session is detected (great for headless Linux servers!).
    #[arg(long, default_value_t = true, action = clap::ArgAction::Set)]
    pub fallback_virtual: bool,

    /// Force starting a fresh private virtual display session (shortcut for `--backend virtual`).
    #[arg(long)]
    pub virtual_session: bool,

    /// Initial resolution for virtual sessions (`WIDTHxHEIGHT`, default `1280x800`).
    #[arg(long, default_value = "1280x800")]
    pub geometry: String,

    /// Optional command/WM to spawn inside a virtual session (e.g. `startxfce4`, `openbox-session`,
    /// `auto` to pick an installed DE/WM, or `none` for bare Xvfb).
    #[arg(long, default_value = "auto")]
    pub virtual_wm: String,

    /// Override X11 DISPLAY (e.g. `:0`).
    #[arg(long, env = "FERRUMD_DISPLAY")]
    pub display: Option<String>,

    /// Override XAUTHORITY file path.
    #[arg(long, env = "FERRUMD_XAUTHORITY")]
    pub xauthority: Option<PathBuf>,

    /// Override WAYLAND_DISPLAY socket name (e.g. `wayland-0`).
    #[arg(long, env = "FERRUMD_WAYLAND_DISPLAY")]
    pub wayland_display: Option<String>,

    /// Override DBUS_SESSION_BUS_ADDRESS for XDG Desktop Portal.
    #[arg(long, env = "FERRUMD_DBUS_ADDRESS")]
    pub dbus_address: Option<String>,

    /// Maximum target frame rate cap (1..=165 FPS; clients negotiate up to this ceiling).
    #[arg(long, default_value_t = MAX_FPS)]
    pub fps: u16,

    /// Video codec mode: `h264` (default) streams whole frames through the best H.264 encoder
    /// on the host for high frame rates on large displays; `tiles` keeps the pixel-perfect tile
    /// path (crisp text, lowest bandwidth) at the cost of lower frame rates on 4K screens.
    #[arg(long, value_enum, default_value_t = VideoMode::H264)]
    pub video: VideoMode,

    /// H.264 encoder backend for `--video h264`. `auto` prefers hardware encoding through the
    /// system's FFmpeg libraries (NVIDIA NVENC, then VA-API on Intel/AMD), falls back to
    /// libx264 and finally to the built-in OpenH264. Pin one to bypass probing, e.g. on a host
    /// where a GPU encoder misbehaves.
    #[arg(
        long,
        value_enum,
        default_value_t = EncoderChoice::Auto,
        env = "FERRUMD_VIDEO_ENCODER"
    )]
    pub video_encoder: EncoderChoice,

    /// Initial lossy JPEG quality for high-entropy photo/video tiles (10..=100; >=95 forces lossless).
    #[arg(long, default_value_t = 82)]
    pub quality: u8,

    /// Tile size in pixels (16..=256, default 64).
    #[arg(long, default_value_t = 64)]
    pub tile_size: u16,

    /// Prefer Zstd over LZ4 on lossless tiles for lower bandwidth over slow WAN links.
    #[arg(long)]
    pub prefer_zstd: bool,

    /// Shared secret token enabling BLAKE3 challenge-response auth (recommended for TCP mode).
    #[arg(long, env = "FERRUMD_AUTH_TOKEN")]
    pub auth_token: Option<String>,

    /// Read the BLAKE3 auth token from a file (e.g. /etc/ferrumd/token) instead of the command
    /// line, so the secret never appears in `ps` output. Takes precedence over --auth-token.
    #[arg(long, value_name = "PATH")]
    pub auth_token_file: Option<PathBuf>,

    /// Exit automatically after this many seconds with no active client (0 = never).
    #[arg(long, default_value_t = 0)]
    pub idle_timeout: u64,

    /// Accept only a single client session and then exit (useful with `--listen 127.0.0.1:0`).
    #[arg(long)]
    pub once: bool,

    /// Remove the `ferrumd` executable on exit if running from `/tmp/` (clean on-demand SSH run).
    #[arg(long)]
    pub self_cleanup: bool,

    /// Log verbosity (`error`, `warn`, `info`, `debug`, `trace`).
    #[arg(long, default_value = "info", env = "FERRUMD_LOG")]
    pub log_level: String,
}

impl CliArgs {
    /// Parse `WIDTHxHEIGHT` geometry string into `(width, height)`.
    pub fn parsed_geometry(&self) -> (u16, u16) {
        let parts: Vec<&str> = self.geometry.split(['x', 'X']).collect();
        if parts.len() == 2 {
            if let (Ok(w), Ok(h)) = (parts[0].parse::<u16>(), parts[1].parse::<u16>()) {
                return (w.clamp(320, 7680), h.clamp(240, 4320));
            }
        }
        (1280, 800)
    }

    pub fn effective_backend(&self) -> BackendChoice {
        if self.virtual_session {
            BackendChoice::Virtual
        } else {
            self.backend
        }
    }
}
