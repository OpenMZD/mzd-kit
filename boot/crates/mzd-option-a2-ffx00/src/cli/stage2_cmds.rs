// SPDX-License-Identifier: GPL-3.0-or-later
//! `flash-helper-exec` and `stage2-menu` CLI subcommands.

use super::next_val;
use option_a2_ffx00::WriteSafetyAuth;
use option_a2_ffx00::pid1_helper::{
    DEFAULT_ACTION_ENV_PATH, execute_flash_helper_action, load_action_env,
};
use option_a2_ffx00::stage2_menu::{
    Mzb1BootControlStore, Stage2InitialScreen, Stage2SessionConfig, build_initial_menu_state,
};
use std::path::PathBuf;

pub(crate) fn cmd_flash_helper_exec(args: &[String]) -> i32 {
    let mut target: Option<PathBuf> = None;
    let mut action_env = PathBuf::from(DEFAULT_ACTION_ENV_PATH);
    let mut auth = WriteSafetyAuth::default();

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--target" => target = Some(PathBuf::from(next_val(args, &mut i, "--target")?)),
                "--action-env" => {
                    action_env = PathBuf::from(next_val(args, &mut i, "--action-env")?)
                }
                "--allow-regular-file" => auth.allow_regular_file = true,
                "--i-have-human-signoff-and-backup" => auth.human_signoff_and_backup = true,
                "--confirm-device-size" => {
                    let raw = next_val(args, &mut i, "--confirm-device-size")?;
                    let v = raw
                        .parse::<u64>()
                        .map_err(|_| format!("invalid --confirm-device-size `{raw}`"))?;
                    auth.confirmed_device_size = Some(v);
                }
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let Some(target) = target else {
        eprintln!("GL_FLASH_HELPER_FAIL: `--target <PATH>` is required");
        return 1;
    };

    let cfg = match load_action_env(&action_env) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            return 2;
        }
    };
    match execute_flash_helper_action(&cfg, &target, auth) {
        Ok(rep) => {
            println!("GL_FLASH_HELPER_OK: action={} {}", rep.action, rep.detail);
            0
        }
        Err(e) => {
            eprintln!("GL_FLASH_HELPER_FAIL: {e}");
            2
        }
    }
}

pub(crate) fn cmd_stage2_menu(args: &[String]) -> i32 {
    let mut initial_screen = Stage2InitialScreen::Menu;
    let mut p3_dir = PathBuf::from("/tmp/mzd-p3");
    let mut data_dir = PathBuf::from("/tmp/mzd-data");
    let mut ffx00_path = PathBuf::from("/dev/ffx00");
    let mut boot1_path: Option<PathBuf> = None;
    let mut carrier_bin = PathBuf::from("/bin/mzd-carrier");
    let mut kexec_module = PathBuf::from("/lib/mzd-boot/oc_kexec_jump.ko");
    let mut bench_stdin = false;
    let mut dry_run = false;

    let mut i = 0;
    while i < args.len() {
        let step: Result<(), String> = (|| {
            match args[i].as_str() {
                "--initial-screen" => {
                    let raw = next_val(args, &mut i, "--initial-screen")?;
                    initial_screen = Stage2InitialScreen::parse(&raw).ok_or_else(|| {
                        format!(
                            "invalid --initial-screen `{raw}` (expected menu|confirm-install|confirm-restore|recovery)"
                        )
                    })?;
                }
                "--p3-dir" => p3_dir = PathBuf::from(next_val(args, &mut i, "--p3-dir")?),
                "--data-dir" => data_dir = PathBuf::from(next_val(args, &mut i, "--data-dir")?),
                "--target" => ffx00_path = PathBuf::from(next_val(args, &mut i, "--target")?),
                "--boot1" => boot1_path = Some(PathBuf::from(next_val(args, &mut i, "--boot1")?)),
                "--carrier-bin" => {
                    carrier_bin = PathBuf::from(next_val(args, &mut i, "--carrier-bin")?);
                }
                "--kexec-module" => {
                    kexec_module = PathBuf::from(next_val(args, &mut i, "--kexec-module")?);
                }
                "--bench-stdin" => bench_stdin = true,
                "--dry-run" => dry_run = true,
                other => return Err(format!("unknown argument `{other}`")),
            }
            Ok(())
        })();
        if let Err(e) = step {
            eprintln!("STAGE2_MENU_FAIL: {e}");
            return 1;
        }
        i += 1;
    }

    let cfg = Stage2SessionConfig {
        initial_screen,
        bench_stdin,
        ..Stage2SessionConfig::default()
    };
    let mut store = Mzb1BootControlStore::new(
        &data_dir,
        boot1_path.clone(),
        Some(ffx00_path.clone()),
        dry_run,
        !dry_run,
    );

    if dry_run {
        let state = build_initial_menu_state(&store, &cfg);
        println!(
            "STAGE2_MENU_DRY_RUN_OK: initial_screen={} installed={} first_time={} default_os={:?} bench_stdin={}",
            initial_screen.as_str(),
            state.installed_name,
            usize::from(state.is_first_time_install),
            state.default_os,
            usize::from(bench_stdin),
        );
        return 0;
    }

    #[cfg(target_os = "linux")]
    {
        use option_a2_ffx00::stage2_menu::linux_stage2::{LinuxStage2Hardware, LinuxStage2Paths};
        use option_a2_ffx00::stage2_menu::run_stage2_session;

        let paths = LinuxStage2Paths {
            ffx00_path,
            boot1_path,
            p3_dir,
            data_dir,
            carrier_bin,
            kexec_module,
            ..LinuxStage2Paths::default()
        };
        let mut hw = LinuxStage2Hardware::new(paths, cfg.clone(), None, false);
        match run_stage2_session(&cfg, &mut store, &mut hw) {
            Ok(reason) => {
                println!("STAGE2_MENU_OK: exit={reason:?}");
                0
            }
            Err(e) => {
                eprintln!("STAGE2_MENU_FAIL: {e}");
                2
            }
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (
            &mut store,
            p3_dir,
            ffx00_path,
            boot1_path,
            carrier_bin,
            kexec_module,
        );
        eprintln!(
            "STAGE2_MENU_FAIL: live /dev/fb0 Stage 2 menu requires Linux ARMv7 (pass --dry-run on host)"
        );
        2
    }
}
