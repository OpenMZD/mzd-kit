// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly validated `/gl-fh/action.env` parser (zero shell evaluation, `O_NOFOLLOW`, `<= 8 KiB`).

use super::FlashHelperConfig;
use crate::OptionA2Error;
use crate::sha256::Digest;
use crate::stage2_menu::Stage2InitialScreen;
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

/// Default PID-1 action config path inside the clean-room initrd overlay.
pub const DEFAULT_ACTION_ENV_PATH: &str = "/gl-fh/action.env";
/// Default factory Sector 0 backup path inside the clean-room initrd overlay.
pub const DEFAULT_FACTORY_SECTOR0_PATH: &str = "/gl-fh/factory-sector0.bin";
/// Maximum bounded size of `action.env` (`8 KiB`).
pub const MAX_ACTION_ENV_BYTES: u64 = 8 * 1024;

fn strip_optional_single_quotes(raw: &str) -> &str {
    if raw.len() >= 2 && raw.starts_with('\'') && raw.ends_with('\'') {
        &raw[1..raw.len() - 1]
    } else {
        raw
    }
}

fn parse_bool01(val: &str, key: &str) -> Result<bool, OptionA2Error> {
    match val {
        "0" | "false" => Ok(false),
        "1" | "true" => Ok(true),
        _ => Err(OptionA2Error::InvalidInput(format!(
            "invalid boolean `{val}` for {key} (expected 0/1)"
        ))),
    }
}

struct ActionEnvBuilder {
    action: Option<String>,
    factory_sector0: PathBuf,
    boot1_path: Option<PathBuf>,
    expected_stock_sha256: Option<Digest>,
    initial_screen: Stage2InitialScreen,
    carrier_bin_path: Option<PathBuf>,
    kexec_module_path: Option<PathBuf>,
    bench_stdin: bool,
    cancel_exits_to_stock: Option<bool>,
    factory_sector0_explicit: bool,
}

impl ActionEnvBuilder {
    fn new() -> Self {
        Self {
            action: None,
            factory_sector0: PathBuf::from(DEFAULT_FACTORY_SECTOR0_PATH),
            boot1_path: None,
            expected_stock_sha256: None,
            initial_screen: Stage2InitialScreen::Menu,
            carrier_bin_path: None,
            kexec_module_path: None,
            bench_stdin: false,
            cancel_exits_to_stock: None,
            factory_sector0_explicit: false,
        }
    }

    fn apply_entry(&mut self, key: &str, val: &str, line_no: usize) -> Result<(), OptionA2Error> {
        match key {
            "GL_FH_ACTION" => self.action = Some(val.to_string()),
            "GL_FH_FACTORY_SECTOR0" => {
                if val.is_empty() {
                    return Err(OptionA2Error::InvalidInput(
                        "GL_FH_FACTORY_SECTOR0 must not be empty".to_string(),
                    ));
                }
                self.factory_sector0 = PathBuf::from(val);
                self.factory_sector0_explicit = true;
            }
            "GL_FH_BOOT1_PATH" => {
                if !val.is_empty() {
                    self.boot1_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_EXPECTED_STOCK_SHA256" => {
                if !val.is_empty() {
                    self.expected_stock_sha256 =
                        Some(Digest::from_hex(val).map_err(OptionA2Error::InvalidInput)?);
                }
            }
            "GL_FH_INITIAL_SCREEN" => {
                self.initial_screen = Stage2InitialScreen::parse(val).ok_or_else(|| {
                    OptionA2Error::InvalidInput(format!(
                        "invalid GL_FH_INITIAL_SCREEN `{val}` (expected menu, confirm-install, confirm-restore, or recovery)"
                    ))
                })?;
            }
            "GL_FH_CARRIER_BIN" => {
                if !val.is_empty() {
                    self.carrier_bin_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_KEXEC_MODULE" => {
                if !val.is_empty() {
                    self.kexec_module_path = Some(PathBuf::from(val));
                }
            }
            "GL_FH_BENCH_STDIN" => {
                self.bench_stdin = parse_bool01(val, key)?;
            }
            "GL_FH_CANCEL_EXITS_TO_STOCK" => {
                self.cancel_exits_to_stock = Some(parse_bool01(val, key)?);
            }
            other => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "unknown key `{other}` in action.env line {line_no}"
                )));
            }
        }
        Ok(())
    }

    fn build(self) -> Result<FlashHelperConfig, OptionA2Error> {
        match self.action.as_deref() {
            Some("stage2-menu") => Ok(FlashHelperConfig::Stage2Menu {
                initial_screen: self.initial_screen,
                factory_sector0_path: self
                    .factory_sector0_explicit
                    .then_some(self.factory_sector0),
                boot1_path: self.boot1_path,
                expected_stock_sha256: self.expected_stock_sha256,
                carrier_bin_path: self.carrier_bin_path,
                kexec_module_path: self.kexec_module_path,
                bench_stdin: self.bench_stdin,
                // `/gl-fh/action.env` is strictly written by Stock Mazda Connect's `mzd-oem-prompt.sh`
                // direct Stage 2 launch, so `ConfirmInstall` Exit/Cancel defaults to returning to Stock
                // Mazda Connect even when a previous install already exists on `p4`.
                cancel_exits_to_stock: self
                    .cancel_exits_to_stock
                    .unwrap_or(self.initial_screen == Stage2InitialScreen::ConfirmInstall),
            }),
            Some(other) => Err(OptionA2Error::InvalidInput(format!(
                "unsupported GL_FH_ACTION `{other}` (expected stage2-menu)"
            ))),
            None => Err(OptionA2Error::InvalidInput(
                "action.env missing GL_FH_ACTION".to_string(),
            )),
        }
    }
}

/// Strictly parse `action.env` text into a [`FlashHelperConfig`] without invoking any shell.
pub fn parse_action_env(raw: &str) -> Result<FlashHelperConfig, OptionA2Error> {
    let mut builder = ActionEnvBuilder::new();
    for (line_idx, raw_line) in raw.lines().enumerate() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((key, val_raw)) = line.split_once('=') else {
            return Err(OptionA2Error::InvalidInput(format!(
                "action.env line {} missing '='",
                line_idx + 1
            )));
        };
        let key = key.trim();
        let val = strip_optional_single_quotes(val_raw.trim());
        builder.apply_entry(key, val, line_idx + 1)?;
    }
    builder.build()
}

/// Read and parse a bounded regular `action.env` file (`O_NOFOLLOW | O_CLOEXEC`).
pub fn load_action_env(path: &Path) -> Result<FlashHelperConfig, OptionA2Error> {
    let sym = std::fs::symlink_metadata(path)
        .map_err(|e| OptionA2Error::Io(format!("lstat {}: {e}", path.display())))?;
    if sym.file_type().is_symlink() {
        return Err(OptionA2Error::InvalidInput(format!(
            "refusing symlink action.env: {}",
            path.display()
        )));
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .map_err(|e| OptionA2Error::Io(format!("open {}: {e}", path.display())))?;
    let meta = file
        .metadata()
        .map_err(|e| OptionA2Error::Io(format!("fstat {}: {e}", path.display())))?;
    if !meta.file_type().is_file() || meta.len() > MAX_ACTION_ENV_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "action.env {} must be a regular file <= {MAX_ACTION_ENV_BYTES} bytes",
            path.display()
        )));
    }
    let mut buf = Vec::with_capacity(meta.len() as usize);
    file.take(MAX_ACTION_ENV_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| OptionA2Error::Io(format!("read {}: {e}", path.display())))?;
    if buf.len() as u64 > MAX_ACTION_ENV_BYTES {
        return Err(OptionA2Error::InvalidInput(format!(
            "action.env {} grew beyond {MAX_ACTION_ENV_BYTES} bytes",
            path.display()
        )));
    }
    let text = std::str::from_utf8(&buf)
        .map_err(|e| OptionA2Error::InvalidInput(format!("non-UTF-8 action.env: {e}")))?;
    parse_action_env(text)
}
