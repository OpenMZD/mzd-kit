// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-libc Linux UAPI constants, `#[repr(C)]` ABI structs, syscalls (`mknodat`, `mount`,
//! `sync`, `statvfs`), and raw FFI bindings (zero external `libc` crate).
//!
//! Note: `umount2` is intentionally ABSENT from this module — it lives strictly function-local
//! inside `rcu_umount::umount2_rcu_safe` as a compile-time Stock `3.0.35` RCU-stall guard.

use super::sysfs::SysfsDevKind;
use std::ffi::{c_char, c_int, c_long, c_ulong, c_void, CString};
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;
use std::ptr;

pub(super) const O_NONBLOCK: c_int = 0o4000;
pub(super) const O_NOCTTY: c_int = 0o400;
// Linux UAPI `O_NOFOLLOW`: ARM32/AArch64 use 0o100000 (0o400000 is O_LARGEFILE on ARM!).
#[cfg(any(target_arch = "arm", target_arch = "aarch64"))]
pub(super) const O_NOFOLLOW: c_int = 0o100000;
#[cfg(not(any(target_arch = "arm", target_arch = "aarch64")))]
pub(super) const O_NOFOLLOW: c_int = 0o400000;
pub(super) const O_CLOEXEC: c_int = 0o2000000;
pub(super) const PROT_READ: c_int = 1;
pub(super) const PROT_WRITE: c_int = 2;
pub(super) const MAP_SHARED: c_int = 1;
pub(super) const MAP_FAILED: *mut c_void = !0usize as *mut c_void;
pub(super) const POLLIN: i16 = 0x0001;
pub(super) const POLLHUP: i16 = 0x0010;
pub(super) const POLLERR: i16 = 0x0008;
pub(super) const F_GETFL: c_int = 3;
pub(super) const F_SETFL: c_int = 4;

pub(super) const MS_RDONLY: c_ulong = 1;
pub(super) const MS_NOSUID: c_ulong = 2;
pub(super) const MS_NODEV: c_ulong = 4;
pub(super) const MS_NOEXEC: c_ulong = 8;
pub(super) const MS_SYNCHRONOUS: c_ulong = 16;
pub(super) const MS_REMOUNT: c_ulong = 32;
pub(super) const MS_NOATIME: c_ulong = 1024;
pub(super) const MS_NODIRATIME: c_ulong = 2048;
pub(super) const ENOENT_ERRNO: i32 = 2;
pub(super) const EINTR_ERRNO: i32 = 4;
pub(super) const EAGAIN_ERRNO: i32 = 11;
pub(super) const EBUSY_ERRNO: i32 = 16;
pub(super) const EINVAL_ERRNO: i32 = 22;
pub(super) const ENOTTY_ERRNO: i32 = 25;

// DRM UAPI constants & ioctls (verified identical across x86_64/armhf Linux UAPI)
pub(super) const DRM_IOCTL_SET_MASTER: c_ulong = 0x0000_641e;
pub(super) const DRM_IOCTL_DROP_MASTER: c_ulong = 0x0000_641f;
pub(super) const DRM_IOCTL_MODE_GETRESOURCES: c_ulong = 0xc040_64a0;
pub(super) const DRM_IOCTL_MODE_SETCRTC: c_ulong = 0xc068_64a2;
pub(super) const DRM_IOCTL_MODE_GETENCODER: c_ulong = 0xc014_64a6;
pub(super) const DRM_IOCTL_MODE_GETCONNECTOR: c_ulong = 0xc050_64a7;
pub(super) const DRM_IOCTL_MODE_RMFB: c_ulong = 0xc004_64af;
pub(super) const DRM_IOCTL_MODE_CREATE_DUMB: c_ulong = 0xc020_64b2;
pub(super) const DRM_IOCTL_MODE_MAP_DUMB: c_ulong = 0xc010_64b3;
pub(super) const DRM_IOCTL_MODE_DESTROY_DUMB: c_ulong = 0xc004_64b4;
pub(super) const DRM_IOCTL_MODE_ADDFB2: c_ulong = 0xc068_64b8;
pub(super) const DRM_MODE_CONNECTED: u32 = 1;
pub(super) const DRM_MODE_CONNECTOR_LVDS: u32 = 7;
pub(super) const DRM_FORMAT_XRGB8888: u32 =
    (b'X' as u32) | ((b'R' as u32) << 8) | ((b'2' as u32) << 16) | ((b'4' as u32) << 24);

// Linux termios constants (verified identical across ARM32/AArch64/x86_64 Linux UAPI)
pub(super) const TCSANOW: c_int = 0;
pub(super) const TCSAFLUSH: c_int = 2;
pub(super) const INLCR: u32 = 0o000100;
pub(super) const IGNCR: u32 = 0o000200;
pub(super) const ICRNL: u32 = 0o000400;
pub(super) const IXON: u32 = 0o002000;
pub(super) const ISIG: u32 = 0o000001;
pub(super) const ICANON: u32 = 0o000002;
pub(super) const ECHO: u32 = 0o000010;
pub(super) const ECHONL: u32 = 0o000100;
pub(super) const VTIME: usize = 5;
pub(super) const VMIN: usize = 6;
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

#[repr(C)]
pub(super) struct PollFd {
    pub(super) fd: c_int,
    pub(super) events: i16,
    pub(super) revents: i16,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Termios {
    pub(super) c_iflag: u32,
    pub(super) c_oflag: u32,
    pub(super) c_cflag: u32,
    pub(super) c_lflag: u32,
    pub(super) c_line: u8,
    pub(super) c_cc: [u8; 32],
    pub(super) c_ispeed: u32,
    pub(super) c_ospeed: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeCardRes {
    pub(super) fb_id_ptr: u64,
    pub(super) crtc_id_ptr: u64,
    pub(super) connector_id_ptr: u64,
    pub(super) encoder_id_ptr: u64,
    pub(super) count_fbs: u32,
    pub(super) count_crtcs: u32,
    pub(super) count_connectors: u32,
    pub(super) count_encoders: u32,
    pub(super) min_width: u32,
    pub(super) max_width: u32,
    pub(super) min_height: u32,
    pub(super) max_height: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeModeInfo {
    pub(super) clock: u32,
    pub(super) hdisplay: u16,
    pub(super) hsync_start: u16,
    pub(super) hsync_end: u16,
    pub(super) htotal: u16,
    pub(super) hskew: u16,
    pub(super) vdisplay: u16,
    pub(super) vsync_start: u16,
    pub(super) vsync_end: u16,
    pub(super) vtotal: u16,
    pub(super) vscan: u16,
    pub(super) vrefresh: u32,
    pub(super) flags: u32,
    pub(super) type_: u32,
    pub(super) name: [u8; 32],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeGetConnector {
    pub(super) encoders_ptr: u64,
    pub(super) modes_ptr: u64,
    pub(super) props_ptr: u64,
    pub(super) prop_values_ptr: u64,
    pub(super) count_modes: u32,
    pub(super) count_props: u32,
    pub(super) count_encoders: u32,
    pub(super) encoder_id: u32,
    pub(super) connector_id: u32,
    pub(super) connector_type: u32,
    pub(super) connector_type_id: u32,
    pub(super) connection: u32,
    pub(super) mm_width: u32,
    pub(super) mm_height: u32,
    pub(super) subpixel: u32,
    pub(super) pad: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeGetEncoder {
    pub(super) encoder_id: u32,
    pub(super) encoder_type: u32,
    pub(super) crtc_id: u32,
    pub(super) possible_crtcs: u32,
    pub(super) possible_clones: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeCreateDumb {
    pub(super) height: u32,
    pub(super) width: u32,
    pub(super) bpp: u32,
    pub(super) flags: u32,
    pub(super) handle: u32,
    pub(super) pitch: u32,
    pub(super) size: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeMapDumb {
    pub(super) handle: u32,
    pub(super) pad: u32,
    pub(super) offset: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeDestroyDumb {
    pub(super) handle: u32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeFbCmd2 {
    pub(super) fb_id: u32,
    pub(super) width: u32,
    pub(super) height: u32,
    pub(super) pixel_format: u32,
    pub(super) flags: u32,
    pub(super) handles: [u32; 4],
    pub(super) pitches: [u32; 4],
    pub(super) offsets: [u32; 4],
    pub(super) modifier: [u64; 4],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct DrmModeCrtc {
    pub(super) set_connectors_ptr: u64,
    pub(super) count_connectors: u32,
    pub(super) crtc_id: u32,
    pub(super) fb_id: u32,
    pub(super) x: u32,
    pub(super) y: u32,
    pub(super) gamma_size: u32,
    pub(super) mode_valid: u32,
    pub(super) mode: DrmModeModeInfo,
}

const AT_FDCWD: c_int = -100;
const S_IFCHR: u32 = 0o020_000;
const S_IFBLK: u32 = 0o060_000;
const EEXIST: i32 = 17;

#[cfg(target_arch = "arm")]
const SYS_MKNODAT: c_long = 324;
#[cfg(target_arch = "x86_64")]
const SYS_MKNODAT: c_long = 259;
#[cfg(target_arch = "aarch64")]
const SYS_MKNODAT: c_long = 33;

unsafe extern "C" {
    pub(super) fn ioctl(fd: c_int, req: c_ulong, ...) -> c_int;
    fn syscall(num: c_long, ...) -> c_long;
    #[cfg(target_env = "musl")]
    pub(super) fn mmap(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    #[cfg(not(target_env = "musl"))]
    pub(super) fn mmap64(
        addr: *mut c_void,
        length: usize,
        prot: c_int,
        flags: c_int,
        fd: c_int,
        offset: i64,
    ) -> *mut c_void;
    pub(super) fn munmap(addr: *mut c_void, length: usize) -> c_int;
    pub(super) fn poll(fds: *mut PollFd, nfds: c_ulong, timeout: c_int) -> c_int;
    pub(super) fn fcntl(fd: c_int, cmd: c_int, ...) -> c_int;
    pub(super) fn read(fd: c_int, buf: *mut c_void, count: usize) -> isize;
    pub(super) fn write(fd: c_int, buf: *const c_void, count: usize) -> isize;
    pub(super) fn tcgetattr(fd: c_int, termios_p: *mut Termios) -> c_int;
    pub(super) fn tcsetattr(fd: c_int, optional_actions: c_int, termios_p: *const Termios)
        -> c_int;
    pub(super) fn mount(
        source: *const c_char,
        target: *const c_char,
        filesystemtype: *const c_char,
        mountflags: c_ulong,
        data: *const c_void,
    ) -> c_int;
    fn sync();
    #[cfg(not(all(target_pointer_width = "32", not(target_env = "musl"))))]
    fn statvfs(path: *const c_char, buf: *mut c_void) -> c_int;
    #[cfg(all(target_pointer_width = "32", not(target_env = "musl")))]
    fn statvfs64(path: *const c_char, buf: *mut c_void) -> c_int;
}

pub(super) fn mknodat_and_verify(
    dev_path: &Path,
    kind: SysfsDevKind,
    major: u32,
    minor: u32,
    expected_dev: u64,
) -> Result<(), String> {
    let kind_lbl = kind.label();
    let cpath = CString::new(dev_path.to_string_lossy().as_bytes())
        .map_err(|_| format!("invalid {kind_lbl} device path {}", dev_path.display()))?;
    let type_bits = match kind {
        SysfsDevKind::Block => S_IFBLK,
        SysfsDevKind::Char => S_IFCHR,
    };
    let mode: c_ulong = (type_bits | 0o600) as c_ulong;
    // SAFETY: Valid AT_FDCWD + NUL-terminated path + Linux-encoded dev_t.
    let rc = unsafe {
        syscall(
            SYS_MKNODAT,
            AT_FDCWD as c_long,
            cpath.as_ptr(),
            mode,
            expected_dev as c_ulong,
        )
    };
    if rc != 0 {
        let err = std::io::Error::last_os_error();
        if err.raw_os_error() != Some(EEXIST) {
            return Err(format!(
                "mknodat({}, {kind_lbl} {major}:{minor}) failed: {err}",
                dev_path.display()
            ));
        }
    }

    let meta = fs::symlink_metadata(dev_path)
        .map_err(|e| format!("post-mknod stat {} failed: {e}", dev_path.display()))?;
    let matches_kind = match kind {
        SysfsDevKind::Block => meta.file_type().is_block_device(),
        SysfsDevKind::Char => meta.file_type().is_char_device(),
    };
    if meta.file_type().is_symlink() || !matches_kind {
        return Err(format!(
            "{} is not a non-symlink {kind_lbl} device after mknodat",
            dev_path.display()
        ));
    }
    if meta.rdev() != expected_dev {
        return Err(format!(
            "{} rdev mismatch after mknodat (got {:#x}, expected {:#x} for {major}:{minor})",
            dev_path.display(),
            meta.rdev(),
            expected_dev
        ));
    }
    Ok(())
}

#[cfg(target_pointer_width = "64")]
#[repr(C)]
struct LinuxStatvfs {
    f_bsize: c_ulong,
    f_frsize: c_ulong,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: c_ulong,
    f_flag: c_ulong,
    f_namemax: c_ulong,
    __f_spare: [c_int; 6],
}

#[cfg(target_pointer_width = "32")]
#[repr(C)]
struct LinuxStatvfs {
    f_bsize: c_ulong,
    f_frsize: c_ulong,
    f_blocks: u64,
    f_bfree: u64,
    f_bavail: u64,
    f_files: u64,
    f_ffree: u64,
    f_favail: u64,
    f_fsid: c_ulong,
    __f_unused: c_int,
    f_flag: c_ulong,
    f_namemax: c_ulong,
    __f_spare: [c_int; 6],
}

pub(super) fn statvfs_free_bytes(dir: &Path) -> Option<u64> {
    let cpath = CString::new(dir.to_string_lossy().as_bytes()).ok()?;
    // SAFETY: Zeroed LinuxStatvfs matches target ARM32/64-bit statvfs64/statvfs ABI.
    let mut st: LinuxStatvfs = unsafe { std::mem::zeroed() };
    #[cfg(all(target_pointer_width = "32", not(target_env = "musl")))]
    let rc = unsafe { statvfs64(cpath.as_ptr(), (&mut st as *mut LinuxStatvfs).cast()) };
    #[cfg(not(all(target_pointer_width = "32", not(target_env = "musl"))))]
    let rc = unsafe { statvfs(cpath.as_ptr(), (&mut st as *mut LinuxStatvfs).cast()) };
    if rc != 0 {
        return None;
    }
    let unit = if st.f_frsize > 0 {
        st.f_frsize as u64
    } else {
        st.f_bsize as u64
    };
    Some(st.f_bavail.saturating_mul(unit))
}

pub(super) fn mount_ext4_ro_linux(dev: &Path, mnt: &Path) -> Result<(), String> {
    let dev_meta =
        fs::symlink_metadata(dev).map_err(|e| format!("lstat {} failed: {e}", dev.display()))?;
    if dev_meta.file_type().is_symlink() || !dev_meta.file_type().is_block_device() {
        return Err(format!(
            "refusing non-block or symlink device {}",
            dev.display()
        ));
    }
    let mnt_meta =
        fs::symlink_metadata(mnt).map_err(|e| format!("lstat {} failed: {e}", mnt.display()))?;
    if mnt_meta.file_type().is_symlink() || !mnt_meta.file_type().is_dir() {
        return Err(format!(
            "refusing non-directory or symlink mountpoint {}",
            mnt.display()
        ));
    }
    let cdev = CString::new(dev.to_string_lossy().as_bytes())
        .map_err(|_| format!("invalid device path {}", dev.display()))?;
    let cmnt = CString::new(mnt.to_string_lossy().as_bytes())
        .map_err(|_| format!("invalid mountpoint path {}", mnt.display()))?;
    let cfs = CString::new("ext4").map_err(|e| e.to_string())?;
    let flags = MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME | MS_NODIRATIME;
    // SAFETY: Valid NUL-terminated device, mountpoint, and fstype strings with RO flags.
    let rc = unsafe {
        mount(
            cdev.as_ptr(),
            cmnt.as_ptr(),
            cfs.as_ptr(),
            flags,
            ptr::null(),
        )
    };
    if rc != 0 {
        return Err(format!(
            "mount({}, {}, ext4, ro) failed: {}",
            dev.display(),
            mnt.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub(super) fn remount_p3_mountpoint_linux(
    mnt: &Path,
    rw: bool,
    sync_io: bool,
) -> Result<(), String> {
    let ctgt = CString::new(mnt.to_string_lossy().as_bytes())
        .map_err(|_| format!("invalid mountpoint path {}", mnt.display()))?;
    let mut flags = MS_REMOUNT | MS_NOSUID | MS_NODEV | MS_NOATIME | MS_NODIRATIME;
    if !rw {
        flags |= MS_RDONLY;
    }
    if sync_io {
        flags |= MS_SYNCHRONOUS;
    }
    // SAFETY: Valid NUL-terminated target mountpoint path with MS_REMOUNT flag.
    let rc = unsafe { mount(ptr::null(), ctgt.as_ptr(), ptr::null(), flags, ptr::null()) };
    if rc != 0 {
        return Err(format!(
            "mount(MS_REMOUNT, {}, rw={rw}, sync={sync_io}) failed: {}",
            mnt.display(),
            std::io::Error::last_os_error()
        ));
    }
    Ok(())
}

pub(super) fn sync_filesystems_linux() {
    // SAFETY: Standard POSIX/Linux sync(2) takes no arguments and cannot fail.
    unsafe {
        sync();
    }
}
