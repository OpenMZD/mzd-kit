// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux PID-1 Stage 2 in-place `execve` helpers and interactive Stage 2 menu launcher.

use super::display_wait::{blank_lvds_display_best_effort, is_bench_cmdline, stop_vip_and_log};
use super::{
    MS_NOATIME, MS_RDONLY, VipKeepaliveGuard, execve, mount_fs, sync_all_filesystems,
    sync_and_reboot_with_carrier, umount_path, wait_block_dev,
};
use crate::fb_progress::Fb0ProgressPresenter;
use crate::mzf1::DEFAULT_BOOT1_DEVICE;
use crate::pid1_helper::ReexecResumePlan;
use crate::sha256::Digest;
use crate::stage2_menu::Stage2InitialScreen;
use std::ffi::{CString, c_char};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Atomically persist the one-shot Stage 2 re-exec loop-guard sentinel (`O_NOFOLLOW | O_CLOEXEC`).
pub(crate) fn write_reexec_sentinel_atomic(
    sentinel_path: &Path,
    new_sha: &str,
) -> Result<(), String> {
    if let Some(parent) = sentinel_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    if let Ok(m) = std::fs::symlink_metadata(sentinel_path)
        && (m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(format!(
            "refusing symlink or directory sentinel {}",
            sentinel_path.display()
        ));
    }
    let mut f = OpenOptions::new()
        .create(true)
        .truncate(true)
        .write(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(sentinel_path)
        .map_err(|e| format!("create sentinel {}: {e}", sentinel_path.display()))?;
    f.write_all(format!("{new_sha}\n").as_bytes())
        .and_then(|()| f.flush())
        .map_err(|e| format!("write sentinel {}: {e}", sentinel_path.display()))
}

/// Replace PID 1 in place via `execve(2)` preserving the current process environment.
pub(crate) fn execve_in_place(exe_path: &Path, args: &[String]) -> Result<(), String> {
    let c_path = CString::new(exe_path.to_string_lossy().as_bytes())
        .map_err(|_| format!("invalid execve path {}", exe_path.display()))?;
    let c_args: Vec<CString> = args
        .iter()
        .map(|a| CString::new(a.as_bytes()).map_err(|_| format!("invalid argv `{a}`")))
        .collect::<Result<_, _>>()?;
    let mut argv_ptrs: Vec<*const c_char> = c_args.iter().map(|s| s.as_ptr()).collect();
    argv_ptrs.push(std::ptr::null());

    let c_envs: Vec<CString> = std::env::vars()
        .filter_map(|(k, v)| CString::new(format!("{k}={v}")).ok())
        .collect();
    let mut envp_ptrs: Vec<*const c_char> = c_envs.iter().map(|s| s.as_ptr()).collect();
    envp_ptrs.push(std::ptr::null());

    // SAFETY: `c_path`, `c_args`, `c_envs`, and both NULL-terminated pointer arrays live
    // across `execve`. On success the process image is replaced and this never returns.
    let _rc = unsafe { execve(c_path.as_ptr(), argv_ptrs.as_ptr(), envp_ptrs.as_ptr()) };
    Err(format!(
        "execve({}) failed: {}",
        exe_path.display(),
        std::io::Error::last_os_error()
    ))
}

/// Parameters for launching the interactive Stage 2 `/dev/fb0` menu session as PID 1.
pub(in crate::pid1_helper) struct Stage2MenuLaunch {
    pub(in crate::pid1_helper) initial_screen: Stage2InitialScreen,
    pub(in crate::pid1_helper) factory_sector0_path: Option<PathBuf>,
    pub(in crate::pid1_helper) boot1_path: Option<PathBuf>,
    pub(in crate::pid1_helper) expected_stock_sha256: Option<Digest>,
    pub(in crate::pid1_helper) carrier_bin_path: Option<PathBuf>,
    pub(in crate::pid1_helper) kexec_module_path: Option<PathBuf>,
    pub(in crate::pid1_helper) bench_stdin: bool,
    pub(in crate::pid1_helper) cancel_exits_to_stock: bool,
    pub(in crate::pid1_helper) raw_args: Vec<String>,
    pub(in crate::pid1_helper) lvds_awake: bool,
    pub(in crate::pid1_helper) resume_plan: Option<ReexecResumePlan>,
    pub(in crate::pid1_helper) detected_region: Option<mzd_boot_layout::RegionProfile>,
}

struct Stage2MmcPresence {
    has_p3: bool,
    has_p4: bool,
    has_boot1: bool,
}

fn wait_stage2_mmc_nodes() -> Stage2MmcPresence {
    let _ = wait_block_dev(
        Path::new("/dev/mmcblk0"),
        "/sys/block/mmcblk0/dev",
        50,
        Duration::from_millis(100),
    );
    if !wait_block_dev(
        Path::new("/dev/mmcblk0p1"),
        "/sys/block/mmcblk0/mmcblk0p1/dev",
        20,
        Duration::from_millis(50),
    ) {
        mzd_boot_menu::diag_log::log_stderr(
            "STAGE2_MMC_P1_WARN: /dev/mmcblk0p1 did not appear via sysfs",
        );
    }
    let has_p4 = wait_block_dev(
        Path::new("/dev/mmcblk0p4"),
        "/sys/block/mmcblk0/mmcblk0p4/dev",
        10,
        Duration::from_millis(50),
    );
    let has_p3 = wait_block_dev(
        Path::new("/dev/mmcblk0p3"),
        "/sys/block/mmcblk0/mmcblk0p3/dev",
        10,
        Duration::from_millis(50),
    );
    let has_boot1 = wait_block_dev(
        Path::new(DEFAULT_BOOT1_DEVICE),
        "/sys/block/mmcblk0boot1/dev",
        10,
        Duration::from_millis(50),
    );
    Stage2MmcPresence {
        has_p3,
        has_p4,
        has_boot1,
    }
}

fn mount_stage2_initial_partitions(mmc: &Stage2MmcPresence, p3_dir: &Path, data_dir: &Path) {
    let Some(data_dev) = crate::stage2_menu::select_stage2_os_data_dev(mmc.has_p4) else {
        return;
    };
    let data_str = data_dir.to_string_lossy().to_string();
    if let Err(e) = mount_fs(data_dev, &data_str, "ext4", MS_NOATIME, "") {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_MOUNT_DATA_WARN: mount {data_dev} -> {data_str}: {e}"
        ));
    } else {
        match crate::path_a::recover_interrupted_os_swap(data_dir) {
            Ok(crate::path_a::OsSwapRecovery::NoOp) => {}
            Ok(rec) => {
                mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_OS_SWAP_RECOVERED: {rec:?}"));
                sync_all_filesystems();
            }
            Err(e) => {
                mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_OS_SWAP_RECOVER_WARN: {e}"))
            }
        }
    }
    if mmc.has_p3 {
        let p3_str = p3_dir.to_string_lossy().to_string();
        if let Err(e) = mount_fs(
            "/dev/mmcblk0p3",
            &p3_str,
            "ext4",
            MS_RDONLY | MS_NOATIME,
            "",
        ) {
            mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_MOUNT_P3_RO_WARN: {e}"));
        }
    }
}

pub(in crate::pid1_helper) fn run_pid1_stage2_menu(
    fb_prog: Fb0ProgressPresenter,
    vip_guard: Option<VipKeepaliveGuard>,
    launch: Stage2MenuLaunch,
) -> ! {
    use crate::stage2_menu::linux_stage2::{LinuxStage2Hardware, LinuxStage2Paths};
    use crate::stage2_menu::{
        Mzb1BootControlStore, Stage2SessionConfig, cmdline_indicates_stage1_recovery,
        run_stage2_session,
    };

    let mmc = wait_stage2_mmc_nodes();
    let p3_dir = PathBuf::from("/tmp/mzd-p3");
    let data_dir = PathBuf::from("/tmp/mzd-data");
    let _ = std::fs::create_dir_all(&p3_dir);
    let _ = std::fs::create_dir_all(&data_dir);

    let effective_boot1 = launch
        .boot1_path
        .or_else(|| mmc.has_boot1.then(|| PathBuf::from(DEFAULT_BOOT1_DEVICE)));

    // Guard #3: Classify internal CMU storage strictly read-only (while VIP keepalive is still
    // running!) BEFORE mounting p3/p4 so an unsupported layout NEVER triggers an ext4 mount or
    // journal replay!
    let initial_storage_state = crate::stage2_menu::linux_stage2::probe_cmu_storage_linux(
        Path::new("/dev/mmcblk0"),
        effective_boot1.as_deref(),
        Path::new("/dev/ffx00"),
    );
    let storage_unsupported = matches!(
        initial_storage_state,
        mzd_boot_layout::classifier::CmuStorageState::UnsupportedStorage(_)
    );
    if !storage_unsupported {
        mount_stage2_initial_partitions(&mmc, &p3_dir, &data_dir);
    }

    // Reuse Stock region captured during module bring-up (avoiding a redundant `/dev/ffx01p1`
    // mount on cold entry); mount RO standalone ONLY on self-reexec while VIP keepalive is active.
    let detected_region = launch
        .detected_region
        .unwrap_or_else(super::read_stock_region_profile_ro);
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "STAGE2_STOCK_REGION: region={} min_p1_mib={} est_mins={}",
        detected_region.as_str(),
        detected_region.min_p1_mib(),
        detected_region.estimated_first_install_minutes()
    ));

    // Release initial bring-up VipKeepaliveGuard cleanly BEFORE handing `/dev/spidev1.0`
    // to the interactive Stage 2 `/dev/fb0` menu loop (so there is zero SPI contention!),
    // preserving any VIP `0x00E0`/`0x0118` illumination state observed during early bring-up.
    let initial_vip_stats = stop_vip_and_log(vip_guard);

    let mut paths = LinuxStage2Paths {
        p3_dir,
        data_dir: data_dir.clone(),
        boot1_path: effective_boot1.clone(),
        factory_sector0_fallback: launch.factory_sector0_path,
        expected_stock_sha256: launch.expected_stock_sha256,
        ..LinuxStage2Paths::default()
    };
    if let Some(cb) = launch.carrier_bin_path {
        paths.carrier_bin = cb;
    }
    if let Some(km) = launch.kexec_module_path {
        paths.kexec_module = km;
    }

    let effective_initial = if launch.initial_screen == Stage2InitialScreen::Menu
        && std::fs::read_to_string("/proc/cmdline")
            .is_ok_and(|c| cmdline_indicates_stage1_recovery(&c))
    {
        Stage2InitialScreen::Recovery
    } else {
        launch.initial_screen
    };

    let cfg = Stage2SessionConfig {
        initial_screen: effective_initial,
        bench_stdin: launch.bench_stdin || is_bench_cmdline(),
        cancel_exits_to_stock: launch.cancel_exits_to_stock,
        detected_region,
        ..Stage2SessionConfig::default()
    };

    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        effective_boot1,
        Some(paths.ffx00_path.clone()),
        false,
        true,
    );
    let mut hw = LinuxStage2Hardware::new_with_reexec_state(
        paths,
        cfg.clone(),
        Some(fb_prog.into_display()),
        launch.lvds_awake,
        Some(initial_storage_state),
        launch.raw_args,
        launch.resume_plan,
    );
    hw.seed_illumination(initial_vip_stats.illumination);
    match run_stage2_session(&cfg, &mut store, &mut hw) {
        Ok(reason) => {
            mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_MENU_EXIT: {reason:?}"));
        }
        Err(e) => mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_MENU_FAIL: {e}")),
    }

    let final_carrier = hw.carrier_bin_path().to_path_buf();
    hw.blank_display_before_reboot();
    blank_lvds_display_best_effort();
    let exit_vip = VipKeepaliveGuard::start().ok();
    umount_path("/tmp/mzd-p3");
    umount_path("/tmp/mzd-data");
    mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(None);
    if let Err(e) = crate::mzf1::restore_emmc_user_area_if_linux(true) {
        eprintln!("STAGE2_EXIT_EMMC_USER_AREA_WARN: {e}");
    }
    let _ = stop_vip_and_log(exit_vip);
    sync_and_reboot_with_carrier(Some(&final_carrier));
}
