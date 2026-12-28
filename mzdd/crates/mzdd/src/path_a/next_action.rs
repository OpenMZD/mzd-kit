// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage 1 `MZB1` / Stage 2 `mmcblk0p4:/mzd-boot/next-action` handoff planning and atomic writes.

#[cfg(target_os = "linux")]
use super::persist_mount::{
    ensure_non_symlink_mount_dir, is_non_symlink_block_dev, is_p3_persist_mounted,
    is_p3_persist_mounted_rw, path_a_p4_root_has_os_meta, remount_p3_persist_rw, syncfs_dir,
    PATH_A_PERSIST_MNT,
};
#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
const PATH_A_INTENT_MNT: &str = "/run/mzd-boot/p3-intent";

/// Planned `#38` Stage 1 `MZB1` handoff for a Path A `next-action` request:
/// - `menu` and `boot-stock` write ONLY `MZB1.next_action` on `boot1` (ZERO `p4` remount).
/// - `confirm-install` and `confirm-restore` write `p4:/mzd-boot/next-action` AND arm
///   `MZB1.next_action = boot-menu` so Stage 1 enters Stage 2 directly on the requested confirm screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) struct Mzb1HandoffPlan {
    pub mzb1_action: &'static str,
    pub write_data_file_action: Option<&'static str>,
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn plan_mzb1_next_action(action: &str) -> Result<Mzb1HandoffPlan, String> {
    match validate_path_a_next_action(action)? {
        "menu" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: None,
        }),
        "boot-stock" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-stock",
            write_data_file_action: None,
        }),
        "confirm-install" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("confirm-install"),
        }),
        "confirm-restore" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("confirm-restore"),
        }),
        _ => unreachable!("validate_path_a_next_action covers all 4 actions"),
    }
}

pub(crate) fn validate_path_a_next_action(action: &str) -> Result<&'static str, String> {
    match action {
        "menu" => Ok("menu"),
        "confirm-install" => Ok("confirm-install"),
        "confirm-restore" => Ok("confirm-restore"),
        "boot-stock" => Ok("boot-stock"),
        other => Err(format!(
            "unsupported Path A next-action '{other}' (expected menu, confirm-install, confirm-restore, or boot-stock)"
        )),
    }
}

#[cfg(any(target_os = "linux", test))]
pub(crate) fn write_path_a_next_action_atomic(
    p3_root: &Path,
    action: &str,
) -> Result<PathBuf, String> {
    let valid = validate_path_a_next_action(action)?;
    let mzd_boot_dir = p3_root.join("mzd-boot");
    let dir_meta = std::fs::symlink_metadata(&mzd_boot_dir)
        .map_err(|e| format!("stat {}: {e}", mzd_boot_dir.display()))?;
    if dir_meta.file_type().is_symlink() || !dir_meta.file_type().is_dir() {
        return Err(format!(
            "refusing non-directory or symlink {}",
            mzd_boot_dir.display()
        ));
    }
    let dst = mzd_boot_dir.join("next-action");
    if let Ok(m) = std::fs::symlink_metadata(&dst) {
        if m.file_type().is_symlink() {
            return Err(format!("refusing symlink target {}", dst.display()));
        }
    }
    let tmp = mzd_boot_dir.join(format!("next-action.tmp.{}", std::process::id()));
    let _ = std::fs::remove_file(&tmp);
    {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .map_err(|e| format!("create {}: {e}", tmp.display()))?;
        f.write_all(format!("{valid}\n").as_bytes())
            .map_err(|e| format!("write {}: {e}", tmp.display()))?;
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", tmp.display()))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        ));
    }
    if let Ok(dir_f) = std::fs::File::open(&mzd_boot_dir) {
        let _ = dir_f.sync_all();
    }
    Ok(dst)
}

#[cfg(target_os = "linux")]
struct TempExt4IntentMount {
    cmnt: std::ffi::CString,
    ro_remount_flags: libc::c_ulong,
}

#[cfg(target_os = "linux")]
impl TempExt4IntentMount {
    fn mount_rw(data_dev: &str, mnt_dir: &Path) -> Result<Self, String> {
        use std::ffi::CString;

        ensure_non_symlink_mount_dir(mnt_dir)?;
        let cdev = CString::new(data_dev).map_err(|e| e.to_string())?;
        let cmnt = CString::new(mnt_dir.to_string_lossy().as_bytes()).map_err(|e| e.to_string())?;
        let cfs = CString::new("ext4").map_err(|e| e.to_string())?;
        let base_flags = libc::MS_NOATIME | libc::MS_NOSUID | libc::MS_NODEV | libc::MS_NOEXEC;
        let rw_flags = base_flags | libc::MS_SYNCHRONOUS;
        let ro_flags = base_flags | libc::MS_RDONLY;

        let rc = unsafe {
            libc::mount(
                cdev.as_ptr(),
                cmnt.as_ptr(),
                cfs.as_ptr(),
                rw_flags,
                std::ptr::null(),
            )
        };
        if rc != 0 {
            let err = std::io::Error::last_os_error();
            if err.raw_os_error() != Some(libc::EBUSY) {
                return Err(format!("mount {data_dev} rw: {err}"));
            }
            let ro_rc = unsafe {
                libc::mount(
                    cdev.as_ptr(),
                    cmnt.as_ptr(),
                    cfs.as_ptr(),
                    ro_flags,
                    std::ptr::null(),
                )
            };
            if ro_rc != 0 {
                let ro_err = std::io::Error::last_os_error();
                return Err(format!("mount {data_dev} ro fallback: {ro_err}"));
            }
            let rem_rc = unsafe {
                libc::mount(
                    std::ptr::null(),
                    cmnt.as_ptr(),
                    std::ptr::null(),
                    libc::MS_REMOUNT | rw_flags,
                    std::ptr::null(),
                )
            };
            if rem_rc != 0 {
                let rem_err = std::io::Error::last_os_error();
                unsafe {
                    let _ = libc::umount2(cmnt.as_ptr(), 0);
                }
                return Err(format!("remount {} rw: {rem_err}", mnt_dir.display()));
            }
        }
        Ok(Self {
            cmnt,
            ro_remount_flags: libc::MS_REMOUNT | ro_flags | libc::MS_SYNCHRONOUS,
        })
    }
}

#[cfg(target_os = "linux")]
impl Drop for TempExt4IntentMount {
    fn drop(&mut self) {
        unsafe {
            libc::sync();
            let _ = libc::mount(
                std::ptr::null(),
                self.cmnt.as_ptr(),
                std::ptr::null(),
                self.ro_remount_flags,
                std::ptr::null(),
            );
            libc::sync();
            if libc::umount2(self.cmnt.as_ptr(), 0) != 0 {
                let _ = libc::umount2(self.cmnt.as_ptr(), libc::MNT_DETACH);
            }
        }
    }
}

#[cfg(target_os = "linux")]
pub(super) fn write_next_action_on_data_partition(
    data_dev: &str,
    valid: &str,
) -> Result<(), String> {
    if !is_non_symlink_block_dev(data_dev) {
        return Err(format!("{data_dev} is not a non-symlink block device"));
    }

    // Shared-superblock safety: when `/mnt/p3-persist` is already mounted ext4 (RW, or RO during
    // early async boot promotion), promote to RW if needed, write `next-action` directly in-place
    // + `syncfs`, and NEVER issue `MS_REMOUNT | MS_RDONLY` (which would flip `SB_RDONLY` across
    // all live bind-mounted `/var` persist directories).
    if is_p3_persist_mounted() {
        if !is_p3_persist_mounted_rw() {
            remount_p3_persist_rw()?;
        }
        let persist_root = Path::new(PATH_A_PERSIST_MNT);
        if !path_a_p4_root_has_os_meta(persist_root) {
            return Err(format!(
                "live persist mount {PATH_A_PERSIST_MNT} is missing /mzd-boot/os/meta.toml"
            ));
        }
        write_path_a_next_action_atomic(persist_root, valid)?;
        syncfs_dir(persist_root)
            .map_err(|e| format!("syncfs {PATH_A_PERSIST_MNT} after next-action={valid}: {e}"))?;
        return Ok(());
    }

    let mnt_dir = Path::new(PATH_A_INTENT_MNT);
    let guard = TempExt4IntentMount::mount_rw(data_dev, mnt_dir)?;
    write_path_a_next_action_atomic(mnt_dir, valid)?;
    drop(guard);
    Ok(())
}
