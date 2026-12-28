// SPDX-License-Identifier: GPL-3.0-or-later
//! Two-Stage `/dev/mmcblk0p4` ext4 persistence mount, RO/RW quiesce, and `syncfs` helpers.

#[cfg(target_os = "linux")]
use super::{spawn_and_wait_logged, MZD_BOOT_BIN};
use std::path::Path;

#[cfg(target_os = "linux")]
pub(super) const PATH_A_P4_DEV: &str = "/dev/mmcblk0p4";
#[cfg(target_os = "linux")]
const PATH_A_P3_BOOTED_MARKER: &str = "/run/mzd-boot/p3-booted";
#[cfg(target_os = "linux")]
const PATH_A_PROBE_MNT: &str = "/run/mzd-boot/p3-probe";
pub(crate) const PATH_A_PERSIST_MNT: &str = "/mnt/p3-persist";
#[cfg(target_os = "linux")]
pub(crate) const PATH_A_PERSIST_ACTIVE_MARKER: &str = "/run/mzd-init/p3-persist-active";
pub(crate) const PATH_A_P4_RW_READY_MARKER: &str = "/run/mzd-init/p4-rw-ready";

/// Pure selector strictly targeting Two-Stage 4-partition `/dev/mmcblk0p4`
/// (`mmcblk0p3` is strictly the 16 MiB kernel-RO Stage 2 partition; legacy 3-part is retired).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const fn select_path_a_data_dev(p4_is_block: bool) -> Option<&'static str> {
    if p4_is_block {
        Some("/dev/mmcblk0p4")
    } else {
        None
    }
}

#[cfg(target_os = "linux")]
pub(super) fn is_non_symlink_block_dev(path: &str) -> bool {
    use std::os::unix::fs::FileTypeExt;
    std::fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
}

#[cfg(target_os = "linux")]
pub(super) fn resolve_active_path_a_dev() -> Option<&'static str> {
    select_path_a_data_dev(is_non_symlink_block_dev(PATH_A_P4_DEV))
}

#[cfg(target_os = "linux")]
pub(super) fn is_mzb1_active() -> bool {
    let args = vec!["mzb1".to_owned(), "read".to_owned()];
    spawn_and_wait_logged(MZD_BOOT_BIN, &args).is_ok()
}

/// Parse `/proc/mounts` text and verify whether `mount_point` is currently mounted `ext4` (either
/// `ro` during early async boot promotion or `rw`) from `expected_dev`. Pure cross-platform helper.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn proc_mounts_has_ext4(
    proc_mounts: &str,
    expected_dev: &str,
    mount_point: &str,
) -> bool {
    let target = if mount_point.len() > 1 {
        mount_point.trim_end_matches('/')
    } else {
        mount_point
    };
    if expected_dev.is_empty() || target.is_empty() {
        return false;
    }
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(mnt) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let Some(_opts) = fields.next() else {
            continue;
        };
        if dev == expected_dev && mnt == target && fstype == "ext4" {
            return true;
        }
    }
    false
}

/// Parse `/proc/mounts` text and verify whether `mount_point` is currently mounted `ext4` with
/// the `rw` option (exact comma-delimited option token) from `expected_dev`. Pure cross-platform helper.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn proc_mounts_has_ext4_rw(
    proc_mounts: &str,
    expected_dev: &str,
    mount_point: &str,
) -> bool {
    let target = if mount_point.len() > 1 {
        mount_point.trim_end_matches('/')
    } else {
        mount_point
    };
    if expected_dev.is_empty() || target.is_empty() {
        return false;
    }
    for line in proc_mounts.lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(dev) = fields.next() else {
            continue;
        };
        let Some(mnt) = fields.next() else {
            continue;
        };
        let Some(fstype) = fields.next() else {
            continue;
        };
        let Some(opts) = fields.next() else {
            continue;
        };
        if dev == expected_dev
            && mnt == target
            && fstype == "ext4"
            && opts.split(',').any(|o| o == "rw")
        {
            return true;
        }
    }
    false
}

/// True when Path A (`mmcblk0p4` two-stage or legacy `mmcblk0p3`) persistence is currently
/// mounted as `ext4` (either `ro` during early async boot promotion or `rw`) at `/mnt/p3-persist`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_p3_persist_mounted() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mnt_ok = std::fs::symlink_metadata(PATH_A_PERSIST_MNT)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
        if !mnt_ok {
            return false;
        }
        let Some(dev) = resolve_active_path_a_dev() else {
            return false;
        };
        std::fs::read_to_string("/proc/mounts")
            .map(|raw| proc_mounts_has_ext4(&raw, dev, PATH_A_PERSIST_MNT))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when Path A (`mmcblk0p4` two-stage or legacy `mmcblk0p3`) persistence is currently
/// mounted read-write at `/mnt/p3-persist`.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn is_p3_persist_mounted_rw() -> bool {
    #[cfg(target_os = "linux")]
    {
        let mnt_ok = std::fs::symlink_metadata(PATH_A_PERSIST_MNT)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir());
        if !mnt_ok {
            return false;
        }
        let Some(dev) = resolve_active_path_a_dev() else {
            return false;
        };
        std::fs::read_to_string("/proc/mounts")
            .map(|raw| proc_mounts_has_ext4_rw(&raw, dev, PATH_A_PERSIST_MNT))
            .unwrap_or(false)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when `/init` initialized Path A `mmcblk0p4`/`mmcblk0p3` ext4 persistence
/// (`/run/mzd-init/p3-persist-active` regular non-symlink AND `/mnt/p3-persist` is live ext4,
/// including during the early boot window before background `remount,rw` completes).
pub(crate) fn is_p3_persist_active() -> bool {
    #[cfg(target_os = "linux")]
    {
        let marker_ok = std::fs::symlink_metadata(PATH_A_PERSIST_ACTIVE_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file());
        marker_ok && is_p3_persist_mounted()
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// True when `/init`'s async `p4` RO -> RW promotion has completed and stamped the regular
/// non-symlink `/run/mzd-init/p4-rw-ready` marker (meaning BOTH `/mnt/p3-persist` AND its 4
/// `/var` bind mounts — including `/var/lib/mzd` — have cleared `MNT_READONLY`).
pub(crate) fn is_p3_persist_rw_ready() -> bool {
    #[cfg(target_os = "linux")]
    {
        std::fs::symlink_metadata(PATH_A_P4_RW_READY_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Remount live `/mnt/p3-persist` ext4 superblock read-write (with `commit=1` fallback to default
/// ext4 data), preserving `nosuid,nodev,noexec,noatime,nodiratime` while keeping `/` `MNT_READONLY`.
#[cfg(target_os = "linux")]
pub(crate) fn remount_p3_persist_rw() -> Result<(), String> {
    use std::ffi::CString;
    let cmnt = CString::new(PATH_A_PERSIST_MNT).map_err(|e| e.to_string())?;
    let copt = CString::new("commit=1").map_err(|e| e.to_string())?;
    let flags = libc::MS_REMOUNT
        | libc::MS_NOSUID
        | libc::MS_NODEV
        | libc::MS_NOEXEC
        | libc::MS_NOATIME
        | libc::MS_NODIRATIME;
    // SAFETY: Valid NUL-terminated mountpoint and ext4 option string for MS_REMOUNT.
    let rc = unsafe {
        libc::mount(
            std::ptr::null(),
            cmnt.as_ptr(),
            std::ptr::null(),
            flags,
            copt.as_ptr().cast::<libc::c_void>(),
        )
    };
    if rc == 0 {
        return Ok(());
    }
    // Retry without `commit=1` in case kernel rejects option on remount.
    // SAFETY: Valid NUL-terminated mountpoint with NULL data for MS_REMOUNT.
    let rc2 = unsafe {
        libc::mount(
            std::ptr::null(),
            cmnt.as_ptr(),
            std::ptr::null(),
            flags,
            std::ptr::null(),
        )
    };
    if rc2 == 0 {
        Ok(())
    } else {
        Err(format!(
            "remount {PATH_A_PERSIST_MNT} rw failed: {}",
            std::io::Error::last_os_error()
        ))
    }
}

/// Clean ACC-OFF shutdown quiesce: commits all dirty pages via `syncfs(2)` and remounts
/// `/mnt/p3-persist` (`mmcblk0p4`/`mmcblk0p3` ext4 superblock) strictly `MS_REMOUNT | MS_RDONLY`
/// BEFORE VIP `PowerdownReady`/`PowerHold(false)` so the kernel clears `EXT4_FEATURE_INCOMPAT_RECOVER`
/// and marks `EXT4_VALID_FS=1` on-disk (saving ~1.1 s on the next cold boot).
///
/// Logs fail-loud diagnostics on error and NEVER blocks or aborts ACC-OFF powerdown.
/// Returns `true` iff `/mnt/p3-persist` was transitioned from RW to RO by this call.
pub(crate) fn quiesce_p3_persist_ro_for_powerdown() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        if !is_p3_persist_mounted_rw() {
            return false;
        }
        let persist_root = Path::new(PATH_A_PERSIST_MNT);
        if let Err(e) = syncfs_dir(persist_root) {
            eprintln!("mzdd: ACC-OFF syncfs {PATH_A_PERSIST_MNT} failed: {e}");
        }
        let Ok(cmnt) = CString::new(PATH_A_PERSIST_MNT) else {
            return false;
        };
        let ro_flags = libc::MS_REMOUNT
            | libc::MS_RDONLY
            | libc::MS_NOSUID
            | libc::MS_NODEV
            | libc::MS_NOEXEC
            | libc::MS_NOATIME
            | libc::MS_NODIRATIME;
        // SAFETY: Valid NUL-terminated mountpoint path; MS_REMOUNT | MS_RDONLY cleanly flushes
        // JBD2 journal and clears needs_recovery without touching `/` MNT_READONLY.
        let rc = unsafe {
            libc::mount(
                std::ptr::null(),
                cmnt.as_ptr(),
                std::ptr::null(),
                ro_flags,
                std::ptr::null(),
            )
        };
        if rc == 0 {
            eprintln!("mzdd: ACC-OFF quiesced {PATH_A_PERSIST_MNT} RO (clean ext4 superblock)");
            true
        } else {
            let err = std::io::Error::last_os_error();
            eprintln!(
                "mzdd: ACC-OFF remount RO {PATH_A_PERSIST_MNT} failed: {err} (continuing powerdown after syncfs)"
            );
            false
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}

/// If ACC returns ON before VIP cuts power after [`quiesce_p3_persist_ro_for_powerdown`],
/// remount `/mnt/p3-persist` back RW so subsequent `hw-prefs.cfg` / BlueZ / CarPlay writes never
/// hit `-EROFS`. Logs loudly on error.
pub(crate) fn resume_p3_persist_rw_after_cancelled_powerdown() -> bool {
    #[cfg(target_os = "linux")]
    {
        if !is_p3_persist_mounted() || is_p3_persist_mounted_rw() {
            return true;
        }
        match remount_p3_persist_rw() {
            Ok(()) => {
                eprintln!("mzdd: ACC-ON resumed {PATH_A_PERSIST_MNT} RW after cancelled powerdown");
                true
            }
            Err(e) => {
                eprintln!("mzdd: ACC-ON failed to resume {PATH_A_PERSIST_MNT} RW: {e}");
                false
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        true
    }
}

/// Query available bytes on `/mnt/p3-persist` via `statvfs(2)` for honest `GuestStorageInfo.quota_bytes`.
pub(crate) fn query_p3_persist_avail_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let cpath = CString::new(PATH_A_PERSIST_MNT).ok()?;
        let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
        if unsafe { libc::statvfs(cpath.as_ptr(), &mut st) } != 0 {
            return None;
        }
        fn widen_statvfs_u64<T: Into<u64>>(v: T) -> u64 {
            v.into()
        }
        widen_statvfs_u64(st.f_bavail).checked_mul(widen_statvfs_u64(st.f_frsize))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Crash-safe non-symlink directory `fsync` + Linux `syncfs(2)` committing the backing filesystem
/// journal immediately (used for `next-action` handoff and BlueZ pairing durability).
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn syncfs_dir(path: &Path) -> std::io::Result<()> {
    use std::io;
    use std::os::unix::fs::OpenOptionsExt;

    let meta = std::fs::symlink_metadata(path)?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing non-directory or symlink path {}", path.display()),
        ));
    }
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)?;
    dir.sync_all()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::io::AsRawFd;
        if unsafe { libc::syncfs(dir.as_raw_fd()) } != 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn path_a_p4_root_has_os_meta(p4_root: &Path) -> bool {
    let mb_dir = p4_root.join("mzd-boot");
    if !std::fs::symlink_metadata(&mb_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return false;
    }
    let os_dir = mb_dir.join("os");
    if !std::fs::symlink_metadata(&os_dir)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
    {
        return false;
    }
    let meta = os_dir.join("meta.toml");
    std::fs::symlink_metadata(&meta)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
}

#[cfg(target_os = "linux")]
pub(super) fn ensure_non_symlink_mount_dir(mnt_dir: &Path) -> Result<(), String> {
    if let Some(parent) = mnt_dir.parent() {
        if let Ok(pm) = std::fs::symlink_metadata(parent) {
            if pm.file_type().is_symlink() || !pm.file_type().is_dir() {
                return Err(format!(
                    "refusing non-directory or symlink {}",
                    parent.display()
                ));
            }
        } else {
            std::fs::create_dir_all(parent)
                .map_err(|e| format!("create {}: {e}", parent.display()))?;
        }
    }
    if let Ok(mm) = std::fs::symlink_metadata(mnt_dir) {
        if mm.file_type().is_symlink() || !mm.file_type().is_dir() {
            return Err(format!(
                "refusing non-directory or symlink {}",
                mnt_dir.display()
            ));
        }
    } else {
        std::fs::create_dir(mnt_dir).map_err(|e| format!("create {}: {e}", mnt_dir.display()))?;
    }
    Ok(())
}

pub(crate) fn path_a_p4_has_os_meta() -> bool {
    #[cfg(target_os = "linux")]
    {
        use std::ffi::CString;
        let Some(data_dev) = resolve_active_path_a_dev() else {
            return false;
        };
        // Fast 0-ms check when Two-Stage ext4 persistence is live (RO or RW) at `/mnt/p3-persist`.
        if is_p3_persist_mounted() {
            return path_a_p4_root_has_os_meta(Path::new(PATH_A_PERSIST_MNT));
        }
        // Fast 0-ms check when already booted from internal Two-Stage `mmcblk0p4`.
        if std::fs::symlink_metadata(PATH_A_P3_BOOTED_MARKER)
            .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
        {
            return true;
        }
        // Two-Stage #38: valid MZB1 v2 on boot1 confirms installed Two-Stage even in Try mode.
        if is_mzb1_active() {
            return true;
        }
        // Live-USB Try mode on a Two-Stage car: briefly mount active data partition strictly
        // read-only to check for `/mzd-boot/os/meta.toml`, then unconditionally unmount.
        let mnt_dir = Path::new(PATH_A_PROBE_MNT);
        if ensure_non_symlink_mount_dir(mnt_dir).is_err() {
            return false;
        }
        let Ok(cdev) = CString::new(data_dev) else {
            return false;
        };
        let Ok(cmnt) = CString::new(PATH_A_PROBE_MNT) else {
            return false;
        };
        let Ok(cfs) = CString::new("ext4") else {
            return false;
        };
        let ro_flags =
            libc::MS_RDONLY | libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        let rc = unsafe {
            libc::mount(
                cdev.as_ptr(),
                cmnt.as_ptr(),
                cfs.as_ptr(),
                ro_flags,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            return false;
        }
        struct ProbeMountGuard(CString);
        impl Drop for ProbeMountGuard {
            fn drop(&mut self) {
                unsafe {
                    if libc::umount2(self.0.as_ptr(), 0) != 0 {
                        let _ = libc::umount2(self.0.as_ptr(), libc::MNT_DETACH);
                    }
                }
            }
        }
        let _guard = ProbeMountGuard(cmnt);
        path_a_p4_root_has_os_meta(mnt_dir)
    }
    #[cfg(not(target_os = "linux"))]
    {
        false
    }
}
