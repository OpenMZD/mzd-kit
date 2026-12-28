// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux PID-1 removable scratch-media discovery, USB device authorization, and Path A
//! uninstall execution orchestration.

use super::path_a_ops::{Pid1PathAOps, Pid1PathAOpsConfig};
use super::{
    MS_NOATIME, MS_RDONLY, is_mountpoint_active, mount_fs, sync, umount_path, wait_block_dev,
};
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind};
use crate::mzf1::DEFAULT_BOOT1_DEVICE;
use crate::path_a::{PathAUninstallOptions, execute_path_a_uninstall_or_resume};
use crate::pid1_helper::{FlashHelperConfig, FlashHelperExecReport, sync_scratch_media_device};
use crate::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind, probe_scratch_directory};
use crate::{OptionA2Error, WriteSafetyAuth};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryOperation, RecoveryStage,
    load_recovery_journal,
};
use std::path::{Path, PathBuf};
use std::time::Duration;

/// RAII guard for the removable USB/SD scratch medium mounted RW at `/mnt/scratch`.
struct MountedScratchGuard {
    mount_dir: PathBuf,
    dev_path: String,
}

impl Drop for MountedScratchGuard {
    fn drop(&mut self) {
        // SAFETY: Flush all dirty scratch buffers before detaching removable USB/SD.
        unsafe {
            sync();
        }
        umount_path(&self.mount_dir.to_string_lossy());
    }
}

pub(super) fn list_pid1_removable_candidates(hint_dev: Option<&str>) -> Vec<String> {
    let mut cands: Vec<String> = Vec::new();
    if let Some(h) = hint_dev {
        cands.push(h.to_string());
    }
    if let Ok(rd) = std::fs::read_dir("/sys/block") {
        let mut disks: Vec<String> = rd
            .filter_map(|e| e.ok())
            .filter_map(|e| e.file_name().into_string().ok())
            .filter(|n| n.starts_with("sd") && n.len() <= 4)
            .collect();
        disks.sort();
        for disk in disks {
            let ro = std::fs::read_to_string(format!("/sys/block/{disk}/ro"))
                .map(|s| s.trim() == "1")
                .unwrap_or(true);
            if ro {
                continue;
            }
            let mut found_part = false;
            for p in 1..=4u8 {
                let sys_dev = format!("/sys/block/{disk}/{disk}{p}/dev");
                if Path::new(&sys_dev).exists() {
                    let dev = format!("/dev/{disk}{p}");
                    if !cands.contains(&dev) {
                        cands.push(dev);
                    }
                    found_part = true;
                }
            }
            if !found_part && Path::new(&format!("/sys/block/{disk}/dev")).exists() {
                let dev = format!("/dev/{disk}");
                if !cands.contains(&dev) {
                    cands.push(dev);
                }
            }
        }
    }
    cands
}

pub(super) fn ensure_sd_block_node(dev: &str) -> bool {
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

/// Best-effort authorize USB hosts & devices under `/sys/bus/usb/devices` in case Stock
/// 3.0.35 booted with `usbcore.authorized_default=0` or a hub enumerated un-authorized.
pub(super) fn authorize_usb_devices_best_effort() {
    let Ok(rd) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return;
    };
    for entry in rd.flatten() {
        let dir = entry.path();
        for fname in ["authorized_default", "authorized"] {
            let p = dir.join(fname);
            if p.exists()
                && std::fs::read_to_string(&p)
                    .map(|s| s.trim() != "1")
                    .unwrap_or(true)
                && let Err(e) = std::fs::write(&p, "1\n")
            {
                eprintln!("GL_FLASH_HELPER_USB_AUTH_WARN: {}: {e}", p.display());
            }
        }
    }
}

enum ScratchCandidateMatch {
    Matched(MountedScratchGuard),
    FallbackWritable,
    Rejected,
}

fn probe_scratch_candidate(
    dev: &str,
    mount_dir: &Path,
    mount_str: &str,
    require_rootfs_rel: Option<&str>,
    prefer_uninstall_journal: bool,
) -> ScratchCandidateMatch {
    if !ensure_sd_block_node(dev) {
        return ScratchCandidateMatch::Rejected;
    }
    let mounted_ok = mount_fs(dev, mount_str, "vfat", MS_NOATIME, "").is_ok()
        || mount_fs(dev, mount_str, "ext4", MS_NOATIME, "").is_ok();
    if !mounted_ok {
        return ScratchCandidateMatch::Rejected;
    }

    if let Some(rf_rel) = require_rootfs_rel {
        let rf_path = mount_dir.join(rf_rel);
        let rf_is_tar = rf_rel.ends_with(".tar");
        let rf_ok = std::fs::symlink_metadata(&rf_path)
            .map(|m| {
                !m.file_type().is_symlink()
                    && if rf_is_tar {
                        m.file_type().is_file()
                    } else {
                        m.file_type().is_dir()
                    }
            })
            .unwrap_or(false);
        if rf_ok {
            println!("GL_FLASH_HELPER_SCRATCH_MOUNTED: dev={dev} rootfs={rf_rel}");
            return ScratchCandidateMatch::Matched(MountedScratchGuard {
                mount_dir: mount_dir.to_path_buf(),
                dev_path: dev.to_string(),
            });
        }
        umount_path(mount_str);
        return ScratchCandidateMatch::Rejected;
    }

    let jpath = mount_dir
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    if prefer_uninstall_journal
        && jpath.is_file()
        && load_recovery_journal(&jpath).is_ok_and(|j| j.operation == RecoveryOperation::Uninstall)
    {
        println!("GL_FLASH_HELPER_SCRATCH_MOUNTED: dev={dev} resume_uninstall=1");
        return ScratchCandidateMatch::Matched(MountedScratchGuard {
            mount_dir: mount_dir.to_path_buf(),
            dev_path: dev.to_string(),
        });
    }

    let writable = probe_scratch_directory(
        mount_dir,
        ScratchMediaKind::UsbDrive,
        None,
        MIN_SCRATCH_FREE_BYTES,
    )
    .is_ok();
    umount_path(mount_str);
    if writable {
        ScratchCandidateMatch::FallbackWritable
    } else {
        ScratchCandidateMatch::Rejected
    }
}

fn mount_pid1_scratch_media(
    hint_dev: Option<&str>,
    require_rootfs_rel: Option<&str>,
    prefer_uninstall_journal: bool,
) -> Result<MountedScratchGuard, OptionA2Error> {
    let mount_dir = PathBuf::from("/mnt/scratch");
    let _ = std::fs::create_dir_all(&mount_dir);
    let mount_str = mount_dir.to_string_lossy().to_string();

    for _attempt in 0..150 {
        authorize_usb_devices_best_effort();
        let cands = list_pid1_removable_candidates(hint_dev);
        let mut fallback_dev: Option<String> = None;
        for dev in cands {
            match probe_scratch_candidate(
                &dev,
                &mount_dir,
                &mount_str,
                require_rootfs_rel,
                prefer_uninstall_journal,
            ) {
                ScratchCandidateMatch::Matched(guard) => return Ok(guard),
                ScratchCandidateMatch::FallbackWritable if fallback_dev.is_none() => {
                    fallback_dev = Some(dev);
                }
                _ => {}
            }
        }

        if let Some(dev) = fallback_dev
            && (mount_fs(&dev, &mount_str, "vfat", MS_NOATIME, "").is_ok()
                || mount_fs(&dev, &mount_str, "ext4", MS_NOATIME, "").is_ok())
        {
            println!("GL_FLASH_HELPER_SCRATCH_MOUNTED: dev={dev}");
            return Ok(MountedScratchGuard {
                mount_dir,
                dev_path: dev,
            });
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    Err(OptionA2Error::SafetyInterlock(
        "no writable removable USB/SD scratch drive (>= 3 GiB free) found within 15 s".to_string(),
    ))
}

fn journal_indicates_car_writes_started(jpath: &Path) -> bool {
    if !jpath.is_file() {
        return false;
    }
    load_recovery_journal(jpath).is_ok_and(|j| {
        !matches!(
            j.stage,
            RecoveryStage::InstallBackupP1Started
                | RecoveryStage::InstallBackupP1Verified
                | RecoveryStage::UninstallBackupP1Started
                | RecoveryStage::UninstallBackupP1Verified
                | RecoveryStage::Completed
        )
    })
}

fn mount_uninstall_stage0_partitions(
    p1_str: &str,
    p3_str: &str,
    jpath: &Path,
) -> Result<(), OptionA2Error> {
    let need_stage0_mounts = if !jpath.is_file() {
        true
    } else {
        load_recovery_journal(jpath).is_ok_and(|j| {
            j.operation == RecoveryOperation::Uninstall
                && j.stage == RecoveryStage::UninstallBackupP1Started
        })
    };
    if !need_stage0_mounts {
        return Ok(());
    }
    if !is_mountpoint_active(p1_str) {
        mount_fs(
            "/dev/mmcblk0p1",
            p1_str,
            "relfs",
            MS_RDONLY | MS_NOATIME,
            "",
        )
        .map_err(OptionA2Error::Io)?;
    }
    if !is_mountpoint_active(p3_str)
        && wait_block_dev(
            Path::new("/dev/mmcblk0p3"),
            "/sys/block/mmcblk0/mmcblk0p3/dev",
            30,
            Duration::from_millis(100),
        )
        && let Err(e) = mount_fs("/dev/mmcblk0p3", p3_str, "ext4", MS_RDONLY | MS_NOATIME, "")
    {
        umount_path(p1_str);
        return Err(OptionA2Error::Io(e));
    }
    Ok(())
}

pub(super) fn execute_pid1_path_a(
    cfg: &FlashHelperConfig,
    ffx_path: &Path,
    auth: WriteSafetyAuth,
    fb_prog: &mut Fb0ProgressPresenter,
    fb_kind: FbProgressKind,
) -> (
    Result<FlashHelperExecReport, OptionA2Error>,
    Option<String>,
    bool,
) {
    if !wait_block_dev(
        Path::new("/dev/mmcblk0"),
        "/sys/block/mmcblk0/dev",
        50,
        Duration::from_millis(100),
    ) {
        return (
            Err(OptionA2Error::Io(
                "/dev/mmcblk0 did not appear within 5 s in PID-1 helper".to_string(),
            )),
            None,
            false,
        );
    }
    let _ = wait_block_dev(
        Path::new("/dev/mmcblk0p1"),
        "/sys/block/mmcblk0/mmcblk0p1/dev",
        30,
        Duration::from_millis(100),
    );
    let has_boot1 = wait_block_dev(
        Path::new(DEFAULT_BOOT1_DEVICE),
        "/sys/block/mmcblk0boot1/dev",
        20,
        Duration::from_millis(100),
    );

    let p1_dir = PathBuf::from("/tmp/mnt/resources");
    let p3_dir = PathBuf::from("/tmp/mzd-p3");
    let _ = std::fs::create_dir_all(&p1_dir);
    let _ = std::fs::create_dir_all(&p3_dir);
    let p1_str = p1_dir.to_string_lossy().to_string();
    let p3_str = p3_dir.to_string_lossy().to_string();

    let FlashHelperConfig::PathAUninstall {
        factory_sector0_path,
        os_name,
        scratch_dev,
        boot1_path,
        expected_stock_sha256,
    } = cfg
    else {
        unreachable!();
    };

    let scratch_guard = match mount_pid1_scratch_media(scratch_dev.as_deref(), None, true) {
        Ok(g) => g,
        Err(e) => return (Err(e), None, false),
    };
    let scratch_dev_used = scratch_guard.dev_path.clone();
    let jpath = scratch_guard
        .mount_dir
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    if let Err(e) = mount_uninstall_stage0_partitions(&p1_str, &p3_str, &jpath) {
        let rec = journal_indicates_car_writes_started(&jpath);
        drop(scratch_guard);
        return (Err(e), Some(scratch_dev_used), rec);
    }

    let effective_boot1 = boot1_path
        .clone()
        .or_else(|| has_boot1.then(|| PathBuf::from(DEFAULT_BOOT1_DEVICE)));
    let mut ops = Pid1PathAOps::new(
        Pid1PathAOpsConfig {
            scratch_dev: PathBuf::from(&scratch_dev_used),
            p1_dir: p1_dir.clone(),
            p3_dir: p3_dir.clone(),
            p4_dir: None,
            ffx00_path: ffx_path.to_path_buf(),
            boot1_path: effective_boot1,
            auth,
            fb_kind,
            os_name: os_name.clone(),
            install_tips: Vec::new(),
        },
        fb_prog,
    );
    let opts = PathAUninstallOptions {
        scratch_dir: scratch_guard.mount_dir.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
        os_name: os_name.clone(),
        expected_stock_sha256: *expected_stock_sha256,
        stock_toob_fallback: factory_sector0_path
            .exists()
            .then(|| factory_sector0_path.clone()),
        stop_after_stage_for_test: None,
    };

    let res = execute_path_a_uninstall_or_resume(&mut ops, &opts);
    let rec_in_prog = journal_indicates_car_writes_started(&jpath);
    if let Err(sync_err) = sync_scratch_media_device(Some(Path::new(&scratch_dev_used))) {
        eprintln!("GL_FLASH_HELPER_FINAL_SYNC_WARN: {sync_err}");
    }
    umount_path(&p3_str);
    umount_path(&p1_str);
    drop(scratch_guard);

    match res {
        Ok(rep) => (
            Ok(FlashHelperExecReport {
                action: "path-a-uninstall",
                detail: format!(
                    "scratch={} resumed={} p1_tree_sha256={} mbr_sha256={} sector0_sha256={} boot1_scrubbed={} recovery_cleaned={}",
                    scratch_dev_used,
                    rep.resumed_from.map(|s| s.as_str()).unwrap_or("none"),
                    rep.restored_p1_tree_sha256,
                    rep.restored_mbr_sha256,
                    rep.restored_sector0_sha256,
                    usize::from(rep.boot1_scrubbed),
                    usize::from(rep.recovery_cleaned),
                ),
            }),
            Some(scratch_dev_used),
            false,
        ),
        Err(e) => (Err(e), Some(scratch_dev_used), rec_in_prog),
    }
}
