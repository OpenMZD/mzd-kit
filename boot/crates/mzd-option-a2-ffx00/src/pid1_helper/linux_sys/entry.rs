// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock `3.0.35` PID-1 clean-room Stage 2 & Path A entry sequence (`run_as_pid1`).

use super::display_wait::{
    blank_lvds_display_best_effort, enable_usb_hub_power_best_effort,
    mark_lvds_already_blanked_low, set_cpu_performance_governor_best_effort,
    wait_complete_and_reboot, wait_error_and_reboot, wake_lvds_display_best_effort,
};
use super::modules_bringup::{StockModulePlan, load_stock_modules_and_start_vip};
use super::scratch_ops::execute_pid1_path_a;
use super::stage2_launch::{Stage2MenuLaunch, run_pid1_stage2_menu};
use super::{
    attach_console, insmod_file, is_mountpoint_active, mount_fs, sync_and_reboot, wait_block_dev,
    wait_char_dev,
};
use crate::WriteSafetyAuth;
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind};
use crate::pid1_helper::{
    DEFAULT_ACTION_ENV_PATH, FlashHelperConfig, LVDS_BRIGHTNESS_WAKE_SAFE, REEXEC_RESUME_PATH,
    ReexecResumePlan, USB_REEXEC_SENTINEL_PATH, consume_reexec_resume, is_usb_reexec_active,
    load_action_env, needs_mmc_modules, requires_vip_keepalive, resolve_flashfx_module_paths,
};
use mzd_boot_menu::diag_log::PRE_REEXEC_LOG_PATH;
use std::os::unix::fs::FileTypeExt;
use std::path::Path;
use std::time::Duration;

fn mount_pid1_pseudo_fs(is_usb_reexec: bool) {
    let _ = std::fs::create_dir_all("/proc");
    let _ = std::fs::create_dir_all("/sys");
    let _ = std::fs::create_dir_all("/dev");

    if !is_mountpoint_active("/proc") {
        let _ = mount_fs("none", "/proc", "proc", 0, "");
    }
    if !is_mountpoint_active("/sys") {
        let _ = mount_fs("none", "/sys", "sysfs", 0, "");
    }
    if !is_mountpoint_active("/dev") {
        let _ = mount_fs("none", "/dev", "devtmpfs", 0, "size=8M");
    }
    attach_console();
    if is_usb_reexec {
        match mzd_boot_menu::diag_log::restore_ring_from_path_and_unlink(Path::new(
            PRE_REEXEC_LOG_PATH,
        )) {
            Ok(bytes) if bytes > 0 => {
                mzd_boot_menu::diag_log::log_stdout(&format!(
                    "STAGE2_REEXEC_RING_RESTORED: bytes={bytes}"
                ));
            }
            Ok(_) => {}
            Err(e) => {
                eprintln!("STAGE2_REEXEC_RING_RESTORE_WARN: {e}");
            }
        }
    }
    mzd_boot_menu::diag_log::init_session(if is_usb_reexec {
        "stage2-pid1-reexec"
    } else {
        "stage2-pid1"
    });
    mzd_boot_menu::diag_log::log_stdout("GL_FLASH_HELPER_START: pid=1");
    if is_usb_reexec {
        mzd_boot_menu::diag_log::log_stdout("STAGE2_SELF_REEXEC_ACTIVE: pid=1");
    }
}

fn load_pid1_config_or_reboot() -> FlashHelperConfig {
    let action_env_path = Path::new(DEFAULT_ACTION_ENV_PATH);
    if action_env_path.exists() {
        match load_action_env(action_env_path) {
            Ok(c) => c,
            Err(e) => {
                eprintln!("GL_FLASH_HELPER_FAIL: {e}");
                sync_and_reboot();
            }
        }
    } else {
        FlashHelperConfig::Stage2Menu {
            initial_screen: crate::stage2_menu::Stage2InitialScreen::Menu,
            factory_sector0_path: None,
            boot1_path: None,
            expected_stock_sha256: None,
            carrier_bin_path: None,
            kexec_module_path: None,
            bench_stdin: false,
            cancel_exits_to_stock: false,
        }
    }
}

fn init_pid1_early_hardware_and_fb(
    cfg: &FlashHelperConfig,
    is_usb_reexec: bool,
    lvds_already_awake: bool,
    fb_kind: FbProgressKind,
    fb_os_name: &str,
) -> Fb0ProgressPresenter {
    let is_stage2_menu = matches!(cfg, FlashHelperConfig::Stage2Menu { .. });
    let is_path_a = matches!(cfg, FlashHelperConfig::PathAUninstall { .. });

    if !is_usb_reexec {
        // Match Stock `/init` (`0x8c1c`): trigger deferred platform device init before loading FlashFX.
        let _ = std::fs::write("/proc/deferred_init", b"1");
        set_cpu_performance_governor_best_effort();
        enable_usb_hub_power_best_effort();
        // Blank MAX9259 LVDS backlight (PWM=0) BEFORE opening/unblanking `/dev/fb0` so warm kexec
        // from Stock 74.00.324A (`HdcpModeStatus=1` + 50% backlight) transitions cleanly
        // `Stock -> solid black -> crisp Stage 2 UI` with 0 ms of HDCP confetti snow!
        blank_lvds_display_best_effort();
    } else if !lvds_already_awake {
        mark_lvds_already_blanked_low();
    }

    let _ = wait_char_dev(
        Path::new("/dev/fb0"),
        "/sys/class/graphics/fb0/dev",
        10,
        Duration::from_millis(50),
    );
    let attach_active_fb = is_usb_reexec && lvds_already_awake;
    let mut fb_prog = if attach_active_fb {
        Fb0ProgressPresenter::attach_active_best_effort()
    } else {
        Fb0ProgressPresenter::open_best_effort()
    };
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "GL_FLASH_HELPER_FB0: {}{}",
        if fb_prog.is_active() { "ok" } else { "none" },
        if attach_active_fb {
            " (attached-active)"
        } else {
            ""
        }
    ));
    if !is_stage2_menu {
        fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
            kind: fb_kind,
            os_name: fb_os_name,
            transition: None,
            pct: 0,
            step_label: "Preparing",
            eta_label: None,
            multi_minute_p1_copy: is_path_a,
            done: false,
            tip: None,
        });
        if !lvds_already_awake {
            if fb_prog.is_active() {
                std::thread::sleep(Duration::from_millis(120));
            }
            wake_lvds_display_best_effort(LVDS_BRIGHTNESS_WAKE_SAFE);
        }
    }
    fb_prog
}

fn bring_up_pid1_flashfx_or_reboot(
    is_usb_reexec: bool,
    release: &str,
    fb_kind: FbProgressKind,
    wake_lvds_on_err: bool,
    fb_prog: &mut Fb0ProgressPresenter,
) {
    let ffx_path = Path::new("/dev/ffx00");
    let ffx_already_ready = is_usb_reexec
        && std::fs::symlink_metadata(ffx_path)
            .map(|m| !m.file_type().is_symlink() && m.file_type().is_block_device())
            .unwrap_or(false);

    // Exact verified dependency order from Stock 74.00.324A initrd `/init`:
    // ffxos.ko (depends=) -> flashfx.ko (depends=ffxos) -> ffxblk.ko (depends=flashfx).
    if !ffx_already_ready {
        let mods = resolve_flashfx_module_paths(Path::new("/lib/modules"), release);
        for mpath in &mods {
            if let Err(e) = insmod_file(mpath) {
                let err_msg = format!("insmod {}: {e}", mpath.display());
                mzd_boot_menu::diag_log::log_stderr(&format!("GL_FLASH_HELPER_FAIL: {err_msg}"));
                let copy = crate::fb_progress::classify_pid1_error(fb_kind, &err_msg, false);
                wait_error_and_reboot(fb_prog, None, &copy, wake_lvds_on_err);
            }
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "GL_FLASH_HELPER_INSMOD_OK: {}",
                mpath.display()
            ));
        }
    }

    if !wait_block_dev(
        ffx_path,
        "/sys/block/ffx00/dev",
        50,
        Duration::from_millis(100),
    ) {
        let err_msg = "/dev/ffx00 did not appear within 5 s";
        mzd_boot_menu::diag_log::log_stderr(&format!("GL_FLASH_HELPER_FAIL: {err_msg}"));
        let copy = crate::fb_progress::classify_pid1_error(fb_kind, err_msg, false);
        wait_error_and_reboot(fb_prog, None, &copy, wake_lvds_on_err);
    }
}

/// Execute the full Stock 3.0.35 PID-1 clean-room Stage 2 / Path A sequence on Linux.
pub fn run_as_pid1() -> ! {
    let raw_args: Vec<String> = std::env::args().collect();
    let is_usb_reexec = is_usb_reexec_active(&raw_args, Path::new(USB_REEXEC_SENTINEL_PATH));
    mount_pid1_pseudo_fs(is_usb_reexec);

    let resume_plan: Option<ReexecResumePlan> = is_usb_reexec
        .then(|| {
            consume_reexec_resume(Path::new(REEXEC_RESUME_PATH))
                .map_err(|e| {
                    mzd_boot_menu::diag_log::log_stderr(&format!(
                        "STAGE2_REEXEC_RESUME_PARSE_WARN: {e}"
                    ));
                })
                .ok()
                .flatten()
        })
        .flatten();
    let lvds_already_awake = resume_plan.as_ref().is_some_and(|p| p.lvds_awake);

    let cfg = load_pid1_config_or_reboot();
    let is_stage2_menu = matches!(&cfg, FlashHelperConfig::Stage2Menu { .. });
    let (fb_kind, fb_os_name) = match &cfg {
        FlashHelperConfig::PathAUninstall { os_name, .. } => {
            (FbProgressKind::Uninstalling, os_name.as_str())
        }
        FlashHelperConfig::Stage2Menu { .. } => (FbProgressKind::Installing, "mzd-boot"),
    };
    let mut fb_prog = init_pid1_early_hardware_and_fb(
        &cfg,
        is_usb_reexec,
        lvds_already_awake,
        fb_kind,
        fb_os_name,
    );

    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "3.0.35".to_string());

    let wake_lvds_on_err = is_stage2_menu && !lvds_already_awake;
    bring_up_pid1_flashfx_or_reboot(
        is_usb_reexec,
        &release,
        fb_kind,
        wake_lvds_on_err,
        &mut fb_prog,
    );

    let bringup_plan = StockModulePlan {
        need_mmc: needs_mmc_modules(&cfg),
        need_storage: true,
        need_vip: requires_vip_keepalive(&cfg),
    };
    let bringup = match load_stock_modules_and_start_vip(&release, bringup_plan) {
        Ok(b) => b,
        Err((maybe_guard, e)) => {
            mzd_boot_menu::diag_log::log_stderr(&format!("GL_FLASH_HELPER_FAIL: {e}"));
            let copy = crate::fb_progress::classify_pid1_error(fb_kind, &e, false);
            wait_error_and_reboot(&mut fb_prog, maybe_guard, &copy, wake_lvds_on_err);
        }
    };
    let (vip_guard, preloaded_region) = (bringup.vip_guard, bringup.detected_region);

    if !is_stage2_menu && let Some(ref g) = vip_guard {
        g.enable_live_lvds_brightness(LVDS_BRIGHTNESS_WAKE_SAFE);
    }

    if let FlashHelperConfig::Stage2Menu {
        initial_screen,
        factory_sector0_path,
        boot1_path,
        expected_stock_sha256,
        carrier_bin_path,
        kexec_module_path,
        bench_stdin,
        cancel_exits_to_stock,
    } = cfg
    {
        run_pid1_stage2_menu(
            fb_prog,
            vip_guard,
            Stage2MenuLaunch {
                initial_screen,
                factory_sector0_path,
                boot1_path,
                expected_stock_sha256,
                carrier_bin_path,
                kexec_module_path,
                bench_stdin,
                cancel_exits_to_stock,
                raw_args,
                lvds_awake: lvds_already_awake,
                resume_plan,
                detected_region: preloaded_region,
            },
        );
    }

    let ffx_path = Path::new("/dev/ffx00");
    let auth = WriteSafetyAuth {
        allow_regular_file: false,
        human_signoff_and_backup: true,
        confirmed_device_size: crate::probe_ffx00_size_bytes(ffx_path).ok(),
    };
    let (run_res, scratch_dev_used, recovery_in_progress) =
        execute_pid1_path_a(&cfg, ffx_path, auth, &mut fb_prog, fb_kind);

    match run_res {
        Ok(rep) => {
            mzd_boot_menu::diag_log::log_stdout(&format!(
                "GL_FLASH_HELPER_OK: action={} {}",
                rep.action, rep.detail
            ));
            wait_complete_and_reboot(
                &mut fb_prog,
                vip_guard,
                fb_kind,
                scratch_dev_used.as_deref(),
            );
        }
        Err(e) => {
            let err_str = e.to_string();
            mzd_boot_menu::diag_log::log_stderr(&format!("GL_FLASH_HELPER_FAIL: {err_str}"));
            let copy =
                crate::fb_progress::classify_pid1_error(fb_kind, &err_str, recovery_in_progress);
            wait_error_and_reboot(&mut fb_prog, vip_guard, &copy, false);
        }
    }
}
