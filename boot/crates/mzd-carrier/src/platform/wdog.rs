// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly bounded `/dev/mem` i.MX6Q `WDOG1_WCR` (`0x020bc000`) warm-reset primitive.

use super::PlatformError;

/// i.MX6Q WDOG1 peripheral base physical address (`WDOG1_WCR`, page-aligned).
/// Proven bit-exact in `#38` Stage 1 (`cmu_gen1.c:1767`) and `oc_kexec_jump.c:304`.
pub const IMX6Q_WDOG1_PHYS_BASE: u64 = 0x020B_C000;
/// Single 4 KiB page mapping window for `WDOG1_WCR`.
pub const IMX6Q_WDOG1_MAP_BYTES: usize = 4096;
/// 16-bit `WDOG1_WCR` value (`WDE=1, SRS=0, WDA=0, WT=0`) asserting immediate i.MX6Q warm reset
/// (`< 50 ms` instead of Stock `3.0.35`'s 15–21 s VIP watchdog timeout hang on `reboot(RESTART)`).
pub const IMX6Q_WDOG1_WCR_WARM_RESET: u16 = 0x0004;

/// Trigger an immediate i.MX6Q `WDOG1` warm reset (`WDOG1_WCR @ 0x020bc000 = 0x0004`) via `/dev/mem`.
///
/// Live execution is strictly restricted to `#[cfg(all(target_os = "linux", target_arch = "arm"))]`
/// on the real `/dev/mem` character device at physical `IMX6Q_WDOG1_PHYS_BASE` (`0x020B_C000`).
pub fn trigger_imx6q_wdog1_warm_reset(dry_run: bool) -> Result<&'static str, PlatformError> {
    if dry_run {
        return Ok("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)");
    }

    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    {
        trigger_imx6q_wdog1_warm_reset_arm()
    }

    #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
    {
        Err(PlatformError::UnsupportedHost(
            "live WDOG1 warm reset requires Linux ARMv7 i.MX6Q".to_string(),
        ))
    }
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
fn ensure_dev_mem_node() -> Result<(), PlatformError> {
    let path = std::path::Path::new("/dev/mem");
    // On Stock 3.0.35 (`CONFIG_DEVTMPFS=n`), `/dev/mem` (char 1:1) may not exist yet in PID-1.
    if std::fs::symlink_metadata(path).is_ok() {
        return Ok(());
    }
    let c_path = std::ffi::CString::new("/dev/mem").expect("static /dev/mem");
    let rdev = ((1u64 << 8) | 1u64) as libc::dev_t;
    // SAFETY: Valid NUL-terminated path and Linux char major 1 / minor 1 (`mem`).
    let rc = unsafe { libc::mknod(c_path.as_ptr(), libc::S_IFCHR | 0o600, rdev) };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(libc::EEXIST) {
            return Err(PlatformError::KexecFailed(format!(
                "mknod /dev/mem (1:1) failed: {err}"
            )));
        }
    }
    Ok(())
}

#[cfg(all(target_os = "linux", target_arch = "arm"))]
fn trigger_imx6q_wdog1_warm_reset_arm() -> Result<&'static str, PlatformError> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{FileTypeExt, OpenOptionsExt};

    ensure_dev_mem_node()?;
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_SYNC | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open("/dev/mem")
        .map_err(|e| PlatformError::KexecFailed(format!("open /dev/mem for WDOG1 reset: {e}")))?;
    let meta = file
        .metadata()
        .map_err(|e| PlatformError::KexecFailed(format!("fstat /dev/mem failed: {e}")))?;
    if !meta.file_type().is_char_device() {
        return Err(PlatformError::KexecFailed(
            "refusing non-char-device /dev/mem for WDOG1 reset".to_string(),
        ));
    }

    let off = libc::off_t::try_from(IMX6Q_WDOG1_PHYS_BASE).map_err(|_| {
        PlatformError::KexecFailed(format!(
            "WDOG1 map offset 0x{IMX6Q_WDOG1_PHYS_BASE:x} overflows off_t"
        ))
    })?;
    // SAFETY: Valid open `/dev/mem` char fd, page-aligned WDOG1 base, bounded 4 KiB window.
    let raw = unsafe {
        libc::mmap(
            std::ptr::null_mut(),
            IMX6Q_WDOG1_MAP_BYTES,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
            file.as_raw_fd(),
            off,
        )
    };
    if raw == libc::MAP_FAILED {
        let err = std::io::Error::last_os_error();
        return Err(PlatformError::KexecFailed(format!(
            "mmap(/dev/mem, offset=0x{IMX6Q_WDOG1_PHYS_BASE:x}, len={IMX6Q_WDOG1_MAP_BYTES}) failed: {err}"
        )));
    }

    println!(
        "WDOG1_WARM_RESET: writing 0x{:04x} to 0x{:08x}",
        IMX6Q_WDOG1_WCR_WARM_RESET, IMX6Q_WDOG1_PHYS_BASE
    );
    let _ = std::io::stdout().flush();
    std::thread::sleep(std::time::Duration::from_millis(20));

    // SAFETY: `raw` is page-aligned (`align >= 4096`) and writable for `IMX6Q_WDOG1_MAP_BYTES`.
    unsafe {
        std::ptr::write_volatile(raw.cast::<u16>(), IMX6Q_WDOG1_WCR_WARM_RESET);
    }

    std::thread::sleep(std::time::Duration::from_millis(250));
    // SAFETY: `raw` was returned by `libc::mmap` with length `IMX6Q_WDOG1_MAP_BYTES`.
    unsafe {
        let _ = libc::munmap(raw, IMX6Q_WDOG1_MAP_BYTES);
    }

    Err(PlatformError::KexecFailed(
        "i.MX6Q WDOG1 warm reset did not trigger within 250 ms".to_string(),
    ))
}
