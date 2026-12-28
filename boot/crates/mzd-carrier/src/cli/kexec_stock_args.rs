// SPDX-License-Identifier: GPL-3.0-or-later
//! Argument parsing & validation for `mzd-carrier kexec-stock`.

use super::{next_val, parse_u32_hex_or_dec};
use mzd_carrier::flash_helper::DEFAULT_OPTION_A2_BIN_PATH;
use mzd_carrier::kexec_stock::{DEFAULT_STOCK_ATAG_REVISION, DEFAULT_STOCK_MACH_TYPE};
use mzd_carrier::platform::ReversePolarity;
use mzd_carrier::sha256::Digest;
use std::path::PathBuf;

#[derive(Debug, Copy, Clone, PartialEq, Eq)]
pub(super) enum KexecExecMode {
    Execute,
    DryRun,
    LoadOnly,
}

pub(super) struct KexecStockArgs {
    pub(super) ffx00_image: Option<PathBuf>,
    pub(super) zimage_path: Option<PathBuf>,
    pub(super) initrd_path: Option<PathBuf>,
    pub(super) cmdline_arg: Option<String>,
    pub(super) stock_cmdline_arg: Option<String>,
    pub(super) cmdline_file: Option<PathBuf>,
    pub(super) expected_zimage_sha256: Option<Digest>,
    pub(super) expected_initrd_sha256: Option<Digest>,
    pub(super) mach_type: u32,
    pub(super) revision: u32,
    pub(super) mem_size_bytes: u32,
    pub(super) exec_mode: KexecExecMode,
    pub(super) via_kexec_module: Option<PathBuf>,
    pub(super) quiesce_mount: Option<PathBuf>,
    pub(super) reverse_gpio: Option<PathBuf>,
    pub(super) reverse_polarity: ReversePolarity,
    pub(super) flash_helper_action: Option<String>,
    pub(super) restore_erased_fill: bool,
    pub(super) scrub_boot1: Option<bool>,
    pub(super) os_name: Option<String>,
    pub(super) scratch_dev: Option<String>,
    pub(super) expected_stock_sha256: Option<Digest>,
    pub(super) option_a2_bin_path: PathBuf,
    pub(super) stage2_overlay_path: Option<PathBuf>,
    pub(super) expected_stage2_overlay_sha256: Option<Digest>,
    pub(super) stage2_initial_screen: Option<String>,
    pub(super) stage2_action: Option<String>,
    pub(super) stage2_bench_stdin: bool,
}

struct RawKexecStockArgs {
    ffx00_image: Option<PathBuf>,
    zimage_path: Option<PathBuf>,
    initrd_path: Option<PathBuf>,
    cmdline_arg: Option<String>,
    stock_cmdline_arg: Option<String>,
    cmdline_file: Option<PathBuf>,
    expected_zimage_sha256: Option<Digest>,
    expected_initrd_sha256: Option<Digest>,
    mach_type: u32,
    revision: u32,
    mem_size_mib: u32,
    dry_run_only: bool,
    load_only: bool,
    via_kexec_module: Option<PathBuf>,
    quiesce_mount: Option<PathBuf>,
    reverse_gpio: Option<PathBuf>,
    reverse_polarity: ReversePolarity,
    flash_helper_action: Option<String>,
    restore_erased_fill: bool,
    scrub_boot1: Option<bool>,
    os_name: Option<String>,
    scratch_dev: Option<String>,
    expected_stock_sha256: Option<Digest>,
    option_a2_bin_path: PathBuf,
    stage2_overlay_path: Option<PathBuf>,
    expected_stage2_overlay_sha256: Option<Digest>,
    stage2_initial_screen: Option<String>,
    stage2_action: Option<String>,
    stage2_bench_stdin: bool,
}

impl Default for RawKexecStockArgs {
    fn default() -> Self {
        Self {
            ffx00_image: None,
            zimage_path: None,
            initrd_path: None,
            cmdline_arg: None,
            stock_cmdline_arg: None,
            cmdline_file: None,
            expected_zimage_sha256: None,
            expected_initrd_sha256: None,
            mach_type: DEFAULT_STOCK_MACH_TYPE,
            revision: DEFAULT_STOCK_ATAG_REVISION,
            mem_size_mib: 1024,
            dry_run_only: false,
            load_only: false,
            via_kexec_module: None,
            quiesce_mount: None,
            reverse_gpio: None,
            // Linux 7 raw gpio43 is active-HIGH by default.
            reverse_polarity: ReversePolarity::Auto {
                default_active_low: false,
            },
            flash_helper_action: None,
            restore_erased_fill: false,
            scrub_boot1: None,
            os_name: None,
            scratch_dev: None,
            expected_stock_sha256: None,
            option_a2_bin_path: PathBuf::from(DEFAULT_OPTION_A2_BIN_PATH),
            stage2_overlay_path: None,
            expected_stage2_overlay_sha256: None,
            stage2_initial_screen: None,
            stage2_action: None,
            stage2_bench_stdin: false,
        }
    }
}

impl RawKexecStockArgs {
    fn apply_flag(&mut self, args: &[String], i: &mut usize) -> Result<(), String> {
        match args[*i].as_str() {
            "--ffx00-image" => {
                self.ffx00_image = Some(PathBuf::from(next_val(args, i, "--ffx00-image")?));
            }
            "--zimage" => {
                self.zimage_path = Some(PathBuf::from(next_val(args, i, "--zimage")?));
            }
            "--initrd" => {
                self.initrd_path = Some(PathBuf::from(next_val(args, i, "--initrd")?));
            }
            "--cmdline" => self.cmdline_arg = Some(next_val(args, i, "--cmdline")?),
            "--stock-cmdline" => {
                self.stock_cmdline_arg = Some(next_val(args, i, "--stock-cmdline")?);
            }
            "--cmdline-file" => {
                self.cmdline_file = Some(PathBuf::from(next_val(args, i, "--cmdline-file")?));
            }
            "--zimage-sha256" => {
                let raw = next_val(args, i, "--zimage-sha256")?;
                self.expected_zimage_sha256 = Some(
                    Digest::from_hex(&raw).map_err(|e| format!("invalid --zimage-sha256: {e}"))?,
                );
            }
            "--initrd-sha256" => {
                let raw = next_val(args, i, "--initrd-sha256")?;
                self.expected_initrd_sha256 = Some(
                    Digest::from_hex(&raw).map_err(|e| format!("invalid --initrd-sha256: {e}"))?,
                );
            }
            "--mach-type" => {
                let raw = next_val(args, i, "--mach-type")?;
                self.mach_type = parse_u32_hex_or_dec(&raw, "--mach-type")?;
            }
            "--revision" => {
                let raw = next_val(args, i, "--revision")?;
                self.revision = parse_u32_hex_or_dec(&raw, "--revision")?;
            }
            "--mem-size-mib" => {
                let raw = next_val(args, i, "--mem-size-mib")?;
                self.mem_size_mib = parse_u32_hex_or_dec(&raw, "--mem-size-mib")?;
            }
            "--reverse-gpio" => {
                self.reverse_gpio = Some(PathBuf::from(next_val(args, i, "--reverse-gpio")?));
            }
            "--reverse-active-high" => self.reverse_polarity = ReversePolarity::ActiveHigh,
            "--reverse-active-low" => self.reverse_polarity = ReversePolarity::ActiveLow,
            "--dry-run" => self.dry_run_only = true,
            "--load-only" => self.load_only = true,
            "--via-kexec-module" => {
                self.via_kexec_module =
                    Some(PathBuf::from(next_val(args, i, "--via-kexec-module")?));
            }
            "--quiesce-mount" => {
                self.quiesce_mount = Some(PathBuf::from(next_val(args, i, "--quiesce-mount")?));
            }
            _ => return self.apply_overlay_flag(args, i),
        }
        Ok(())
    }

    fn apply_overlay_flag(&mut self, args: &[String], i: &mut usize) -> Result<(), String> {
        match args[*i].as_str() {
            "--flash-helper-action" => {
                let raw = next_val(args, i, "--flash-helper-action")?;
                if !matches!(raw.as_str(), "uninstall" | "path-a-uninstall") {
                    return Err(format!(
                        "invalid or retired --flash-helper-action `{raw}` (expected uninstall or path-a-uninstall; installs/updates run via --stage2-overlay)"
                    ));
                }
                self.flash_helper_action = Some(raw);
            }
            "--restore-erased-fill" => self.restore_erased_fill = true,
            "--scrub-boot1" => self.scrub_boot1 = Some(true),
            "--os-name" => self.os_name = Some(next_val(args, i, "--os-name")?),
            "--scratch-dev" => self.scratch_dev = Some(next_val(args, i, "--scratch-dev")?),
            "--expected-stock-sha256" => {
                let raw = next_val(args, i, "--expected-stock-sha256")?;
                self.expected_stock_sha256 = Some(
                    Digest::from_hex(&raw)
                        .map_err(|e| format!("invalid --expected-stock-sha256: {e}"))?,
                );
            }
            "--option-a2-bin" => {
                self.option_a2_bin_path = PathBuf::from(next_val(args, i, "--option-a2-bin")?);
            }
            "--stage2-overlay" => {
                self.stage2_overlay_path =
                    Some(PathBuf::from(next_val(args, i, "--stage2-overlay")?));
            }
            "--expected-stage2-overlay-sha256" => {
                let raw = next_val(args, i, "--expected-stage2-overlay-sha256")?;
                self.expected_stage2_overlay_sha256 = Some(
                    Digest::from_hex(&raw)
                        .map_err(|e| format!("invalid --expected-stage2-overlay-sha256: {e}"))?,
                );
            }
            "--initial-screen" => {
                let raw = next_val(args, i, "--initial-screen")?;
                if !matches!(
                    raw.as_str(),
                    "menu" | "confirm-install" | "confirm-restore" | "recovery"
                ) {
                    return Err(format!(
                        "invalid --initial-screen `{raw}` (expected menu, confirm-install, confirm-restore, or recovery)"
                    ));
                }
                self.stage2_initial_screen = Some(raw);
            }
            "--stage2-action" => {
                let raw = next_val(args, i, "--stage2-action")?;
                if !matches!(raw.as_str(), "stage2-menu" | "path-a-uninstall") {
                    return Err(format!(
                        "invalid --stage2-action `{raw}` (expected stage2-menu or path-a-uninstall)"
                    ));
                }
                self.stage2_action = Some(raw);
            }
            "--bench-stdin" => self.stage2_bench_stdin = true,
            other => return Err(format!("unknown argument `{other}`")),
        }
        Ok(())
    }

    fn validate(self) -> Result<KexecStockArgs, String> {
        let exec_mode = match (self.dry_run_only, self.load_only) {
            (true, true) => {
                return Err("`--dry-run` and `--load-only` are mutually exclusive".to_string());
            }
            (true, false) => KexecExecMode::DryRun,
            (false, true) => KexecExecMode::LoadOnly,
            (false, false) => KexecExecMode::Execute,
        };
        if self.via_kexec_module.is_some() && exec_mode == KexecExecMode::LoadOnly {
            return Err(
                "`--via-kexec-module` cannot be combined with `--load-only` (oc_kexec_jump.ko executes immediately)"
                    .to_string(),
            );
        }
        self.validate_overlay_flags()?;
        if self.ffx00_image.is_some() && (self.zimage_path.is_some() || self.initrd_path.is_some())
        {
            return Err(
                "`--ffx00-image` cannot be combined with `--zimage` or `--initrd`".to_string(),
            );
        }
        if self.ffx00_image.is_none() && self.zimage_path.is_none() {
            return Err(
                "must provide either `--ffx00-image <FILE>` or `--zimage <FILE>`".to_string(),
            );
        }
        let mem_size_bytes = self.mem_size_mib.checked_mul(1024 * 1024).ok_or_else(|| {
            format!(
                "`--mem-size-mib {}` overflows 32-bit address space",
                self.mem_size_mib
            )
        })?;

        Ok(KexecStockArgs {
            ffx00_image: self.ffx00_image,
            zimage_path: self.zimage_path,
            initrd_path: self.initrd_path,
            cmdline_arg: self.cmdline_arg,
            stock_cmdline_arg: self.stock_cmdline_arg,
            cmdline_file: self.cmdline_file,
            expected_zimage_sha256: self.expected_zimage_sha256,
            expected_initrd_sha256: self.expected_initrd_sha256,
            mach_type: self.mach_type,
            revision: self.revision,
            mem_size_bytes,
            exec_mode,
            via_kexec_module: self.via_kexec_module,
            quiesce_mount: self.quiesce_mount,
            reverse_gpio: self.reverse_gpio,
            reverse_polarity: self.reverse_polarity,
            flash_helper_action: self.flash_helper_action,
            restore_erased_fill: self.restore_erased_fill,
            scrub_boot1: self.scrub_boot1,
            os_name: self.os_name,
            scratch_dev: self.scratch_dev,
            expected_stock_sha256: self.expected_stock_sha256,
            option_a2_bin_path: self.option_a2_bin_path,
            stage2_overlay_path: self.stage2_overlay_path,
            expected_stage2_overlay_sha256: self.expected_stage2_overlay_sha256,
            stage2_initial_screen: self.stage2_initial_screen,
            stage2_action: self.stage2_action,
            stage2_bench_stdin: self.stage2_bench_stdin,
        })
    }

    fn validate_overlay_flags(&self) -> Result<(), String> {
        if self.stage2_overlay_path.is_some() && self.flash_helper_action.is_some() {
            return Err(
                "`--stage2-overlay` and `--flash-helper-action` are mutually exclusive".to_string(),
            );
        }
        if self.stage2_overlay_path.is_none()
            && (self.expected_stage2_overlay_sha256.is_some()
                || self.stage2_initial_screen.is_some()
                || self.stage2_action.is_some()
                || self.stage2_bench_stdin)
        {
            return Err(
                "`--expected-stage2-overlay-sha256`, `--initial-screen`, `--stage2-action`, and `--bench-stdin` require `--stage2-overlay <FILE>`"
                    .to_string(),
            );
        }
        if self.stage2_overlay_path.is_some() {
            if self.ffx00_image.is_none() {
                return Err(
                    "`--stage2-overlay` requires `--ffx00-image <FILE>` (provides factory Sector 0 + Stock initrd)"
                        .to_string(),
                );
            }
            if self.stock_cmdline_arg.is_some() && self.cmdline_file.is_some() {
                return Err(
                    "`--stock-cmdline` and `--cmdline-file` are mutually exclusive".to_string(),
                );
            }
            if self.cmdline_arg.is_some() || self.restore_erased_fill || self.scrub_boot1.is_some()
            {
                return Err(
                    "`--stage2-overlay` cannot be combined with flash-helper flags".to_string(),
                );
            }
            if self.stage2_action.as_deref() == Some("path-a-uninstall")
                && self.stage2_initial_screen.is_some()
            {
                return Err(
                    "`--initial-screen` cannot be combined with `--stage2-action path-a-uninstall`"
                        .to_string(),
                );
            }
        } else if self.flash_helper_action.is_none() {
            if self.restore_erased_fill
                || self.scrub_boot1.is_some()
                || self.os_name.is_some()
                || self.scratch_dev.is_some()
                || self.expected_stock_sha256.is_some()
                || self.stock_cmdline_arg.is_some()
            {
                return Err(
                    "flash-helper options require `--flash-helper-action <uninstall|path-a-uninstall>`"
                        .to_string(),
                );
            }
            if self.cmdline_arg.is_some() && self.cmdline_file.is_some() {
                return Err("`--cmdline` and `--cmdline-file` are mutually exclusive".to_string());
            }
        } else {
            if self.ffx00_image.is_none() {
                return Err(
                    "`--flash-helper-action` requires `--ffx00-image <FILE>` (provides factory Sector 0 + Stock initrd)"
                        .to_string(),
                );
            }
            if self.stock_cmdline_arg.is_some() && self.cmdline_file.is_some() {
                return Err(
                    "`--stock-cmdline` and `--cmdline-file` are mutually exclusive".to_string(),
                );
            }
            if self.cmdline_arg.is_some() {
                return Err(
                    "`--flash-helper-action` does not accept `--cmdline` (use `--stock-cmdline` or `--cmdline-file`)"
                        .to_string(),
                );
            }
        }
        Ok(())
    }
}

pub(super) fn parse_kexec_stock_args(args: &[String]) -> Result<KexecStockArgs, String> {
    let mut raw = RawKexecStockArgs::default();
    let mut i = 0;
    while i < args.len() {
        raw.apply_flag(args, &mut i)?;
        i += 1;
    }
    raw.validate()
}
