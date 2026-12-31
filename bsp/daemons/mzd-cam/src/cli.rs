// SPDX-License-Identifier: GPL-3.0-or-later
//! CLI argument and environment configuration parser for `mzd-cam`.

use std::path::PathBuf;

pub const DEFAULT_V4L2_DEV: &str = "/dev/video6";
pub const DEFAULT_CAM_SOCK: &str = "/run/mzd/camera.sock";
pub const DEFAULT_CAM_SHM: &str = "/run/mzd/camera.shm";
pub const DEFAULT_STATE_SHM: &str = "/run/mzd/state.shm";

const FLAG_NO_DMABUF: u8 = 1 << 0;
const FLAG_NO_VDIC: u8 = 1 << 1;
const FLAG_NO_AUTO_FALLBACK: u8 = 1 << 2;
const FLAG_FALLBACK_RESTARTED: u8 = 1 << 3;
const FLAG_ALWAYS_ON: u8 = 1 << 4;
const FLAG_DIAGNOSTICS: u8 = 1 << 5;

/// Compact boolean feature flags sourced from `MZD_CAM_*` environment variables.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CamEnvFlags(u8);

impl CamEnvFlags {
    pub fn from_env<F>(get_env: F) -> Self
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut bits = 0u8;
        if env_is_one(&get_env, "MZD_CAM_NO_DMABUF") {
            bits |= FLAG_NO_DMABUF;
        }
        if env_is_one(&get_env, "MZD_CAM_NO_VDIC") {
            bits |= FLAG_NO_VDIC;
        }
        if env_is_one(&get_env, "MZD_CAM_NO_AUTO_FALLBACK") {
            bits |= FLAG_NO_AUTO_FALLBACK;
        }
        if env_is_one(&get_env, "MZD_CAM_FALLBACK_RESTART") {
            bits |= FLAG_FALLBACK_RESTARTED;
        }
        if env_is_one(&get_env, "MZD_CAM_ALWAYS_ON") {
            bits |= FLAG_ALWAYS_ON;
        }
        if env_is_one(&get_env, "MZD_CAMERA_DIAGNOSTICS") {
            bits |= FLAG_DIAGNOSTICS;
        }
        Self(bits)
    }

    pub const fn no_dmabuf(self) -> bool {
        (self.0 & FLAG_NO_DMABUF) != 0
    }

    pub const fn no_vdic(self) -> bool {
        (self.0 & FLAG_NO_VDIC) != 0
    }

    pub const fn no_auto_fallback(self) -> bool {
        (self.0 & FLAG_NO_AUTO_FALLBACK) != 0
    }

    pub const fn fallback_restarted(self) -> bool {
        (self.0 & FLAG_FALLBACK_RESTARTED) != 0
    }

    pub const fn always_on(self) -> bool {
        (self.0 & FLAG_ALWAYS_ON) != 0
    }

    pub const fn diagnostics(self) -> bool {
        (self.0 & FLAG_DIAGNOSTICS) != 0
    }
}

fn env_is_one<F>(get_env: &F, key: &str) -> bool
where
    F: Fn(&str) -> Option<String>,
{
    get_env(key).as_deref() == Some("1")
}

/// Resolved runtime configuration for `mzd-cam`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliConfig {
    pub dev: String,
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
    format!("usage: {prog} [--camera-sock <path>] [--dev <v4l2_dev>] [v4l2_dev]\n")
}

/// Parse argv (excluding `argv[0]`) and environment variables into [`CliOutcome`].
pub fn parse_args<F>(args: &[String], get_env: F) -> CliOutcome
where
    F: Fn(&str) -> Option<String>,
{
    let mut dev = DEFAULT_V4L2_DEV.to_string();
    let mut cam_sock = get_env("MZD_CAM_SOCK")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CAM_SOCK.to_string());
    let cam_shm = get_env("MZD_CAM_SHM")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_CAM_SHM.to_string());
    let state_shm = get_env("MZD_STATE_SHM")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| DEFAULT_STATE_SHM.to_string());
    let flags = CamEnvFlags::from_env(get_env);

    let mut seen_positional = false;
    let mut i = 0usize;
    while i < args.len() {
        let arg = &args[i];
        match arg.as_str() {
            "--camera-sock" => {
                let Some(val) = args.get(i + 1) else {
                    return CliOutcome::UsageError(
                        "V4L2_CAM_ERR: --camera-sock requires a non-empty path".to_string(),
                    );
                };
                if val.is_empty() {
                    return CliOutcome::UsageError(
                        "V4L2_CAM_ERR: --camera-sock requires a non-empty path".to_string(),
                    );
                }
                cam_sock = val.clone();
                i += 2;
            }
            "--dev" => {
                let Some(val) = args.get(i + 1) else {
                    return CliOutcome::UsageError(
                        "V4L2_CAM_ERR: --dev requires a non-empty path".to_string(),
                    );
                };
                if val.is_empty() {
                    return CliOutcome::UsageError(
                        "V4L2_CAM_ERR: --dev requires a non-empty path".to_string(),
                    );
                }
                dev = val.clone();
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
                dev = positional.to_string();
                seen_positional = true;
                i += 1;
            }
        }
    }

    CliOutcome::Run(CliConfig {
        dev,
        cam_sock_path: PathBuf::from(cam_sock),
        cam_shm_path: PathBuf::from(cam_shm),
        state_shm_path: PathBuf::from(state_shm),
        flags,
    })
}
