use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};

use crate::config::CliArgs;
use crate::session::{
    read_hostname, read_os_pretty_name, DesktopEnvironment, DisplayServerKind, SessionContext,
};

/// Known Linux graphical compositor / session manager process names inspected in `/proc`.
const DESKTOP_PROCESS_NAMES: &[&str] = &[
    "gnome-shell",
    "mutter",
    "plasmashell",
    "kwin_wayland",
    "kwin_x11",
    "xfce4-session",
    "xfwm4",
    "cinnamon",
    "cinnamon-session",
    "mate-session",
    "marco",
    "lxqt-session",
    "lxsession",
    "sway",
    "Hyprland",
    "hyprland",
    "labwc",
    "wayfire",
    "river",
    "cosmic-comp",
    "cosmic-session",
    "weston",
    "i3",
    "openbox",
    "dde-desktop",
    "dde-session",
    "ukui-session",
    "budgie-wm",
    "unity-panel-service",
    "Xwayland",
    "Xorg",
];

/// Discover the active Linux graphical desktop context, even when launched from a bare SSH shell
/// where `DISPLAY`, `WAYLAND_DISPLAY`, `XAUTHORITY`, and `DBUS_SESSION_BUS_ADDRESS` are unset.
pub fn discover_session(args: &CliArgs) -> SessionContext {
    let uid = unsafe { libc::geteuid() };
    let mut notes = Vec::new();

    let mut display = args.display.clone().or_else(|| env_non_empty("DISPLAY"));
    let mut xauthority = args
        .xauthority
        .clone()
        .or_else(|| env_non_empty("XAUTHORITY").map(PathBuf::from));
    let mut wayland_display = args
        .wayland_display
        .clone()
        .or_else(|| env_non_empty("WAYLAND_DISPLAY"));
    let mut dbus_addr = args
        .dbus_address
        .clone()
        .or_else(|| env_non_empty("DBUS_SESSION_BUS_ADDRESS"));
    let mut xdg_runtime_dir = env_non_empty("XDG_RUNTIME_DIR").map(PathBuf::from);
    let mut raw_desktop =
        env_non_empty("XDG_CURRENT_DESKTOP").or_else(|| env_non_empty("DESKTOP_SESSION"));
    let mut raw_session_type = env_non_empty("XDG_SESSION_TYPE");
    let mut detected_proc_name: Option<String> = None;

    // 1. Default XDG_RUNTIME_DIR to /run/user/<uid> when absent in SSH shell
    if xdg_runtime_dir.is_none() {
        let candidate = PathBuf::from(format!("/run/user/{uid}"));
        if candidate.is_dir() {
            notes.push(format!("inferred XDG_RUNTIME_DIR={}", candidate.display()));
            xdg_runtime_dir = Some(candidate);
        }
    }

    // 2. Scan /proc/<pid>/environ for active graphical desktop processes owned by current UID
    //    (or, when running as root via SSH, fall back to active logged-in desktop user UID >= 1000
    //    so root correctly distinguishes Wayland vs Xorg instead of blindly grabbing Xwayland :0!)
    let mut env_owner_uid = uid;
    if let Some((owner_uid, proc_name, proc_env)) = scan_proc_for_graphical_env(uid) {
        env_owner_uid = owner_uid;
        if owner_uid != uid {
            notes.push(format!(
                "discovered graphical environment from process '{proc_name}' (uid={owner_uid})"
            ));
        } else {
            notes.push(format!(
                "discovered graphical environment from process '{proc_name}'"
            ));
        }
        detected_proc_name = Some(proc_name);
        if display.is_none() {
            display = proc_env.get("DISPLAY").cloned();
        }
        if xauthority.is_none() {
            xauthority = proc_env.get("XAUTHORITY").map(PathBuf::from);
        }
        if wayland_display.is_none() {
            wayland_display = proc_env.get("WAYLAND_DISPLAY").cloned();
        }
        if dbus_addr.is_none() && owner_uid == uid {
            dbus_addr = proc_env.get("DBUS_SESSION_BUS_ADDRESS").cloned();
        }
        if raw_desktop.is_none() {
            raw_desktop = proc_env
                .get("XDG_CURRENT_DESKTOP")
                .or_else(|| proc_env.get("DESKTOP_SESSION"))
                .cloned();
        }
        if raw_session_type.is_none() {
            raw_session_type = proc_env.get("XDG_SESSION_TYPE").cloned();
        }
        if xdg_runtime_dir.is_none() || (owner_uid != uid && uid == 0) {
            let owner_rt = PathBuf::from(format!("/run/user/{owner_uid}"));
            if owner_rt.is_dir() {
                xdg_runtime_dir = Some(owner_rt);
            }
        }
    }

    // 3. Probe XDG_RUNTIME_DIR for live Wayland, D-Bus, PipeWire, and Xauth files
    let mut has_pipewire_socket = false;
    if let Some(ref runtime_dir) = xdg_runtime_dir {
        if wayland_display.is_none() {
            if let Some(sock) = find_live_wayland_socket(runtime_dir) {
                notes.push(format!(
                    "found live Wayland socket '{sock}' in {}",
                    runtime_dir.display()
                ));
                wayland_display = Some(sock);
            }
        }
        if dbus_addr.is_none() && env_owner_uid == uid {
            let bus_path = runtime_dir.join("bus");
            if is_connectable_unix_socket(&bus_path) {
                let addr = format!("unix:path={}", bus_path.display());
                notes.push(format!("found D-Bus session bus at {addr}"));
                dbus_addr = Some(addr);
            }
        }
        has_pipewire_socket = is_connectable_unix_socket(&runtime_dir.join("pipewire-0"));
        if xauthority.is_none() {
            if let Some(xa) = find_xauthority_file(runtime_dir) {
                notes.push(format!("found Xauthority file at {}", xa.display()));
                xauthority = Some(xa);
            }
        }
    }

    // 4. Fallback scan of /tmp/.X11-unix/X* if DISPLAY is still unset
    if display.is_none() {
        if let Some(xdisp) = find_live_x11_display() {
            notes.push(format!("found X11 socket for DISPLAY={xdisp}"));
            display = Some(xdisp);
        }
    }

    // 5. Fallback ~/.Xauthority
    if xauthority.is_none() {
        if let Some(home) = dirs::home_dir() {
            let candidate = home.join(".Xauthority");
            if candidate.is_file() {
                xauthority = Some(candidate);
            }
        }
    }

    // 6. Classify DisplayServerKind and DesktopEnvironment
    let mut display_server = classify_display_server(
        raw_session_type.as_deref(),
        wayland_display.as_deref(),
        display.as_deref(),
        xdg_runtime_dir.as_deref(),
    );
    if matches!(
        detected_proc_name.as_deref(),
        Some(
            "Xwayland"
                | "kwin_wayland"
                | "sway"
                | "Hyprland"
                | "hyprland"
                | "labwc"
                | "wayfire"
                | "river"
                | "cosmic-comp"
                | "weston"
        )
    ) {
        display_server = DisplayServerKind::Wayland;
    }
    let desktop_env = classify_desktop_environment(
        raw_desktop.as_deref(),
        detected_proc_name.as_deref(),
        display_server,
    );

    let (has_libpipewire, libpipewire_err) = probe_libpipewire();
    if display_server == DisplayServerKind::Wayland {
        if let Some(err) = libpipewire_err {
            notes.push(format!("libpipewire-0.3.so.0 unavailable: {err}"));
        }
    }
    let has_drm_device = probe_drm_device();
    let has_uinput_write = probe_uinput_writable();
    let has_xvfb = find_in_path("Xvfb").is_some();

    SessionContext {
        uid,
        hostname: read_hostname(),
        os_pretty_name: read_os_pretty_name(),
        display_server,
        desktop_env,
        raw_xdg_current_desktop: raw_desktop,
        raw_xdg_session_type: raw_session_type,
        display,
        xauthority,
        wayland_display,
        xdg_runtime_dir,
        dbus_session_bus_address: dbus_addr,
        has_pipewire_socket,
        has_libpipewire,
        has_drm_device,
        has_uinput_write,
        has_xvfb,
        discovery_notes: notes,
    }
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key)
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// Inspect `/proc/<pid>/environ` for active Linux DE/WMs.
/// Prefers processes owned by `uid`; when running as `root` (`uid == 0`) with no root desktop,
/// falls back to the highest-priority active user graphical session (`owner_uid >= 1000`).
fn scan_proc_for_graphical_env(uid: u32) -> Option<(u32, String, HashMap<String, String>)> {
    let entries = fs::read_dir("/proc").ok()?;
    let mut own_best: Option<(usize, u32, String, HashMap<String, String>)> = None;
    let mut other_best: Option<(usize, u32, String, HashMap<String, String>)> = None;

    for entry in entries.flatten() {
        let fname = entry.file_name();
        let Some(pid_str) = fname.to_str() else {
            continue;
        };
        if !pid_str.bytes().all(|b| b.is_ascii_digit()) {
            continue;
        }
        let proc_dir = entry.path();
        let Ok(meta) = fs::metadata(&proc_dir) else {
            continue;
        };
        let proc_uid = meta.uid();
        if proc_uid != uid && !(uid == 0 && proc_uid >= 1000) {
            continue;
        }
        let Ok(comm) = fs::read_to_string(proc_dir.join("comm")) else {
            continue;
        };
        let comm = comm.trim();
        let Some(priority) = DESKTOP_PROCESS_NAMES.iter().position(|&n| n == comm) else {
            continue;
        };
        let Ok(raw_env) = fs::read(proc_dir.join("environ")) else {
            continue;
        };
        let env_map = parse_proc_environ(&raw_env);
        if !env_map.contains_key("DISPLAY") && !env_map.contains_key("WAYLAND_DISPLAY") {
            continue;
        }

        let target = if proc_uid == uid {
            &mut own_best
        } else {
            &mut other_best
        };
        let is_better = target
            .as_ref()
            .is_none_or(|(best_prio, _, _, _)| priority < *best_prio);
        if is_better {
            *target = Some((priority, proc_uid, comm.to_string(), env_map));
        }
    }

    own_best
        .or(other_best)
        .map(|(_, owner_uid, name, map)| (owner_uid, name, map))
}

pub(crate) fn parse_proc_environ(raw: &[u8]) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for part in raw.split(|&b| b == 0) {
        if let Some(eq_idx) = part.iter().position(|&b| b == b'=') {
            let key = String::from_utf8_lossy(&part[..eq_idx]).into_owned();
            let val = String::from_utf8_lossy(&part[eq_idx + 1..]).into_owned();
            if !key.is_empty() && !val.is_empty() {
                map.insert(key, val);
            }
        }
    }
    map
}

fn is_connectable_unix_socket(path: &Path) -> bool {
    UnixStream::connect(path).is_ok()
}

fn find_live_wayland_socket(runtime_dir: &Path) -> Option<String> {
    let mut candidates: Vec<String> = fs::read_dir(runtime_dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            if name.starts_with("wayland-") && !name.ends_with(".lock") {
                Some(name)
            } else {
                None
            }
        })
        .collect();
    candidates.sort();
    candidates
        .into_iter()
        .find(|name| is_connectable_unix_socket(&runtime_dir.join(name)))
}

fn find_xauthority_file(runtime_dir: &Path) -> Option<PathBuf> {
    let fixed_candidates = [
        runtime_dir.join("gdm/Xauthority"),
        runtime_dir.join("Xauthority"),
    ];
    for p in fixed_candidates {
        if p.is_file() {
            return Some(p);
        }
    }
    if let Ok(entries) = fs::read_dir(runtime_dir) {
        for entry in entries.flatten() {
            if let Some(name) = entry.file_name().to_str() {
                if (name.starts_with(".mutter-Xwaylandauth.") || name.starts_with("xauth_"))
                    && entry.path().is_file()
                {
                    return Some(entry.path());
                }
            }
        }
    }
    None
}

fn find_live_x11_display() -> Option<String> {
    let dir = Path::new("/tmp/.X11-unix");
    let mut nums: Vec<u32> = fs::read_dir(dir)
        .ok()?
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_str()?.to_string();
            let num: u32 = name.strip_prefix('X')?.parse().ok()?;
            Some(num)
        })
        .collect();
    nums.sort();
    for num in nums {
        let sock = dir.join(format!("X{num}"));
        if is_connectable_unix_socket(&sock) {
            return Some(format!(":{num}"));
        }
    }
    None
}

pub(crate) fn classify_display_server(
    xdg_session_type: Option<&str>,
    wayland_display: Option<&str>,
    display: Option<&str>,
    xdg_runtime_dir: Option<&Path>,
) -> DisplayServerKind {
    if let Some(st) = xdg_session_type {
        let lower = st.to_ascii_lowercase();
        if lower == "wayland" && wayland_display.is_some() {
            return DisplayServerKind::Wayland;
        }
        if lower == "x11" && display.is_some() {
            return DisplayServerKind::X11;
        }
    }
    if let Some(wd) = wayland_display {
        let live = if Path::new(wd).is_absolute() {
            is_connectable_unix_socket(Path::new(wd))
        } else if let Some(rt) = xdg_runtime_dir {
            is_connectable_unix_socket(&rt.join(wd))
        } else {
            true
        };
        if live {
            return DisplayServerKind::Wayland;
        }
    }
    if display.is_some() {
        return DisplayServerKind::X11;
    }
    DisplayServerKind::Headless
}

pub(crate) fn classify_desktop_environment(
    raw_xdg_desktop: Option<&str>,
    proc_name: Option<&str>,
    display_server: DisplayServerKind,
) -> DesktopEnvironment {
    let combined = format!(
        "{} {}",
        raw_xdg_desktop.unwrap_or(""),
        proc_name.unwrap_or("")
    )
    .to_ascii_lowercase();

    if combined.contains("hyprland") {
        DesktopEnvironment::Hyprland
    } else if combined.contains("sway") {
        DesktopEnvironment::Sway
    } else if combined.contains("labwc") {
        DesktopEnvironment::Labwc
    } else if combined.contains("wayfire") {
        DesktopEnvironment::Wayfire
    } else if combined.contains("river") {
        DesktopEnvironment::River
    } else if combined.contains("cosmic") {
        DesktopEnvironment::Cosmic
    } else if combined.contains("weston") {
        DesktopEnvironment::Weston
    } else if combined.contains("gnome")
        || combined.contains("ubuntu")
        || combined.contains("mutter")
    {
        DesktopEnvironment::Gnome
    } else if combined.contains("kde") || combined.contains("plasma") || combined.contains("kwin") {
        DesktopEnvironment::KdePlasma
    } else if combined.contains("xfce") || combined.contains("xfwm") {
        DesktopEnvironment::Xfce
    } else if combined.contains("cinnamon") {
        DesktopEnvironment::Cinnamon
    } else if combined.contains("mate") || combined.contains("marco") {
        DesktopEnvironment::Mate
    } else if combined.contains("lxqt") {
        DesktopEnvironment::Lxqt
    } else if combined.contains("lxde") || combined.contains("lxsession") {
        DesktopEnvironment::Lxde
    } else if combined.contains("deepin") || combined.contains("dde") {
        DesktopEnvironment::DeepinDde
    } else if combined.contains("ukui") || combined.contains("kylin") {
        DesktopEnvironment::UkuiKylin
    } else if combined.contains("budgie") {
        DesktopEnvironment::Budgie
    } else if combined.contains("unity") {
        DesktopEnvironment::Unity
    } else if combined.contains("i3") {
        DesktopEnvironment::I3
    } else if combined.contains("openbox") {
        DesktopEnvironment::Openbox
    } else {
        match display_server {
            DisplayServerKind::X11 => DesktopEnvironment::GenericX11,
            DisplayServerKind::Wayland => DesktopEnvironment::GenericWayland,
            DisplayServerKind::Headless => DesktopEnvironment::Headless,
        }
    }
}

fn probe_libpipewire() -> (bool, Option<String>) {
    match unsafe { libloading::Library::new("libpipewire-0.3.so.0") } {
        Ok(_) => (true, None),
        Err(e) => (false, Some(e.to_string())),
    }
}

fn probe_drm_device() -> bool {
    let Ok(entries) = fs::read_dir("/dev/dri") else {
        return false;
    };
    for entry in entries.flatten() {
        if let Some(name) = entry.file_name().to_str() {
            if name.starts_with("card")
                && fs::OpenOptions::new().read(true).open(entry.path()).is_ok()
            {
                return true;
            }
        }
    }
    false
}

fn probe_uinput_writable() -> bool {
    fs::OpenOptions::new()
        .write(true)
        .open("/dev/uinput")
        .is_ok()
}

pub fn find_in_path(binary: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(binary);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_proc_environ_cleanly() {
        let raw = b"DISPLAY=:0\0XDG_CURRENT_DESKTOP=ubuntu:GNOME\0WAYLAND_DISPLAY=wayland-0\0";
        let env = parse_proc_environ(raw);
        assert_eq!(env.get("DISPLAY").map(String::as_str), Some(":0"));
        assert_eq!(
            env.get("XDG_CURRENT_DESKTOP").map(String::as_str),
            Some("ubuntu:GNOME")
        );
        assert_eq!(
            env.get("WAYLAND_DISPLAY").map(String::as_str),
            Some("wayland-0")
        );
    }

    #[test]
    fn classifies_all_major_linux_desktop_environments() {
        assert_eq!(
            classify_desktop_environment(Some("ubuntu:GNOME"), None, DisplayServerKind::Wayland),
            DesktopEnvironment::Gnome
        );
        assert_eq!(
            classify_desktop_environment(
                Some("KDE"),
                Some("kwin_wayland"),
                DisplayServerKind::Wayland
            ),
            DesktopEnvironment::KdePlasma
        );
        assert_eq!(
            classify_desktop_environment(Some("XFCE"), None, DisplayServerKind::X11),
            DesktopEnvironment::Xfce
        );
        assert_eq!(
            classify_desktop_environment(Some("Hyprland"), None, DisplayServerKind::Wayland),
            DesktopEnvironment::Hyprland
        );
        assert_eq!(
            classify_desktop_environment(None, Some("sway"), DisplayServerKind::Wayland),
            DesktopEnvironment::Sway
        );
        assert_eq!(
            classify_desktop_environment(Some("Deepin"), None, DisplayServerKind::X11),
            DesktopEnvironment::DeepinDde
        );
        assert_eq!(
            classify_desktop_environment(Some("UKUI"), None, DisplayServerKind::X11),
            DesktopEnvironment::UkuiKylin
        );
        assert_eq!(
            classify_desktop_environment(Some("COSMIC"), None, DisplayServerKind::Wayland),
            DesktopEnvironment::Cosmic
        );
        assert_eq!(
            classify_desktop_environment(None, None, DisplayServerKind::Headless),
            DesktopEnvironment::Headless
        );
    }
}
