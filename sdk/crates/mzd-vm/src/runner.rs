// SPDX-License-Identifier: GPL-3.0-or-later
//! Virtual CMU session orchestration (GUI, Docker, native guest, headless script, and REPL).

use crate::diag::read_state_summary;
use crate::docker::{
    DockerRunSpec, build_docker_args, gui_container_name, run_docker, stop_docker_container,
    validate_guest_id,
};
use crate::guest::ChildGuard;
#[cfg(feature = "gui")]
use crate::guest::{GuestController, plan_gui_launch};
use crate::inject::{
    ScriptRunSummary, SimAction, format_vm_ok_line, parse_command, parse_script, run_actions,
    run_actions_cancelable_summary, send_action,
};
use crate::render::capture_screenshot;
#[cfg(feature = "gui")]
use crate::sim_server::CameraSelector;
use crate::sim_server::{SimServerHandle, SimServerOptions};
use crate::{VmConfig, VmMode};
use mzd_protocol::{DISPLAY_SHM_FILE, DisplayShmHost, ENV_SIM_DISPLAY_SHM, endpoint_path};
use std::fs;
use std::io::{self, BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use std::sync::Arc;
#[cfg(feature = "gui")]
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

fn capture_end_shot(cfg: &VmConfig, host: &DisplayShmHost) -> Result<usize, String> {
    if let Some(ref shot_path) = cfg.screenshot_on_end {
        let src = capture_screenshot(&cfg.run_dir, Some(host), shot_path)?;
        eprintln!(
            "mzd-vm: wrote 800x480 PNG -> {} (source={})",
            shot_path.display(),
            src.label()
        );
        return Ok(1);
    }
    Ok(0)
}

/// Run a virtual CMU session (unified `mzdd-core` simulator) + optional guest/script/REPL.
pub fn run_vm(cfg: &VmConfig) -> Result<i32, String> {
    validate_guest_id(&cfg.guest_id)?;

    if cfg.dry_run
        && let Some(ref dspec) = cfg.docker
    {
        return run_docker(dspec, true);
    }

    fs::create_dir_all(&cfg.run_dir)
        .map_err(|e| format!("create run_dir {}: {e}", cfg.run_dir.display()))?;
    let _ = fs::set_permissions(&cfg.run_dir, fs::Permissions::from_mode(0o750));
    fs::create_dir_all(&cfg.data_dir)
        .map_err(|e| format!("create data_dir {}: {e}", cfg.data_dir.display()))?;
    let _ = fs::set_permissions(&cfg.data_dir, fs::Permissions::from_mode(0o750));

    let _sim_handle = SimServerHandle::start_with_options(
        &cfg.run_dir,
        Arc::new(std::sync::atomic::AtomicU64::new(0)),
        SimServerOptions {
            bose_amp: cfg.amp_profile.is_bose(),
            guest_dir: Some(cfg.data_dir.clone()),
        },
    )
    .map_err(|e| format!("failed to start virtual CMU server: {e}"))?;

    let script_actions = match cfg.script {
        Some(ref text) => Some(parse_script(text)?),
        None => None,
    };

    let display_shm_path = endpoint_path(&cfg.run_dir, DISPLAY_SHM_FILE);
    let display_host = DisplayShmHost::create(&display_shm_path)
        .map_err(|e| format!("create {}: {e}", display_shm_path.display()))?;

    let (interactive, exit_after_script) = match cfg.mode {
        VmMode::Gui => {
            #[cfg(feature = "gui")]
            let selector = _sim_handle.camera_selector.clone();
            #[cfg(not(feature = "gui"))]
            let selector = ();
            return run_gui_session(
                cfg,
                &display_shm_path,
                &display_host,
                script_actions,
                selector,
            );
        }
        VmMode::Headless {
            interactive,
            exit_after_script,
        } => (interactive, exit_after_script),
    };

    if let Some(ref dspec) = cfg.docker {
        return run_docker_session(cfg, dspec, &display_host, script_actions, exit_after_script);
    }

    if !cfg.guest_cmd.is_empty() {
        return run_native_guest_session(
            cfg,
            &display_shm_path,
            &display_host,
            script_actions,
            interactive,
            exit_after_script,
        );
    }

    run_headless_session(
        cfg,
        &display_host,
        script_actions,
        interactive,
        exit_after_script,
    )
}

#[cfg(not(feature = "gui"))]
fn run_gui_session(
    _cfg: &VmConfig,
    _display_shm_path: &Path,
    _display_host: &DisplayShmHost,
    _script_actions: Option<Vec<SimAction>>,
    _camera_selector: (),
) -> Result<i32, String> {
    Err(
        "mzd-vm was compiled without the 'gui' feature (rebuild without --no-default-features)"
            .to_string(),
    )
}

#[cfg(feature = "gui")]
fn run_gui_session(
    cfg: &VmConfig,
    display_shm_path: &Path,
    display_host: &DisplayShmHost,
    script_actions: Option<Vec<SimAction>>,
    camera_selector: Option<CameraSelector>,
) -> Result<i32, String> {
    let launch_plan = plan_gui_launch(cfg)?;
    let guest_ctrl = Arc::new(Mutex::new(GuestController::start(
        launch_plan,
        cfg.run_dir.clone(),
        cfg.data_dir.clone(),
        cfg.guest_id.clone(),
        display_shm_path.to_path_buf(),
    )?));

    let script_thread = script_actions.map(|actions| {
        let rd = cfg.run_dir.clone();
        thread::spawn(move || run_actions(&rd, &actions, 2000))
    });

    let gui_res = crate::gui::run_gui_with_camera_selector(
        crate::gui::GuiOptions {
            run_dir: &cfg.run_dir,
            display_host,
            guest_id: &cfg.guest_id,
            guest_controller: Some(Arc::clone(&guest_ctrl)),
        },
        camera_selector,
    );

    let shot_res = capture_end_shot(cfg, display_host);
    let exit_code = guest_ctrl
        .lock()
        .map(|mut ctrl| ctrl.shutdown())
        .unwrap_or(0);

    if let Some(handle) = script_thread {
        let _ = handle.join();
    }

    gui_res?;
    let _ = shot_res?;
    Ok(exit_code)
}

fn run_exit_after_script_child(
    cfg: &VmConfig,
    display_host: &DisplayShmHost,
    mut guard: ChildGuard,
    actions: Vec<SimAction>,
    started: Instant,
    docker_container: Option<&str>,
) -> Result<i32, String> {
    let rd = cfg.run_dir.clone();
    let expected_steps = actions.len();
    let abort = Arc::new(AtomicBool::new(false));
    let abort_bg = Arc::clone(&abort);
    let script_thread = thread::spawn(move || {
        run_actions_cancelable_summary(&rd, &actions, 2000, Some(&abort_bg), Some(started))
    });
    let mut early_exit: Option<i32> = None;
    while !script_thread.is_finished() {
        if let Some(rc) = guard.try_exit_code() {
            abort.store(true, Ordering::Release);
            early_exit = Some(rc);
            break;
        }
        thread::sleep(Duration::from_millis(10));
    }
    let script_res = script_thread
        .join()
        .map_err(|_| "script injector thread panicked".to_string())?;
    if early_exit.is_none() {
        early_exit = guard.try_exit_code();
    }
    // Capture --screenshot-on-end strictly BEFORE tearing down the live Guest/container.
    let shot_res = capture_end_shot(cfg, display_host);
    if early_exit.is_none() {
        early_exit = guard.try_exit_code();
    }
    if early_exit.is_none()
        && let Some(cname) = docker_container
    {
        stop_docker_container(cname);
    }
    drop(guard);
    let end_shots = shot_res?;
    let (exit_code, ok_line) =
        finalize_exit_after_script(early_exit, script_res, expected_steps, end_shots)?;
    if let Some(line) = ok_line {
        println!("{line}");
    }
    Ok(exit_code)
}

fn run_docker_session(
    cfg: &VmConfig,
    dspec: &DockerRunSpec,
    display_host: &DisplayShmHost,
    script_actions: Option<Vec<SimAction>>,
    exit_after_script: bool,
) -> Result<i32, String> {
    if exit_after_script && let Some(actions) = script_actions {
        let mut spec = dspec.clone();
        let cname = spec
            .container_name
            .clone()
            .unwrap_or_else(|| gui_container_name(&cfg.guest_id));
        spec.container_name = Some(cname.clone());
        let docker_args = build_docker_args(&spec)?;
        let started = Instant::now();
        let mut cmd = Command::new("docker");
        cmd.args(&docker_args);
        let guard = ChildGuard::spawn(&mut cmd, "docker")?;
        return run_exit_after_script_child(
            cfg,
            display_host,
            guard,
            actions,
            started,
            Some(&cname),
        );
    }

    let script_thread = script_actions.map(|actions| {
        let rd = cfg.run_dir.clone();
        thread::spawn(move || run_actions(&rd, &actions, 2000))
    });
    let rc = run_docker(dspec, false)?;
    if let Some(handle) = script_thread {
        let res = handle
            .join()
            .map_err(|_| "script injector thread panicked".to_string())?;
        res?;
    }
    let _ = capture_end_shot(cfg, display_host)?;
    Ok(rc)
}

fn run_native_guest_session(
    cfg: &VmConfig,
    display_shm_path: &Path,
    display_host: &DisplayShmHost,
    script_actions: Option<Vec<SimAction>>,
    interactive: bool,
    exit_after_script: bool,
) -> Result<i32, String> {
    let mut cmd = Command::new(&cfg.guest_cmd[0]);
    cmd.args(&cfg.guest_cmd[1..])
        .env("MZD_RUN_DIR", &cfg.run_dir)
        .env("MZD_GUEST_ID", &cfg.guest_id)
        .env("MZD_GUEST_DIR", &cfg.data_dir)
        .env("MZD_DRM_DEVICE", "virtual:800x480@60")
        .env(ENV_SIM_DISPLAY_SHM, display_shm_path);

    let started = Instant::now();
    let mut guard = ChildGuard::spawn(&mut cmd, &format!("guest '{}'", cfg.guest_cmd[0]))?;

    if exit_after_script && let Some(actions) = script_actions {
        return run_exit_after_script_child(cfg, display_host, guard, actions, started, None);
    }

    let script_thread = script_actions.map(|actions| {
        let rd = cfg.run_dir.clone();
        thread::spawn(move || run_actions(&rd, &actions, 2000))
    });

    let exit_code = if interactive {
        run_repl(&cfg.run_dir)?;
        guard.wait_exit()?
    } else {
        guard.wait_exit()?
    };

    if let Some(handle) = script_thread {
        let res = handle
            .join()
            .map_err(|_| "script injector thread panicked".to_string())?;
        res?;
    }
    let _ = capture_end_shot(cfg, display_host)?;
    Ok(exit_code)
}

fn run_headless_session(
    cfg: &VmConfig,
    display_host: &DisplayShmHost,
    script_actions: Option<Vec<SimAction>>,
    interactive: bool,
    exit_after_script: bool,
) -> Result<i32, String> {
    let mut headless_summary = None;
    if let Some(actions) = script_actions {
        let summary = run_actions_cancelable_summary(&cfg.run_dir, &actions, 2000, None, None)?;
        eprintln!(
            "mzd-vm: executed {} scenario action(s) on {}",
            summary.script_steps,
            cfg.run_dir.display()
        );
        headless_summary = Some(summary);
    }
    if interactive {
        run_repl(&cfg.run_dir)?;
    }
    let end_shots = capture_end_shot(cfg, display_host)?;
    if exit_after_script
        && !interactive
        && let Some(summary) = headless_summary
    {
        println!(
            "{}",
            format_vm_ok_line(
                summary.ready_ms,
                summary.script_steps,
                summary.screenshots + end_shots,
            )
        );
    }
    Ok(0)
}

/// Interactive virtual CMU event-injection REPL (`reverse on`, `dial commander 1`, `status`, `quit`).
pub fn run_repl(run_dir: &Path) -> Result<(), String> {
    eprintln!(
        "mzd-vm virtual CMU ready at {} (type 'status', 'reverse on', 'dial commander 1', 'quit')",
        run_dir.display()
    );
    let stdin = io::stdin();
    let mut stderr = io::stderr();
    for line_res in stdin.lock().lines() {
        let line = line_res.map_err(|e| format!("stdin read failed: {e}"))?;
        let trimmed = line.split('#').next().unwrap_or("").trim();
        if trimmed.is_empty() {
            continue;
        }
        if matches!(trimmed, "q" | "quit" | "exit") {
            break;
        }
        if trimmed == "status" {
            match read_state_summary(run_dir) {
                Ok(s) => {
                    let _ = writeln!(stderr, "{s}");
                }
                Err(e) => {
                    let _ = writeln!(stderr, "error: {e}");
                }
            }
            continue;
        }
        let tokens: Vec<&str> = trimmed.split_whitespace().collect();
        match parse_command(&tokens) {
            Ok(action) => match send_action(run_dir, &action, 2000) {
                Ok(()) => {
                    if let Ok(s) = read_state_summary(run_dir) {
                        let _ = writeln!(stderr, "ok | {s}");
                    }
                }
                Err(e) => {
                    let _ = writeln!(stderr, "inject error: {e}");
                }
            },
            Err(e) => {
                let _ = writeln!(stderr, "parse error: {e}");
            }
        }
    }
    Ok(())
}

/// Fail-closed completion check for headless `--script --exit-after-script` runs.
pub(crate) fn finalize_exit_after_script(
    early_exit: Option<i32>,
    script_res: Result<ScriptRunSummary, String>,
    expected_steps: usize,
    end_shots: usize,
) -> Result<(i32, Option<String>), String> {
    match early_exit {
        None => {
            let summary = script_res?;
            if summary.script_steps < expected_steps {
                return Err(format!(
                    "script aborted after {}/{} step(s)",
                    summary.script_steps, expected_steps
                ));
            }
            Ok((
                0,
                Some(format_vm_ok_line(
                    summary.ready_ms,
                    summary.script_steps,
                    summary.screenshots + end_shots,
                )),
            ))
        }
        Some(0) => {
            let summary = script_res?;
            if summary.script_steps < expected_steps {
                return Err(format!(
                    "guest exited prematurely with status 0 after {}/{} script step(s)",
                    summary.script_steps, expected_steps
                ));
            }
            Ok((
                0,
                Some(format_vm_ok_line(
                    summary.ready_ms,
                    summary.script_steps,
                    summary.screenshots + end_shots,
                )),
            ))
        }
        Some(rc) => Ok((rc, None)),
    }
}
