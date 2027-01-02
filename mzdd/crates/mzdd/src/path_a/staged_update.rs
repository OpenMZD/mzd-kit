// SPDX-License-Identifier: GPL-3.0-or-later
//! Layer-1 single-file `.mzd` staged OTA `p4` quarantine, atomic promotion, `next-action` / `MZB1`
//! commit, and complete pre-reboot rollback for `CmdUsbUpdate(ApplyStaged)` (`0x0167`, mode `2`).

#[cfg(any(target_os = "linux", test))]
use super::next_action::write_path_a_next_action_atomic;
#[cfg(target_os = "linux")]
use super::persist_mount::{
    is_p3_persist_mounted, is_p3_persist_mounted_rw, path_a_p4_root_has_os_meta,
    remount_p3_persist_rw, syncfs_dir, PATH_A_PERSIST_MNT,
};
#[cfg(target_os = "linux")]
use super::{spawn_and_wait_logged, MZD_BOOT_BIN};
use crate::usb_probe::{VerifiedUsbBundle, ZIP_LOCAL_FILE_HEADER_MAGIC};
use mzd_protocol::{AckStatus, HalAck};
use std::fs::{self, OpenOptions};
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

pub(crate) const STAGED_UPDATE_SRC_REL: &str = "mzd-boot/persist/mzd/staged-update.mzd";
#[cfg(any(target_os = "linux", test))]
pub(crate) const STAGED_UPDATE_VERIFYING_REL: &str = "mzd-boot/staged-update.verifying.mzd";
#[cfg(any(target_os = "linux", test))]
pub(crate) const STAGED_UPDATE_DST_REL: &str = "mzd-boot/staged-update.mzd";

/// Typed pre-reboot error returned when `ApplyStaged` fails validation, preemption, or handoff.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StagedUpdateError {
    pub status: AckStatus,
    pub detail: String,
}

impl StagedUpdateError {
    pub(crate) fn bad_request(detail: impl Into<String>) -> Self {
        Self {
            status: AckStatus::BadRequest,
            detail: detail.into(),
        }
    }

    pub(crate) fn unsupported(detail: impl Into<String>) -> Self {
        Self {
            status: AckStatus::Unsupported,
            detail: detail.into(),
        }
    }

    pub(crate) fn blocked(detail: impl Into<String>) -> Self {
        Self {
            status: AckStatus::BlockedByInterlock,
            detail: detail.into(),
        }
    }

    pub(crate) fn into_ack(self) -> HalAck {
        HalAck {
            status: self.status,
            detail: self.detail,
            persisted: false,
        }
    }
}

impl std::fmt::Display for StagedUpdateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.detail)
    }
}

/// Root-only quarantined staged `.mzd` bundle moved out of Guest-writable `/var/lib/mzd` before hashing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct QuarantinedStagedUpdate {
    pub p4_root: PathBuf,
    pub verifying_file: PathBuf,
}

pub(super) fn require_non_symlink_dir(path: &Path, label: &str) -> Result<(), StagedUpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|e| {
        StagedUpdateError::bad_request(format!("{label} {} unavailable: {e}", path.display()))
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
        return Err(StagedUpdateError::bad_request(format!(
            "refusing symlink or non-directory {label} {}",
            path.display()
        )));
    }
    Ok(())
}

pub(super) fn require_non_symlink_file(
    path: &Path,
    label: &str,
    status: AckStatus,
) -> Result<(), StagedUpdateError> {
    let meta = fs::symlink_metadata(path).map_err(|e| StagedUpdateError {
        status,
        detail: format!("{label} {} unavailable: {e}", path.display()),
    })?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(StagedUpdateError {
            status,
            detail: format!("refusing symlink or non-regular {label} {}", path.display()),
        });
    }
    Ok(())
}

/// Fast `< 1 ms` check that `path` is a regular non-symlink `.mzd` file with ZIP magic `PK\x03\x04`.
pub(super) fn require_non_symlink_mzd_file(
    path: &Path,
    label: &str,
    status: AckStatus,
) -> Result<(), StagedUpdateError> {
    require_non_symlink_file(path, label, status)?;
    let mut f = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| StagedUpdateError {
            status,
            detail: format!("open {label} {}: {e}", path.display()),
        })?;
    let meta = f.metadata().map_err(|e| StagedUpdateError {
        status,
        detail: format!("stat {label} {}: {e}", path.display()),
    })?;
    if !meta.file_type().is_file() || meta.len() < 4 {
        return Err(StagedUpdateError {
            status,
            detail: format!("{label} {} is empty or not a regular file", path.display()),
        });
    }
    let mut magic = [0u8; 4];
    f.read_exact(&mut magic).map_err(|e| StagedUpdateError {
        status,
        detail: format!("read {label} header {}: {e}", path.display()),
    })?;
    if magic != ZIP_LOCAL_FILE_HEADER_MAGIC {
        return Err(StagedUpdateError {
            status,
            detail: format!(
                "{label} {} is not a valid .mzd ZIP archive (bad magic {:02x?})",
                path.display(),
                magic
            ),
        });
    }
    Ok(())
}

fn fsync_dir_nofollow(path: &Path) -> Result<(), StagedUpdateError> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
        .map_err(|e| {
            StagedUpdateError::unsupported(format!("open dir {} for fsync: {e}", path.display()))
        })?;
    #[cfg(target_os = "linux")]
    dir.sync_all().map_err(|e| {
        StagedUpdateError::unsupported(format!("fsync dir {}: {e}", path.display()))
    })?;
    #[cfg(not(target_os = "linux"))]
    let _ = dir;
    Ok(())
}

#[cfg(any(target_os = "linux", test))]
fn unlink_regular_nofollow(path: &Path) {
    if fs::symlink_metadata(path)
        .is_ok_and(|m| !m.file_type().is_symlink() && m.file_type().is_file())
    {
        let _ = fs::remove_file(path);
    }
}

/// Validate all `p4` ancestors (`mzd-boot`, `persist`, `persist/mzd`) and `staged-update.mzd`
/// (`PK\x03\x04` regular non-symlink), clean any stale non-symlink `.verifying.mzd`, and
/// atomically rename `p4:/mzd-boot/persist/mzd/staged-update.mzd` ->
/// root-only `p4:/mzd-boot/staged-update.verifying.mzd` BEFORE SHA-256 verification.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn quarantine_staged_update_atomic(
    p4_root: &Path,
) -> Result<QuarantinedStagedUpdate, StagedUpdateError> {
    let mzd_boot_dir = p4_root.join("mzd-boot");
    let persist_dir = mzd_boot_dir.join("persist");
    let persist_mzd_dir = persist_dir.join("mzd");
    let src = p4_root.join(STAGED_UPDATE_SRC_REL);
    let verifying_file = p4_root.join(STAGED_UPDATE_VERIFYING_REL);

    require_non_symlink_dir(&mzd_boot_dir, "p4 mzd-boot dir")?;
    require_non_symlink_dir(&persist_dir, "p4 persist dir")?;
    require_non_symlink_dir(&persist_mzd_dir, "p4 persist/mzd dir")?;
    require_non_symlink_mzd_file(&src, "staged .mzd bundle", AckStatus::BadRequest)?;

    if let Ok(vm) = fs::symlink_metadata(&verifying_file) {
        if vm.file_type().is_symlink() || !vm.file_type().is_file() {
            return Err(StagedUpdateError::bad_request(format!(
                "refusing symlink or non-regular quarantine path {}",
                verifying_file.display()
            )));
        }
        fs::remove_file(&verifying_file).map_err(|e| {
            StagedUpdateError::unsupported(format!(
                "remove stale quarantine {}: {e}",
                verifying_file.display()
            ))
        })?;
    }

    fs::rename(&src, &verifying_file).map_err(|e| {
        StagedUpdateError::unsupported(format!(
            "quarantine {} -> {} failed: {e}",
            src.display(),
            verifying_file.display()
        ))
    })?;
    fsync_dir_nofollow(&mzd_boot_dir)?;
    let _ = fsync_dir_nofollow(&persist_mzd_dir);

    Ok(QuarantinedStagedUpdate {
        p4_root: p4_root.to_path_buf(),
        verifying_file,
    })
}

/// Restore a quarantined or promoted `staged-update*.mzd` file back to
/// `p4:/mzd-boot/persist/mzd/staged-update.mzd` when `src` does not already exist (or safely
/// remove `from_file` if Guest has already staged a newer `.mzd`), preventing stranded blobs.
pub(crate) fn restore_staged_update_file_to_src(p4_root: &Path, from_file: &Path) {
    let Ok(fm) = fs::symlink_metadata(from_file) else {
        return;
    };
    if fm.file_type().is_symlink() || !fm.file_type().is_file() {
        return;
    }
    let mzd_boot_dir = p4_root.join("mzd-boot");
    let persist_dir = mzd_boot_dir.join("persist");
    let persist_mzd_dir = persist_dir.join("mzd");
    let src = p4_root.join(STAGED_UPDATE_SRC_REL);

    let parents_ok = require_non_symlink_dir(&mzd_boot_dir, "p4 mzd-boot dir").is_ok()
        && require_non_symlink_dir(&persist_dir, "p4 persist dir").is_ok()
        && require_non_symlink_dir(&persist_mzd_dir, "p4 persist/mzd dir").is_ok();
    let src_absent = matches!(
        fs::symlink_metadata(&src),
        Err(ref e) if e.kind() == std::io::ErrorKind::NotFound
    );

    if parents_ok && src_absent && fs::rename(from_file, &src).is_ok() {
        let _ = fsync_dir_nofollow(&mzd_boot_dir);
        let _ = fsync_dir_nofollow(&persist_mzd_dir);
        return;
    }
    let _ = fs::remove_file(from_file);
    let _ = fsync_dir_nofollow(&mzd_boot_dir);
}

/// Atomically promote verified root-only `verifying_file` -> `p4:/mzd-boot/staged-update.mzd`
/// in a single POSIX `rename(2)` + parent dir `fsync`, refusing any symlink or directory target.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn promote_quarantined_staged_update_atomic(
    p4_root: &Path,
    verifying_file: &Path,
) -> Result<PathBuf, StagedUpdateError> {
    let mzd_boot_dir = p4_root.join("mzd-boot");
    let dst = p4_root.join(STAGED_UPDATE_DST_REL);

    require_non_symlink_dir(&mzd_boot_dir, "p4 mzd-boot dir")?;
    require_non_symlink_mzd_file(
        verifying_file,
        "quarantined .mzd bundle",
        AckStatus::BadRequest,
    )?;

    if let Ok(dm) = fs::symlink_metadata(&dst) {
        if dm.file_type().is_symlink() || !dm.file_type().is_file() {
            return Err(StagedUpdateError::bad_request(format!(
                "refusing symlink or non-regular staged destination {}",
                dst.display()
            )));
        }
    }

    fs::rename(verifying_file, &dst).map_err(|e| {
        StagedUpdateError::unsupported(format!(
            "atomic promote {} -> {} failed: {e}",
            verifying_file.display(),
            dst.display()
        ))
    })?;
    fsync_dir_nofollow(&mzd_boot_dir)?;
    Ok(dst)
}

/// Promote verified quarantine -> `p4:/mzd-boot/staged-update.mzd`, write `next-action =
/// apply-staged-update`, syncfs, and arm `MZB1 = boot-menu`, performing full atomic rollback of
/// `next-action` and file restoration back to `STAGED_UPDATE_SRC_REL` on ANY failure.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn commit_verified_staged_update_with<FSync, FArm>(
    p4_root: &Path,
    verifying_file: &Path,
    mut syncfs_fn: FSync,
    mut arm_mzb1_fn: FArm,
) -> Result<PathBuf, StagedUpdateError>
where
    FSync: FnMut(&Path) -> std::io::Result<()>,
    FArm: FnMut() -> Result<(), String>,
{
    let promoted = match promote_quarantined_staged_update_atomic(p4_root, verifying_file) {
        Ok(dst) => dst,
        Err(err) => {
            restore_staged_update_file_to_src(p4_root, verifying_file);
            let _ = syncfs_fn(p4_root);
            return Err(err);
        }
    };

    let next_action_path = match write_path_a_next_action_atomic(p4_root, "apply-staged-update") {
        Ok(p) => p,
        Err(e) => {
            restore_staged_update_file_to_src(p4_root, &promoted);
            let _ = syncfs_fn(p4_root);
            return Err(StagedUpdateError::unsupported(e));
        }
    };

    if let Err(e) = syncfs_fn(p4_root) {
        unlink_regular_nofollow(&next_action_path);
        restore_staged_update_file_to_src(p4_root, &promoted);
        let _ = syncfs_fn(p4_root);
        return Err(StagedUpdateError::unsupported(format!(
            "syncfs {} after next-action=apply-staged-update failed: {e}",
            p4_root.display()
        )));
    }

    if let Err(e) = arm_mzb1_fn() {
        unlink_regular_nofollow(&next_action_path);
        restore_staged_update_file_to_src(p4_root, &promoted);
        let _ = syncfs_fn(p4_root);
        return Err(StagedUpdateError::unsupported(format!(
            "failed to arm MZB1 boot-menu for staged update: {e}"
        )));
    }

    Ok(promoted)
}

/// Complete rollback if an emergency interlock (e.g. Reverse) fires strictly after MZB1 arming
/// and strictly before hardware reboot.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn rollback_committed_staged_update_with<FDisarm, FSync>(
    p4_root: &Path,
    promoted: &Path,
    mut disarm_mzb1_fn: FDisarm,
    mut syncfs_fn: FSync,
) where
    FDisarm: FnMut() -> Result<(), String>,
    FSync: FnMut(&Path) -> std::io::Result<()>,
{
    let _ = disarm_mzb1_fn();
    unlink_regular_nofollow(&p4_root.join("mzd-boot/next-action"));
    restore_staged_update_file_to_src(p4_root, promoted);
    let _ = syncfs_fn(p4_root);
}

/// Fast (`< 2 ms`, zero SHA-256, zero subprocess) Linux pre-check + atomic quarantine into
/// root-only `p4:/mzd-boot/staged-update.verifying.mzd` so background verification has zero TOCTOU.
#[cfg(target_os = "linux")]
pub(crate) fn prepare_and_quarantine_staged_update(
) -> Result<QuarantinedStagedUpdate, StagedUpdateError> {
    if !is_p3_persist_mounted() {
        return Err(StagedUpdateError::unsupported(format!(
            "Two-Stage {PATH_A_PERSIST_MNT} ext4 mount is not active"
        )));
    }
    if !is_p3_persist_mounted_rw() {
        remount_p3_persist_rw().map_err(StagedUpdateError::unsupported)?;
    }
    let p4_root = Path::new(PATH_A_PERSIST_MNT);
    if !path_a_p4_root_has_os_meta(p4_root) {
        return Err(StagedUpdateError::unsupported(format!(
            "live persist mount {PATH_A_PERSIST_MNT} is missing /mzd-boot/os/meta.toml"
        )));
    }
    quarantine_staged_update_atomic(p4_root)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn prepare_and_quarantine_staged_update(
) -> Result<QuarantinedStagedUpdate, StagedUpdateError> {
    Err(StagedUpdateError::unsupported(
        "staged update handoff requires Linux",
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn commit_verified_staged_update(
    p4_root: &Path,
    verifying_file: &Path,
    verified: &VerifiedUsbBundle,
    flight: &mut mzdd_core::flight::FlightRecorder,
    now_ms: u64,
) -> Result<PathBuf, StagedUpdateError> {
    let args = vec![
        "mzb1".to_owned(),
        "set-next-action".to_owned(),
        "--action".to_owned(),
        "boot-menu".to_owned(),
    ];
    let promoted = commit_verified_staged_update_with(p4_root, verifying_file, syncfs_dir, || {
        spawn_and_wait_logged(MZD_BOOT_BIN, &args)
    })?;
    eprintln!(
        "mzdd: staged update verified ({}), promoted to {}, and armed MZB1=boot-menu next-action=apply-staged-update",
        verified.info.display_label(),
        promoted.display()
    );
    flight.record(
        now_ms,
        "lifecycle",
        "staged_update verified, promoted, and armed mzb1=boot-menu next-action=apply-staged-update",
    );
    Ok(promoted)
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn commit_verified_staged_update(
    p4_root: &Path,
    verifying_file: &Path,
    _verified: &VerifiedUsbBundle,
    _flight: &mut mzdd_core::flight::FlightRecorder,
    _now_ms: u64,
) -> Result<PathBuf, StagedUpdateError> {
    restore_staged_update_file_to_src(p4_root, verifying_file);
    Err(StagedUpdateError::unsupported(
        "staged update handoff requires Linux",
    ))
}

#[cfg(target_os = "linux")]
pub(crate) fn rollback_committed_staged_update(p4_root: &Path, promoted: &Path) {
    let args = vec![
        "mzb1".to_owned(),
        "set-next-action".to_owned(),
        "--action".to_owned(),
        "none".to_owned(),
    ];
    rollback_committed_staged_update_with(
        p4_root,
        promoted,
        || spawn_and_wait_logged(MZD_BOOT_BIN, &args),
        syncfs_dir,
    );
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn rollback_committed_staged_update(p4_root: &Path, promoted: &Path) {
    restore_staged_update_file_to_src(p4_root, promoted);
}
