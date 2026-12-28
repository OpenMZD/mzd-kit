// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux syscall / ioctl FFI boundary for `SYS_kexec_load`, `SYS_reboot(KEXEC)`,
//! eMMC `PARTITION_ACCESS=0` switch, LVDS PWM=0 blanking, and Commander Back key probing.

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

    pub const MS_RDONLY: usize = 0x1;
    pub const MS_NOSUID: usize = 0x2;
    pub const MS_NODEV: usize = 0x4;
    pub const MS_NOEXEC: usize = 0x8;
    pub const MNT_DETACH: i32 = 0x2;
    pub const EVIOCGKEY_96: usize = 0x8060_4518;
    pub const TCGETS: usize = 0x5401;
    pub const TCSETS: usize = 0x5402;
    pub const B230400: u32 = 0o010003;
    pub const CBAUD: u32 = 0o010017;
    pub const CSIZE: u32 = 0o000060;
    pub const CS8: u32 = 0o000060;
    pub const CREAD: u32 = 0o000200;
    pub const PARENB: u32 = 0o000400;
    pub const PARODD: u32 = 0o001000;
    pub const CSTOPB: u32 = 0o000100;
    pub const CLOCAL: u32 = 0o004000;
    pub const CRTSCTS: u32 = 0o20000000000;
    pub const O_NOCTTY_FLAG: i32 = 0o400;

    /// Exact 36-byte Linux kernel `struct termios` UAPI (`TCGETS`/`TCSETS`, identical on
    /// ARMv7/AArch64/x86_64 across glibc and musl).
    #[repr(C)]
    #[derive(Clone, Copy)]
    pub struct KernelTermios {
        pub c_iflag: u32,
        pub c_oflag: u32,
        pub c_cflag: u32,
        pub c_lflag: u32,
        pub c_line: u8,
        pub c_cc: [u8; 19],
    }

    const _: () = assert!(core::mem::size_of::<KernelTermios>() == 36);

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
        pub fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
        pub fn mount(
            source: *const u8,
            target: *const u8,
            fstype: *const u8,
            flags: usize,
            data: *const c_void,
        ) -> i32;
        pub fn umount2(target: *const u8, flags: i32) -> i32;
    }
}

/// Mazda Gen-1 11-byte write-only LVDS backlight PWM=0 frame (`0..=10_000`, checksum `0x87`).
pub const LVDS_BACKLIGHT_BLANK_CMD: [u8; 11] = [
    0x79, 0x04, 0x00, 0x06, 0x01, 0x01, 0x02, 0x00, 0x00, 0x00, 0x87,
];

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

/// Best-effort write-only LVDS backlight PWM=0 blanking (`230400 8E1`, `CREAD=0`, zero touch RX)
/// with 25 ms drain/settle BEFORE tearing down DRM or resetting IPU/MAX9259 across `kexec`.
/// Prevents pulsing static / unlocked GMSL snow when jumping back to Stock `3.0.35` or another OS.
#[cfg(target_os = "linux")]
pub fn blank_lvds_backlight_best_effort() {
    use core::ffi::c_void;
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;
    use std::time::Duration;

    let Ok(file) = OpenOptions::new()
        .write(true)
        .custom_flags(sys::O_NOCTTY_FLAG | O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG)
        .open("/dev/ttymxc0")
    else {
        return;
    };
    let fd = file.as_raw_fd();
    // SAFETY: Zeroed 36-byte Linux UAPI `struct termios` matches ARMv7/x86_64/AArch64.
    let mut tio: sys::KernelTermios = unsafe { core::mem::zeroed() };
    // SAFETY: Valid TTY fd and initialized KernelTermios pointer.
    if unsafe { sys::ioctl(fd, sys::TCGETS, &mut tio) } == 0 {
        tio.c_iflag = 0;
        tio.c_oflag = 0;
        tio.c_lflag = 0;
        tio.c_cflag = (tio.c_cflag
            & !(sys::CSIZE | sys::PARODD | sys::CSTOPB | sys::CRTSCTS | sys::CBAUD | sys::CREAD))
            | sys::CS8
            | sys::PARENB
            | sys::CLOCAL
            | sys::B230400;
        // SAFETY: Valid TTY fd and properly populated `KernelTermios` struct.
        let _ = unsafe { sys::ioctl(fd, sys::TCSETS, &tio) };
    }
    // SAFETY: Valid open write-only TTY fd and 11-byte static PWM=0 command frame.
    let _ = unsafe {
        sys::write(
            fd,
            LVDS_BACKLIGHT_BLANK_CMD.as_ptr().cast::<c_void>(),
            LVDS_BACKLIGHT_BLANK_CMD.len(),
        )
    };
    std::thread::sleep(Duration::from_millis(25));
}

#[cfg(not(target_os = "linux"))]
pub fn blank_lvds_backlight_best_effort() {}

#[cfg(target_os = "linux")]
pub(super) fn linux_evdev_back_pressed() -> bool {
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::io::AsRawFd;

    let entries = match fs::read_dir("/dev/input") {
        Ok(rd) => rd,
        Err(_) => return false,
    };
    const BACK_KEYCODES: [usize; 3] = [158, 14, 1]; // KEY_BACK, KEY_BACKSPACE, KEY_ESC
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !name_str.starts_with("event") {
            continue;
        }
        let path = entry.path();
        let Ok(file) = OpenOptions::new()
            .read(true)
            .custom_flags(O_NOFOLLOW_FLAG | O_CLOEXEC_FLAG | crate::toob::O_NONBLOCK_FLAG)
            .open(&path)
        else {
            continue;
        };
        let mut key_bits = [0u8; 96];
        // SAFETY: Valid open evdev fd and 96-byte writable buffer matching `EVIOCGKEY_96`.
        let rc = unsafe { sys::ioctl(file.as_raw_fd(), sys::EVIOCGKEY_96, key_bits.as_mut_ptr()) };
        if rc >= 0 {
            for &code in &BACK_KEYCODES {
                let byte_idx = code / 8;
                let bit_mask = 1u8 << (code % 8);
                if byte_idx < key_bits.len() && (key_bits[byte_idx] & bit_mask) != 0 {
                    return true;
                }
            }
        }
    }
    false
}

#[cfg(not(target_os = "linux"))]
pub(super) fn linux_evdev_back_pressed() -> bool {
    false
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
        // Fade LVDS backlight PWM=0 cleanly BEFORE IPU/MAX9259 kexec reset so the LCD never
        // flashes pulsing static during Stock 3.0.35 or OS handover.
        blank_lvds_backlight_best_effort();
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
