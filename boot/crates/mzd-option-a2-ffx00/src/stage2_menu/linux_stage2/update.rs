// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Linux Stock `3.0.35` single-slot atomic OS update (`p4:/mzd-boot/os/` + optional Stage 1
//! / Stage 2 overlay refresh).

use super::{LinuxStage2Hardware, LinuxStage2Paths};
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind, FbProgressSpec};
use crate::path_a::{
    OsInstallSpec, PathAProgressPhase, ProgressEmitKind, ProgressEmitThrottle,
    SingleSlotUpdateOptions, execute_single_slot_update_with_progress,
    p3_stage2_overlay_matches_sha256,
};
use crate::pid1_helper::linux_sys::{
    MS_NOATIME, MS_RDONLY, MS_REMOUNT, VipKeepaliveGuard, is_mountpoint_active, mount_fs,
    sync_all_filesystems, umount_path, wait_block_dev, wake_lvds_display_best_effort,
};
use crate::sha256::Digest;
use crate::stage2_menu::error_report::{
    ERR_UPD_MZB1, ERR_UPD_P3RW, ERR_UPD_ROOTFS, ERR_UPD_VERIFY, ERR_UPD_VIP,
    classify_update_error_code,
};
use crate::stage2_menu::{
    BootControlStore, OsUpdateSource, STAGED_UPDATE_REL_PATH, Stage2ActionOutcome,
    resolve_bundle_rootfs_source, resolve_os_update_progress, update_phase_label,
};
use mzd_boot_menu::state::UsbBundleInfo;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct UpdateProgressEmitter {
    fb_prog: Fb0ProgressPresenter,
    throttle: ProgressEmitThrottle,
    fb_kind: FbProgressKind,
    os_label: String,
    progress_transition: Option<(String, String)>,
}

impl UpdateProgressEmitter {
    fn new(
        fb_prog: Fb0ProgressPresenter,
        fb_kind: FbProgressKind,
        os_label: String,
        progress_transition: Option<(String, String)>,
    ) -> Self {
        Self {
            fb_prog,
            throttle: ProgressEmitThrottle::with_visual_interval(Duration::from_millis(250)),
            fb_kind,
            os_label,
            progress_transition,
        }
    }

    fn emit(&mut self, phase: PathAProgressPhase, pct: u8) {
        let eta_label = if matches!(phase, PathAProgressPhase::Done) || pct == 0 {
            None
        } else {
            Some("Less than 1 min remaining")
        };
        let step_label = update_phase_label(self.fb_kind, phase);
        let (kind, mono_pct) =
            self.throttle
                .classify_monotonic(phase, pct, eta_label, false, Instant::now());
        match kind {
            ProgressEmitKind::Skip => {}
            ProgressEmitKind::SerialHeartbeatOnly => {
                mzd_boot_menu::diag_log::log_stdout(&format!(
                    "GL_FLASH_HELPER_PROGRESS: phase=\"{step_label}\" pct={mono_pct}% (heartbeat)",
                ));
            }
            ProgressEmitKind::FullUiAndSerial => {
                mzd_boot_menu::diag_log::log_stdout(&format!(
                    "GL_FLASH_HELPER_PROGRESS: phase=\"{step_label}\" pct={mono_pct}%",
                ));
                self.fb_prog.present_detailed(&FbProgressSpec {
                    kind: self.fb_kind,
                    os_name: &self.os_label,
                    transition: self
                        .progress_transition
                        .as_ref()
                        .map(|(a, b)| (a.as_str(), b.as_str())),
                    pct: mono_pct,
                    step_label,
                    eta_label,
                    multi_minute_p1_copy: false,
                    done: matches!(phase, PathAProgressPhase::Done),
                    tip: None,
                });
            }
        }
    }

    fn into_presenter(self) -> Fb0ProgressPresenter {
        self.fb_prog
    }
}

struct UpdateTwoStagePayloads {
    stage1_bin_path: Option<PathBuf>,
    stage1_sha256: Option<Digest>,
    stage2_overlay_path: Option<PathBuf>,
    stage2_overlay_sha256: Option<Digest>,
    slot_initramfs_path: Option<PathBuf>,
}

fn parse_update_two_stage_payloads(
    bundle: &UsbBundleInfo,
) -> Result<UpdateTwoStagePayloads, String> {
    match bundle.two_stage {
        Some(ref ts) => {
            let s1_d = Digest::from_hex(&ts.stage1_bin_sha256)
                .map_err(|e| format!("invalid stage1_bin SHA-256: {e}"))?;
            let ov_d = Digest::from_hex(&ts.stage2_overlay_sha256)
                .map_err(|e| format!("invalid stage2_overlay SHA-256: {e}"))?;
            Ok(UpdateTwoStagePayloads {
                stage1_bin_path: Some(ts.stage1_bin_path.clone()),
                stage1_sha256: Some(s1_d),
                stage2_overlay_path: Some(ts.stage2_overlay_path.clone()),
                stage2_overlay_sha256: Some(ov_d),
                slot_initramfs_path: ts
                    .slot_initramfs_path
                    .clone()
                    .or_else(|| bundle.initramfs_path.clone()),
            })
        }
        None => Ok(UpdateTwoStagePayloads {
            stage1_bin_path: None,
            stage1_sha256: None,
            stage2_overlay_path: None,
            stage2_overlay_sha256: None,
            slot_initramfs_path: bundle.initramfs_path.clone(),
        }),
    }
}

#[derive(Copy, Clone, PartialEq, Eq)]
enum P3RwCleanup {
    None,
    RemountRo,
    Umount,
}

/// Remount/mount `p3` RW ONLY when a new `stage2-overlay` actually differs from on-disk `p3`;
/// FAIL LOUDLY if `p3` cannot be made writable before flashing Stage 1 or `MZB1`!
fn prepare_p3_rw_if_needed(
    paths: &LinuxStage2Paths,
    p3_str: &str,
    ov_sha: Option<Digest>,
) -> Result<P3RwCleanup, String> {
    let need_p3_rw = ov_sha.is_some_and(|d| !p3_stage2_overlay_matches_sha256(&paths.p3_dir, d));
    if !need_p3_rw {
        return Ok(P3RwCleanup::None);
    }
    let was_mounted = is_mountpoint_active(p3_str);
    if !was_mounted {
        let _ = fs::create_dir_all(&paths.p3_dir);
        if !wait_block_dev(
            Path::new("/dev/mmcblk0p3"),
            "/sys/block/mmcblk0/mmcblk0p3/dev",
            10,
            Duration::from_millis(20),
        ) {
            return Err(
                "failed to materialize /dev/mmcblk0p3 for stage2-overlay refresh".to_string(),
            );
        }
    }
    let flags = if was_mounted {
        MS_REMOUNT | MS_NOATIME
    } else {
        MS_NOATIME
    };
    mount_fs("/dev/mmcblk0p3", p3_str, "ext4", flags, "").map_err(|e| {
        format!("failed to mount /dev/mmcblk0p3 RW for stage2-overlay refresh: {e}")
    })?;
    Ok(if was_mounted {
        P3RwCleanup::RemountRo
    } else {
        P3RwCleanup::Umount
    })
}

fn cleanup_p3_rw(cleanup: P3RwCleanup, p3_str: &str) {
    match cleanup {
        P3RwCleanup::RemountRo => {
            sync_all_filesystems();
            if let Err(e) = mount_fs(
                "/dev/mmcblk0p3",
                p3_str,
                "ext4",
                MS_REMOUNT | MS_RDONLY | MS_NOATIME,
                "",
            ) {
                eprintln!("STAGE2_P3_REMOUNT_RO_WARN: {e}");
            }
        }
        P3RwCleanup::Umount => {
            sync_all_filesystems();
            umount_path(p3_str);
        }
        P3RwCleanup::None => {}
    }
}

fn build_single_slot_update_options(
    paths: &LinuxStage2Paths,
    bundle: &UsbBundleInfo,
    rootfs_source: crate::path_a::RootfsSource,
    boot1_path: PathBuf,
    payloads: UpdateTwoStagePayloads,
    allow_p3_overlay_refresh: bool,
) -> SingleSlotUpdateOptions {
    SingleSlotUpdateOptions {
        p4_dir: paths.data_dir.clone(),
        p3_dir: paths.p3_dir.clone(),
        ffx00_path: paths.ffx00_path.clone(),
        boot1_path,
        auth: paths.auth,
        os_spec: OsInstallSpec {
            os_id: bundle.id.clone(),
            os_name: bundle.name.clone(),
            os_version: bundle.version.clone(),
            rootfs_source,
            cmdline: bundle.cmdline.clone(),
        },
        slot_kernel_path: bundle.kernel_path.clone(),
        slot_dtb_path: bundle.dtb_path.clone(),
        slot_initramfs_path: payloads.slot_initramfs_path,
        slot_cmdline: bundle.cmdline.clone(),
        stage1_bin_path: payloads.stage1_bin_path,
        expected_stage1_sha256: payloads.stage1_sha256,
        stage2_overlay_path: payloads.stage2_overlay_path,
        expected_stage2_overlay_sha256: payloads.stage2_overlay_sha256,
        expected_stock_sha256: paths.expected_stock_sha256,
        allow_p3_overlay_refresh,
    }
}

fn remount_data_partition_ro_best_effort(data_dir: &Path) {
    // Entering `ActionComplete`: remount OS data partition (`/dev/mmcblk0p4`) strictly
    // RO so ext4 clears `needs_recovery` (`EXT4_VALID_FS=1`) immediately before
    // post-Update reboot/power-off!
    let data_str = data_dir.to_string_lossy().to_string();
    let data_dev = "/dev/mmcblk0p4";
    if is_mountpoint_active(&data_str)
        && let Err(e) = mount_fs(
            data_dev,
            &data_str,
            "ext4",
            MS_REMOUNT | MS_RDONLY | MS_NOATIME,
            "",
        )
    {
        eprintln!("STAGE2_ACTION_COMPLETE_DATA_RO_WARN: {data_dev} -> {data_str}: {e}");
    }
}

fn cleanup_staged_update_dir_best_effort(data_dir: &Path) {
    let staged_dir = data_dir.join(STAGED_UPDATE_REL_PATH);
    match fs::symlink_metadata(&staged_dir) {
        Ok(m) if m.file_type().is_symlink() => {
            let _ = fs::remove_file(&staged_dir);
        }
        Ok(m) if m.file_type().is_dir() => {
            if let Err(e) = fs::remove_dir_all(&staged_dir) {
                eprintln!(
                    "STAGE2_STAGED_UPDATE_CLEAN_WARN: remove {}: {e}",
                    staged_dir.display()
                );
            } else {
                mzd_boot_menu::diag_log::log_stdout(&format!(
                    "STAGE2_STAGED_UPDATE_CLEANED: {}",
                    staged_dir.display()
                ));
            }
        }
        Ok(_) => {
            let _ = fs::remove_file(&staged_dir);
        }
        Err(_) => {}
    }
}

fn start_update_progress_emitter(
    hw: &mut LinuxStage2Hardware,
    vip_guard: &VipKeepaliveGuard,
    bundle: &UsbBundleInfo,
    store: &mut dyn BootControlStore,
) -> UpdateProgressEmitter {
    let installed_meta = store.load().ok().flatten().and_then(|snap| snap.os_meta);
    let (fb_kind, progress_transition) =
        resolve_os_update_progress(installed_meta.as_ref(), bundle);
    let os_label =
        mzd_boot_menu::state::format_os_label(Some(&bundle.name), bundle.version.as_deref());
    let mut emitter = UpdateProgressEmitter::new(
        hw.ensure_fb0_presenter(),
        fb_kind,
        os_label,
        progress_transition,
    );
    // Paint 0% immediately so OS Update glides smoothly from 0% -> 100% (never jumping
    // straight from 35% to 100%!). Wake LVDS if entering directly from headless boot
    // (such as next-action = apply-staged-update).
    emitter.emit(PathAProgressPhase::Preparing, 0);
    if !hw.lvds_awake {
        if emitter.fb_prog.is_active() {
            std::thread::sleep(Duration::from_millis(120));
        }
        let pwm = vip_guard.wake_brightness();
        wake_lvds_display_best_effort(pwm);
        vip_guard.enable_live_lvds_brightness(pwm);
        hw.lvds_awake = true;
        hw.last_lvds_brightness = pwm;
    }
    emitter
}

fn fail_update_early(
    hw: &mut LinuxStage2Hardware,
    emitter: UpdateProgressEmitter,
    vip: VipKeepaliveGuard,
    code: &'static str,
    err: impl Into<String>,
) -> Stage2ActionOutcome {
    hw.reclaim_fb0_presenter(emitter.into_presenter());
    hw.active_usb = None;
    hw.finish_vip_for_action(vip);
    Stage2ActionOutcome::Failed {
        code,
        err: err.into(),
        recovery_in_progress: false,
    }
}

pub(super) fn execute_os_update(
    hw: &mut LinuxStage2Hardware,
    bundle: &UsbBundleInfo,
    usb_dev: Option<&Path>,
    source: OsUpdateSource,
    store: &mut dyn BootControlStore,
) -> Stage2ActionOutcome {
    let rootfs_source = match resolve_bundle_rootfs_source(&bundle.bundle_dir, bundle) {
        Ok(s) => s,
        Err(e) => {
            return Stage2ActionOutcome::Failed {
                code: ERR_UPD_ROOTFS,
                err: e,
                recovery_in_progress: false,
            };
        }
    };
    let vip_guard = match hw.start_vip_for_action() {
        Ok(g) => g,
        Err(e) => {
            return Stage2ActionOutcome::Failed {
                code: ERR_UPD_VIP,
                err: format!("failed to start VIP SPI keepalive before OS update: {e}"),
                recovery_in_progress: false,
            };
        }
    };

    let mut emitter = start_update_progress_emitter(hw, &vip_guard, bundle, store);

    if !store.has_valid_or_legacy_v1_mzb1() {
        return fail_update_early(
            hw,
            emitter,
            vip_guard,
            ERR_UPD_MZB1,
            "Single-slot OS update requires valid MZB1 v2 (or upgradeable v1) state on /dev/mmcblk0boot1",
        );
    }
    let Some(boot1_path) = hw.paths.boot1_path.clone() else {
        return fail_update_early(
            hw,
            emitter,
            vip_guard,
            ERR_UPD_MZB1,
            "Single-slot OS update requires /dev/mmcblk0boot1",
        );
    };
    let payloads = match parse_update_two_stage_payloads(bundle) {
        Ok(p) => p,
        Err(e) => return fail_update_early(hw, emitter, vip_guard, ERR_UPD_VERIFY, e),
    };

    let p3_str = hw.paths.p3_dir.to_string_lossy().to_string();
    let p3_cleanup =
        match prepare_p3_rw_if_needed(&hw.paths, &p3_str, payloads.stage2_overlay_sha256) {
            Ok(c) => c,
            Err(e) => return fail_update_early(hw, emitter, vip_guard, ERR_UPD_P3RW, e),
        };

    let update_opts = build_single_slot_update_options(
        &hw.paths,
        bundle,
        rootfs_source,
        boot1_path,
        payloads,
        p3_cleanup != P3RwCleanup::None,
    );
    let res = execute_single_slot_update_with_progress(&update_opts, |phase, pct| {
        // Hold 100% Done until post-update staged cleanup + p3/p4 RO remount completes below!
        let capped_pct = if matches!(phase, PathAProgressPhase::Done) {
            98
        } else {
            pct.min(98)
        };
        let eff_phase = if matches!(phase, PathAProgressPhase::Done) {
            PathAProgressPhase::Finalizing
        } else {
            phase
        };
        emitter.emit(eff_phase, capped_pct);
    });

    cleanup_p3_rw(p3_cleanup, &p3_str);
    if res.is_ok() && source == OsUpdateSource::Staged {
        // Delete p4:/mzd-boot/staged-update/ strictly AFTER MZB1 v2 commits and BEFORE p4 RO remount!
        cleanup_staged_update_dir_best_effort(&hw.paths.data_dir);
    }
    sync_all_filesystems();
    if res.is_ok() {
        remount_data_partition_ro_best_effort(&hw.paths.data_dir);
        emitter.emit(PathAProgressPhase::Done, 100);
    }
    hw.reclaim_fb0_presenter(emitter.into_presenter());
    hw.active_usb = None;
    hw.finish_vip_for_action(vip_guard);

    match res {
        Ok(_) => Stage2ActionOutcome::Succeeded {
            watched_dev: usb_dev.map(Path::to_path_buf),
        },
        Err(e) => Stage2ActionOutcome::Failed {
            code: classify_update_error_code(&e),
            err: e.to_string(),
            recovery_in_progress: false,
        },
    }
}
