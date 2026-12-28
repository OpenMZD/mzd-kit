// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux PID-1 Stage 2 USB self-upgrade (`execve`) probe and interactive Stage 2 menu launcher.

use super::display_wait::{blank_lvds_display_best_effort, is_bench_cmdline, stop_vip_and_log};
use super::scratch_ops::{
    authorize_usb_devices_best_effort, ensure_sd_block_node, list_pid1_removable_candidates,
};
use super::{
    MS_NOATIME, MS_NODEV, MS_NOEXEC, MS_NOSUID, MS_RDONLY, VipKeepaliveGuard, execve, mount_fs,
    sync_all_filesystems, sync_and_reboot_with_carrier, umount_path, wait_block_dev,
};
use crate::fb_progress::Fb0ProgressPresenter;
use crate::mzf1::DEFAULT_BOOT1_DEVICE;
use crate::pid1_helper::{
    USB_REEXEC_SENTINEL_PATH, USB_REEXEC_STAGED_BIN_PATH, UsbReexecDecision, build_usb_reexec_argv,
    stage_verified_usb_mzd_boot_for_reexec,
};
use crate::sha256::Digest;
use crate::stage2_menu::Stage2InitialScreen;
use std::ffi::{CString, c_char};
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

struct TempUsbReexecMountGuard {
    mount_dir: PathBuf,
}

impl TempUsbReexecMountGuard {
    fn dir(&self) -> &Path {
        &self.mount_dir
    }
}

impl Drop for TempUsbReexecMountGuard {
    fn drop(&mut self) {
        umount_path(&self.mount_dir.to_string_lossy());
    }
}

fn count_usb_mass_storage_interfaces() -> usize {
    let Ok(rd) = std::fs::read_dir("/sys/bus/usb/devices") else {
        return 0;
    };
    let mut count = 0usize;
    for entry in rd.flatten() {
        let cls_path = entry.path().join("bInterfaceClass");
        if std::fs::read_to_string(&cls_path)
            .map(|s| s.trim().eq_ignore_ascii_case("08"))
            .unwrap_or(false)
        {
            count += 1;
        }
    }
    count
}

fn count_sysfs_sd_disks() -> (usize, bool) {
    let Ok(rd) = std::fs::read_dir("/sys/block") else {
        return (0, false);
    };
    let mut disks = 0usize;
    let mut unpartitioned_nonempty = false;
    for entry in rd.flatten() {
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        if !name.starts_with("sd") || name.len() > 4 {
            continue;
        }
        disks += 1;
        let sz = std::fs::read_to_string(format!("/sys/block/{name}/size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if sz > 0 {
            let has_part =
                (1..=4u8).any(|p| Path::new(&format!("/sys/block/{name}/{name}{p}/dev")).exists());
            if !has_part {
                unpartitioned_nonempty = true;
            }
        }
    }
    (disks, unpartitioned_nonempty)
}

fn list_nonempty_pid1_removable_candidates() -> Vec<String> {
    let mut out = Vec::new();
    for dev in list_pid1_removable_candidates(None) {
        let Some(name) = dev.strip_prefix("/dev/") else {
            continue;
        };
        let disk: String = name.chars().take_while(|c| !c.is_ascii_digit()).collect();
        let sz = std::fs::read_to_string(format!("/sys/block/{disk}/size"))
            .ok()
            .and_then(|s| s.trim().parse::<u64>().ok())
            .unwrap_or(0);
        if sz == 0 {
            continue;
        }
        out.push(dev);
    }
    out
}

fn write_reexec_sentinel_atomic(sentinel_path: &Path, new_sha: &str) -> Result<(), String> {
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

fn execve_in_place(exe_path: &Path, args: &[String]) -> Result<(), String> {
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

enum UsbReexecProbeOutcome {
    Continue,
    Stop,
    ReadyToExec {
        staged_path: PathBuf,
        new_sha256: Digest,
    },
}

fn mount_usb_reexec_candidate_ro(dev: &str, mount_dir: &Path) -> Option<TempUsbReexecMountGuard> {
    if !ensure_sd_block_node(dev) {
        return None;
    }
    let mnt_str = mount_dir.to_string_lossy().to_string();
    for fstype in ["vfat", "ext4"] {
        if mount_fs(
            dev,
            &mnt_str,
            fstype,
            MS_RDONLY | MS_NOSUID | MS_NODEV | MS_NOEXEC,
            "",
        )
        .is_ok()
        {
            return Some(TempUsbReexecMountGuard {
                mount_dir: mount_dir.to_path_buf(),
            });
        }
    }
    None
}

fn probe_usb_reexec_candidate(
    dev: &str,
    mount_dir: &Path,
    self_exe: &Path,
    raw_args: &[String],
) -> UsbReexecProbeOutcome {
    let Some(mnt_guard) = mount_usb_reexec_candidate_ro(dev, mount_dir) else {
        return UsbReexecProbeOutcome::Continue;
    };
    let bundle_dir = if mnt_guard.dir().join("cmu-boot.toml").is_file() {
        Some(mnt_guard.dir().to_path_buf())
    } else if mnt_guard.dir().join("boot/cmu-boot.toml").is_file() {
        Some(mnt_guard.dir().join("boot"))
    } else {
        None
    };
    let Some(bundle_dir) = bundle_dir else {
        return UsbReexecProbeOutcome::Continue;
    };

    match stage_verified_usb_mzd_boot_for_reexec(
        &bundle_dir,
        self_exe,
        Path::new(USB_REEXEC_STAGED_BIN_PATH),
        Path::new(USB_REEXEC_SENTINEL_PATH),
        raw_args,
    ) {
        Ok(UsbReexecDecision::AlreadyReexeced) => UsbReexecProbeOutcome::Stop,
        Ok(UsbReexecDecision::UpToDate { sha256 }) => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_USB_REEXEC_SKIP: dev={dev} reason=up_to_date sha={sha256}"
            ));
            UsbReexecProbeOutcome::Stop
        }
        Ok(UsbReexecDecision::NotApplicable { reason }) => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_USB_REEXEC_SKIP: dev={dev} reason={reason}"
            ));
            UsbReexecProbeOutcome::Continue
        }
        Err(e) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_USB_REEXEC_SKIP: dev={dev} err={e}"
            ));
            let _ = std::fs::remove_file(USB_REEXEC_STAGED_BIN_PATH);
            UsbReexecProbeOutcome::Continue
        }
        Ok(UsbReexecDecision::ReadyToExec {
            staged_path,
            old_sha256,
            new_sha256,
            size_bytes,
        }) => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "STAGE2_USB_REEXEC: dev={dev} old_sha={old_sha256} new_sha={new_sha256} bytes={size_bytes}"
            ));
            // Flush pre-reexec diagnostics while the verified USB partition is mounted
            // RO (zero writes unless `MZD_DRIVE_DIAG` regular marker is present!).
            mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(Some((
                dev,
                mnt_guard.dir(),
            )));
            UsbReexecProbeOutcome::ReadyToExec {
                staged_path,
                new_sha256,
            }
        }
    }
}

fn perform_usb_reexec(
    fb_prog: Fb0ProgressPresenter,
    vip_guard: Option<VipKeepaliveGuard>,
    staged_path: &Path,
    new_sha256: Digest,
    raw_args: &[String],
) -> (Fb0ProgressPresenter, Option<VipKeepaliveGuard>) {
    if let Err(e) =
        write_reexec_sentinel_atomic(Path::new(USB_REEXEC_SENTINEL_PATH), &new_sha256.to_string())
    {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_USB_REEXEC_FAIL: {e}; falling back to p3 /mzd-boot"
        ));
        let _ = std::fs::remove_file(staged_path);
        return (fb_prog, vip_guard);
    }

    // Release `/dev/spidev1.0` and `/dev/fb0` cleanly before replacing PID 1
    // (the new binary re-opens VIP within < 200 ms, well inside 7 s WDT).
    stop_vip_and_log(vip_guard);
    drop(fb_prog);

    let new_argv = build_usb_reexec_argv(raw_args);
    match execve_in_place(staged_path, &new_argv) {
        Ok(()) => unreachable!("execve never returns Ok"),
        Err(err) => {
            mzd_boot_menu::diag_log::log_stderr(&format!(
                "STAGE2_USB_REEXEC_FAIL: {err}; falling back to p3 /mzd-boot"
            ));
            let _ = std::fs::remove_file(staged_path);
            let recovered_fb = Fb0ProgressPresenter::open_best_effort();
            let recovered_vip = VipKeepaliveGuard::start().ok();
            (recovered_fb, recovered_vip)
        }
    }
}

/// Wave 20D Pillar 1: Probe removable USB partitions strictly read-only while `VipKeepaliveGuard`
/// is active (before mounting `p3`/`p4`, consuming `next-action`, or painting any Stage 2 UI).
/// If a fully SHA-256-verified USB bundle carries a newer/different static ARM32 `/mzd-boot`
/// inside `stage2-overlay.cpio[.gz]`, stage it to `/tmp/mzd-boot-usb-exec` (`0700`), flush
/// `mzd-boot.log`, stop VIP cleanly, write `/run/mzd-boot-reexeced`, and `execve` in-place as
/// PID 1! Any absence, mismatch, or failure falls back seamlessly to `p3`'s proven `/mzd-boot`.
pub(in crate::pid1_helper) fn try_usb_reexec_before_stage2_menu(
    fb_prog: Fb0ProgressPresenter,
    vip_guard: Option<VipKeepaliveGuard>,
    raw_args: &[String],
) -> (Fb0ProgressPresenter, Option<VipKeepaliveGuard>) {
    const MIN_SETTLE_MS: u64 = 800;
    const MAX_SETTLE_MS: u64 = 2_500;
    const USB_REEXEC_MOUNT_DIR: &str = "/tmp/mzd-boot-reexec-usb";

    let mount_dir = PathBuf::from(USB_REEXEC_MOUNT_DIR);
    if let Ok(m) = std::fs::symlink_metadata(&mount_dir)
        && (m.file_type().is_symlink() || !m.file_type().is_dir())
    {
        mzd_boot_menu::diag_log::log_stderr(
            "STAGE2_USB_REEXEC_SKIP: refusing non-dir/symlink /tmp/mzd-boot-reexec-usb",
        );
        return (fb_prog, vip_guard);
    }
    if let Err(e) = std::fs::create_dir_all(&mount_dir) {
        mzd_boot_menu::diag_log::log_stderr(&format!(
            "STAGE2_USB_REEXEC_SKIP: mkdir {}: {e}",
            mount_dir.display()
        ));
        return (fb_prog, vip_guard);
    }

    let self_exe = if Path::new("/proc/self/exe").exists() {
        PathBuf::from("/proc/self/exe")
    } else {
        PathBuf::from("/mzd-boot")
    };

    let mut probed_devs: std::collections::HashSet<String> = std::collections::HashSet::new();
    let started = Instant::now();
    let mut last_auth = Instant::now();
    authorize_usb_devices_best_effort();

    loop {
        let now = Instant::now();
        if now.saturating_duration_since(last_auth) >= Duration::from_millis(200) {
            authorize_usb_devices_best_effort();
            last_auth = now;
        }

        for dev in list_nonempty_pid1_removable_candidates() {
            if !probed_devs.insert(dev.clone()) {
                continue;
            }
            match probe_usb_reexec_candidate(&dev, &mount_dir, &self_exe, raw_args) {
                UsbReexecProbeOutcome::Continue => {}
                UsbReexecProbeOutcome::Stop => return (fb_prog, vip_guard),
                UsbReexecProbeOutcome::ReadyToExec {
                    staged_path,
                    new_sha256,
                } => {
                    return perform_usb_reexec(
                        fb_prog,
                        vip_guard,
                        &staged_path,
                        new_sha256,
                        raw_args,
                    );
                }
            }
        }

        let elapsed_ms = now.saturating_duration_since(started).as_millis() as u64;
        if elapsed_ms >= MAX_SETTLE_MS {
            break;
        }
        let usb_msc = count_usb_mass_storage_interfaces();
        let (sd_disks, unpart_nonempty) = count_sysfs_sd_disks();
        if elapsed_ms >= MIN_SETTLE_MS && sd_disks >= usb_msc && !unpart_nonempty {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }

    (fb_prog, vip_guard)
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
            | mzd_boot_layout::classifier::CmuStorageState::LegacyThreePartInstalled
    );
    if !storage_unsupported {
        mount_stage2_initial_partitions(&mmc, &p3_dir, &data_dir);
    }

    // Release initial bring-up VipKeepaliveGuard cleanly BEFORE handing `/dev/spidev1.0`
    // to the interactive Stage 2 `/dev/fb0` menu loop (so there is zero SPI contention!).
    stop_vip_and_log(vip_guard);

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
        ..Stage2SessionConfig::default()
    };

    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        effective_boot1,
        Some(paths.ffx00_path.clone()),
        false,
        true,
    );
    let mut hw = LinuxStage2Hardware::new_with_storage_state(
        paths,
        cfg.clone(),
        Some(fb_prog.into_display()),
        false,
        Some(initial_storage_state),
    );
    match run_stage2_session(&cfg, &mut store, &mut hw) {
        Ok(reason) => {
            mzd_boot_menu::diag_log::log_stdout(&format!("STAGE2_MENU_EXIT: {reason:?}"));
        }
        Err(e) => mzd_boot_menu::diag_log::log_stderr(&format!("STAGE2_MENU_FAIL: {e}")),
    }

    let final_carrier = hw.carrier_bin_path().to_path_buf();
    hw.blank_display_before_reboot();
    umount_path("/tmp/mzd-p3");
    umount_path("/tmp/mzd-data");
    blank_lvds_display_best_effort();
    mzd_boot_menu::diag_log::flush_final_before_reboot_best_effort(None);
    sync_and_reboot_with_carrier(Some(&final_carrier));
}
