// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly bounded `/dev/mem` i.MX6Q `WDOG1_WCR` (`0x020bc000`) warm-reset primitive.

use super::PlatformError;
use std::fs;
use std::path::Path;

/// i.MX6Q WDOG1 peripheral base physical address (`WDOG1_WCR`, page-aligned).
/// Proven bit-exact in `#38` Stage 1 (`cmu_gen1.c:1767`) and `oc_kexec_jump.c:304`.
pub const IMX6Q_WDOG1_PHYS_BASE: u64 = 0x020B_C000;
/// Single 4 KiB page mapping window for `WDOG1_WCR`.
pub const IMX6Q_WDOG1_MAP_BYTES: usize = 4096;
/// 16-bit `WDOG1_WCR` value (`WDE=1, SRS=0, WDA=0, WT=0`) asserting immediate i.MX6Q warm reset
/// (`< 50 ms` instead of Stock `3.0.35`'s 15–21 s VIP watchdog timeout hang on `reboot(RESTART)`).
pub const IMX6Q_WDOG1_WCR_WARM_RESET: u16 = 0x0004;

/// Trigger an immediate i.MX6Q `WDOG1` warm reset (`WDOG1_WCR @ 0x020bc000 = 0x0004`) via `/dev/mem`
/// (the single Layer-0 `/dev/mem` boundary authorized by `AGENTS.md` #4 / safety Gate `[11/20]`).
///
/// Safety guarantees:
/// - `dry_run == true`: validates path (refusing symlinks if present) with zero writes.
/// - Real char device (`/dev/mem`): permitted ONLY on `#[cfg(all(target_os = "linux", target_arch = "arm"))]`
///   and strictly confined to the single 4 KiB page at `IMX6Q_WDOG1_PHYS_BASE` (`0x020B_C000`).
/// - Regular backing file (`>= 4096 B`, Linux test harness): writes LE `0x0004` at offset 0 via
///   `mmap` so unit/integration tests verify the exact 16-bit write without touching hardware.
pub fn trigger_imx6q_wdog1_warm_reset(
    dev_mem_path: Option<&Path>,
    dry_run: bool,
) -> Result<&'static str, PlatformError> {
    let path = dev_mem_path.unwrap_or_else(|| Path::new("/dev/mem"));
    if let Ok(sym) = fs::symlink_metadata(path)
        && sym.file_type().is_symlink()
    {
        return Err(PlatformError::KexecFailed(format!(
            "refusing symlink WDOG1 target {}",
            path.display()
        )));
    }
    if dry_run {
        return Ok("DRY_RUN: WOULD_WDOG1_WARM_RESET (0x020bc000=0x0004)");
    }

    #[cfg(target_os = "linux")]
    {
        trigger_imx6q_wdog1_warm_reset_linux(dev_mem_path, path)
    }

    #[cfg(not(target_os = "linux"))]
    {
        Err(PlatformError::UnsupportedHost(
            "live WDOG1 warm reset requires Linux ARMv7 i.MX6Q".to_string(),
        ))
    }
}

#[cfg(target_os = "linux")]
fn ensure_default_dev_mem_node(path: &Path) -> Result<(), PlatformError> {
    // On Stock 3.0.35 (`CONFIG_DEVTMPFS=n`), `/dev/mem` (char 1:1) may not exist yet in PID-1.
    if fs::symlink_metadata(path).is_ok() {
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

#[cfg(target_os = "linux")]
fn resolve_wdog1_target(meta: &fs::Metadata, path: &Path) -> Result<(u64, bool), PlatformError> {
    use std::os::unix::fs::FileTypeExt;

    let ft = meta.file_type();
    if ft.is_char_device() {
        #[cfg(not(target_arch = "arm"))]
        {
            return Err(PlatformError::UnsupportedHost(
                "live char-device WDOG1 warm reset is restricted to Linux ARMv7 i.MX6Q".to_string(),
            ));
        }
        #[cfg(target_arch = "arm")]
        {
            if path != Path::new("/dev/mem") {
                return Err(PlatformError::KexecFailed(format!(
                    "refusing char-device WDOG1 reset on non-/dev/mem target {}",
                    path.display()
                )));
            }
            return Ok((IMX6Q_WDOG1_PHYS_BASE, true));
        }
    }
    if ft.is_file() {
        if meta.len() < IMX6Q_WDOG1_MAP_BYTES as u64 {
            return Err(PlatformError::KexecFailed(format!(
                "WDOG1 test file {} too small ({} < {IMX6Q_WDOG1_MAP_BYTES} bytes)",
                path.display(),
                meta.len()
            )));
        }
        return Ok((0u64, false));
    }
    Err(PlatformError::KexecFailed(format!(
        "refusing non-char/non-regular WDOG1 target {}",
        path.display()
    )))
}

#[cfg(target_os = "linux")]
fn trigger_imx6q_wdog1_warm_reset_linux(
    dev_mem_path: Option<&Path>,
    path: &Path,
) -> Result<&'static str, PlatformError> {
    use std::io::Write;
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::OpenOptionsExt;

    if dev_mem_path.is_none() {
        ensure_default_dev_mem_node(path)?;
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_SYNC | libc::O_CLOEXEC | libc::O_NOFOLLOW)
        .open(path)
        .map_err(|e| {
            PlatformError::KexecFailed(format!(
                "open {} for WDOG1 reset failed: {e}",
                path.display()
            ))
        })?;
    let meta = file
        .metadata()
        .map_err(|e| PlatformError::KexecFailed(format!("fstat {} failed: {e}", path.display())))?;
    let (map_offset, is_real_hw) = resolve_wdog1_target(&meta, path)?;

    let off = libc::off_t::try_from(map_offset).map_err(|_| {
        PlatformError::KexecFailed(format!("WDOG1 map offset 0x{map_offset:x} overflows off_t"))
    })?;
    // SAFETY: Valid open fd, page-aligned offset, and bounded 4 KiB window.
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
            "mmap({}, offset=0x{map_offset:x}, len={IMX6Q_WDOG1_MAP_BYTES}) failed: {err}",
            path.display()
        )));
    }

    if is_real_hw {
        println!(
            "WDOG1_WARM_RESET: writing 0x{:04x} to 0x{:08x}",
            IMX6Q_WDOG1_WCR_WARM_RESET, IMX6Q_WDOG1_PHYS_BASE
        );
        let _ = std::io::stdout().flush();
        std::thread::sleep(std::time::Duration::from_millis(20));
    }

    // SAFETY: `raw` is page-aligned (`align >= 4096`) and writable for `IMX6Q_WDOG1_MAP_BYTES`.
    unsafe {
        std::ptr::write_volatile(raw.cast::<u16>(), IMX6Q_WDOG1_WCR_WARM_RESET);
    }

    if is_real_hw {
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // SAFETY: `raw` was returned by `libc::mmap` with length `IMX6Q_WDOG1_MAP_BYTES`.
    unsafe {
        let _ = libc::munmap(raw, IMX6Q_WDOG1_MAP_BYTES);
    }

    if is_real_hw {
        Err(PlatformError::KexecFailed(
            "i.MX6Q WDOG1 warm reset did not trigger within 250 ms".to_string(),
        ))
    } else {
        Ok("WDOG1_WARM_RESET_TEST_FILE_OK")
    }
}
