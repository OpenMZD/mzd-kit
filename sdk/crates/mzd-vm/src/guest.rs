// SPDX-License-Identifier: GPL-3.0-or-later
//! Managed Guest process supervision and RAII child reaping for `mzd-vm`.

use mzd_protocol::{DisplayShmHost, ENV_SIM_DISPLAY_SHM, HEALTHY_FILE, endpoint_path};
use std::fs;
use std::path::{Path, PathBuf};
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

    pub(crate) fn spawn_guest(
        argv: &[String],
        run_dir: &Path,
        data_dir: &Path,
        guest_id: &str,
        display_shm_path: &Path,
    ) -> Result<Self, String> {
        let mut cmd = Command::new(&argv[0]);
        cmd.args(&argv[1..])
            .env("MZD_RUN_DIR", run_dir)
            .env("MZD_GUEST_ID", guest_id)
            .env("MZD_GUEST_DIR", data_dir)
            .env("MZD_DRM_DEVICE", "virtual:800x480@60")
            .env(ENV_SIM_DISPLAY_SHM, display_shm_path);
        Self::spawn(&mut cmd, &format!("guest '{}'", argv[0]))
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

/// Live lifecycle state of the Guest process managed by `mzd-vm --gui`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GuestProcessState {
    /// Standalone `--gui` session (no Guest command configured).
    Standalone,
    /// Managed Guest process is currently running.
    Running { generation: u32 },
    /// Managed Guest process exited (`code = 0` on clean ACC shutdown).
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

/// Owns and supervises the spawned native Guest for `--gui` sessions so the UI can detect exits
/// immediately (never displaying stale frozen Guest pixels), clear `display.shm`, and cleanly
/// restart the OS on `Restart OS` or `ACC Off -> On`.
pub struct GuestController {
    guest_cmd: Vec<String>,
    run_dir: PathBuf,
    data_dir: PathBuf,
    guest_id: String,
    display_shm_path: PathBuf,
    child: Option<ChildGuard>,
    generation: u32,
    last_exit_code: Option<i32>,
}

impl GuestController {
    pub fn start(
        guest_cmd: Vec<String>,
        run_dir: PathBuf,
        data_dir: PathBuf,
        guest_id: String,
        display_shm_path: PathBuf,
    ) -> Result<Self, String> {
        let mut ctrl = Self {
            guest_cmd,
            run_dir,
            data_dir,
            guest_id,
            display_shm_path,
            child: None,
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
        !self.guest_cmd.is_empty()
    }

    fn spawn_inner(&mut self) -> Result<(), String> {
        if self.guest_cmd.is_empty() {
            return Ok(());
        }
        let guard = ChildGuard::spawn_guest(
            &self.guest_cmd,
            &self.run_dir,
            &self.data_dir,
            &self.guest_id,
            &self.display_shm_path,
        )?;
        self.child = Some(guard);
        self.generation = self.generation.saturating_add(1);
        self.last_exit_code = None;
        Ok(())
    }

    /// Non-blocking lifecycle check; clears stale `display.shm` pixels upon Guest exit.
    pub fn poll_state(&mut self) -> GuestProcessState {
        if !self.is_managed() {
            return GuestProcessState::Standalone;
        }
        if let Some(ref mut guard) = self.child {
            if let Some(code) = guard.try_exit_code() {
                self.child = None;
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
        let _ = fs::remove_file(endpoint_path(&self.run_dir, HEALTHY_FILE));
        let _ = DisplayShmHost::create(&self.display_shm_path);
        self.spawn_inner()?;
        Ok(GuestProcessState::Running {
            generation: self.generation,
        })
    }

    fn stop_active_child(&mut self) -> Option<i32> {
        self.child
            .take()
            .and_then(|mut guard| guard.try_exit_code())
    }

    /// Stop & reap any running child and return the Guest's observed exit code (or `0`).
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
