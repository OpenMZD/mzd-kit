// SPDX-License-Identifier: GPL-3.0-or-later
//! LVDS Display MCU sleep-dark synchronization & atomic `/run/mzd/*` readiness markers.

use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU32, Ordering};

#[cfg(test)]
pub(crate) const GUEST_READY_MARKER_NAME: &str = "guest-ready";
pub(crate) const REVERSE_EARLY_MARKER_NAME: &str = "reverse-early";

/// Compute whether the LVDS Display MCU should be held in Stock SleepMode (mode 6, `PWM=0`):
/// dark during BOTH Door-Open Stealth Pre-Wake (`stealth_dark`) and ACC-OFF / LowVoltage
/// `quiescing`, overridden immediately whenever hardware/VIP Reverse is engaged (`FMVSS 111`).
#[inline]
pub(crate) fn compute_lvds_sleep_dark(
    stealth_dark: bool,
    quiescing: bool,
    eff_reverse: bool,
) -> bool {
    (stealth_dark || quiescing) && !eff_reverse
}

/// Apply immediate LVDS blanking BEFORE `power_teardown` (`enter_quiesce` / `prepare_powerdown_diag`)
/// without prematurely waking the backlight before `server.dispatch_outputs()` delivers `EvtPower`
/// and `EvtDisplay` to connected Guests.
#[inline]
pub(crate) fn pre_dispatch_lvds_blank(
    stealth_dark_atomic: &AtomicBool,
    desired_pwm_atomic: &AtomicU16,
    sleep_dark: bool,
    effective_pwm: u16,
) {
    if sleep_dark {
        stealth_dark_atomic.store(true, Ordering::Release);
        desired_pwm_atomic.store(0, Ordering::Release);
    } else if effective_pwm == 0 {
        desired_pwm_atomic.store(0, Ordering::Release);
    }
}

/// Synchronize LVDS sleep/PWM and wake generation strictly AFTER `server.dispatch_outputs()` so
/// Guests always observe updated `state.shm` + `EvtPower` / `EvtDisplay` ahead of backlight wake,
/// while preserving `quiescing` sleep-dark mode across the post-dispatch resync.
#[inline]
pub(crate) fn post_dispatch_lvds_sync(
    stealth_dark_atomic: &AtomicBool,
    desired_pwm_atomic: &AtomicU16,
    lvds_wake_gen: &AtomicU32,
    sleep_dark: bool,
    effective_pwm: u16,
    lvds_wake_requested: bool,
) {
    stealth_dark_atomic.store(sleep_dark, Ordering::Release);
    desired_pwm_atomic.store(effective_pwm, Ordering::Release);
    if lvds_wake_requested {
        lvds_wake_gen.fetch_add(1, Ordering::Release);
    }
}

/// Atomically stamp a 0-byte marker file inside `run_dir` (rejecting symlinked `run_dir` or
/// symlink/non-regular destination paths) so `/init` can gate background services behind Guest
/// Frame-1 (`CmdGuestReady`) or cold-boot Reverse (`FMVSS 111`) with zero IPC overhead.
pub(crate) fn write_runtime_marker_atomic(run_dir: &Path, name: &str) -> std::io::Result<()> {
    let dir_meta = std::fs::symlink_metadata(run_dir)?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(std::io::Error::other(format!(
            "refusing non-directory run_dir {}",
            run_dir.display()
        )));
    }
    let dst = run_dir.join(name);
    if let Ok(m) = std::fs::symlink_metadata(&dst) {
        if m.file_type().is_symlink() || !m.file_type().is_file() {
            return Err(std::io::Error::other(format!(
                "refusing non-regular marker path {}",
                dst.display()
            )));
        }
    }
    let tmp = run_dir.join(format!(".{name}.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o644)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(&tmp)?;
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)?;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    Ok(())
}

/// Remove a stale regular non-symlink marker from `run_dir` on daemon startup.
pub(crate) fn clear_runtime_marker_if_regular(run_dir: &Path, name: &str) {
    let dst = run_dir.join(name);
    if let Ok(m) = std::fs::symlink_metadata(&dst) {
        if !m.file_type().is_symlink() && m.file_type().is_file() {
            if let Err(e) = std::fs::remove_file(&dst) {
                eprintln!("mzdd: failed to clear stale marker {}: {e}", dst.display());
            }
        }
    }
}
