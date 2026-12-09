//! Universal clipboard helper bridging X11 (`xclip`/`xsel`) and Wayland (`wl-copy`/`wl-paste`)
//! as a resilient fallback whenever native clipboard protocols are unavailable.

use std::io::Write;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use tracing::debug;

use crate::session::discover::find_in_path;

/// A clipboard manager can keep `wl-paste`/`xclip` alive well beyond the display frame budget.
/// Never let an external clipboard helper stall the capture/input thread indefinitely.
const CLIPBOARD_COMMAND_TIMEOUT: Duration = Duration::from_millis(250);

/// Wait for a clipboard helper to exit, but kill it once the frame-budget timeout elapses.
fn wait_for_exit(child: &mut Child) -> Result<ExitStatus> {
    let deadline = Instant::now() + CLIPBOARD_COMMAND_TIMEOUT;
    loop {
        if let Some(status) = child.try_wait()? {
            return Ok(status);
        }
        if Instant::now() >= deadline {
            let _ = child.kill();
            let _ = child.wait();
            bail!(
                "clipboard helper exceeded {}ms",
                CLIPBOARD_COMMAND_TIMEOUT.as_millis()
            );
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Spawn a clipboard reader with a piped stdout, bound its runtime, and return decoded UTF-8.
fn read_clipboard_output(program: &str, args: &[&str]) -> Result<Option<String>> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .with_context(|| format!("failed to start {program}"))?;
    let status = wait_for_exit(&mut child)?;
    if !status.success() {
        return Ok(None);
    }
    let mut bytes = Vec::new();
    if let Some(mut stdout) = child.stdout.take() {
        std::io::Read::read_to_end(&mut stdout, &mut bytes)?;
    }
    Ok(Some(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Read UTF-8 text from the Wayland or X11 clipboard via standard CLI tools if installed.
pub fn read_clipboard_via_cli(prefer_wayland: bool) -> Result<Option<String>> {
    if prefer_wayland && find_in_path("wl-paste").is_some() {
        return read_clipboard_output(
            "wl-paste",
            &["--no-newline", "--type", "text/plain;charset=utf-8"],
        );
    }

    if find_in_path("xclip").is_some() {
        return read_clipboard_output("xclip", &["-o", "-selection", "clipboard"]);
    }

    if find_in_path("xsel").is_some() {
        return read_clipboard_output("xsel", &["--clipboard", "--output"]);
    }

    Ok(None)
}

/// Write UTF-8 text into the Wayland or X11 clipboard via standard CLI tools if installed.
pub fn write_clipboard_via_cli(text: &str, prefer_wayland: bool) -> Result<()> {
    if prefer_wayland && find_in_path("wl-copy").is_some() {
        let mut child = Command::new("wl-copy")
            .args(["--type", "text/plain;charset=utf-8"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        // wl-copy forks into background to serve selection requests; bound the parent wait.
        if let Err(e) = wait_for_exit(&mut child) {
            debug!("{e:#}");
        }
        return Ok(());
    }

    if find_in_path("xclip").is_some() {
        let mut child = Command::new("xclip")
            .args(["-i", "-selection", "clipboard"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        // xclip forks to hold selection ownership until replaced; bound the parent wait.
        if let Err(e) = wait_for_exit(&mut child) {
            debug!("{e:#}");
        }
        return Ok(());
    }

    if find_in_path("xsel").is_some() {
        let mut child = Command::new("xsel")
            .args(["--clipboard", "--input"])
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            stdin.write_all(text.as_bytes())?;
        }
        if let Err(e) = wait_for_exit(&mut child) {
            debug!("{e:#}");
        }
    }

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::wait_for_exit;
    use std::process::{Command, Stdio};
    use std::time::{Duration, Instant};

    #[test]
    fn slow_clipboard_helper_is_killed_at_timeout() {
        // `sleep 5` must be cut off at the 250ms budget instead of blocking the caller.
        let mut child = Command::new("sleep")
            .arg("5")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let start = Instant::now();
        let res = wait_for_exit(&mut child);
        let elapsed = start.elapsed();
        assert!(res.is_err(), "expected a timeout error, got {res:?}");
        assert!(
            elapsed < Duration::from_secs(2),
            "helper was not killed promptly: {elapsed:?}"
        );
    }

    #[test]
    fn fast_clipboard_helper_returns_normally() {
        let mut child = Command::new("true")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let status = wait_for_exit(&mut child).unwrap();
        assert!(status.success());
    }
}
