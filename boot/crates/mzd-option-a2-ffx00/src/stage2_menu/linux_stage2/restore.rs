// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux Stock `3.0.35` Zero-USB `~5 s` Restore Factory via `relrs` in-place CoW grow.

use super::LinuxStage2Hardware;
use crate::fb_progress::FbProgressKind;
use crate::path_a::{PathAUninstallOptions, execute_path_a_uninstall};
use crate::pid1_helper::linux_sys::{
    MS_NOATIME, MS_RDONLY, Pid1PathAOps, Pid1PathAOpsConfig, is_mountpoint_active, mount_fs,
    sync_all_filesystems, umount_path, wait_block_dev, wake_lvds_display_best_effort,
};
use crate::stage2_menu::Stage2ActionOutcome;
use crate::stage2_menu::error_report::{ERR_RST_EXEC, ERR_RST_MOUNT, ERR_RST_VIP};
use mzd_boot_layout::two_stage_mbr::STAGE2_FACTORY_SECTOR0_REL;
use std::fs;
use std::path::Path;
use std::time::Duration;

pub(super) fn execute_restore_factory(
    hw: &mut LinuxStage2Hardware,
    os_name: &str,
    usb_dev: Option<&Path>,
) -> Stage2ActionOutcome {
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

    if !wait_block_dev(
        Path::new("/dev/mmcblk0"),
        "/sys/block/mmcblk0/dev",
        20,
        Duration::from_millis(50),
    ) || !wait_block_dev(
        &hw.paths.p1_dev,
        "/sys/block/mmcblk0/mmcblk0p1/dev",
        20,
        Duration::from_millis(50),
    ) {
        hw.finish_vip_for_action(vip_guard);
        return Stage2ActionOutcome::Failed {
            code: ERR_RST_MOUNT,
            err: "block device /dev/mmcblk0p1 not found".to_string(),
            recovery_in_progress: false,
        };
    }

    let _ = fs::create_dir_all(&hw.paths.p3_dir);
    let p1_str = hw.paths.p1_dir.to_string_lossy().to_string();
    let p3_str = hw.paths.p3_dir.to_string_lossy().to_string();
    let data_str = hw.paths.data_dir.to_string_lossy().to_string();

    // Unmount p4 (`data_dir`) cleanly; mount `p3` RO if present and not already mounted so
    // `execute_path_a_uninstall` can load verified `p3:/mzd-boot/factory/*` into RAM before
    // unmounting `p3` and restoring the factory 2-partition MBR!
    sync_all_filesystems();
    umount_path(&data_str);
    if !is_mountpoint_active(&p3_str)
        && wait_block_dev(
            Path::new("/dev/mmcblk0p3"),
            "/sys/block/mmcblk0/mmcblk0p3/dev",
            10,
            Duration::from_millis(50),
        )
        && let Err(e) = mount_fs(
            "/dev/mmcblk0p3",
            &p3_str,
            "ext4",
            MS_RDONLY | MS_NOATIME,
            "",
        )
    {
        eprintln!("STAGE2_RESTORE_P3_MOUNT_NOTE: {e}");
    }

    let s0_fallback = hw.paths.factory_sector0_fallback.clone().or_else(|| {
        let p = hw.paths.p3_dir.join(STAGE2_FACTORY_SECTOR0_REL);
        p.is_file().then_some(p)
    });

    let mut fb_prog = hw.ensure_fb0_presenter();
    if !hw.lvds_awake {
        fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
            kind: FbProgressKind::Uninstalling,
            os_name,
            transition: None,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            done: false,
            tip: None,
        });
        if fb_prog.is_active() {
            std::thread::sleep(Duration::from_millis(120));
        }
        let pwm = vip_guard.wake_brightness();
        wake_lvds_display_best_effort(pwm);
        vip_guard.enable_live_lvds_brightness(pwm);
        hw.lvds_awake = true;
        hw.last_lvds_brightness = pwm;
    }

    let mut ops = Pid1PathAOps::new(
        Pid1PathAOpsConfig {
            p1_dev: hw.paths.p1_dev.clone(),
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
        os_name: os_name.to_string(),
        expected_stock_sha256: hw.paths.expected_stock_sha256,
        stock_toob_fallback: s0_fallback,
    };

    let res = execute_path_a_uninstall(&mut ops, &opts);
    let writes_started = ops.car_writes_started();
    drop(ops);
    hw.reclaim_fb0_presenter(fb_prog);
    umount_path(&p3_str);
    umount_path(&p1_str);
    if res.is_err() && !writes_started {
        // Pre-write failure returns to MainMenu: restore Stage 2 mounts so Boot/★/Update stay usable!
        hw.remount_stage2_partitions_best_effort(false);
    }
    hw.finish_vip_for_action(vip_guard);

    match res {
        Ok(_) => Stage2ActionOutcome::Succeeded {
            watched_dev: usb_dev.map(Path::to_path_buf),
        },
        Err(e) => Stage2ActionOutcome::Failed {
            code: ERR_RST_EXEC,
            err: e.to_string(),
            recovery_in_progress: writes_started,
        },
    }
}
