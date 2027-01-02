// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux syscall / ioctl FFI boundary for `SYS_kexec_load`, `SYS_reboot(KEXEC)`,
//! and eMMC `PARTITION_ACCESS=0` switch.

use super::{KexecError, KexecPlan, KexecTransport};
#[cfg(target_os = "linux")]
use super::{
    DEFAULT_EMMC_USER_DEV, LINUX_REBOOT_CMD_KEXEC, LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2,
};
use crate::toob::TOOB_SECTOR_SIZE;
#[cfg(unix)]
use crate::toob::{O_CLOEXEC_FLAG, O_NOFOLLOW_FLAG};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::path::Path;

#[cfg(target_os = "linux")]
pub(super) mod sys {
    use core::ffi::c_void;

    #[cfg(target_arch = "arm")]
    pub const SYS_KEXEC_LOAD: isize = 347;
    #[cfg(target_arch = "arm")]
    pub const SYS_REBOOT: isize = 88;

    #[cfg(target_arch = "aarch64")]
    pub const SYS_KEXEC_LOAD: isize = 104;
    #[cfg(target_arch = "aarch64")]
    pub const SYS_REBOOT: isize = 142;

    #[cfg(target_arch = "x86_64")]
    pub const SYS_KEXEC_LOAD: isize = 246;
    #[cfg(target_arch = "x86_64")]
    pub const SYS_REBOOT: isize = 169;

    #[repr(C)]
    pub struct RawKexecSegment {
        pub buf: *const c_void,
        pub bufsz: usize,
        pub mem: *const c_void,
        pub memsz: usize,
    }

    extern "C" {
        pub fn syscall(num: isize, ...) -> isize;
        pub fn sync();
        pub fn ioctl(fd: i32, request: usize, ...) -> i32;
    }
}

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
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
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
            const BLKFLSBUF: usize = 0x1261;
            // SAFETY: `file` is a valid open block-device fd and `BLKFLSBUF` takes no pointer arg.
            let rc = unsafe { sys::ioctl(file.as_raw_fd(), BLKFLSBUF, 0usize) };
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

/// Native Linux `SYS_kexec_load` + `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` transport.
#[cfg(target_os = "linux")]
pub struct LinuxKexecTransport;

#[cfg(target_os = "linux")]
impl KexecTransport for LinuxKexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError> {
        use core::ffi::c_void;
        let raw: Vec<sys::RawKexecSegment> = plan
            .segments
            .iter()
            .map(|seg| sys::RawKexecSegment {
                buf: seg.data.as_ptr().cast::<c_void>(),
                bufsz: seg.data.len(),
                mem: seg.phys_addr as usize as *const c_void,
                memsz: seg.mem_size,
            })
            .collect();

        // SAFETY: `raw` points to a contiguous array of `raw.len()` valid `RawKexecSegment`s
        // whose `buf` slices live for the entire duration of the synchronous `SYS_kexec_load` call.
        let rc = unsafe {
            sys::syscall(
                sys::SYS_KEXEC_LOAD,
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
        Ok(())
    }

    fn sync_fs(&mut self) {
        // SAFETY: POSIX `sync()` takes no arguments and is always safe to invoke.
        unsafe {
            sys::sync();
        }
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        let _ = switch_emmc_to_user_area(Path::new(DEFAULT_EMMC_USER_DEV))?;
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        use core::ffi::c_void;
        // Keep Stock `lvds_service` SIGSTOP'd across `SYS_reboot(LINUX_REBOOT_CMD_KEXEC)` so it
        // cannot race PWM/HDCP writes after disarm; `Drop` resumes it only if `SYS_reboot` fails.
        let _lvds_guard = super::lvds::LvdsServicePauseGuard::pause_stock_lvds_service();
        super::lvds::blank_lvds_backlight_with_stopped_count(_lvds_guard.stopped_pids().len());
        // SAFETY: `SYS_reboot(LINUX_REBOOT_MAGIC1, LINUX_REBOOT_MAGIC2, LINUX_REBOOT_CMD_KEXEC, NULL)`
        // invokes the kernel's validated kexec reboot path with no user buffer dereference.
        let rc = unsafe {
            sys::syscall(
                sys::SYS_REBOOT,
                LINUX_REBOOT_MAGIC1 as usize,
                LINUX_REBOOT_MAGIC2 as usize,
                LINUX_REBOOT_CMD_KEXEC as usize,
                core::ptr::null::<c_void>(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            return Err(KexecError::Syscall(format!(
                "SYS_reboot(LINUX_REBOOT_CMD_KEXEC) failed: {err}"
            )));
        }
        Ok(())
    }
}

/// Non-Linux host stub (fails closed on real syscalls; `--dry-run` works everywhere).
#[cfg(not(target_os = "linux"))]
pub struct HostStubKexecTransport;

#[cfg(not(target_os = "linux"))]
impl KexecTransport for HostStubKexecTransport {
    fn kexec_load(&mut self, _plan: &KexecPlan) -> Result<(), KexecError> {
        Err(KexecError::UnsupportedHost(
            "SYS_kexec_load requires Linux ARMv7 with CONFIG_KEXEC=y".to_string(),
        ))
    }

    fn sync_fs(&mut self) {}

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        Err(KexecError::UnsupportedHost(
            "LINUX_REBOOT_CMD_KEXEC requires Linux ARMv7".to_string(),
        ))
    }
}

/// Construct the native [`KexecTransport`] for the current host OS.
pub fn native_kexec_transport() -> Box<dyn KexecTransport> {
    #[cfg(target_os = "linux")]
    {
        Box::new(LinuxKexecTransport)
    }
    #[cfg(not(target_os = "linux"))]
    {
        Box::new(HostStubKexecTransport)
    }
}
