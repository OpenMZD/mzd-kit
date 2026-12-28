// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock `3.0.35`-safe `umount2(2)` and periodic RCU grace-period kicker.
//!
//! Compile-time systemic guard: `extern "C" fn umount2` lives strictly function-local inside
//! [`umount2_rcu_safe`] so no Stage 2 call site can invoke raw `umount2` without the RCU kicker.

use std::time::Duration;

#[cfg(target_os = "linux")]
use std::path::Path;

/// Periodic CPU wakeup interval (ms) for [`run_with_rcu_kicker`] / [`umount2_rcu_safe`].
///
/// Stock Mazda `74.00.324A` Linux `3.0.35` (`CONFIG_NO_HZ` + `CONFIG_TREE_RCU` + i.MX6Q WAIT-mode
/// errata) stalls indefinitely inside `sys_umount -> release_mounts -> synchronize_rcu()` (~19.8 s
/// until Renesas VIP watchdog hard-resets the CMU!) whenever Stage 2 PID 1 calls `umount2()`
/// single-threaded with zero runnable threads waking a CPU. A lightweight 20 ms timer wakeup forces
/// RCU grace-period completion in `<= 20-40 ms` while `Condvar::notify_all()` joins in `< 0.1 ms`
/// the instant `umount2()` returns.
pub const UMOUNT_RCU_KICK_INTERVAL_MS: u64 = 20;

/// Linux `umount2(2)` detach flag (`MNT_DETACH = 2`).
pub const MNT_DETACH: i32 = 2;

pub(super) fn run_with_rcu_kicker_with_interval<T, F>(
    interval: Duration,
    on_tick: Option<std::sync::Arc<std::sync::atomic::AtomicUsize>>,
    f: F,
) -> T
where
    F: FnOnce() -> T,
{
    use std::sync::atomic::Ordering;
    use std::sync::{Arc, Condvar, Mutex};

    struct RcuKickerGuard {
        state: Arc<(Mutex<bool>, Condvar)>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Drop for RcuKickerGuard {
        fn drop(&mut self) {
            let (lock, cv) = &*self.state;
            {
                let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
                *done = true;
            }
            cv.notify_all();
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    let state = Arc::new((Mutex::new(false), Condvar::new()));
    let worker_state = Arc::clone(&state);
    let handle = match std::thread::Builder::new()
        .name("mzd-rcu-kick".to_string())
        .spawn(move || {
            let (lock, cv) = &*worker_state;
            let mut done = lock.lock().unwrap_or_else(|e| e.into_inner());
            while !*done {
                let (next, _) = cv
                    .wait_timeout(done, interval)
                    .unwrap_or_else(|e| e.into_inner());
                done = next;
                if let Some(ref ticks) = on_tick {
                    ticks.fetch_add(1, Ordering::Relaxed);
                }
            }
        }) {
        Ok(h) => Some(h),
        Err(e) => {
            eprintln!(
                "MZD_BOOT_UMOUNT_RCU_WARN: failed to spawn mzd-rcu-kick thread ({e}); running umount2 directly"
            );
            None
        }
    };
    let _guard = RcuKickerGuard { state, handle };
    f()
}

/// Execute `f` while a lightweight `20 ms` timer-wakeup thread keeps Linux `3.0.35`'s `CONFIG_NO_HZ`
/// `CONFIG_TREE_RCU` grace periods progressing. Unconditionally stops and joins the kicker thread
/// (even on panic) via RAII before returning.
pub fn run_with_rcu_kicker<T, F: FnOnce() -> T>(f: F) -> T {
    run_with_rcu_kicker_with_interval(Duration::from_millis(UMOUNT_RCU_KICK_INTERVAL_MS), None, f)
}

/// Stock `3.0.35`-safe `umount2(2)` wrapper — the **ONLY** permitted `umount2` call site across
/// `mzd-boot-menu` and `mzd-option-a2-ffx00` (compile-time enforced by keeping `extern "C" fn
/// umount2` strictly function-local here!).
///
/// Captures `std::io::Error::last_os_error()` strictly inside the syscall closure before stopping
/// and joining the `mzd-rcu-kick` thread so exact `errno` is always preserved.
#[cfg(target_os = "linux")]
pub fn umount2_rcu_safe(path: &Path, flags: i32) -> std::io::Result<()> {
    use std::ffi::{c_char, c_int, CString};
    use std::os::unix::ffi::OsStrExt;

    unsafe extern "C" {
        fn umount2(target: *const c_char, flags: c_int) -> c_int;
    }

    let cpath = CString::new(path.as_os_str().as_bytes()).map_err(|_| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("umount2 path contains interior NUL: {}", path.display()),
        )
    })?;
    run_with_rcu_kicker(|| {
        // SAFETY: `cpath` is a valid NUL-terminated path for the duration of the syscall.
        let rc = unsafe { umount2(cpath.as_ptr(), flags as c_int) };
        if rc == 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    })
}

#[cfg(target_os = "linux")]
pub(super) fn umount2_detach_best_effort(path: &Path) {
    use super::linux_ffi::{EINVAL_ERRNO, ENOENT_ERRNO};
    if let Err(err) = umount2_rcu_safe(path, MNT_DETACH) {
        if !matches!(err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO)) {
            eprintln!("MZD_BOOT_UMOUNT_WARN: {}: {err}", path.display());
        }
    }
}
