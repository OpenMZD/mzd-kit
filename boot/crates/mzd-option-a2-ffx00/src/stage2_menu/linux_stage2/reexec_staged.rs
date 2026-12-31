// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Stock `3.0.35` Stage 2 error persistence, staged-update verification, and event-driven
//! PID-1 self-reexec (`execve`) + RO USB resume helpers.

use super::LinuxStage2Hardware;
use crate::pid1_helper::linux_sys::{
    MS_NOATIME, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY, VipKeepaliveGuard,
    blank_lvds_display_best_effort, ensure_sd_block_node, execve_in_place, is_mountpoint_active,
    mount_fs, stop_vip_and_log, sync_all_filesystems, umount_path, write_reexec_sentinel_atomic,
};
use crate::pid1_helper::{
    REEXEC_RESUME_PATH, ReexecResumePlan, ReexecResumeSource, USB_REEXEC_SENTINEL_PATH,
    USB_REEXEC_STAGED_BIN_PATH, UsbReexecDecision, build_usb_reexec_argv,
    compute_relative_bundle_subpath, is_usb_reexec_active, save_reexec_resume_atomic,
    stage_verified_overlay_mzd_boot_for_reexec,
};
use crate::stage2_menu::error_report::{
    ERR_UPD_RESUME, ERR_UPD_STAGED_MISSING, ERR_UPD_VERIFY, ERR_UPD_VIP,
    MAX_LAST_BOOT_ERROR_RING_LINES, format_last_boot_error, persist_last_boot_error_atomic,
};
use crate::stage2_menu::{
    BootControlStore, STAGED_UPDATE_REL_PATH, SelfReexecError, SelfReexecRequest,
    bundle_ro_mount_root,
};
use mzd_boot_menu::diag_log::{PRE_REEXEC_LOG_PATH, is_removable_sd_dev_path};
use mzd_boot_menu::hw_linux::{
    authorize_usb_devices_best_effort, build_usb_bundle_info_from_report,
};
use mzd_boot_menu::mzd_boot_kexec::kexec::verify_os_bundle;
use mzd_boot_menu::state::UsbBundleInfo;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Active read-only USB mount retained either from an interactive menu selection or from a
/// post-self-reexec RO mount. Always unmounts RCU-safely on `Drop`.
pub(super) enum ActiveUsbMount {
    FromMenu(Box<mzd_boot_menu::hw_linux::StandaloneMenuOutcome>),
    ResumedRo { dev: PathBuf, mount_dir: PathBuf },
}

impl ActiveUsbMount {
    pub(super) fn ro_mount(&self) -> Option<(&str, &Path)> {
        match self {
            Self::FromMenu(g) => {
                let dev = g.usb_dev.as_deref()?.to_str()?;
                let mnt = g.usb_mount_dir()?;
                Some((dev, mnt))
            }
            Self::ResumedRo { dev, mount_dir } => Some((dev.to_str()?, mount_dir.as_path())),
        }
    }
}

impl Drop for ActiveUsbMount {
    fn drop(&mut self) {
        if let Self::ResumedRo { mount_dir, .. } = self {
            umount_path(&mount_dir.to_string_lossy());
        }
    }
}

/// Persist durable `p4:/mzd-boot/persist/mzd/last-boot-error.txt` (when `p4` is mounted RW) and
/// execute an immediate blocking diagnostic log flush BEFORE Stage 2 paints `Screen::Error`,
/// keeping the Renesas VIP active-mode watchdog fed best-effort across USB/SD flush I/O.
pub(super) fn on_stage2_error(
    hw: &LinuxStage2Hardware,
    code: &'static str,
    detail: &str,
    store: &dyn BootControlStore,
) {
    let vip = VipKeepaliveGuard::start().ok();
    let tail = mzd_boot_menu::diag_log::tail_lines(MAX_LAST_BOOT_ERROR_RING_LINES);
    let stage1_ver = store.installed_mzd_boot_version();
    let payload =
        format_last_boot_error(stage1_ver.as_deref(), &hw.cfg.version, code, detail, &tail);
    let data_str = hw.paths.data_dir.to_string_lossy().to_string();
    if is_mountpoint_active(&data_str) {
        match persist_last_boot_error_atomic(&hw.paths.data_dir, &payload) {
            Ok(dst) => {
                mzd_boot_menu::diag_log::log_stdout(&format!(
                    "STAGE2_LAST_BOOT_ERROR_SAVED: path={} code={code}",
                    dst.display()
                ));
            }
            Err(e) => {
                eprintln!("STAGE2_LAST_BOOT_ERROR_WARN: {e}");
            }
        }
    }
    sync_all_filesystems();
    let existing_ro = hw.active_usb_ro_mount();
    mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(existing_ro);
    stop_vip_and_log(vip);
}

fn find_verified_bundle_subdir(root: &Path) -> Result<PathBuf, (&'static str, String)> {
    let root_meta = fs::symlink_metadata(root).map_err(|e| {
        (
            ERR_UPD_STAGED_MISSING,
            format!(
                "staged update directory {} unavailable: {e}",
                root.display()
            ),
        )
    })?;
    if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
        return Err((
            ERR_UPD_STAGED_MISSING,
            format!(
                "refusing symlink or non-directory staged update root {}",
                root.display()
            ),
        ));
    }
    let root_manifest = root.join("cmu-boot.toml");
    if let Ok(m) = fs::symlink_metadata(&root_manifest)
        && !m.file_type().is_symlink()
        && m.file_type().is_file()
    {
        return Ok(root.to_path_buf());
    }
    let boot_dir = root.join("boot");
    if let Ok(bm) = fs::symlink_metadata(&boot_dir)
        && !bm.file_type().is_symlink()
        && bm.file_type().is_dir()
    {
        let boot_manifest = boot_dir.join("cmu-boot.toml");
        if let Ok(m) = fs::symlink_metadata(&boot_manifest)
            && !m.file_type().is_symlink()
            && m.file_type().is_file()
        {
            return Ok(boot_dir);
        }
    }
    Err((
        ERR_UPD_STAGED_MISSING,
        format!(
            "staged update {} missing regular cmu-boot.toml",
            root.display()
        ),
    ))
}

/// Locate and SHA-256-verify `p4:/mzd-boot/staged-update/` (or `.../boot`) using the exact same
/// `verify_os_bundle` pipeline used for USB sticks, holding VIP keepalive across full-bundle hash.
pub(super) fn prepare_staged_update_bundle(
    hw: &mut LinuxStage2Hardware,
) -> Result<UsbBundleInfo, (&'static str, String)> {
    let vip =
        VipKeepaliveGuard::start_with_illumination(hw.illumination, false, hw.last_lvds_brightness)
            .map_err(|e| {
                (
                    ERR_UPD_VIP,
                    format!("failed to start VIP SPI keepalive before staged verification: {e}"),
                )
            })?;
    let res = (|| {
        let staged_root = hw.paths.data_dir.join(STAGED_UPDATE_REL_PATH);
        let bundle_dir = find_verified_bundle_subdir(&staged_root)?;
        let rep = verify_os_bundle(&bundle_dir).map_err(|e| {
            (
                ERR_UPD_VERIFY,
                format!("staged update verification failed: {e}"),
            )
        })?;
        Ok(build_usb_bundle_info_from_report(bundle_dir, rep))
    })();
    let stats = stop_vip_and_log(Some(vip));
    if stats.illumination.desired_lvds_brightness.is_some() {
        hw.seed_illumination(stats.illumination);
    }
    res
}

fn prepare_resumed_usb_mount_dir() -> Result<PathBuf, String> {
    let dir = if Path::new("/run").is_dir() {
        PathBuf::from("/run/mzd-boot/usb")
    } else {
        PathBuf::from("/tmp/mzd-boot-usb")
    };
    if let Some(parent) = dir.parent()
        && let Ok(m) = fs::symlink_metadata(parent)
        && (m.file_type().is_symlink() || !m.file_type().is_dir())
    {
        return Err(format!(
            "refusing symlink or non-directory {}",
            parent.display()
        ));
    }
    if let Ok(m) = fs::symlink_metadata(&dir) {
        if m.file_type().is_symlink() || !m.file_type().is_dir() {
            return Err(format!(
                "refusing symlink or non-directory {}",
                dir.display()
            ));
        }
        return Ok(dir);
    }
    fs::create_dir_all(&dir).map_err(|e| format!("mkdir {}: {e}", dir.display()))?;
    Ok(dir)
}

/// Mount removable USB partition `dev` strictly read-only (zero `ro == 1` skip!) onto the
/// canonical Stage 2 USB mountpoint and retain it in `hw.active_usb`.
fn mount_usb_dev_ro(hw: &mut LinuxStage2Hardware, dev: &str) -> Result<PathBuf, String> {
    let mount_dir = prepare_resumed_usb_mount_dir()?;
    let mnt_str = mount_dir.to_string_lossy().to_string();
    umount_path(&mnt_str);

    let mut errs = Vec::new();
    for fstype in ["vfat", "ext4"] {
        match mount_fs(
            dev,
            &mnt_str,
            fstype,
            MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC | MS_NOATIME,
            "",
        ) {
            Ok(()) => {
                hw.active_usb = Some(ActiveUsbMount::ResumedRo {
                    dev: PathBuf::from(dev),
                    mount_dir: mount_dir.clone(),
                });
                return Ok(mount_dir);
            }
            Err(e) => errs.push(format!("{fstype}: {e}")),
        }
    }
    Err(format!("mount RO {dev} failed ({})", errs.join("; ")))
}

/// Mount the confirmed USB partition strictly read-only (zero `ro == 1` skip!) and SHA-256-verify
/// the bundle after an event-driven Stage 2 PID-1 self-reexec, holding VIP keepalive throughout.
pub(super) fn prepare_resumed_usb_bundle(
    hw: &mut LinuxStage2Hardware,
    plan: &ReexecResumePlan,
) -> Result<(UsbBundleInfo, PathBuf), (&'static str, String)> {
    let Some(dev) = plan.dev.as_deref() else {
        return Err((
            ERR_UPD_RESUME,
            "USB reexec resume plan missing block device path".to_string(),
        ));
    };
    if !is_removable_sd_dev_path(dev) {
        return Err((
            ERR_UPD_RESUME,
            format!("refusing non-removable USB resume device {dev}"),
        ));
    }

    let vip =
        VipKeepaliveGuard::start_with_illumination(hw.illumination, false, hw.last_lvds_brightness)
            .map_err(|e| {
                (
                    ERR_UPD_VIP,
                    format!("failed to start VIP SPI keepalive before USB resume verify: {e}"),
                )
            })?;
    let res = (|| {
        // Bounded wait for block device node after re-exec (kernel already enumerated it, so this
        // usually resolves on attempt 0; no `ro == 1` skip since bundle verification is strictly RO!).
        let start = Instant::now();
        let mut node_ready = false;
        while start.elapsed() < Duration::from_millis(2_500) {
            authorize_usb_devices_best_effort();
            if ensure_sd_block_node(dev) {
                node_ready = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        if !node_ready {
            return Err((
                ERR_UPD_RESUME,
                format!("resumed USB block device {dev} not present after self-reexec"),
            ));
        }

        let mount_dir = mount_usb_dev_ro(hw, dev).map_err(|e| (ERR_UPD_RESUME, e))?;
        let bundle_dir = if plan.bundle_rel.is_empty() {
            mount_dir
        } else {
            mount_dir.join(&plan.bundle_rel)
        };
        let rep = match verify_os_bundle(&bundle_dir) {
            Ok(r) => r,
            Err(e) => {
                hw.active_usb = None;
                return Err((
                    ERR_UPD_VERIFY,
                    format!("resumed USB bundle verification failed: {e}"),
                ));
            }
        };
        Ok((
            build_usb_bundle_info_from_report(bundle_dir, rep),
            PathBuf::from(dev),
        ))
    })();
    let stats = stop_vip_and_log(Some(vip));
    if stats.illumination.desired_lvds_brightness.is_some() {
        hw.seed_illumination(stats.illumination);
    }
    res
}

fn infer_usb_mount_root(hw: &LinuxStage2Hardware, bundle_dir: &Path) -> PathBuf {
    if let Some((_, mnt)) = hw.active_usb_ro_mount() {
        return mnt.to_path_buf();
    }
    bundle_ro_mount_root(bundle_dir)
}

fn build_reexec_resume_plan(
    hw: &LinuxStage2Hardware,
    req: &SelfReexecRequest<'_>,
) -> Result<ReexecResumePlan, String> {
    let (dev, bundle_rel) = match req.source {
        ReexecResumeSource::Usb => {
            let Some(usb_dev) = req.usb_dev.and_then(|p| p.to_str()) else {
                return Err("USB self-reexec skipped: missing usb_dev block path".to_string());
            };
            let mount_root = infer_usb_mount_root(hw, &req.bundle.bundle_dir);
            let rel = compute_relative_bundle_subpath(&mount_root, &req.bundle.bundle_dir)?;
            (Some(usb_dev.to_string()), rel)
        }
        ReexecResumeSource::Staged => {
            let rel = compute_relative_bundle_subpath(&hw.paths.data_dir, &req.bundle.bundle_dir)?;
            (None, rel)
        }
    };
    Ok(ReexecResumePlan {
        source: req.source,
        dev,
        bundle_rel,
        action: req.action,
        scratch_dev: req
            .scratch_dev
            .and_then(|p| p.to_str())
            .map(ToString::to_string),
        // Always blank LVDS cleanly dark before `execve` so the new PID 1 opens `/dev/fb0`
        // dark (zero MAX9259 GMSL desync on FBIOBLANK POWERDOWN -> UNBLANK) and wakes LVDS
        // cleanly on 0% progress or `Screen::Error`.
        lvds_awake: false,
    })
}

fn rollback_after_execve_failure(
    hw: &mut LinuxStage2Hardware,
    req: &SelfReexecRequest<'_>,
    staged_path: &Path,
    resume_path: &Path,
    pre_log_path: &Path,
    sentinel: &Path,
    exec_err: String,
) -> SelfReexecError {
    let _ = fs::remove_file(staged_path);
    let _ = fs::remove_file(resume_path);
    let _ = fs::remove_file(pre_log_path);
    let _ = fs::remove_file(sentinel);
    let rec_vip = VipKeepaliveGuard::start().ok();
    hw.remount_stage2_partitions_best_effort(false);
    let usb_remount_err = if req.source == ReexecResumeSource::Usb {
        if let Some(usb_dev) = req.usb_dev.and_then(|p| p.to_str()) {
            mount_usb_dev_ro(hw, usb_dev).err()
        } else {
            Some("missing usb_dev for RO remount after execve failure".to_string())
        }
    } else {
        None
    };
    stop_vip_and_log(rec_vip);
    if let Some(remount_err) = usb_remount_err {
        SelfReexecError::Fatal {
            code: ERR_UPD_RESUME,
            detail: format!(
                "self-reexec failed ({exec_err}) and USB RO remount failed ({remount_err})"
            ),
        }
    } else {
        SelfReexecError::Skipped(exec_err)
    }
}

/// Event-driven self-reexec: when an already-verified USB bundle or `p4:/mzd-boot/staged-update/`
/// carries a `stage2-overlay.cpio.gz` whose `/mzd-boot` SHA-256 differs from `/proc/self/exe`,
/// hold VIP keepalive across overlay TOCTOU verify + staging, persist the RAM diag ring +
/// `/run/mzd-boot-resume.toml` to tmpfs, blank LVDS cleanly dark, unmount filesystems, stop VIP
/// keepalive right after a fresh heartbeat, and `execve` in place as PID 1.
pub(super) fn maybe_reexec_from_bundle(
    hw: &mut LinuxStage2Hardware,
    req: &SelfReexecRequest<'_>,
) -> Result<(), SelfReexecError> {
    let sentinel = Path::new(USB_REEXEC_SENTINEL_PATH);
    if is_usb_reexec_active(&hw.raw_args, sentinel) {
        return Ok(());
    }
    let Some(ref ts) = req.bundle.two_stage else {
        mzd_boot_menu::diag_log::log_stdout(&format!(
            "STAGE2_SELF_REEXEC_SKIP: source={} reason=bundle omits stage2_overlay",
            req.source.as_str()
        ));
        return Ok(());
    };
    let self_exe = if Path::new("/proc/self/exe").exists() {
        PathBuf::from("/proc/self/exe")
    } else {
        PathBuf::from("/mzd-boot")
    };
    let staged_bin = Path::new(USB_REEXEC_STAGED_BIN_PATH);

    let vip_guard = VipKeepaliveGuard::start()
        .map_err(|e| SelfReexecError::Skipped(format!("VIP keepalive start failed: {e}")))?;

    let decision = match stage_verified_overlay_mzd_boot_for_reexec(
        &req.bundle.bundle_dir,
        &ts.stage2_overlay_path,
        &ts.stage2_overlay_sha256,
        &self_exe,
        staged_bin,
        sentinel,
        &hw.raw_args,
    ) {
        Ok(d) => d,
        Err(e) => {
            stop_vip_and_log(Some(vip_guard));
            return Err(SelfReexecError::Skipped(e.to_string()));
        }
    };

    let (staged_path, old_sha256, new_sha256, size_bytes) = match decision {
        UsbReexecDecision::AlreadyReexeced => {
            stop_vip_and_log(Some(vip_guard));
            return Ok(());
        }
        UsbReexecDecision::UpToDate { sha256 } => {
            stop_vip_and_log(Some(vip_guard));
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_SELF_REEXEC_SKIP: source={} reason=up_to_date sha={sha256}",
                req.source.as_str()
            ));
            return Ok(());
        }
        UsbReexecDecision::NotApplicable { reason } => {
            stop_vip_and_log(Some(vip_guard));
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_SELF_REEXEC_SKIP: source={} reason={reason}",
                req.source.as_str()
            ));
            return Ok(());
        }
        UsbReexecDecision::ReadyToExec {
            staged_path,
            old_sha256,
            new_sha256,
            size_bytes,
        } => (staged_path, old_sha256, new_sha256, size_bytes),
    };

    let resume_plan = match build_reexec_resume_plan(hw, req) {
        Ok(p) => p,
        Err(e) => {
            let _ = fs::remove_file(&staged_path);
            stop_vip_and_log(Some(vip_guard));
            return Err(SelfReexecError::Skipped(e));
        }
    };

    mzd_boot_menu::diag_log::log_stdout(&format!(
        "STAGE2_SELF_REEXEC: source={} action={} old_sha={old_sha256} new_sha={new_sha256} bytes={size_bytes}",
        req.source.as_str(),
        req.action.as_str()
    ));

    let resume_path = Path::new(REEXEC_RESUME_PATH);
    let pre_log_path = Path::new(PRE_REEXEC_LOG_PATH);
    if let Err(e) = save_reexec_resume_atomic(resume_path, &resume_plan) {
        let _ = fs::remove_file(&staged_path);
        stop_vip_and_log(Some(vip_guard));
        return Err(SelfReexecError::Skipped(format!(
            "save reexec resume plan: {e}"
        )));
    }
    if let Err(e) = mzd_boot_menu::diag_log::save_ring_to_path(pre_log_path) {
        eprintln!("STAGE2_SELF_REEXEC_RING_WARN: {e}");
    }
    if let Err(e) = write_reexec_sentinel_atomic(sentinel, &new_sha256.to_string()) {
        let _ = fs::remove_file(&staged_path);
        let _ = fs::remove_file(resume_path);
        let _ = fs::remove_file(pre_log_path);
        stop_vip_and_log(Some(vip_guard));
        return Err(SelfReexecError::Skipped(format!(
            "write reexec sentinel: {e}"
        )));
    }

    // Blank LVDS cleanly dark before `execve` so the new PID 1 runs `Fb0Handle::open()` while
    // MAX9259 LVDS is dark (zero GMSL desync risk) and wakes cleanly on 0% progress / Error.
    if hw.lvds_awake || hw.fb0.is_some() {
        hw.blank_display_before_reboot();
        blank_lvds_display_best_effort();
    }

    // Unmount USB, p4, and p3 cleanly while VIP keepalive is still active, then stop VIP strictly
    // right before `execve_in_place` so `/dev/spidev1.0` closes right after a fresh heartbeat.
    hw.active_usb = None;
    umount_path(&hw.paths.data_dir.to_string_lossy());
    umount_path(&hw.paths.p3_dir.to_string_lossy());
    sync_all_filesystems();
    stop_vip_and_log(Some(vip_guard));

    let new_argv = build_usb_reexec_argv(&hw.raw_args);
    match execve_in_place(&staged_path, &new_argv) {
        Ok(()) => unreachable!("execve never returns Ok"),
        Err(err) => Err(rollback_after_execve_failure(
            hw,
            req,
            &staged_path,
            resume_path,
            pre_log_path,
            sentinel,
            err,
        )),
    }
}
