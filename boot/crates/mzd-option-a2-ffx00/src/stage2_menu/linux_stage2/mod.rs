// SPDX-License-Identifier: GPL-3.0-or-later
//! Live Stock `3.0.35` `/dev/fb0` Stage 2 hardware driver implementing [`Stage2HardwareOps`].

mod install;
mod reexec_staged;
mod restore;
mod update;

use super::storage_probe::read_prefix_512_nofollow;
use super::{
    BootControlStore, OsUpdateSource, SelfReexecError, SelfReexecRequest, Stage2ActionOutcome,
    Stage2HardwareOps, Stage2MenuRunResult, Stage2SessionConfig, StockCmdlineSource,
    build_stage2_boot_installed_args, build_stage2_boot_stock_args, build_stage2_try_usb_args,
    probe_cmu_storage_from_paths, sanitize_stock_cmdline_fallback,
};
use crate::WriteSafetyAuth;
use crate::fb_progress::Fb0ProgressPresenter;
use crate::pid1_helper::ReexecResumePlan;
use crate::pid1_helper::linux_sys::{
    MS_NOATIME, MS_RDONLY, VipKeepaliveGuard, blank_lvds_display_best_effort, mount_fs,
    stop_vip_and_log, sync_all_filesystems, sync_and_reboot_with_carrier, umount_path,
    wait_block_dev,
};
use crate::sha256::Digest;
use mzd_boot_layout::SECTOR_SIZE as LAYOUT_SECTOR_SIZE;
use mzd_boot_layout::classifier::CmuStorageState;
use mzd_boot_layout::os_meta::{OS_BOOT_DIR_REL_PATH, OS_DIR_REL_PATH, OsMeta};
use mzd_boot_layout::recovery::{
    RECOVERY_DIR_NAME, RECOVERY_JOURNAL_FILE, RecoveryStage, load_recovery_journal,
};
use mzd_boot_layout::two_stage_mbr::{
    STAGE2_STOCK_CMDLINE_REL, STAGE2_STOCK_INITRD_REL, STAGE2_STOCK_ZIMAGE_REL,
};
use mzd_boot_menu::fbdev::Fb0Display;
use mzd_boot_menu::hw_linux::{
    LVDS_BRIGHTNESS_WAKE_SAFE, MenuDisplayBackend, StandaloneMenuConfig, VipIlluminationState,
    block_disk_name_from_dev_path, is_removable_disk_absent_or_empty, run_standalone_menu_with_fb0,
};
use mzd_boot_menu::state::{InitialScreen, MenuAction, MenuState, UsbBundleInfo};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

pub(super) fn probe_emmc_total_sectors_linux(emmc_path: &Path) -> u64 {
    if let Some(name) = emmc_path.file_name().and_then(|n| n.to_str())
        && let Ok(raw) = fs::read_to_string(format!("/sys/block/{name}/size"))
        && let Ok(sectors) = raw.trim().parse::<u64>()
        && sectors > 0
    {
        return sectors;
    }
    crate::probe_block_device_size_bytes_ro(emmc_path)
        .ok()
        .map(|bytes| bytes / LAYOUT_SECTOR_SIZE)
        .unwrap_or(0)
}

/// Strictly read-only live Linux probe of `/dev/mmcblk0`, `/dev/mmcblk0boot1`, and
/// `/dev/ffx00` for upfront Guard #3 classification (zero mounts, zero writes).
pub fn probe_cmu_storage_linux(
    emmc_path: &Path,
    boot1_path: Option<&Path>,
    ffx00_path: &Path,
) -> CmuStorageState {
    let emmc_total_sectors = probe_emmc_total_sectors_linux(emmc_path);
    probe_cmu_storage_from_paths(
        emmc_path,
        emmc_total_sectors,
        boot1_path,
        ffx00_path,
        false,
        false,
    )
}

/// Runtime paths for live Stock `3.0.35` Stage 2 interactive menu execution.
#[derive(Debug, Clone)]
pub struct LinuxStage2Paths {
    pub ffx00_path: PathBuf,
    pub boot1_path: Option<PathBuf>,
    pub p1_dir: PathBuf,
    pub p3_dir: PathBuf,
    pub data_dir: PathBuf,
    pub carrier_bin: PathBuf,
    pub kexec_module: PathBuf,
    pub factory_sector0_fallback: Option<PathBuf>,
    pub expected_stock_sha256: Option<Digest>,
    pub auth: WriteSafetyAuth,
}

impl Default for LinuxStage2Paths {
    fn default() -> Self {
        let ffx00_path = PathBuf::from("/dev/ffx00");
        let confirmed_device_size = crate::probe_ffx00_size_bytes(&ffx00_path).ok();
        Self {
            ffx00_path,
            boot1_path: Some(PathBuf::from(crate::mzf1::DEFAULT_BOOT1_DEVICE)),
            p1_dir: PathBuf::from("/tmp/mnt/resources"),
            p3_dir: PathBuf::from("/tmp/mzd-p3"),
            data_dir: PathBuf::from("/tmp/mzd-data"),
            carrier_bin: PathBuf::from("/bin/mzd-carrier"),
            kexec_module: PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko"),
            factory_sector0_fallback: None,
            expected_stock_sha256: None,
            auth: WriteSafetyAuth {
                allow_regular_file: false,
                human_signoff_and_backup: true,
                confirmed_device_size,
            },
        }
    }
}

use reexec_staged::ActiveUsbMount;

/// Live Stock `3.0.35` `/dev/fb0` hardware driver implementing [`Stage2HardwareOps`].
/// Holds ONE continuous `Fb0Display` handle across Menu <-> Progress <-> Complete/Error,
/// and preserves any active RO USB mount across `TryUsb` / `execute_os_update` while cleanly
/// releasing it before single-stick RW `execute_first_time_install` (zero `-EBUSY`!).
pub struct LinuxStage2Hardware {
    pub(super) paths: LinuxStage2Paths,
    pub(super) cfg: Stage2SessionConfig,
    pub(super) fb0: Option<Fb0Display>,
    pub(super) lvds_awake: bool,
    pub(super) illumination: VipIlluminationState,
    pub(super) last_lvds_brightness: u16,
    active_usb: Option<ActiveUsbMount>,
    cached_storage_state: Option<CmuStorageState>,
    pub(super) raw_args: Vec<String>,
    pending_reexec_resume: Option<ReexecResumePlan>,
}

impl LinuxStage2Hardware {
    pub fn new(
        paths: LinuxStage2Paths,
        cfg: Stage2SessionConfig,
        initial_fb0: Option<Fb0Display>,
        lvds_awake: bool,
    ) -> Self {
        Self::new_with_reexec_state(paths, cfg, initial_fb0, lvds_awake, None, Vec::new(), None)
    }

    pub fn new_with_reexec_state(
        paths: LinuxStage2Paths,
        cfg: Stage2SessionConfig,
        initial_fb0: Option<Fb0Display>,
        lvds_awake: bool,
        initial_storage_state: Option<CmuStorageState>,
        raw_args: Vec<String>,
        pending_reexec_resume: Option<ReexecResumePlan>,
    ) -> Self {
        Self {
            paths,
            cfg,
            fb0: initial_fb0,
            lvds_awake,
            illumination: VipIlluminationState::default(),
            last_lvds_brightness: LVDS_BRIGHTNESS_WAKE_SAFE,
            active_usb: None,
            cached_storage_state: initial_storage_state,
            raw_args,
            pending_reexec_resume,
        }
    }

    pub(crate) fn seed_illumination(&mut self, state: VipIlluminationState) {
        self.illumination = state;
        if !self.lvds_awake {
            self.last_lvds_brightness = state.wake_brightness();
        }
    }

    pub(super) fn start_vip_for_action(&self) -> Result<VipKeepaliveGuard, String> {
        VipKeepaliveGuard::start_with_illumination(
            self.illumination,
            self.lvds_awake,
            self.last_lvds_brightness,
        )
    }

    pub(super) fn finish_vip_for_action(&mut self, guard: VipKeepaliveGuard) {
        let stats = guard.stop_and_join();
        self.illumination = stats.illumination;
        self.last_lvds_brightness = stats.last_lvds_brightness;
    }

    pub(super) fn active_usb_ro_mount(&self) -> Option<(&str, &Path)> {
        self.active_usb.as_ref().and_then(ActiveUsbMount::ro_mount)
    }

    pub fn carrier_bin_path(&self) -> &Path {
        &self.paths.carrier_bin
    }

    pub fn blank_display_before_reboot(&mut self) {
        if let Some(mut fb0) = self.fb0.take() {
            fb0.blank_black();
        }
        self.lvds_awake = false;
    }

    pub(super) fn remap_under_mount(
        path: &Path,
        old_mount_root: &Path,
        new_mount_root: &Path,
    ) -> PathBuf {
        if let Ok(rel) = path.strip_prefix(old_mount_root) {
            new_mount_root.join(rel)
        } else {
            path.to_path_buf()
        }
    }

    pub(super) fn ensure_fb0_presenter(&mut self) -> Fb0ProgressPresenter {
        let disp = self.fb0.take().unwrap_or_else(Fb0Display::open_best_effort);
        Fb0ProgressPresenter::from_display(disp)
    }

    pub(super) fn reclaim_fb0_presenter(&mut self, presenter: Fb0ProgressPresenter) {
        self.fb0 = Some(presenter.into_display());
    }

    pub(super) fn journal_writes_started(scratch_dir: &Path) -> bool {
        let jpath = scratch_dir
            .join(RECOVERY_DIR_NAME)
            .join(RECOVERY_JOURNAL_FILE);
        if !jpath.is_file() {
            return false;
        }
        load_recovery_journal(&jpath).is_ok_and(|j| {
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

    pub(super) fn mount_scratch_rw(dev: &str, mnt: &str) -> Result<(), String> {
        match mount_fs(dev, mnt, "vfat", MS_NOATIME, "") {
            Ok(()) => Ok(()),
            Err(vfat_err) => match mount_fs(dev, mnt, "ext4", MS_NOATIME, "") {
                Ok(()) => Ok(()),
                Err(ext4_err) => Err(format!(
                    "failed to mount scratch device {dev} RW (vfat: {vfat_err}; ext4: {ext4_err})"
                )),
            },
        }
    }

    pub(super) fn remount_stage2_partitions_best_effort(&self, data_ro: bool) {
        let p3_str = self.paths.p3_dir.to_string_lossy().to_string();
        let data_str = self.paths.data_dir.to_string_lossy().to_string();
        let data_flags = if data_ro {
            MS_RDONLY | MS_NOATIME
        } else {
            MS_NOATIME
        };
        // Materialize newly partitioned `/dev/mmcblk0p{3,4}` nodes via sysfs on Stock 3.0.35
        // (`CONFIG_DEVTMPFS=n`) instead of bare `Path::exists()`.
        let has_p4 = wait_block_dev(
            Path::new("/dev/mmcblk0p4"),
            "/sys/block/mmcblk0/mmcblk0p4/dev",
            10,
            Duration::from_millis(20),
        );
        let has_p3 = wait_block_dev(
            Path::new("/dev/mmcblk0p3"),
            "/sys/block/mmcblk0/mmcblk0p3/dev",
            10,
            Duration::from_millis(20),
        );
        if has_p4 && let Err(e) = mount_fs("/dev/mmcblk0p4", &data_str, "ext4", data_flags, "") {
            eprintln!("STAGE2_REMOUNT_WARN: /dev/mmcblk0p4 -> {data_str}: {e}");
        }
        if has_p3
            && let Err(e) = mount_fs(
                "/dev/mmcblk0p3",
                &p3_str,
                "ext4",
                MS_RDONLY | MS_NOATIME,
                "",
            )
        {
            eprintln!("STAGE2_REMOUNT_WARN: /dev/mmcblk0p3 -> {p3_str}: {e}");
        }
    }

    fn run_carrier(
        &mut self,
        args: &[String],
        require_kexec_module: bool,
        ctx: &str,
    ) -> Result<(), String> {
        let bin_ok = fs::symlink_metadata(&self.paths.carrier_bin)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
            .unwrap_or(false);
        if !bin_ok {
            return Err(format!(
                "{ctx}: non-symlink mzd-carrier binary missing at {}",
                self.paths.carrier_bin.display()
            ));
        }
        if require_kexec_module {
            let kmod_ok = fs::symlink_metadata(&self.paths.kexec_module)
                .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                .unwrap_or(false);
            if !kmod_ok {
                return Err(format!(
                    "{ctx}: non-symlink oc_kexec_jump.ko missing at {}",
                    self.paths.kexec_module.display()
                ));
            }
        }
        // Blank immediately if LVDS/fb0 is still awake (zero 150 ms transient transition hold!):
        // clear `/dev/fb0` black + powerdown + PWM=0 + LVDS Sleep Mode 6 + LVDS Powerdown LOW
        // before flushing `mzd-boot.log` and invoking kexec.
        if self.lvds_awake || self.fb0.is_some() {
            self.blank_display_before_reboot();
            blank_lvds_display_best_effort();
        }
        mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_CARRIER_EXEC: ctx={ctx}"));
        let flush_vip = VipKeepaliveGuard::start().ok();
        let existing_ro = self.active_usb_ro_mount();
        mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(existing_ro);
        sync_all_filesystems();
        let _ = stop_vip_and_log(flush_vip);
        let out = Command::new(&self.paths.carrier_bin)
            .args(args)
            .output()
            .map_err(|e| format!("{ctx}: exec {}: {e}", self.paths.carrier_bin.display()))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            return Err(format!(
                "{ctx}: mzd-carrier exited {}: {} {}",
                out.status,
                stdout.trim(),
                stderr.trim()
            ));
        }
        Ok(())
    }

    pub(super) fn read_emmc_mbr_prefix() -> Option<[u8; 512]> {
        read_prefix_512_nofollow(Path::new("/dev/mmcblk0"))
    }
}

impl Stage2HardwareOps for LinuxStage2Hardware {
    fn classify_storage(&mut self) -> CmuStorageState {
        if let Some(ref cached) = self.cached_storage_state {
            return cached.clone();
        }
        let st = probe_cmu_storage_linux(
            Path::new("/dev/mmcblk0"),
            self.paths.boot1_path.as_deref(),
            &self.paths.ffx00_path,
        );
        self.cached_storage_state = Some(st.clone());
        st
    }

    fn run_menu_step(
        &mut self,
        state: &mut MenuState,
        initial_screen: InitialScreen,
        skip_initial_screen_override: bool,
        watch_removed_dev: Option<&Path>,
        store: &mut dyn BootControlStore,
    ) -> Result<Stage2MenuRunResult, String> {
        // Release any prior step's RO USB mount before scanning fresh hotplug devices.
        self.active_usb = None;
        let menu_cfg = StandaloneMenuConfig {
            drm_device: None,
            probe_ms: 0,
            skip_hw_probe: false,
            initial_screen,
            usb_settle_ms: self.cfg.usb_settle_ms,
            stock_toob_fallback_dst: self.cfg.stock_toob_fallback_dst.clone(),
            bench_stdin: self.cfg.bench_stdin,
            watch_removed_dev: watch_removed_dev.map(Path::to_path_buf),
            skip_initial_screen_override,
            display_backend: MenuDisplayBackend::Fb0,
            lvds_already_awake: self.lvds_awake,
            initial_illumination: self.illumination,
            initial_lvds_brightness: self.lvds_awake.then_some(self.last_lvds_brightness),
        };
        let existing_fb0 = self.fb0.take();
        let mut outcome = run_standalone_menu_with_fb0(state, &menu_cfg, existing_fb0, |c| {
            store.save_default_os(c)
        })?;
        self.fb0 = outcome.take_fb0_display();
        // Track whether `run_standalone_menu_with_fb0` already blanked `/dev/fb0` + LVDS dark
        // (instant blank on all exit/boot/restart actions) vs kept it awake for progress UI.
        self.lvds_awake = !outcome.lvds_blanked;
        self.illumination = outcome.illumination;
        self.last_lvds_brightness = outcome.last_lvds_brightness;
        let res = Stage2MenuRunResult {
            action: outcome.action.clone(),
            usb_dev: outcome.usb_dev.clone(),
            scratch_dev: outcome.scratch_dev.clone(),
            recovered_stock_toob: outcome.recovered_stock_toob.clone(),
            last_battery_mv: outcome.last_battery_mv,
        };
        // Keep RO USB mount alive across TryUsb / InstallUsb until consumed or dropped.
        if matches!(
            res.action,
            MenuAction::TryUsb(_) | MenuAction::InstallUsb(_)
        ) {
            self.active_usb = Some(ActiveUsbMount::FromMenu(Box::new(outcome)));
        }
        Ok(res)
    }

    fn execute_first_time_install(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        scratch_dev: Option<&Path>,
        recovered_stock_toob: Option<&Path>,
    ) -> Stage2ActionOutcome {
        install::execute_first_time_install(
            self,
            bundle,
            usb_dev,
            scratch_dev,
            recovered_stock_toob,
        )
    }

    fn execute_os_update(
        &mut self,
        bundle: &UsbBundleInfo,
        usb_dev: Option<&Path>,
        source: OsUpdateSource,
        store: &mut dyn BootControlStore,
    ) -> Stage2ActionOutcome {
        update::execute_os_update(self, bundle, usb_dev, source, store)
    }

    fn execute_restore_factory(
        &mut self,
        os_name: &str,
        scratch_dev: Option<&Path>,
    ) -> Stage2ActionOutcome {
        restore::execute_restore_factory(self, os_name, scratch_dev)
    }

    fn boot_installed_os(
        &mut self,
        _meta: &OsMeta,
        store: &mut dyn BootControlStore,
    ) -> Result<(), String> {
        // Two-Stage #38 Stage 1 cold-boot handoff: when valid MZB1 v2 exists and the canonical
        // single-slot boot directory (`p4:/mzd-boot/os/boot/`) has zImage + board.dtb, arm
        // MZB1 BootCustomOnce (with boot_attempts = 0 so Recovery Retry works cleanly) and
        // cold-reboot into Stage 1!
        let stage1_boot_dir = self.paths.data_dir.join(OS_BOOT_DIR_REL_PATH);
        let has_stage1_os_boot =
            stage1_boot_dir.join("zImage").is_file() && stage1_boot_dir.join("board.dtb").is_file();
        if store.has_valid_mzb1() && has_stage1_os_boot && store.prepare_stage1_boot_custom()? {
            return self.reboot_system();
        }

        let os_dir = self.paths.data_dir.join(OS_DIR_REL_PATH);
        let boot_dir = if os_dir.join("cmu-boot.toml").is_file() {
            os_dir
        } else {
            stage1_boot_dir
        };
        if !boot_dir.join("cmu-boot.toml").is_file() {
            return Err(format!(
                "installed OS missing boot payload under {}",
                boot_dir.display()
            ));
        }
        let args = build_stage2_boot_installed_args(&boot_dir, None);
        self.run_carrier(&args, false, "stage2-boot-installed")
    }

    fn boot_stock_mazda_connect(&mut self, store: &mut dyn BootControlStore) -> Result<(), String> {
        // When Stage 1 MZB1 is active, prefer clean 150 ms Stage 1 cold-boot into Stock!
        if store.prepare_stage1_boot_stock()? {
            return self.reboot_system();
        }

        let zimg = self.paths.p3_dir.join(STAGE2_STOCK_ZIMAGE_REL);
        let initrd = self.paths.p3_dir.join(STAGE2_STOCK_INITRD_REL);
        if !zimg.is_file() || !initrd.is_file() {
            // On a Bone-Stock car (first-time ConfirmInstall Cancel before any partitions exist),
            // `/dev/ffx00` still holds untouched factory Stock Mazda Connect -> clean reboot!
            // Check live kernel sysfs (not `/dev/` tmpfs, which can hold stale nodes under
            // Stock 3.0.35 `CONFIG_DEVTMPFS=n`).
            if !Path::new("/sys/block/mmcblk0/mmcblk0p3/dev").exists()
                && !Path::new("/sys/block/mmcblk0/mmcblk0p4/dev").exists()
            {
                return self.reboot_system();
            }
            return Err(format!(
                "Stage 2 factory Stock images missing ({}, {})",
                zimg.display(),
                initrd.display()
            ));
        }
        let cmdline_file = self.paths.p3_dir.join(STAGE2_STOCK_CMDLINE_REL);
        let cmdline_file_ok = fs::symlink_metadata(&cmdline_file)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_file() && m.len() > 0)
            .unwrap_or(false);
        let args = if cmdline_file_ok {
            build_stage2_boot_stock_args(
                &zimg,
                &initrd,
                &self.paths.kexec_module,
                StockCmdlineSource::File(&cmdline_file),
            )
        } else {
            let raw = fs::read_to_string("/proc/cmdline").map_err(|e| {
                format!(
                    "Stage 2 factory Stock cmdline missing at {} and failed to read /proc/cmdline: {e}",
                    cmdline_file.display()
                )
            })?;
            let sanitized = sanitize_stock_cmdline_fallback(&raw).ok_or_else(|| {
                format!(
                    "Stage 2 factory Stock cmdline missing at {} and sanitized /proc/cmdline is empty",
                    cmdline_file.display()
                )
            })?;
            build_stage2_boot_stock_args(
                &zimg,
                &initrd,
                &self.paths.kexec_module,
                StockCmdlineSource::Inline(&sanitized),
            )
        };
        self.run_carrier(&args, true, "stage2-boot-stock")
    }

    fn try_usb_bundle(
        &mut self,
        bundle: &UsbBundleInfo,
        _usb_dev: Option<&Path>,
    ) -> Result<(), String> {
        let args = build_stage2_try_usb_args(&bundle.bundle_dir, None);
        self.run_carrier(&args, false, "stage2-try-usb")
    }

    fn is_media_removed(&self, dev: &Path) -> bool {
        block_disk_name_from_dev_path(dev)
            .map(|disk| is_removable_disk_absent_or_empty(&disk))
            .unwrap_or(true)
    }

    fn reboot_system(&mut self) -> Result<(), String> {
        // Blank immediately if LVDS/fb0 is still awake (on `Restart` / `BootStock`,
        // `hw_linux.rs` already blanked dark immediately before returning!).
        if self.lvds_awake || self.fb0.is_some() {
            self.blank_display_before_reboot();
            blank_lvds_display_best_effort();
        }
        mzd_boot_menu::diag_log::log_stdout(
            "STAGE2_REBOOT: unmounting filesystems and flushing diag log",
        );
        let reboot_vip = VipKeepaliveGuard::start().ok();
        self.active_usb = None;
        umount_path(&self.paths.data_dir.to_string_lossy());
        umount_path(&self.paths.p3_dir.to_string_lossy());
        mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(None);
        sync_all_filesystems();
        let _ = stop_vip_and_log(reboot_vip);
        sync_and_reboot_with_carrier(Some(&self.paths.carrier_bin));
    }

    fn on_stage2_error(&mut self, code: &'static str, detail: &str, store: &dyn BootControlStore) {
        reexec_staged::on_stage2_error(self, code, detail, store);
    }

    fn take_reexec_resume(&mut self) -> Option<ReexecResumePlan> {
        self.pending_reexec_resume.take()
    }

    fn maybe_reexec_from_bundle(
        &mut self,
        req: &SelfReexecRequest<'_>,
    ) -> Result<(), SelfReexecError> {
        reexec_staged::maybe_reexec_from_bundle(self, req)
    }

    fn prepare_staged_update_bundle(&mut self) -> Result<UsbBundleInfo, (&'static str, String)> {
        reexec_staged::prepare_staged_update_bundle(self)
    }

    fn prepare_resumed_usb_bundle(
        &mut self,
        plan: &ReexecResumePlan,
    ) -> Result<(UsbBundleInfo, PathBuf), (&'static str, String)> {
        reexec_staged::prepare_resumed_usb_bundle(self, plan)
    }
}
