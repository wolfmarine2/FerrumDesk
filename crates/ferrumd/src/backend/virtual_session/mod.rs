//! Headless / server Linux virtual desktop backend.
//!
//! Uses `Xvfb -displayfd <pipe_fd>` for 100% atomic, race-free display number allocation
//! (safe under concurrent launches on shared servers), enables MIT-SHM + XDamage + XRandR +
//! XTest extensions, optionally launches an installed lightweight DE/WM, attaches our
//! pure-Rust [`X11Backend`], and binds `PR_SET_PDEATHSIG(SIGTERM)` to every child so even
//! an abrupt `SIGKILL` leaves zero orphan `Xvfb` or WM processes!

use std::fs::File;
use std::io::Read;
use std::os::fd::{FromRawFd, RawFd};
use std::os::unix::process::CommandExt;
use std::process::{Child, Command, Stdio};

use anyhow::{bail, Context, Result};
use fdp_protocol::{
    Capabilities, DisplayInfo, KeyEvent, PointerButton, PointerMove, PointerScroll, ResizeRequest,
};
use tracing::{debug, info, warn};

use crate::backend::x11::X11Backend;
use crate::backend::{CapturedFrame, CursorSnapshot, DesktopBackend};
use crate::config::CliArgs;
use crate::session::discover::find_in_path;

/// Ordered fallback list of Linux DEs / WMs auto-detected for virtual sessions.
/// Full desktop sessions (with panel + wallpaper) come FIRST; bare WMs come second and also
/// receive a visible backdrop + starter terminal so the user never lands on a blank black screen!
/// Tuple: `(binary, args, is_full_de)`
const AUTO_VIRTUAL_WMS: &[(&str, &[&str], bool)] = &[
    ("startxfce4", &[], true),
    ("mate-session", &[], true),
    ("cinnamon-session", &[], true),
    ("startlxqt", &[], true),
    ("startlxde", &[], true),
    ("lxsession", &[], true),
    ("icewm-session", &[], true),
    ("openbox-session", &[], false),
    ("fluxbox", &[], false),
    ("openbox", &[], false),
    ("xfwm4", &[], false),
    ("metacity", &[], false),
    ("marco", &[], false),
    ("twm", &[], false),
];

/// Starter terminal binaries auto-launched when a virtual session only has a bare WM or bare Xvfb.
const STARTER_TERMINALS: &[&str] = &[
    "x-terminal-emulator",
    "xfce4-terminal",
    "gnome-terminal",
    "konsole",
    "mate-terminal",
    "lxterminal",
    "alacritty",
    "kitty",
    "xterm",
    "urxvt",
];

/// Clean slate-blue backdrop RGB painted onto bare Xvfb root windows (never pure #000000 black).
const VIRTUAL_BACKDROP_RGB: u32 = 0x001B_263B;

/// Configure a child command so the Linux kernel automatically sends `SIGTERM` if the spawning
/// `ferrumd-backend` thread / process dies (even on `SIGKILL`).
fn attach_parent_death_sig(cmd: &mut Command, keep_open_fd: Option<RawFd>) {
    #[cfg(target_os = "linux")]
    unsafe {
        cmd.pre_exec(move || {
            libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
            if let Some(fd) = keep_open_fd {
                let flags = libc::fcntl(fd, libc::F_GETFD);
                if flags >= 0 {
                    libc::fcntl(fd, libc::F_SETFD, flags & !libc::FD_CLOEXEC);
                }
            }
            Ok(())
        });
    }
}

/// Self-managed headless virtual desktop backed by `Xvfb` + pure-Rust [`X11Backend`].
pub struct VirtualSessionBackend {
    display_name: String,
    xvfb: Child,
    wm: Option<Child>,
    helper_app: Option<Child>,
    inner: X11Backend,
}

impl VirtualSessionBackend {
    pub fn launch(args: &CliArgs) -> Result<Self> {
        let Some(xvfb_path) = find_in_path("Xvfb") else {
            bail!(
                "Xvfb is not installed on PATH; install `xvfb` (Debian/Ubuntu) or `xorg-x11-server-Xvfb` (RHEL/Fedora)"
            );
        };

        let (width, height) = args.parsed_geometry();
        let screen_spec = format!("{width}x{height}x24");

        // Create pipe for `Xvfb -displayfd <write_fd>` atomic display allocation & readiness notification
        let mut fds = [0 as RawFd; 2];
        if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
            bail!("pipe2 failed: {}", std::io::Error::last_os_error());
        }
        let read_fd = fds[0];
        let write_fd = fds[1];
        let mut read_file = unsafe { File::from_raw_fd(read_fd) };

        let fd_str = write_fd.to_string();
        let mut xvfb_cmd = Command::new(&xvfb_path);
        xvfb_cmd
            .args([
                "-displayfd",
                &fd_str,
                "-screen",
                "0",
                &screen_spec,
                "-ac",
                "-nolisten",
                "tcp",
                "+extension",
                "RANDR",
                "+extension",
                "DAMAGE",
                "+extension",
                "MIT-SHM",
                "+extension",
                "XTEST",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        attach_parent_death_sig(&mut xvfb_cmd, Some(write_fd));

        let spawn_res = xvfb_cmd.spawn();
        // Always close parent's copy of write_fd so EOF triggers immediately if Xvfb crashes
        unsafe {
            libc::close(write_fd);
        }
        let mut xvfb = spawn_res.context("failed to spawn Xvfb")?;

        let display_num = match read_displayfd_with_timeout(&mut read_file, 4000) {
            Ok(num) => num,
            Err(e) => {
                let _ = xvfb.kill();
                let _ = xvfb.wait();
                return Err(e);
            }
        };
        let display_name = format!(":{display_num}");
        info!(
            "headless virtual X11 session ready on {display_name} ({screen_spec}) via {}",
            xvfb_path.display()
        );

        std::env::set_var("DISPLAY", &display_name);
        std::env::remove_var("XAUTHORITY");

        let mut inner = match X11Backend::connect_checked(Some(&display_name), true) {
            Ok(b) => b,
            Err(e) => {
                let _ = xvfb.kill();
                let _ = xvfb.wait();
                return Err(e).context("failed to attach X11Backend to freshly spawned Xvfb");
            }
        };

        // Paint a visible slate-blue backdrop onto Xvfb's root window immediately so even a
        // bare WM or minimal server without a DE never appears as a broken black screen.
        inner.paint_virtual_backdrop(VIRTUAL_BACKDROP_RGB);

        let (wm, is_full_de) = spawn_virtual_wm(&args.virtual_wm, &display_name);
        let helper_app = if !is_full_de && !args.virtual_wm.trim().eq_ignore_ascii_case("none") {
            spawn_starter_terminal(&display_name)
        } else {
            None
        };

        Ok(Self {
            display_name,
            xvfb,
            wm,
            helper_app,
            inner,
        })
    }
}

fn read_displayfd_with_timeout(file: &mut File, timeout_ms: libc::c_int) -> Result<u32> {
    use std::os::fd::AsRawFd;

    let mut pfd = libc::pollfd {
        fd: file.as_raw_fd(),
        events: libc::POLLIN,
        revents: 0,
    };
    let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
    if rc == 0 {
        bail!("timed out waiting for Xvfb -displayfd readiness");
    }
    if rc < 0 {
        bail!(
            "poll(displayfd) failed: {}",
            std::io::Error::last_os_error()
        );
    }

    let mut buf = String::new();
    file.read_to_string(&mut buf)?;
    let trimmed = buf.trim();
    if trimmed.is_empty() {
        bail!("Xvfb exited without reporting a display number on -displayfd");
    }
    trimmed
        .parse::<u32>()
        .with_context(|| format!("invalid display number from Xvfb -displayfd: '{trimmed}'"))
}

impl Drop for VirtualSessionBackend {
    fn drop(&mut self) {
        debug!("shutting down virtual X11 session {}", self.display_name);
        if let Some(ref mut app) = self.helper_app {
            let _ = app.kill();
            let _ = app.wait();
        }
        if let Some(ref mut wm) = self.wm {
            let _ = wm.kill();
            let _ = wm.wait();
        }
        let _ = self.xvfb.kill();
        let _ = self.xvfb.wait();
    }
}

impl DesktopBackend for VirtualSessionBackend {
    fn name(&self) -> &'static str {
        "virtual-xvfb"
    }

    fn capabilities(&self) -> Capabilities {
        self.inner
            .capabilities()
            .with(Capabilities::VIRTUAL_DISPLAY)
    }

    fn displays(&mut self) -> Result<Vec<DisplayInfo>> {
        self.inner.displays()
    }

    fn capture_frame(&mut self, display_id: Option<u32>) -> Result<Option<CapturedFrame>> {
        self.inner.capture_frame(display_id)
    }

    fn capture_cursor(&mut self) -> Result<Option<CursorSnapshot>> {
        self.inner.capture_cursor()
    }

    fn inject_pointer_move(&mut self, ev: PointerMove) -> Result<()> {
        self.inner.inject_pointer_move(ev)
    }

    fn inject_pointer_button(&mut self, ev: PointerButton) -> Result<()> {
        self.inner.inject_pointer_button(ev)
    }

    fn inject_pointer_scroll(&mut self, ev: PointerScroll) -> Result<()> {
        self.inner.inject_pointer_scroll(ev)
    }

    fn inject_key(&mut self, ev: KeyEvent) -> Result<()> {
        self.inner.inject_key(ev)
    }

    fn resize_display(&mut self, req: ResizeRequest) -> Result<bool> {
        self.inner.resize_display(req)
    }

    fn read_clipboard_text(&mut self) -> Result<Option<String>> {
        self.inner.read_clipboard_text()
    }

    fn write_clipboard_text(&mut self, text: &str) -> Result<()> {
        self.inner.write_clipboard_text(text)
    }
}

fn configure_clean_virtual_env(cmd: &mut Command, display_name: &str) {
    cmd.env("DISPLAY", display_name)
        .env("XDG_SESSION_TYPE", "x11")
        .env_remove("XAUTHORITY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("SESSION_MANAGER")
        .env_remove("XDG_SESSION_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    attach_parent_death_sig(cmd, None);
}

fn spawn_virtual_wm(spec: &str, display_name: &str) -> (Option<Child>, bool) {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        debug!("virtual session configured without WM (virtual_wm={trimmed})");
        return (None, false);
    }

    let dbus_run = find_in_path("dbus-run-session");

    if trimmed.eq_ignore_ascii_case("auto") {
        for &(bin, extra_args, is_full_de) in AUTO_VIRTUAL_WMS {
            if let Some(path) = find_in_path(bin) {
                let mut cmd = if is_full_de {
                    if let Some(ref dbus_bin) = dbus_run {
                        let mut c = Command::new(dbus_bin);
                        c.arg("--").arg(&path).args(extra_args);
                        c
                    } else {
                        let mut c = Command::new(&path);
                        c.args(extra_args);
                        c
                    }
                } else {
                    let mut c = Command::new(&path);
                    c.args(extra_args);
                    c
                };
                configure_clean_virtual_env(&mut cmd, display_name);
                match cmd.spawn() {
                    Ok(child) => {
                        info!(
                            "spawned virtual {} '{bin}' on {display_name}",
                            if is_full_de {
                                "desktop session"
                            } else {
                                "window manager"
                            }
                        );
                        return (Some(child), is_full_de);
                    }
                    Err(e) => warn!("failed to launch '{bin}': {e}"),
                }
            }
        }
        warn!("no Linux desktop/WM binary found for virtual session (install xfce4, mate, openbox, or xterm); running bare Xvfb with slate backdrop");
        return (None, false);
    }

    let mut parts = trimmed.split_whitespace();
    let Some(bin) = parts.next() else {
        return (None, false);
    };
    let args: Vec<&str> = parts.collect();
    let mut cmd = if let Some(ref dbus_bin) = dbus_run {
        let mut c = Command::new(dbus_bin);
        c.arg("--").arg(bin).args(&args);
        c
    } else {
        let mut c = Command::new(bin);
        c.args(&args);
        c
    };
    configure_clean_virtual_env(&mut cmd, display_name);
    match cmd.spawn() {
        Ok(child) => {
            info!("spawned custom virtual session command '{trimmed}' on {display_name}");
            (Some(child), true)
        }
        Err(e) => {
            warn!("failed to spawn custom virtual WM '{trimmed}': {e}");
            (None, false)
        }
    }
}

fn spawn_starter_terminal(display_name: &str) -> Option<Child> {
    for &term in STARTER_TERMINALS {
        if let Some(path) = find_in_path(term) {
            let mut cmd = Command::new(&path);
            configure_clean_virtual_env(&mut cmd, display_name);
            match cmd.spawn() {
                Ok(child) => {
                    info!(
                        "spawned starter terminal '{term}' inside virtual display {display_name}"
                    );
                    return Some(child);
                }
                Err(e) => debug!("failed to launch starter terminal '{term}': {e}"),
            }
        }
    }
    None
}
