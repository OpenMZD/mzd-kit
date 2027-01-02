// SPDX-License-Identifier: GPL-3.0-or-later
//! Stage 1 `MZB1` / Stage 2 `mmcblk0p4:/mzd-boot/next-action` handoff planning and atomic writes.

#[cfg(target_os = "linux")]
use super::persist_mount::{
    is_non_symlink_block_dev, is_p3_persist_mounted, is_p3_persist_mounted_rw,
    path_a_p4_root_has_os_meta, remount_p3_persist_rw, syncfs_dir, PATH_A_PERSIST_MNT,
};
#[cfg(any(target_os = "linux", test))]
use std::path::{Path, PathBuf};

/// Planned `#38` Stage 1 `MZB1` handoff for a Path A `next-action` request:
/// - `menu` and `boot-stock` write ONLY `MZB1.next_action` on `boot1` (ZERO `p4` remount).
/// - `confirm-install`, `confirm-restore`, and `apply-staged-update` write
///   `p4:/mzd-boot/next-action` AND arm `MZB1.next_action = boot-menu` so Stage 1 enters Stage 2
///   directly on the requested screen or staged update execution path.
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
        "apply-staged-update" => Ok(Mzb1HandoffPlan {
            mzb1_action: "boot-menu",
            write_data_file_action: Some("apply-staged-update"),
        }),
        _ => unreachable!("validate_path_a_next_action covers all 5 actions"),
    }
}

pub(crate) fn validate_path_a_next_action(action: &str) -> Result<&'static str, String> {
    match action {
        "menu" => Ok("menu"),
        "confirm-install" => Ok("confirm-install"),
        "confirm-restore" => Ok("confirm-restore"),
        "apply-staged-update" => Ok("apply-staged-update"),
        "boot-stock" => Ok("boot-stock"),
        other => Err(format!(
            "unsupported Path A next-action '{other}' (expected menu, confirm-install, confirm-restore, apply-staged-update, or boot-stock)"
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
        #[cfg(target_os = "linux")]
        f.sync_all()
            .map_err(|e| format!("fsync {}: {e}", tmp.display()))?;
        #[cfg(not(target_os = "linux"))]
        f.flush()
            .map_err(|e| format!("flush {}: {e}", tmp.display()))?;
    }
    if let Err(e) = std::fs::rename(&tmp, &dst) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            dst.display()
        ));
    }
    #[cfg(target_os = "linux")]
    if let Ok(dir_f) = std::fs::File::open(&mzd_boot_dir) {
        let _ = dir_f.sync_all();
    }
    Ok(dst)
}

#[cfg(target_os = "linux")]
pub(super) fn write_next_action_on_data_partition(
    data_dev: &str,
    valid: &str,
) -> Result<(), String> {
    if !is_non_symlink_block_dev(data_dev) {
        return Err(format!("{data_dev} is not a non-symlink block device"));
    }

    // Shared-superblock safety: require live `/mnt/p3-persist` mount (mounted by `mzd-init` on
    // every installed Two-Stage boot), promote RO->RW if still in early boot promotion, write
    // `next-action` atomically + `syncfs`, and never perform a temporary double-mount that could
    // flip `SB_RDONLY` on the shared ext4 superblock.
    if !is_p3_persist_mounted() {
        return Err(format!(
            "Two-Stage persistence partition {PATH_A_PERSIST_MNT} is not mounted"
        ));
    }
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
    Ok(())
}
