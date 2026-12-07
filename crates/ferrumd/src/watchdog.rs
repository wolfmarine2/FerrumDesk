//! Linux lifecycle safety: parent-death SIGTERM guard (`PR_SET_PDEATHSIG`) so on-demand
//! `/tmp/ferrumd --stdio` instances never linger as orphans when an SSH channel drops, plus
//! optional `/tmp/` self-cleanup on graceful exit.

use std::path::PathBuf;
use tracing::{debug, info, warn};

/// Ask the Linux kernel to send `SIGTERM` to `ferrumd` if the parent process (e.g. `sshd`)
/// terminates unexpectedly.
pub fn install_parent_death_guard() {
    #[cfg(target_os = "linux")]
    unsafe {
        let ppid_before = libc::getppid();
        let rc = libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGTERM);
        if rc != 0 {
            warn!(
                "prctl(PR_SET_PDEATHSIG) failed: errno={}",
                std::io::Error::last_os_error()
            );
            return;
        }
        // Guard against the race where the parent already exited right before prctl().
        let ppid_after = libc::getppid();
        if ppid_after != ppid_before || ppid_after == 1 {
            debug!("parent already reparented (before={ppid_before}, after={ppid_after})");
        } else {
            debug!("installed PR_SET_PDEATHSIG(SIGTERM) guard for parent pid={ppid_before}");
        }
    }
}

/// Safely unlink the running executable if `--self-cleanup` was requested and it resides
/// inside `/tmp/` (prevents accidentally deleting `/usr/local/bin/ferrumd`).
pub fn maybe_self_cleanup(enabled: bool) {
    if !enabled {
        return;
    }
    let Ok(exe) = std::env::current_exe() else {
        return;
    };
    let tmp_prefix = PathBuf::from("/tmp");
    if exe.starts_with(&tmp_prefix) {
        match std::fs::remove_file(&exe) {
            Ok(()) => info!("self-cleanup removed temporary binary {}", exe.display()),
            Err(e) => warn!("self-cleanup failed for {}: {e}", exe.display()),
        }
    } else {
        debug!(
            "skipping self-cleanup because binary {} is outside /tmp",
            exe.display()
        );
    }
}
