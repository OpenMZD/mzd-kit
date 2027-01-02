// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux-specific PID-1 syscall bindings, mount/device helpers, console attach, `insmod`, and
//! warm-reset / reboot helpers.

mod display_wait;
mod entry;
mod modules_bringup;
mod path_a_ops;
mod stage2_launch;
mod vip_guard;

pub(crate) use display_wait::{
    blank_lvds_display_best_effort, stop_vip_and_log, wake_lvds_display_best_effort,
};
pub use entry::run_as_pid1;
pub(crate) use modules_bringup::read_stock_region_profile_ro;
pub(crate) use path_a_ops::{Pid1PathAOps, Pid1PathAOpsConfig};
pub(crate) use stage2_launch::{execve_in_place, write_reexec_sentinel_atomic};
pub(crate) use vip_guard::VipKeepaliveGuard;

use crate::OptionA2Error;
use mzd_boot_menu::hw_linux::{
    SysfsDevKind, ensure_dev_node_major_minor, wait_dev_node_from_sysfs,
};
use std::ffi::{CString, c_char, c_int, c_long, c_ulong, c_void};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

const O_RDWR: c_int = 2;
pub(super) const O_NOCTTY: c_int = 0o400;
const EEXIST: i32 = 17;
const LINUX_REBOOT_CMD_RESTART: c_int = 0x0123_4567;
pub(crate) const MS_NOSUID: c_ulong = 0x0002;
pub(crate) const MS_NODEV: c_ulong = 0x0004;
pub(crate) const MS_NOEXEC: c_ulong = 0x0008;
pub(crate) const MS_RDONLY: c_ulong = 0x0001;
pub(crate) const MS_REMOUNT: c_ulong = 0x0020;
pub(crate) const MS_NOATIME: c_ulong = 0x0400;
const ENOENT_ERRNO: i32 = 2;
const EINVAL_ERRNO: i32 = 22;
pub(super) const POLLPRI: i16 = 0x0002;
pub(super) const POLLERR: i16 = 0x0008;

// Linux kernel UAPI termios ioctls & flags (verified via arm-linux-gnueabihf-gcc
// <asm/termbits.h> & <asm/ioctls.h> — identical across glibc and musl!).
pub(super) const TCGETS: usize = 0x5401;
pub(super) const TCSETS: usize = 0x5402;
pub(super) const B230400: u32 = 0o010003;
pub(super) const CBAUD: u32 = 0o010017;
pub(super) const CSIZE: u32 = 0o000060;
pub(super) const CS8: u32 = 0o000060;
pub(super) const PARENB: u32 = 0o000400;
pub(super) const PARODD: u32 = 0o001000;
pub(super) const CSTOPB: u32 = 0o000100;
pub(super) const CLOCAL: u32 = 0o004000;
pub(super) const CREAD: u32 = 0o000200;
pub(super) const CRTSCTS: u32 = 0o20000000000;

pub(super) const F_GETFL: c_int = 3;
pub(super) const F_SETFL: c_int = 4;
pub(super) const O_NONBLOCK: c_int = 0o4000;

#[repr(C)]
pub(super) struct KernelTermios {
    pub(super) c_iflag: u32,
    pub(super) c_oflag: u32,
    pub(super) c_cflag: u32,
    pub(super) c_lflag: u32,
    pub(super) c_line: u8,
    pub(super) c_cc: [u8; 19],
}

const _: () = assert!(std::mem::size_of::<KernelTermios>() == 36);

#[cfg(target_arch = "arm")]
const SYS_INIT_MODULE: c_long = 128;
#[cfg(target_arch = "x86_64")]
const SYS_INIT_MODULE: c_long = 175;
#[cfg(target_arch = "aarch64")]
const SYS_INIT_MODULE: c_long = 105;

#[repr(C)]
pub(super) struct PollFd {
    pub(super) fd: c_int,
    pub(super) events: i16,
    pub(super) revents: i16,
}

unsafe extern "C" {
    pub(super) fn getpid() -> c_int;
    fn mount(
        source: *const c_char,
        target: *const c_char,
        fstype: *const c_char,
        flags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn open(path: *const c_char, oflag: c_int, ...) -> c_int;
    fn dup2(oldfd: c_int, newfd: c_int) -> c_int;
    fn close(fd: c_int) -> c_int;
    pub(super) fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    pub(super) fn ioctl(fd: c_int, request: usize, ...) -> c_int;
    pub(super) fn sync();
    fn reboot(cmd: c_int) -> c_int;
    pub(super) fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    pub(super) fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    fn syscall(num: c_long, ...) -> c_long;
    pub(super) fn execve(
        path: *const c_char,
        argv: *const *const c_char,
        envp: *const *const c_char,
    ) -> c_int;
}

pub(crate) fn mount_fs(
    source: &str,
    target: &str,
    fstype: &str,
    flags: c_ulong,
    data: &str,
) -> Result<(), String> {
    let c_src = CString::new(source).map_err(|_| "invalid mount source".to_string())?;
    let c_tgt = CString::new(target).map_err(|_| "invalid mount target".to_string())?;
    let c_fs = CString::new(fstype).map_err(|_| "invalid mount fstype".to_string())?;
    let c_data = CString::new(data).map_err(|_| "invalid mount data".to_string())?;
    // SAFETY: All pointers are valid NUL-terminated CStrings for the duration of the call.
    let rc = unsafe {
        mount(
            c_src.as_ptr(),
            c_tgt.as_ptr(),
            c_fs.as_ptr(),
            flags,
            if data.is_empty() {
                std::ptr::null()
            } else {
                c_data.as_ptr().cast::<c_void>()
            },
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(format!(
            "mount({source}, {target}, {fstype}) failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

pub(crate) fn umount_path(target: &str) {
    let path = Path::new(target);
    if let Err(err) = mzd_boot_menu::hw_linux::umount2_rcu_safe(path, 0)
        && !matches!(err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO))
        && let Err(det_err) =
            mzd_boot_menu::hw_linux::umount2_rcu_safe(path, mzd_boot_menu::hw_linux::MNT_DETACH)
        && !matches!(det_err.raw_os_error(), Some(ENOENT_ERRNO | EINVAL_ERRNO))
    {
        eprintln!(
            "GL_FLASH_HELPER_UMOUNT_WARN: umount({target}) failed: {err}; MNT_DETACH failed: {det_err}"
        );
    }
}

pub(crate) fn ensure_sd_block_node(dev: &str) -> bool {
    let p = Path::new(dev);
    let Some(name) = dev.strip_prefix("/dev/") else {
        return false;
    };
    let disk: String = name.chars().take_while(|c| !c.is_ascii_digit()).collect();
    let sys_path = if disk == name {
        format!("/sys/block/{disk}/dev")
    } else {
        format!("/sys/block/{disk}/{name}/dev")
    };
    wait_block_dev(p, &sys_path, 5, Duration::from_millis(20))
}

pub(crate) fn wait_block_dev(
    dev_path: &Path,
    sysfs_dev_path: &str,
    attempts: usize,
    delay: Duration,
) -> bool {
    match wait_dev_node_from_sysfs(
        dev_path,
        Path::new(sysfs_dev_path),
        SysfsDevKind::Block,
        attempts,
        delay,
    ) {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_DEV_ERR: {}: {e}", dev_path.display());
            false
        }
    }
}

pub(super) fn wait_char_dev(
    dev_path: &Path,
    sysfs_dev_path: &str,
    attempts: usize,
    delay: Duration,
) -> bool {
    match wait_dev_node_from_sysfs(
        dev_path,
        Path::new(sysfs_dev_path),
        SysfsDevKind::Char,
        attempts,
        delay,
    ) {
        Ok(ready) => ready,
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_DEV_ERR: {}: {e}", dev_path.display());
            false
        }
    }
}

/// Single canonical live Stage 2 read-only SPI-NOR `mtd0..mtd3` allowlist preflight.
///
/// Stock `3.0.35` builds `spi_imx`, `mtdchar`, and `m25p80` directly into `zImage` (zero `.ko`
/// modules), while `entry.rs`'s best-effort `devtmpfs` mount fails on Stock `3.0.35`
/// (`CONFIG_DEVTMPFS=n`). `wait_char_dev` materializes `/dev/mtd0..mtd3` from
/// `/sys/class/mtd/mtd{0..3}/dev` and fails closed if any device is missing, unreadable,
/// unrecognized in the allowlist, or `mtd1[0] != 0xff`.
pub(crate) fn verify_live_stage2_bootloader_preflight() -> Result<(), String> {
    for idx in 0..4 {
        let dev = format!("/dev/mtd{idx}");
        let sysfs = format!("/sys/class/mtd/mtd{idx}/dev");
        if !wait_char_dev(Path::new(&dev), &sysfs, 20, Duration::from_millis(50)) {
            return Err(format!(
                "SPI-NOR preflight failed closed: {dev} unavailable ({sysfs})"
            ));
        }
    }
    let report = mzd_boot_kexec::toob::verify_bootloader_preflight_ro(
        Path::new("/dev/mtd0"),
        Path::new("/dev/mtd1"),
        Path::new("/dev/mtd2"),
        Path::new("/dev/mtd3"),
    )
    .map_err(|e| format!("SPI-NOR preflight read failed: {e}"))?;
    if !report.all_allowlisted() {
        let detail = report
            .mismatch_summary()
            .unwrap_or_else(|| "unrecognized SPI-NOR bootloader".to_string());
        return Err(format!("SPI-NOR preflight refused: {detail}"));
    }
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "STAGE2_MTD_PREFLIGHT_PASS: mtd0={} mtd1=0x{:02x} mtd2={} mtd3={}",
        report.mtd0.sha256, report.mtd1_first_byte, report.mtd2.sha256, report.mtd3.sha256
    ));
    Ok(())
}

pub(super) fn is_fs_registered(fstype: &str) -> bool {
    let Ok(txt) = std::fs::read_to_string("/proc/filesystems") else {
        return false;
    };
    txt.lines()
        .any(|line| line.split_whitespace().last() == Some(fstype))
}

pub(crate) fn is_mountpoint_active(target: &str) -> bool {
    let Ok(txt) = std::fs::read_to_string("/proc/mounts") else {
        return false;
    };
    let norm = target.trim_end_matches('/');
    txt.lines().any(|line| {
        line.split_whitespace()
            .nth(1)
            .is_some_and(|mp| mp.trim_end_matches('/') == norm)
    })
}

pub(super) fn umount_strict(target: &str, ctx: &str) -> Result<(), OptionA2Error> {
    if !is_mountpoint_active(target) {
        return Ok(());
    }
    mzd_boot_menu::hw_linux::umount2_rcu_safe(Path::new(target), 0)
        .map_err(|e| OptionA2Error::Io(format!("{ctx}: umount({target}) failed: {e}")))?;
    if is_mountpoint_active(target) {
        return Err(OptionA2Error::SafetyInterlock(format!(
            "{ctx}: {target} remained mounted after umount"
        )));
    }
    Ok(())
}

pub(crate) fn sync_all_filesystems() {
    // SAFETY: POSIX `sync(2)` takes no arguments and synchronously flushes all dirty kernel
    // VFS superblocks, FAT32 directory/FAT tables, and block-layer buffers.
    unsafe {
        sync();
    }
}

pub(super) fn attach_console() {
    let Ok(c_console) = CString::new("/dev/console") else {
        return;
    };
    // SAFETY: NUL-terminated path; materializes /dev/console (5,1) via shared helper if absent.
    unsafe {
        let mut fd = open(c_console.as_ptr(), O_RDWR);
        if fd < 0 {
            let _ =
                ensure_dev_node_major_minor(Path::new("/dev/console"), SysfsDevKind::Char, 5, 1);
            fd = open(c_console.as_ptr(), O_RDWR);
        }
        if fd >= 0 {
            let _ = dup2(fd, 0);
            let _ = dup2(fd, 1);
            let _ = dup2(fd, 2);
            if fd > 2 {
                let _ = close(fd);
            }
        }
    }
}

pub(super) fn insmod_file(path: &Path) -> Result<(), String> {
    const MAX_KO_BYTES: u64 = 2 * 1024 * 1024;
    let sym = std::fs::symlink_metadata(path).map_err(|e| format!("lstat failed: {e}"))?;
    if sym.file_type().is_symlink() {
        return Err("refusing symlink kernel module".to_string());
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| format!("open failed: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("fstat failed: {e}"))?;
    if !meta.file_type().is_file() || meta.len() == 0 || meta.len() > MAX_KO_BYTES {
        return Err(format!(
            "module must be a regular file in 1..={MAX_KO_BYTES} bytes"
        ));
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_KO_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|e| format!("read failed: {e}"))?;
    if bytes.len() as u64 > MAX_KO_BYTES {
        return Err(format!("module grew beyond {MAX_KO_BYTES} bytes"));
    }
    let empty = CString::new("").unwrap();
    // SAFETY: `bytes` stays alive across `SYS_init_module` and `empty` is NUL-terminated.
    let rc = unsafe {
        syscall(
            SYS_INIT_MODULE,
            bytes.as_ptr(),
            bytes.len() as c_ulong,
            empty.as_ptr(),
        )
    };
    if rc == 0 {
        return Ok(());
    }
    let err = std::io::Error::last_os_error();
    if err.raw_os_error() == Some(EEXIST) {
        return Ok(());
    }
    Err(format!("SYS_init_module failed: {err}"))
}

pub(crate) fn sync_and_reboot_with_carrier(carrier_bin: Option<&Path>) -> ! {
    // SAFETY: Standard Linux sync(2) flushes dirty VFS/block buffers before reset.
    unsafe {
        sync();
    }
    std::thread::sleep(Duration::from_millis(100));

    // On Stock 3.0.35 PID 1 (`CONFIG_MAGIC_SYSRQ=n`, no JCI `sm`), `reboot(RESTART)` can
    // stall 15–21 s waiting on the VIP hardware watchdog. Invoke `mzd-carrier wdog-reset`
    // (isolated Layer-0 `/dev/mem` WDOG1_WCR @ 0x020bc000 = 0x0004 boundary) for an instant
    // `< 100 ms` i.MX6Q warm reset, falling back cleanly to `reboot(RESTART)` if unavailable.
    let carrier = carrier_bin.unwrap_or_else(|| Path::new("/bin/mzd-carrier"));
    let carrier_ok = std::fs::symlink_metadata(carrier)
        .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        .unwrap_or(false);
    if carrier_ok {
        let args = crate::stage2_menu::build_stage2_wdog_reset_args();
        match Command::new(carrier).args(&args).status() {
            Ok(st) => {
                eprintln!(
                    "GL_FLASH_HELPER_REBOOT_WARN: {} wdog-reset returned ({st}); falling back to reboot(RESTART)",
                    carrier.display()
                );
            }
            Err(e) => {
                eprintln!(
                    "GL_FLASH_HELPER_REBOOT_WARN: exec {} wdog-reset failed ({e}); falling back to reboot(RESTART)",
                    carrier.display()
                );
            }
        }
    }

    // SAFETY: Standard Linux reboot(LINUX_REBOOT_CMD_RESTART) fallback as PID 1.
    unsafe {
        let _ = reboot(LINUX_REBOOT_CMD_RESTART);
    }
    let _ = std::fs::write("/proc/sysrq-trigger", b"b");
    loop {
        std::thread::sleep(Duration::from_secs(10));
    }
}

pub(crate) fn sync_and_reboot() -> ! {
    sync_and_reboot_with_carrier(None)
}
