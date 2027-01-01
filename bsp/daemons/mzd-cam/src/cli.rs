// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI argument and environment configuration parser for `mzd-cam`.

use std::path::PathBuf;

pub const DEFAULT_CAM_SOCK: &str = "/run/mzd/camera.sock";
pub const DEFAULT_CAM_SHM: &str = "/run/mzd/camera.shm";
pub const DEFAULT_STATE_SHM: &str = "/run/mzd/state.shm";

const FLAG_NO_DMABUF: u8 = 1 << 0;
const FLAG_ALWAYS_ON: u8 = 1 << 1;
const FLAG_DIAGNOSTICS: u8 = 1 << 2;

/// Compact boolean feature flags sourced from `MZD_CAM_*` environment variables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CamEnvFlags(u8);

impl CamEnvFlags {
    pub fn from_env<F: Fn(&str) -> Option<String>>(get_env: F) -> Self {
        let mut bits = 0u8;
        for (key, bit) in [
            ("MZD_CAM_NO_DMABUF", FLAG_NO_DMABUF),
            ("MZD_CAM_ALWAYS_ON", FLAG_ALWAYS_ON),
            ("MZD_CAMERA_DIAGNOSTICS", FLAG_DIAGNOSTICS),
        ] {
            if get_env(key).as_deref() == Some("1") {
                bits |= bit;
            }
        }
        Self(bits)
    }

    pub const fn no_dmabuf(self) -> bool {
        (self.0 & FLAG_NO_DMABUF) != 0
    }
    pub const fn always_on(self) -> bool {
        (self.0 & FLAG_ALWAYS_ON) != 0
    }
    pub const fn diagnostics(self) -> bool {
        (self.0 & FLAG_DIAGNOSTICS) != 0
    }
}

/// Resolved runtime configuration for `mzd-cam`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliConfig {
    /// Optional explicit CSI capture V4L2 node override (`None` = auto-discover `ipu2_csi1 capture`).
    pub dev: Option<String>,
    /// Optional explicit m2m VDIC V4L2 node override (`None` = auto-discover `ipu2_vdic_m2m`).
    pub vdic_dev: Option<String>,
    pub cam_sock_path: PathBuf,
    pub cam_shm_path: PathBuf,
    pub state_shm_path: PathBuf,
    pub flags: CamEnvFlags,
}

/// Result of parsing process arguments.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CliOutcome {
    Run(CliConfig),
    Help,
    UsageError(String),
}

pub fn usage_text(prog: &str) -> String {
    format!(
        "usage: {prog} [--camera-sock <path>] [--dev <csi_v4l2_dev>] [--vdic-dev <m2m_v4l2_dev>] [csi_v4l2_dev]\n"
    )
}

/// Parse argv (excluding `argv[0]`) and environment variables into [`CliOutcome`].
pub fn parse_args<F: Fn(&str) -> Option<String>>(args: &[String], get_env: F) -> CliOutcome {
    let env_or = |key: &str, default: &str| {
        get_env(key)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| default.to_string())
    };
    let mut dev: Option<String> = None;
    let mut vdic_dev: Option<String> = None;
    let mut cam_sock = env_or("MZD_CAM_SOCK", DEFAULT_CAM_SOCK);
    let cam_shm = env_or("MZD_CAM_SHM", DEFAULT_CAM_SHM);
    let state_shm = env_or("MZD_STATE_SHM", DEFAULT_STATE_SHM);
    let flags = CamEnvFlags::from_env(get_env);

    let mut seen_positional = false;
    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            flag @ ("--camera-sock" | "--dev" | "--vdic-dev") => {
                let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                    return CliOutcome::UsageError(format!(
                        "V4L2_CAM_ERR: {flag} requires a non-empty path"
                    ));
                };
                match flag {
                    "--camera-sock" => cam_sock = val.clone(),
                    "--dev" => dev = Some(val.clone()),
                    "--vdic-dev" => vdic_dev = Some(val.clone()),
                    _ => unreachable!(),
                }
                i += 2;
            }
            "-h" | "--help" => return CliOutcome::Help,
            other if other.starts_with('-') => {
                return CliOutcome::UsageError(format!("V4L2_CAM_ERR: unknown option '{other}'"));
            }
            positional => {
                if seen_positional {
                    return CliOutcome::UsageError(format!(
                        "V4L2_CAM_ERR: unexpected extra positional argument '{positional}'"
                    ));
                }
                if positional.is_empty() {
                    return CliOutcome::UsageError(
                        "V4L2_CAM_ERR: positional V4L2 device path cannot be empty".to_string(),
                    );
                }
                dev = Some(positional.to_string());
                seen_positional = true;
                i += 1;
            }
        }
    }

    CliOutcome::Run(CliConfig {
        dev,
        vdic_dev,
        cam_sock_path: PathBuf::from(cam_sock),
        cam_shm_path: PathBuf::from(cam_shm),
        state_shm_path: PathBuf::from(state_shm),
        flags,
    })
}
