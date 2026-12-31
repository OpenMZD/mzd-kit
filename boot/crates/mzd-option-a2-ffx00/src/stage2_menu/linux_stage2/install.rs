// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux Stock `3.0.35` first-time Two-Stage Path A install (and power-cut resume).

use super::{LinuxStage2Hardware, LinuxStage2Paths, probe_emmc_total_sectors_linux};
use crate::fb_progress::FbProgressKind;
use crate::path_a::{
    OsInstallSpec, PathAInstallOptions, RootfsSource, TwoStagePayloadSpec,
    execute_path_a_install_or_resume,
};
use crate::pid1_helper::linux_sys::{
    MS_NOATIME, MS_RDONLY, MS_REMOUNT, Pid1PathAOps, Pid1PathAOpsConfig, VipKeepaliveGuard,
    is_mountpoint_active, mount_fs, umount_path, wait_block_dev, wake_lvds_display_best_effort,
};
use crate::scratch::{MIN_SCRATCH_FREE_BYTES, ScratchMediaKind};
use crate::sha256::Digest;
use crate::stage2_menu::error_report::{
    ERR_INS_EXEC, ERR_INS_MOUNT, ERR_INS_PREFLIGHT, ERR_INS_ROOTFS, ERR_INS_SCRATCH, ERR_INS_TWOS,
    ERR_INS_VIP,
};
use crate::stage2_menu::{Stage2ActionOutcome, bundle_ro_mount_root, resolve_bundle_rootfs_source};
use crate::tar_stream::measure_dir_tree;
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryJournal, RecoveryStage, load_recovery_journal,
};
use mzd_boot_layout::two_stage_mbr::plan_two_stage_install;
use mzd_boot_layout::{
    DiskGeometry, SECTOR_SIZE as LAYOUT_SECTOR_SIZE, ShrinkPolicy, parse_factory_mbr_sector,
};
use mzd_boot_menu::state::{TwoStageBundleInfo, UsbBundleInfo};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn should_run_pre_mbr_upfront_check(single_stick: bool, old_ro_root: &Path) -> bool {
    if single_stick {
        let ro_jpath = old_ro_root
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        let ro_journal = if fs::symlink_metadata(&ro_jpath)
            .map(|m| m.file_type().is_file())
            .unwrap_or(false)
        {
            load_recovery_journal(&ro_jpath).ok()
        } else {
            None
        };
        ro_journal
            .as_ref()
            .is_none_or(|j| j.stage == RecoveryStage::InstallBackupP1Started)
    } else {
        !Path::new("/sys/block/mmcblk0/mmcblk0p3/dev").exists()
    }
}

/// Guards #1 + #4A: Strictly BEFORE dropping the RO USB mount or mounting USB RW (and BEFORE any
/// `MZD_RECOVERY/journal.toml` can be created!), verify `boot1` clean canvas and RO `p1` health +
/// shrink plan on fresh / pre-MBR installs! Leaves `p1` mounted RO on `Ok(())`.
fn verify_upfront_p1_and_boot1_guards(
    paths: &LinuxStage2Paths,
    p1_str: &str,
) -> Result<(), String> {
    if let Some(ref b1) = paths.boot1_path {
        crate::preflight::verify_boot1_clean_canvas(
            b1,
            true,
            crate::preflight::DEFAULT_GREENLIGHT_BOOT1_MAGICS,
        )
        .map_err(|e| e.to_string())?;
    }
    if !wait_block_dev(
        Path::new("/dev/mmcblk0p1"),
        "/sys/block/mmcblk0/mmcblk0p1/dev",
        20,
        Duration::from_millis(50),
    ) {
        return Err("block device /dev/mmcblk0p1 not found".to_string());
    }
    mount_fs(
        "/dev/mmcblk0p1",
        p1_str,
        "relfs",
        MS_RDONLY | MS_NOATIME,
        "",
    )
    .map_err(|e| format!("upfront RO /dev/mmcblk0p1 mount failed: {e}"))?;

    let plan_res: Result<(), String> = (|| {
        let raw_mbr = LinuxStage2Hardware::read_emmc_mbr_prefix()
            .ok_or_else(|| "failed to read /dev/mmcblk0 MBR".to_string())?;
        let emmc_sectors = probe_emmc_total_sectors_linux(Path::new("/dev/mmcblk0"));
        let geom = if emmc_sectors > 0 {
            DiskGeometry {
                sector_size: LAYOUT_SECTOR_SIZE,
                total_sectors: emmc_sectors,
            }
        } else {
            DiskGeometry::hardware_mmc04g()
        };
        let factory_mbr = parse_factory_mbr_sector(&raw_mbr, geom).map_err(|e| e.to_string())?;
        let (_files, used_p1_bytes) = measure_dir_tree(&paths.p1_dir).map_err(|e| e.to_string())?;
        let policy = ShrinkPolicy::default();
        plan_two_stage_install(&factory_mbr, used_p1_bytes.max(4096), &policy)
            .map(|_| ())
            .map_err(|e| e.to_string())
    })();
    if let Err(err) = plan_res {
        umount_path(p1_str);
        return Err(format!(
            "upfront RO p1 health/plan check refused install: {err}"
        ));
    }
    Ok(())
}

struct PreparedInstallInputs {
    two_stage_spec: TwoStagePayloadSpec,
    rootfs_source: RootfsSource,
}

fn prepare_install_inputs(
    bundle: &UsbBundleInfo,
    ts_bundle: &TwoStageBundleInfo,
    paths: &LinuxStage2Paths,
    single_stick: bool,
    old_ro_root: &Path,
    scratch_mnt: &Path,
) -> Result<PreparedInstallInputs, String> {
    let remap = |p: &Path| -> PathBuf {
        if single_stick {
            LinuxStage2Hardware::remap_under_mount(p, old_ro_root, scratch_mnt)
        } else {
            p.to_path_buf()
        }
    };
    let effective_bundle_root = remap(&bundle.bundle_dir);
    let kernel_path = remap(&bundle.kernel_path);
    let dtb_path = remap(&bundle.dtb_path);

    let s1_sha = Some(
        Digest::from_hex(&ts_bundle.stage1_bin_sha256)
            .map_err(|e| format!("invalid stage1_bin SHA-256: {e}"))?,
    );
    let ov_sha = Some(
        Digest::from_hex(&ts_bundle.stage2_overlay_sha256)
            .map_err(|e| format!("invalid stage2_overlay SHA-256: {e}"))?,
    );
    let slot_ir = ts_bundle
        .slot_initramfs_path
        .as_deref()
        .or(bundle.initramfs_path.as_deref())
        .map(&remap);
    let two_stage_spec = TwoStagePayloadSpec {
        stage1_bin_path: remap(&ts_bundle.stage1_bin_path),
        expected_stage1_sha256: s1_sha,
        stage2_overlay_path: remap(&ts_bundle.stage2_overlay_path),
        expected_stage2_overlay_sha256: ov_sha,
        slot_kernel_path: kernel_path,
        slot_dtb_path: dtb_path,
        slot_initramfs_path: slot_ir,
        slot_cmdline: bundle.cmdline.clone(),
        expected_stock_sha256: paths.expected_stock_sha256,
    };
    let rootfs_source = resolve_bundle_rootfs_source(&effective_bundle_root, bundle)?;
    Ok(PreparedInstallInputs {
        two_stage_spec,
        rootfs_source,
    })
}

fn load_journal_opt(scratch_mnt: &Path) -> Option<RecoveryJournal> {
    let jpath = scratch_mnt
        .join(RECOVERY_DIR_NAME)
        .join(RECOVERY_JOURNAL_FILE);
    if fs::symlink_metadata(&jpath)
        .map(|m| m.file_type().is_file())
        .unwrap_or(false)
    {
        load_recovery_journal(&jpath).ok()
    } else {
        None
    }
}

fn mount_ext4_rw_for_resume(
    dev: &str,
    sysfs_dev: &str,
    mnt_str: &str,
) -> Result<(), (String, bool)> {
    if !wait_block_dev(Path::new(dev), sysfs_dev, 30, Duration::from_millis(100)) {
        return Err((
            format!("resume install failed: {dev} block device not found"),
            true,
        ));
    }
    let flags = if is_mountpoint_active(mnt_str) {
        MS_REMOUNT | MS_NOATIME
    } else {
        MS_NOATIME
    };
    if let Err(e) = mount_fs(dev, mnt_str, "ext4", flags, "") {
        eprintln!("STAGE2_RESUME_MOUNT_FAIL: {dev} -> {mnt_str}: {e}");
        return Err((format!("resume install failed: mount RW {dev}: {e}"), true));
    }
    Ok(())
}

fn mount_install_partitions(
    scratch_mnt: &Path,
    p1_str: &str,
    p3_str: &str,
    data_str: &str,
    p1_mounted_ro_upfront: bool,
) -> Result<(), (String, bool)> {
    let journal_opt = load_journal_opt(scratch_mnt);
    let need_p1_ro = journal_opt
        .as_ref()
        .map(|j| j.stage == RecoveryStage::InstallBackupP1Started)
        .unwrap_or(true);
    if need_p1_ro && !p1_mounted_ro_upfront {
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
    } else if !need_p1_ro && p1_mounted_ro_upfront {
        umount_path(p1_str);
    }

    let need_ext4_rw = journal_opt.as_ref().is_some_and(|j| {
        matches!(
            j.stage,
            RecoveryStage::InstallP3Populated | RecoveryStage::InstallMzdBootFlashed
        )
    });
    if need_ext4_rw {
        mount_ext4_rw_for_resume("/dev/mmcblk0p3", "/sys/block/mmcblk0/mmcblk0p3/dev", p3_str)?;
        if let Err(err) = mount_ext4_rw_for_resume(
            "/dev/mmcblk0p4",
            "/sys/block/mmcblk0/mmcblk0p4/dev",
            data_str,
        ) {
            umount_path(p3_str);
            return Err(err);
        }
    }
    Ok(())
}

fn run_path_a_install_and_cleanup(
    hw: &mut LinuxStage2Hardware,
    vip_guard: &VipKeepaliveGuard,
    bundle: &UsbBundleInfo,
    scratch_dev_path: &Path,
    scratch_mnt: &Path,
    prepared: PreparedInstallInputs,
) -> (
    Result<crate::path_a::PathAInstallReport, crate::OptionA2Error>,
    bool,
) {
    let p1_str = hw.paths.p1_dir.to_string_lossy().to_string();
    let p3_str = hw.paths.p3_dir.to_string_lossy().to_string();
    let data_str = hw.paths.data_dir.to_string_lossy().to_string();
    let scratch_str = scratch_mnt.to_string_lossy().to_string();

    let mut fb_prog = hw.ensure_fb0_presenter();
    if !hw.lvds_awake {
        fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
            kind: FbProgressKind::Installing,
            os_name: &mzd_boot_menu::state::format_os_label(
                Some(&bundle.name),
                bundle.version.as_deref(),
            ),
            transition: None,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            multi_minute_p1_copy: true,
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
            scratch_dev: scratch_dev_path.to_path_buf(),
            p1_dir: hw.paths.p1_dir.clone(),
            p3_dir: hw.paths.p3_dir.clone(),
            p4_dir: Some(hw.paths.data_dir.clone()),
            ffx00_path: hw.paths.ffx00_path.clone(),
            boot1_path: hw.paths.boot1_path.clone(),
            auth: hw.paths.auth,
            fb_kind: FbProgressKind::Installing,
            os_name: mzd_boot_menu::state::format_os_label(
                Some(&bundle.name),
                bundle.version.as_deref(),
            ),
            install_tips: bundle.install_tips.clone(),
        },
        &mut fb_prog,
    );
    let opts = PathAInstallOptions {
        scratch_dir: scratch_mnt.to_path_buf(),
        scratch_kind: ScratchMediaKind::UsbDrive,
        min_scratch_free_bytes: MIN_SCRATCH_FREE_BYTES,
        policy: ShrinkPolicy::default(),
        os_spec: OsInstallSpec {
            os_id: bundle.id.clone(),
            os_name: bundle.name.clone(),
            os_version: bundle.version.clone(),
            rootfs_source: prepared.rootfs_source,
            cmdline: bundle.cmdline.clone(),
        },
        two_stage: prepared.two_stage_spec,
        stop_after_stage_for_test: None,
    };

    let res = execute_path_a_install_or_resume(&mut ops, &opts);
    let rec_in_prog = LinuxStage2Hardware::journal_writes_started(scratch_mnt);
    let _ = crate::pid1_helper::sync_scratch_media_device(Some(scratch_dev_path));
    drop(ops);
    hw.reclaim_fb0_presenter(fb_prog);
    umount_path(&data_str);
    umount_path(&p3_str);
    umount_path(&p1_str);
    umount_path(&scratch_str);
    hw.active_usb = None;
    // On success (`ActionComplete`), remount `p4`/`p3` strictly READ-ONLY so
    // `refresh_menu_state_from_store` can read `os/meta.toml` while leaving ext4
    // 100% clean (`EXT4_VALID_FS=1`, zero dirty journal!) if the user power-cycles before
    // pressing Restart. On pre-write failure returning to MainMenu, remount RW so
    // interactive `★` default / Update actions remain usable.
    if res.is_ok() {
        hw.remount_stage2_partitions_best_effort(true);
    } else if !rec_in_prog {
        hw.remount_stage2_partitions_best_effort(false);
    }
    (res, rec_in_prog)
}

fn fail_install(
    code: &'static str,
    err: impl Into<String>,
    recovery_in_progress: bool,
) -> Stage2ActionOutcome {
    Stage2ActionOutcome::Failed {
        code,
        err: err.into(),
        recovery_in_progress,
    }
}

pub(super) fn execute_first_time_install(
    hw: &mut LinuxStage2Hardware,
    bundle: &UsbBundleInfo,
    usb_dev: Option<&Path>,
    scratch_dev: Option<&Path>,
    _recovered_stock_toob: Option<&Path>,
) -> Stage2ActionOutcome {
    let Some(scratch_dev_path) = scratch_dev.or(usb_dev).map(Path::to_path_buf) else {
        return fail_install(
            ERR_INS_SCRATCH,
            "no writable USB scratch block device available for install",
            false,
        );
    };
    let Some(ref ts_bundle) = bundle.two_stage else {
        return fail_install(
            ERR_INS_TWOS,
            "USB OS bundle missing required Two-Stage bootloader payloads (stage1_bin + stage2_overlay)",
            false,
        );
    };

    let single_stick = usb_dev.is_some_and(|u| u == scratch_dev_path.as_path());
    let old_ro_root = bundle_ro_mount_root(&bundle.bundle_dir);

    // Start VIP SPI keepalive BEFORE upfront RO p1 / boot1 checks and before releasing
    // `active_usb` (belt-and-suspenders alongside `umount2_rcu_safe` so Renesas VIP
    // `0x0030` heartbeats stay continuous across single-stick RO -> RW remount handoff!).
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

    let _ = fs::create_dir_all(&hw.paths.p1_dir);
    let _ = fs::create_dir_all(&hw.paths.p3_dir);
    let _ = fs::create_dir_all(&hw.paths.data_dir);
    let p1_str = hw.paths.p1_dir.to_string_lossy().to_string();
    let p3_str = hw.paths.p3_dir.to_string_lossy().to_string();
    let data_str = hw.paths.data_dir.to_string_lossy().to_string();

    let mut p1_mounted_ro_upfront = false;
    if should_run_pre_mbr_upfront_check(single_stick, &old_ro_root) {
        if let Err(err) = verify_upfront_p1_and_boot1_guards(&hw.paths, &p1_str) {
            hw.finish_vip_for_action(vip_guard);
            return fail_install(ERR_INS_PREFLIGHT, err, false);
        }
        p1_mounted_ro_upfront = true;
    }

    if single_stick {
        // Release RO mount FIRST so RW mount of the same partition never hits -EBUSY!
        hw.active_usb = None;
    }

    let scratch_mnt = PathBuf::from("/mnt/stage2-scratch");
    let _ = fs::create_dir_all(&scratch_mnt);
    let scratch_str = scratch_mnt.to_string_lossy().to_string();
    let dev_str = scratch_dev_path.to_string_lossy().to_string();
    if let Err(err) = LinuxStage2Hardware::mount_scratch_rw(&dev_str, &scratch_str) {
        if p1_mounted_ro_upfront {
            umount_path(&p1_str);
        }
        let _ = vip_guard.stop_and_join();
        return fail_install(ERR_INS_SCRATCH, err, false);
    }

    let prepared = match prepare_install_inputs(
        bundle,
        ts_bundle,
        &hw.paths,
        single_stick,
        &old_ro_root,
        &scratch_mnt,
    ) {
        Ok(p) => p,
        Err(err) => {
            if p1_mounted_ro_upfront {
                umount_path(&p1_str);
            }
            umount_path(&scratch_str);
            hw.finish_vip_for_action(vip_guard);
            return fail_install(ERR_INS_ROOTFS, err, false);
        }
    };

    if let Err((err, rec)) = mount_install_partitions(
        &scratch_mnt,
        &p1_str,
        &p3_str,
        &data_str,
        p1_mounted_ro_upfront,
    ) {
        umount_path(&p1_str);
        umount_path(&scratch_str);
        hw.finish_vip_for_action(vip_guard);
        return fail_install(ERR_INS_MOUNT, err, rec);
    }

    let (res, rec_in_prog) = run_path_a_install_and_cleanup(
        hw,
        &vip_guard,
        bundle,
        &scratch_dev_path,
        &scratch_mnt,
        prepared,
    );
    hw.finish_vip_for_action(vip_guard);

    match res {
        Ok(_) => Stage2ActionOutcome::Succeeded {
            watched_dev: Some(scratch_dev_path),
        },
        Err(e) => fail_install(ERR_INS_EXEC, e.to_string(), rec_in_prog),
    }
}
