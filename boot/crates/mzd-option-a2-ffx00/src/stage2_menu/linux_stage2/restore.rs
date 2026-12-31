// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux Stock `3.0.35` factory restore (Path A uninstall / power-cut resume).

use super::LinuxStage2Hardware;
use crate::fb_progress::FbProgressKind;
use crate::path_a::{PathAUninstallOptions, execute_path_a_uninstall_or_resume};
use crate::pid1_helper::linux_sys::{
    MS_NOATIME, MS_RDONLY, Pid1PathAOps, Pid1PathAOpsConfig, mount_fs, sync_all_filesystems,
    umount_path, wait_block_dev,
};
use crate::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind};
use crate::stage2_menu::Stage2ActionOutcome;
use crate::stage2_menu::error_report::{ERR_RST_EXEC, ERR_RST_MOUNT, ERR_RST_SCRATCH, ERR_RST_VIP};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryStage, load_recovery_journal,
};
use mzd_boot_layout::two_stage_mbr::STAGE2_FACTORY_SECTOR0_REL;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn mount_restore_source_partitions(
    scratch_mnt: &Path,
    p1_str: &str,
    p3_str: &str,
) -> Result<(), (String, bool)> {
    let jpath = scratch_mnt
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    let journal_opt = if fs::symlink_metadata(&jpath)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
    {
        load_recovery_journal(&jpath).ok()
    } else {
        None
    };
    let need_p1_ro = journal_opt
        .as_ref()
        .map(|j| j.stage == RecoveryStage::UninstallBackupP1Started)
        .unwrap_or(true);
    if need_p1_ro {
        if !wait_block_dev(
            Path::new("/dev/mmcblk0p1"),
            "/sys/block/mmcblk0/mmcblk0p1/dev",
            20,
            Duration::from_millis(50),
        ) {
            return Err((
                "block device /dev/mmcblk0p1 not found".to_string(),
                LinuxStage2Hardware::journal_writes_started(scratch_mnt),
            ));
        }
        if let Err(e) = mount_fs(
            "/dev/mmcblk0p1",
            p1_str,
            "relfs",
            MS_RDONLY | MS_NOATIME,
            "",
        ) {
            return Err((
                format!("mount RO /dev/mmcblk0p1: {e}"),
                LinuxStage2Hardware::journal_writes_started(scratch_mnt),
            ));
        }
    }
    if wait_block_dev(
        Path::new("/dev/mmcblk0p3"),
        "/sys/block/mmcblk0/mmcblk0p3/dev",
        20,
        Duration::from_millis(50),
    ) && let Err(e) = mount_fs("/dev/mmcblk0p3", p3_str, "ext4", MS_RDONLY | MS_NOATIME, "")
    {
        // Harmless if already mounted RO/RW; log loudly on any unexpected failure.
        eprintln!("STAGE2_RESTORE_P3_MOUNT_NOTE: {e}");
    }
    Ok(())
}

pub(super) fn execute_restore_factory(
    hw: &mut LinuxStage2Hardware,
    os_name: &str,
    scratch_dev: Option<&Path>,
) -> Stage2ActionOutcome {
    let Some(scratch_dev_path) = scratch_dev.map(Path::to_path_buf) else {
        return Stage2ActionOutcome::Failed {
            code: ERR_RST_SCRATCH,
            err: "no writable USB/SD scratch drive (>= 3 GiB free) detected".to_string(),
            recovery_in_progress: false,
        };
    };

    let vip_guard = match hw.start_vip_for_action() {
        Ok(g) => g,
        Err(e) => {
            return Stage2ActionOutcome::Failed {
                code: ERR_RST_VIP,
                err: format!("failed to start VIP SPI keepalive before restore: {e}"),
                recovery_in_progress: false,
            };
        }
    };

    let scratch_mnt = PathBuf::from("/mnt/stage2-scratch");
    let _ = fs::create_dir_all(&scratch_mnt);
    let scratch_str = scratch_mnt.to_string_lossy().to_string();
    let dev_str = scratch_dev_path.to_string_lossy().to_string();
    if let Err(err) = LinuxStage2Hardware::mount_scratch_rw(&dev_str, &scratch_str) {
        hw.finish_vip_for_action(vip_guard);
        return Stage2ActionOutcome::Failed {
            code: ERR_RST_SCRATCH,
            err,
            recovery_in_progress: false,
        };
    }

    let _ = fs::create_dir_all(&hw.paths.p1_dir);
    let _ = fs::create_dir_all(&hw.paths.p3_dir);
    let p1_str = hw.paths.p1_dir.to_string_lossy().to_string();
    let p3_str = hw.paths.p3_dir.to_string_lossy().to_string();
    let data_str = hw.paths.data_dir.to_string_lossy().to_string();
    // Unmount data_dir (p4) before MBR revert so BLKPG_DEL_PARTITION(p4) succeeds!
    sync_all_filesystems();
    umount_path(&data_str);

    if let Err((err, rec)) = mount_restore_source_partitions(&scratch_mnt, &p1_str, &p3_str) {
        umount_path(&scratch_str);
        hw.remount_stage2_partitions_best_effort(false);
        hw.finish_vip_for_action(vip_guard);
        return Stage2ActionOutcome::Failed {
            code: ERR_RST_MOUNT,
            err,
            recovery_in_progress: rec,
        };
    }

    let s0_fallback = hw.paths.factory_sector0_fallback.clone().or_else(|| {
        let p = hw.paths.p3_dir.join(STAGE2_FACTORY_SECTOR0_REL);
        p.is_file().then_some(p)
    });

    let mut fb_prog = hw.ensure_fb0_presenter();
    let mut ops = Pid1PathAOps::new(
        Pid1PathAOpsConfig {
            scratch_dev: scratch_dev_path.clone(),
            p1_dir: hw.paths.p1_dir.clone(),
            p3_dir: hw.paths.p3_dir.clone(),
            p4_dir: None,
            ffx00_path: hw.paths.ffx00_path.clone(),
            boot1_path: hw.paths.boot1_path.clone(),
            auth: hw.paths.auth,
            fb_kind: FbProgressKind::Uninstalling,
            os_name: os_name.to_string(),
            install_tips: Vec::new(),
        },
        &mut fb_prog,
    );
    let opts = PathAUninstallOptions {
        scratch_dir: scratch_mnt.clone(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
        os_name: os_name.to_string(),
        expected_stock_sha256: hw.paths.expected_stock_sha256,
        stock_toob_fallback: s0_fallback,
        stop_after_stage_for_test: None,
    };

    let res = execute_path_a_uninstall_or_resume(&mut ops, &opts);
    let rec_in_prog = LinuxStage2Hardware::journal_writes_started(&scratch_mnt);
    let _ = crate::pid1_helper::sync_scratch_media_device(Some(&scratch_dev_path));
    drop(ops);
    hw.reclaim_fb0_presenter(fb_prog);
    umount_path(&p3_str);
    umount_path(&p1_str);
    umount_path(&scratch_str);
    if res.is_err() && !rec_in_prog {
        // Pre-write failure returns to MainMenu: restore Stage 2 mounts so Boot/★/Update stay usable!
        hw.remount_stage2_partitions_best_effort(false);
    }
    hw.finish_vip_for_action(vip_guard);

    match res {
        Ok(_) => Stage2ActionOutcome::Succeeded {
            watched_dev: Some(scratch_dev_path),
        },
        Err(e) => Stage2ActionOutcome::Failed {
            code: ERR_RST_EXEC,
            err: e.to_string(),
            recovery_in_progress: rec_in_prog,
        },
    }
}
