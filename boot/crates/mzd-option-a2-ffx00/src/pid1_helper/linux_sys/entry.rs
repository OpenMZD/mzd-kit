// SPDX-License-Identifier: GPL-3.0-or-later
//! Stock `3.0.35` PID-1 clean-room Flash-Helper entry sequence (`run_as_pid1`).

use super::display_wait::{
    blank_lvds_display_best_effort, enable_usb_hub_power_best_effort,
    mark_lvds_already_blanked_low, set_cpu_performance_governor_best_effort,
    wait_complete_and_reboot, wait_error_and_reboot, wake_lvds_display_best_effort,
};
use super::modules_bringup::{StockModulePlan, load_stock_modules_and_start_vip};
use super::scratch_ops::execute_pid1_path_a;
use super::stage2_launch::{
    Stage2MenuLaunch, run_pid1_stage2_menu, try_usb_reexec_before_stage2_menu,
};
use super::{
    attach_console, insmod_file, is_mountpoint_active, mount_fs, sync_and_reboot, wait_block_dev,
    wait_char_dev,
};
use crate::WriteSafetyAuth;
use crate::fb_progress::{Fb0ProgressPresenter, FbProgressKind};
use crate::mzf1::DEFAULT_BOOT1_DEVICE;
use crate::pid1_helper::{
    DEFAULT_ACTION_ENV_PATH, FlashHelperConfig, FlashHelperExecReport, USB_REEXEC_SENTINEL_PATH,
    execute_flash_helper_action, is_usb_reexec_active, load_action_env, needs_mmc_modules,
    requires_vip_keepalive, resolve_flashfx_module_paths,
};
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
    mzd_boot_menu::diag_log::init_session(if is_usb_reexec {
        "stage2-pid1-usb-reexec"
    } else {
        "stage2-pid1"
    });
    mzd_boot_menu::diag_log::log_stdout("GL_FLASH_HELPER_START: pid=1");
    if is_usb_reexec {
        mzd_boot_menu::diag_log::log_stdout("STAGE2_USB_REEXEC_ACTIVE: pid=1");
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
    fb_kind: FbProgressKind,
    fb_os_name: &str,
) -> Fb0ProgressPresenter {
    let is_stage2_menu = matches!(cfg, FlashHelperConfig::Stage2Menu { .. });
    let is_path_a = matches!(cfg, FlashHelperConfig::PathAUninstall { .. });
    let need_storage_mods = is_path_a || is_stage2_menu;

    if !is_usb_reexec {
        // Match Stock `/init` (`0x8c1c`): trigger deferred platform device init before loading FlashFX.
        let _ = std::fs::write("/proc/deferred_init", b"1");
        set_cpu_performance_governor_best_effort();
        if need_storage_mods {
            enable_usb_hub_power_best_effort();
        }
        // Blank MAX9259 LVDS backlight (PWM=0) BEFORE opening/unblanking `/dev/fb0` so warm kexec
        // from Stock 74.00.324A (`HdcpModeStatus=1` + 50% backlight) transitions cleanly
        // `Stock -> solid black -> crisp Stage 2 UI` with 0 ms of HDCP confetti snow!
        blank_lvds_display_best_effort();
    } else {
        mark_lvds_already_blanked_low();
    }

    let _ = wait_char_dev(
        Path::new("/dev/fb0"),
        "/sys/class/graphics/fb0/dev",
        10,
        Duration::from_millis(50),
    );
    let mut fb_prog = Fb0ProgressPresenter::open_best_effort();
    mzd_boot_menu::diag_log::log_stdout(&format!(
        "GL_FLASH_HELPER_FB0: {}",
        if fb_prog.is_active() { "ok" } else { "none" }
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
        if fb_prog.is_active() {
            std::thread::sleep(Duration::from_millis(120));
        }
        wake_lvds_display_best_effort();
    }
    fb_prog
}

fn bring_up_pid1_flashfx_or_reboot(
    is_usb_reexec: bool,
    release: &str,
    fb_kind: FbProgressKind,
    is_stage2_menu: bool,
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
                wait_error_and_reboot(fb_prog, None, &copy, is_stage2_menu);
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
        wait_error_and_reboot(fb_prog, None, &copy, is_stage2_menu);
    }
}

fn run_pid1_flash_action(
    cfg: &FlashHelperConfig,
    fb_kind: FbProgressKind,
    fb_os_name: &str,
    fb_prog: &mut Fb0ProgressPresenter,
) -> (
    Result<FlashHelperExecReport, crate::OptionA2Error>,
    Option<String>,
    bool,
) {
    let ffx_path = Path::new("/dev/ffx00");
    let auth = WriteSafetyAuth {
        allow_regular_file: false,
        human_signoff_and_backup: true,
        confirmed_device_size: crate::probe_ffx00_size_bytes(ffx_path).ok(),
    };
    if matches!(cfg, FlashHelperConfig::PathAUninstall { .. }) {
        return execute_pid1_path_a(cfg, ffx_path, auth, fb_prog, fb_kind);
    }
    if needs_mmc_modules(cfg) {
        let _ = wait_block_dev(
            Path::new(DEFAULT_BOOT1_DEVICE),
            "/sys/block/mmcblk0boot1/dev",
            20,
            Duration::from_millis(100),
        );
    }
    fb_prog.present_detailed(&crate::fb_progress::FbProgressSpec {
        kind: fb_kind,
        os_name: fb_os_name,
        transition: None,
        pct: 48,
        step_label: match fb_kind {
            FbProgressKind::Installing => "Installing",
            FbProgressKind::Upgrading => "Upgrading",
            FbProgressKind::Uninstalling => "Restoring",
        },
        eta_label: None,
        multi_minute_p1_copy: matches!(
            cfg,
            FlashHelperConfig::Uninstall {
                restore_erased_fill: true,
                ..
            }
        ),
        done: false,
        tip: None,
    });
    (
        execute_flash_helper_action(cfg, ffx_path, auth),
        None,
        false,
    )
}

/// Execute the full Stock 3.0.35 PID-1 clean-room Flash-Helper sequence on Linux.
pub fn run_as_pid1() -> ! {
    let raw_args: Vec<String> = std::env::args().collect();
    let is_usb_reexec = is_usb_reexec_active(&raw_args, Path::new(USB_REEXEC_SENTINEL_PATH));
    mount_pid1_pseudo_fs(is_usb_reexec);

    let cfg = load_pid1_config_or_reboot();
    let is_stage2_menu = matches!(&cfg, FlashHelperConfig::Stage2Menu { .. });
    let (fb_kind, fb_os_name) = match &cfg {
        FlashHelperConfig::Uninstall { os_name, .. }
        | FlashHelperConfig::PathAUninstall { os_name, .. } => {
            (FbProgressKind::Uninstalling, os_name.as_str())
        }
        FlashHelperConfig::Stage2Menu { .. } => (FbProgressKind::Installing, "mzd-boot"),
    };
    let mut fb_prog = init_pid1_early_hardware_and_fb(&cfg, is_usb_reexec, fb_kind, fb_os_name);

    let release = std::fs::read_to_string("/proc/sys/kernel/osrelease")
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "3.0.35".to_string());

    bring_up_pid1_flashfx_or_reboot(
        is_usb_reexec,
        &release,
        fb_kind,
        is_stage2_menu,
        &mut fb_prog,
    );

    let bringup_plan = StockModulePlan {
        need_mmc: needs_mmc_modules(&cfg),
        need_storage: matches!(
            &cfg,
            FlashHelperConfig::PathAUninstall { .. } | FlashHelperConfig::Stage2Menu { .. }
        ),
        need_vip: requires_vip_keepalive(&cfg),
    };
    let vip_guard = match load_stock_modules_and_start_vip(&release, bringup_plan) {
        Ok(g) => g,
        Err((maybe_guard, e)) => {
            mzd_boot_menu::diag_log::log_stderr(&format!("GL_FLASH_HELPER_FAIL: {e}"));
            let copy = crate::fb_progress::classify_pid1_error(fb_kind, &e, false);
            wait_error_and_reboot(&mut fb_prog, maybe_guard, &copy, is_stage2_menu);
        }
    };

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
        let (fb_prog, vip_guard) = if !is_usb_reexec {
            try_usb_reexec_before_stage2_menu(fb_prog, vip_guard, &raw_args)
        } else {
            (fb_prog, vip_guard)
        };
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
            },
        );
    }

    let (run_res, scratch_dev_used, recovery_in_progress) =
        run_pid1_flash_action(&cfg, fb_kind, fb_os_name, &mut fb_prog);

    match run_res {
        Ok(rep) => {
            println!("GL_FLASH_HELPER_OK: action={} {}", rep.action, rep.detail);
            wait_complete_and_reboot(
                &mut fb_prog,
                vip_guard,
                fb_kind,
                scratch_dev_used.as_deref(),
            );
        }
        Err(e) => {
            let err_str = e.to_string();
            eprintln!("GL_FLASH_HELPER_FAIL: {err_str}");
            let copy =
                crate::fb_progress::classify_pid1_error(fb_kind, &err_str, recovery_in_progress);
            wait_error_and_reboot(&mut fb_prog, vip_guard, &copy, false);
        }
    }
}
