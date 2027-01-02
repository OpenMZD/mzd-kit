// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux syscall / ioctl FFI boundary for `SYS_kexec_load`, `SYS_reboot(KEXEC)`,
//! and eMMC `PARTITION_ACCESS=0` switch.

use super::{validate_kexec_segments, KexecError, KexecPlan};
#[cfg(target_os = "linux")]
use super::{
    DEFAULT_EMMC_USER_DEV, LINUX_REBOOT_CMD_KEXEC, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
};
use crate::toob::TOOB_SECTOR_SIZE;
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;

/// Perform a read-only 1-sector cache-dropped read on `/dev/mmcblk0` so Linux's
/// `mmc_blk_part_switch()` restores `EXT_CSD[179] PARTITION_ACCESS = 0` before kexec.
pub fn switch_emmc_to_user_area(dev_path: &Path) -> Result<bool, KexecError> {
    let sym = match fs::symlink_metadata(dev_path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => {
            return Err(KexecError::Io(format!("lstat {}: {e}", dev_path.display())));
        }
    };
    if sym.file_type().is_symlink() {
        return Err(KexecError::InvalidInput(format!(
            "refusing symlink eMMC path {}",
            dev_path.display()
        )));
    }

    #[cfg(unix)]
    let mut file = {
        use std::os::unix::fs::OpenOptionsExt;
        OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_CLOEXEC)
            .open(dev_path)
            .map_err(|e| KexecError::Io(format!("open {} RO: {e}", dev_path.display())))?
    };
    #[cfg(not(unix))]
    let mut file = OpenOptions::new()
        .read(true)
        .open(dev_path)
        .map_err(|e| KexecError::Io(format!("open {} RO: {e}", dev_path.display())))?;

    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::FileTypeExt;
        use std::os::unix::io::AsRawFd;
        let ft = file
            .metadata()
            .map_err(|e| KexecError::Io(format!("fstat {}: {e}", dev_path.display())))?
            .file_type();
        if !ft.is_block_device() && !ft.is_file() {
            return Err(KexecError::InvalidInput(format!(
                "{} is neither a block device nor regular file",
                dev_path.display()
            )));
        }
        if ft.is_block_device() {
            // Linux UAPI BLKFLSBUF = _IO(0x12, 97) = 0x1261 (read-only cache invalidation).
            const BLKFLSBUF: libc::c_ulong = 0x1261;
            // SAFETY: `file` is a valid open block-device fd and `BLKFLSBUF` takes no pointer arg.
            let rc = unsafe { libc::ioctl(file.as_raw_fd(), BLKFLSBUF as _, 0usize) };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                return Err(KexecError::Io(format!(
                    "BLKFLSBUF {} failed: {err}",
                    dev_path.display()
                )));
            }
        }
    }

    let mut sector = [0u8; TOOB_SECTOR_SIZE];
    file.read_exact(&mut sector).map_err(|e| {
        KexecError::Io(format!(
            "read 512 B from {} to switch eMMC PARTITION_ACCESS=0: {e}",
            dev_path.display()
        ))
    })?;
    Ok(true)
}

#[cfg(target_os = "linux")]
#[repr(C)]
struct RawKexecSegment {
    buf: *const libc::c_void,
    bufsz: usize,
    mem: *const libc::c_void,
    memsz: usize,
}

/// Validate `plan` and execute `sync()` -> `SYS_kexec_load` -> (`sync()` -> eMMC user-area
/// switch -> LVDS disarm -> `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` unless `load_only`).
pub fn execute_kexec_plan(plan: &KexecPlan, load_only: bool) -> Result<(), KexecError> {
    validate_kexec_segments(&plan.segments)?;
    #[cfg(target_os = "linux")]
    {
        // SAFETY: POSIX `sync()` takes no arguments and is always safe to invoke.
        unsafe {
            libc::sync();
        }
        let raw: Vec<RawKexecSegment> = plan
            .segments
            .iter()
            .map(|seg| RawKexecSegment {
                buf: seg.data.as_ptr().cast::<libc::c_void>(),
                bufsz: seg.data.len(),
                mem: seg.phys_addr as usize as *const libc::c_void,
                memsz: seg.mem_size,
            })
            .collect();

        // SAFETY: `raw` points to `raw.len()` valid `RawKexecSegment`s whose buffers live
        // across the synchronous `SYS_kexec_load` syscall.
        let rc = unsafe {
            libc::syscall(
                libc::SYS_kexec_load,
                plan.entry_phys as usize,
                raw.len(),
                raw.as_ptr(),
                plan.arch_flags,
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecError::Syscall(format!(
                "SYS_kexec_load(entry=0x{:08x}, nr_segments={}, flags=0x{:x}) failed: {err}",
                plan.entry_phys,
                raw.len(),
                plan.arch_flags
            )));
        }

        if !load_only {
            // SAFETY: POSIX `sync()` takes no arguments.
            unsafe {
                libc::sync();
            }
            let _ = switch_emmc_to_user_area(Path::new(DEFAULT_EMMC_USER_DEV))?;
            // Keep Stock `lvds_service` SIGSTOP'd across `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` so
            // it cannot race PWM/HDCP writes after disarm; `Drop` resumes only if `SYS_reboot` fails.
            let _lvds_guard = super::lvds::LvdsServicePauseGuard::pause_stock_lvds_service();
            super::lvds::blank_lvds_backlight_with_stopped_count(_lvds_guard.stopped_pids().len());
            // SAFETY: Invokes Linux kexec reboot with standard magic constants and NULL arg.
            let rc = unsafe {
                libc::syscall(
                    libc::SYS_reboot,
                    LINUX_REBOOT_MAGIC1 as usize,
                    LINUX_REBOOT_MAGIC2 as usize,
                    LINUX_REBOOT_CMD_KEXEC as usize,
                    std::ptr::null::<libc::c_void>(),
                )
            };
            if rc != 0 {
                let err = std::io::Error::last_os_error();
                return Err(KexecError::Syscall(format!(
                    "SYS_reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
                )));
            }
        }
        Ok(())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = load_only;
        Err(KexecError::UnsupportedHost(
            "SYS_kexec_load requires Linux ARMv7 with CONFIG_KEXEC=y".to_string(),
        ))
    }
}
