// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux Stock `3.0.35` first-time Two-Stage Path A install via `relrs` in-place CoW shrink.
//!
//! Keeps the installer USB stick strictly READ-ONLY throughout install (zero USB scratch space,
//! zero `MZD_RECOVERY/` journal, zero `mkfs.relfs`/`fsck.relfs`).

use super::LinuxStage2Hardware;
use crate::fb_progress::FbProgressKind;
use crate::path_a::{PathAInstallOptions, execute_path_a_install};
use crate::pid1_helper::linux_sys::{
    Pid1PathAOps, Pid1PathAOpsConfig, umount_path, wait_block_dev, wake_lvds_display_best_effort,
};
use crate::stage2_menu::Stage2ActionOutcome;
use crate::stage2_menu::error_report::{
    ERR_INS_EXEC, ERR_INS_MOUNT, ERR_INS_PREFLIGHT, ERR_INS_TWOS, ERR_INS_VIP,
};
use mzd_boot_layout::ShrinkPolicy;
use mzd_boot_menu::state::UsbBundleInfo;
use std::fs;
use std::path::Path;
use std::time::Duration;

fn fail_install(
    code: &'static str,
    err: impl Into<String>,
    writes_started: bool,
) -> Stage2ActionOutcome {
    Stage2ActionOutcome::Failed {
        code,
        err: err.into(),
        recovery_in_progress: writes_started,
    }
}

pub(super) fn execute_first_time_install(
    hw: &mut LinuxStage2Hardware,
    bundle: &UsbBundleInfo,
    usb_dev: Option<&Path>,
) -> Stage2ActionOutcome {
    if bundle.two_stage.is_none() {
        return fail_install(
            ERR_INS_TWOS,
            "OS bundle missing required Bootloader and Boot Menu / Recovery images",
            false,
        );
    }

    // Start VIP SPI keepalive BEFORE SPI-NOR preflight and RelFS in-place shrink!
    let vip_guard = match hw.start_vip_for_action() {
        Ok(g) => g,
        Err(e) => {
            return fail_install(
                ERR_INS_VIP,
                format!("failed to start VIP SPI keepalive before install: {e}"),
                false,
            );
        }
    };

    // Single canonical SPI-NOR mtd0..mtd3 allowlist preflight strictly BEFORE any internal
    // eMMC/NAND mutation!
    if let Err(err) = crate::pid1_helper::linux_sys::verify_live_stage2_bootloader_preflight() {
        hw.finish_vip_for_action(vip_guard);
        return fail_install(ERR_INS_PREFLIGHT, err, false);
    }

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
        return fail_install(
            ERR_INS_MOUNT,
            "block device /dev/mmcblk0p1 not found",
            false,
        );
    }

    let _ = fs::create_dir_all(&hw.paths.p3_dir);
    let _ = fs::create_dir_all(&hw.paths.data_dir);
    let p1_str = hw.paths.p1_dir.to_string_lossy().to_string();
    let p3_str = hw.paths.p3_dir.to_string_lossy().to_string();
    let data_str = hw.paths.data_dir.to_string_lossy().to_string();

    let os_label =
        mzd_boot_menu::state::format_os_label(Some(&bundle.name), bundle.version.as_deref());
    let mut fb_prog = hw.ensure_fb0_presenter();
    if !hw.lvds_awake {
        fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
            kind: FbProgressKind::Installing,
            os_name: &os_label,
            transition: None,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            done: false,
            tip: bundle.install_tips.first().map(String::as_str),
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
            p4_dir: Some(hw.paths.data_dir.clone()),
            ffx00_path: hw.paths.ffx00_path.clone(),
            boot1_path: hw.paths.boot1_path.clone(),
            auth: hw.paths.auth,
            fb_kind: FbProgressKind::Installing,
            os_name: os_label,
            install_tips: bundle.install_tips.clone(),
        },
        &mut fb_prog,
    );
    let opts = PathAInstallOptions {
        policy: ShrinkPolicy::for_region(hw.cfg.detected_region),
        bundle_path: bundle.bundle_path.clone(),
        expected_stock_sha256: hw.paths.expected_stock_sha256,
    };

    let res = execute_path_a_install(&mut ops, &opts);
    let writes_started = ops.car_writes_started();
    drop(ops);
    hw.reclaim_fb0_presenter(fb_prog);

    umount_path(&data_str);
    umount_path(&p3_str);
    umount_path(&p1_str);
    hw.active_usb = None;

    // On success (`ActionComplete`), remount `p4`/`p3` strictly READ-ONLY so
    // `refresh_menu_state_from_store` reads `os/meta.toml` while leaving ext4 100% clean
    // (`EXT4_VALID_FS=1`, zero dirty journal!) if the user power-cycles before pressing Restart.
    if res.is_ok() {
        hw.remount_stage2_partitions_best_effort(true);
    } else if !writes_started {
        hw.remount_stage2_partitions_best_effort(false);
    }
    hw.finish_vip_for_action(vip_guard);

    match res {
        Ok(_) => Stage2ActionOutcome::Succeeded {
            watched_dev: usb_dev.map(Path::to_path_buf),
        },
        Err(e) => fail_install(ERR_INS_EXEC, e.to_string(), writes_started),
    }
}
