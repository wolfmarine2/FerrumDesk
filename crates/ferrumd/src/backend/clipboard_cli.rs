//! Universal clipboard helper bridging X11 (`xclip`/`xsel`) and Wayland (`wl-copy`/`wl-paste`)
//! as a resilient fallback whenever native clipboard protocols are unavailable.

use std::io::Write;
use std::process::{Command, Stdio};

use anyhow::Result;

use crate::session::discover::find_in_path;

/// Read UTF-8 text from the Wayland or X11 clipboard via standard CLI tools if installed.
pub fn read_clipboard_via_cli(prefer_wayland: bool) -> Result<Option<String>> {
    if prefer_wayland && find_in_path("wl-paste").is_some() {
        let out = Command::new("wl-paste")
            .args(["--no-newline", "--type", "text/plain;charset=utf-8"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
        return Ok(None);
    }

    if find_in_path("xclip").is_some() {
        let out = Command::new("xclip")
            .args(["-o", "-selection", "clipboard"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
        return Ok(None);
    }

    if find_in_path("xsel").is_some() {
        let out = Command::new("xsel")
            .args(["--clipboard", "--output"])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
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
        // wl-copy forks into background to serve selection requests; wait briefly for parent exit
        let _ = child.wait();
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
        // xclip forks to hold selection ownership until replaced; wait for parent return
        let _ = child.wait();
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
        let _ = child.wait();
    }

    Ok(())
}
