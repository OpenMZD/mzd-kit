// SPDX-License-Identifier: GPL-3.0-or-later
//! Managed Guest process / Docker container supervision and RAII child reaping for `mzd-vm`.

use crate::VmConfig;
use crate::docker::{build_docker_args, gui_container_name, stop_docker_container};
use mzd_protocol::{DisplayShmHost, ENV_SIM_DISPLAY_SHM, HEALTHY_FILE, endpoint_path};
use std::fs;
use std::path::PathBuf;
use std::process::{Child, Command};

/// RAII child reaper: guarantees every spawned child is killed and reaped with `.wait()`.
pub(crate) struct ChildGuard {
    child: Option<Child>,
}

impl ChildGuard {
    pub(crate) fn spawn(cmd: &mut Command, context: &str) -> Result<Self, String> {
        let child = cmd
            .spawn()
            .map_err(|e| format!("failed to launch {context}: {e}"))?;
        Ok(Self { child: Some(child) })
    }

    pub(crate) fn wait_exit(&mut self) -> Result<i32, String> {
        let Some(mut child) = self.child.take() else {
            return Ok(0);
        };
        let status = child
            .wait()
            .map_err(|e| format!("failed waiting on child process: {e}"))?;
        Ok(status.code().unwrap_or(1))
    }

    pub(crate) fn try_exit_code(&mut self) -> Option<i32> {
        let child = self.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => {
                self.child = None;
                Some(status.code().unwrap_or(1))
            }
            _ => None,
        }
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

/// Mode selection helper for `--gui`: never spawn native `<GUEST_CMD>` when `--docker` is active.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuiLaunchPlan {
    /// Standalone simulator GUI (no guest process).
    Standalone,
    /// Native host guest process (`docker == None && !guest_cmd.is_empty()`).
    NativeGuest(Vec<String>),
    /// Containerized Cortex-A9 Docker guest (`docker == Some(_)`), with deterministic `--name`.
    DockerContainer {
        container_name: String,
        docker_args: Vec<String>,
    },
}

/// Resolve the exact guest launch plan for `--gui` mode (ensuring `--gui --docker -- <CMD>`
/// strictly runs `<CMD>` inside Docker and never spawns it unconfined on the host).
pub fn plan_gui_launch(cfg: &VmConfig) -> Result<GuiLaunchPlan, String> {
    if let Some(ref dspec) = cfg.docker {
        let mut gui_spec = dspec.clone();
        let container_name = gui_spec
            .container_name
            .clone()
            .unwrap_or_else(|| gui_container_name(&cfg.guest_id));
        gui_spec.container_name = Some(container_name.clone());
        let docker_args = build_docker_args(&gui_spec)?;
        Ok(GuiLaunchPlan::DockerContainer {
            container_name,
            docker_args,
        })
    } else if !cfg.guest_cmd.is_empty() {
        Ok(GuiLaunchPlan::NativeGuest(cfg.guest_cmd.clone()))
    } else {
        Ok(GuiLaunchPlan::Standalone)
    }
}

/// Live lifecycle state of the Guest process managed by `mzd-vm --gui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestProcessState {
    /// Standalone `--gui` session (no Guest command or container configured).
    Standalone,
    /// Managed Guest process or container is currently running.
    Running { generation: u32 },
    /// Managed Guest process or container exited (`code = 0` on clean ACC shutdown).
    Exited { code: i32, generation: u32 },
}

impl GuestProcessState {
    #[inline]
    pub const fn exit_code(self) -> Option<i32> {
        match self {
            Self::Exited { code, .. } => Some(code),
            _ => None,
        }
    }

    pub fn describe(self) -> String {
        match self {
            Self::Standalone => "standalone (no managed guest)".to_string(),
            Self::Running { generation } => format!("running (generation {generation})"),
            Self::Exited { code, generation } => {
                format!("exited (code={code}, generation {generation})")
            }
        }
    }
}

/// Owns and supervises the spawned native or Docker Guest for `--gui` sessions so the UI can
/// detect exits immediately (never displaying stale frozen Guest pixels), clear `display.shm`,
/// and cleanly restart the OS on `Restart OS` or `ACC Off -> On`.
pub struct GuestController {
    plan: GuiLaunchPlan,
    run_dir: PathBuf,
    data_dir: PathBuf,
    guest_id: String,
    display_shm_path: PathBuf,
    child: Option<ChildGuard>,
    docker_container_name: Option<String>,
    generation: u32,
    last_exit_code: Option<i32>,
}

impl GuestController {
    pub fn start(
        plan: GuiLaunchPlan,
        run_dir: PathBuf,
        data_dir: PathBuf,
        guest_id: String,
        display_shm_path: PathBuf,
    ) -> Result<Self, String> {
        let mut ctrl = Self {
            plan,
            run_dir,
            data_dir,
            guest_id,
            display_shm_path,
            child: None,
            docker_container_name: None,
            generation: 0,
            last_exit_code: None,
        };
        if ctrl.is_managed() {
            ctrl.spawn_inner()?;
        }
        Ok(ctrl)
    }

    #[inline]
    pub fn is_managed(&self) -> bool {
        !matches!(self.plan, GuiLaunchPlan::Standalone)
    }

    fn spawn_inner(&mut self) -> Result<(), String> {
        match &self.plan {
            GuiLaunchPlan::Standalone => Ok(()),
            GuiLaunchPlan::NativeGuest(cmd_argv) => {
                let mut cmd = Command::new(&cmd_argv[0]);
                cmd.args(&cmd_argv[1..])
                    .env("MZD_RUN_DIR", &self.run_dir)
                    .env("MZD_GUEST_ID", &self.guest_id)
                    .env("MZD_GUEST_DIR", &self.data_dir)
                    .env("MZD_DRM_DEVICE", "virtual:800x480@60")
                    .env(ENV_SIM_DISPLAY_SHM, &self.display_shm_path);
                let guard = ChildGuard::spawn(&mut cmd, &format!("guest '{}'", cmd_argv[0]))?;
                self.child = Some(guard);
                self.docker_container_name = None;
                self.generation = self.generation.saturating_add(1);
                self.last_exit_code = None;
                Ok(())
            }
            GuiLaunchPlan::DockerContainer {
                container_name,
                docker_args,
            } => {
                let mut cmd = Command::new("docker");
                cmd.args(docker_args);
                let guard = ChildGuard::spawn(&mut cmd, "docker")?;
                self.child = Some(guard);
                self.docker_container_name = Some(container_name.clone());
                self.generation = self.generation.saturating_add(1);
                self.last_exit_code = None;
                Ok(())
            }
        }
    }

    /// Non-blocking lifecycle check; clears stale `display.shm` pixels upon Guest exit.
    pub fn poll_state(&mut self) -> GuestProcessState {
        if !self.is_managed() {
            return GuestProcessState::Standalone;
        }
        if let Some(ref mut guard) = self.child {
            if let Some(code) = guard.try_exit_code() {
                self.child = None;
                self.docker_container_name = None;
                self.last_exit_code = Some(code);
                let _ = DisplayShmHost::create(&self.display_shm_path);
                return GuestProcessState::Exited {
                    code,
                    generation: self.generation,
                };
            }
            return GuestProcessState::Running {
                generation: self.generation,
            };
        }
        GuestProcessState::Exited {
            code: self.last_exit_code.unwrap_or(0),
            generation: self.generation,
        }
    }

    /// Stop any running Guest cleanly, clear stale SHM/healthy state, and spawn a fresh instance.
    pub fn restart(&mut self) -> Result<GuestProcessState, String> {
        if !self.is_managed() {
            return Err("no managed guest configured to restart".to_string());
        }
        self.stop_active_child();
        if let GuiLaunchPlan::DockerContainer {
            ref container_name, ..
        } = self.plan
        {
            stop_docker_container(container_name);
        }
        let _ = fs::remove_file(endpoint_path(&self.run_dir, HEALTHY_FILE));
        let _ = DisplayShmHost::create(&self.display_shm_path);
        self.spawn_inner()?;
        Ok(GuestProcessState::Running {
            generation: self.generation,
        })
    }

    fn stop_active_child(&mut self) -> Option<i32> {
        let mut exited = None;
        if let Some(mut guard) = self.child.take() {
            if let Some(rc) = guard.try_exit_code() {
                exited = Some(rc);
            } else if let Some(ref cname) = self.docker_container_name {
                stop_docker_container(cname);
            }
            drop(guard);
        }
        self.docker_container_name = None;
        exited
    }

    /// Stop & reap any running child/container and return the Guest's observed exit code (or `0`).
    pub fn shutdown(&mut self) -> i32 {
        if let Some(rc) = self.stop_active_child() {
            self.last_exit_code = Some(rc);
        }
        self.last_exit_code.unwrap_or(0)
    }
}

impl Drop for GuestController {
    fn drop(&mut self) {
        let _ = self.shutdown();
    }
}
