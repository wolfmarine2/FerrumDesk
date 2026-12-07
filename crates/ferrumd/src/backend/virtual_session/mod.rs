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

/// Ordered fallback list of lightweight Linux DEs / WMs auto-detected for virtual sessions.
const AUTO_VIRTUAL_WMS: &[(&str, &[&str])] = &[
    ("openbox-session", &[]),
    ("openbox", &[]),
    ("fluxbox", &[]),
    ("icewm-session", &[]),
    ("xfwm4", &[]),
    ("startxfce4", &[]),
    ("mate-session", &[]),
    ("startlxqt", &[]),
    ("twm", &[]),
];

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

        let wm = spawn_virtual_wm(&args.virtual_wm, &display_name);

        let inner = match X11Backend::connect(Some(&display_name)) {
            Ok(b) => b,
            Err(e) => {
                if let Some(mut w) = wm {
                    let _ = w.kill();
                    let _ = w.wait();
                }
                let _ = xvfb.kill();
                let _ = xvfb.wait();
                return Err(e).context("failed to attach X11Backend to freshly spawned Xvfb");
            }
        };

        Ok(Self {
            display_name,
            xvfb,
            wm,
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

fn spawn_virtual_wm(spec: &str, display_name: &str) -> Option<Child> {
    let trimmed = spec.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("none") {
        debug!("virtual session configured without WM (virtual_wm={trimmed})");
        return None;
    }

    if trimmed.eq_ignore_ascii_case("auto") {
        for &(bin, extra_args) in AUTO_VIRTUAL_WMS {
            if let Some(path) = find_in_path(bin) {
                let mut cmd = Command::new(&path);
                cmd.args(extra_args)
                    .env("DISPLAY", display_name)
                    .env_remove("XAUTHORITY")
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null());
                attach_parent_death_sig(&mut cmd, None);
                match cmd.spawn() {
                    Ok(child) => {
                        info!("spawned virtual window manager '{bin}' on {display_name}");
                        return Some(child);
                    }
                    Err(e) => warn!("failed to launch '{bin}': {e}"),
                }
            }
        }
        debug!("no desktop WM binary found for auto virtual session; running bare Xvfb");
        return None;
    }

    let mut parts = trimmed.split_whitespace();
    let bin = parts.next()?;
    let args: Vec<&str> = parts.collect();
    let mut cmd = Command::new(bin);
    cmd.args(&args)
        .env("DISPLAY", display_name)
        .env_remove("XAUTHORITY")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    attach_parent_death_sig(&mut cmd, None);
    match cmd.spawn() {
        Ok(child) => {
            info!("spawned custom virtual session command '{trimmed}' on {display_name}");
            Some(child)
        }
        Err(e) => {
            warn!("failed to spawn custom virtual WM '{trimmed}': {e}");
            None
        }
    }
}
