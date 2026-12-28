// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzd-vm` — 1-command virtual Mazda Connect Gen-1 CMU runner.
//!
//! Launches a guest binary natively (with the unified `mzdd-core` `PROTOCOL_V1` virtual CMU
//! server) or inside a Cortex-A9 cgroup Docker container (`--memory=1024m --cpus=2`),
//! exporting the exact `MZD_RUN_DIR` / `MZD_GUEST_ID` / `MZD_GUEST_DIR` / `MZD_DRM_DEVICE`
//! environment contract that guests receive on real car hardware.

pub mod cam_shm;
mod diag;
pub mod docker;
mod guest;
#[cfg(feature = "gui")]
pub mod gui;
pub mod inject;
pub mod png;
pub mod render;
mod runner;
pub mod sim_server;

#[cfg(test)]
mod tests;

pub use diag::{
    DiagnosticLogContext, dump_diagnostic_log, fetch_flight_recorder, format_state_summary,
    read_state_summary,
};
pub use guest::{GuestController, GuestProcessState, GuiLaunchPlan, plan_gui_launch};
pub use runner::{run_repl, run_vm};

use docker::DockerRunSpec;
use std::path::PathBuf;

/// Initial virtual CMU amplifier profile (`--bose on|off`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum VmAmpProfile {
    #[default]
    Bose,
    Standard,
}

impl VmAmpProfile {
    #[inline]
    pub const fn is_bose(self) -> bool {
        matches!(self, Self::Bose)
    }
}

/// Interactive / headless / native-GUI execution mode for `mzd-vm run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VmMode {
    Headless {
        interactive: bool,
        exit_after_script: bool,
    },
    Gui,
}

impl Default for VmMode {
    fn default() -> Self {
        Self::Headless {
            interactive: false,
            exit_after_script: false,
        }
    }
}

#[derive(Debug, Clone)]
pub struct VmConfig {
    pub run_dir: PathBuf,
    pub data_dir: PathBuf,
    pub guest_id: String,
    pub script: Option<String>,
    pub mode: VmMode,
    pub screenshot_on_end: Option<PathBuf>,
    pub guest_cmd: Vec<String>,
    pub docker: Option<DockerRunSpec>,
    pub dry_run: bool,
    pub amp_profile: VmAmpProfile,
}
