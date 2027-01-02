// SPDX-License-Identifier: GPL-3.0-or-later
//! Clean-room Stock-`3.0.35` Stage 2 Overlay Initrd Builder (`#37 + #38`).
//!
//! Packs the direct Bone-Stock `74.00.324A` -> Pure-Stock-`3.0.35` Stage 2 initrd combining:
//! 1. Tiny uncompressed SVR4 `newc` action overlay (`/gl-fh/factory-sector0.bin` +
//!    `/gl-fh/action.env`)
//! 2. Verified Stock `3.0.35` `stock_initrd` (carrying the vehicle's own FlashFX modules)
//! 3. Verified `stage2-overlay.cpio[.gz]` (carrying static ARMv7 musl `/mzd-boot`,
//!    `/bin/mzd-carrier`, and `/lib/mzd-boot/oc_kexec_jump.ko`)

use crate::kexec_stock::{KexecError, MAX_STOCK_INITRD_BYTES};
use crate::sha256::{Digest, Sha256};
use mzd_boot_kexec::cpio::{
    CPIO_MODE_DIR, CPIO_MODE_REG_RO, CpioEntry, build_newc_archive, concat_pad_len,
};

/// Stage 2 interactive PID-1 executable path inside `stage2-overlay.cpio[.gz]`.
pub const STAGE2_INIT_PATH: &str = "/mzd-boot";
/// Dedicated overlay directory (disjoint from all 55 entries in Stock 3.0.35's initrd).
pub const FLASH_HELPER_DATA_DIR: &str = "/gl-fh";
/// Maximum bounded size for `stage2-overlay.cpio[.gz]` (`12 MiB`).
pub const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

/// Validate a 512-byte factory Stock 3.0.35 sector-0 `TOOB` dynamically via the canonical
/// `mzd-boot-layout` classifier.
pub fn validate_factory_sector0_for_helper(sector0: &[u8; 512]) -> Result<(), KexecError> {
    mzd_boot_kexec::toob::validate_factory_stock_toob_sector0(sector0)
        .map_err(|e| KexecError::InvalidInput(e.to_string()))
}

/// Requested direct Pure-Stock-`3.0.35` Stage 2 overlay action (`#37 + #38`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2OverlayAction {
    /// Launch interactive `/mzd-boot` Stage 2 UI on Stock `3.0.35` `/dev/fb0`.
    Menu {
        initial_screen: String,
        bench_stdin: bool,
    },
}

/// Inputs to [`build_stage2_overlay_initrd`].
#[derive(Debug)]
pub struct Stage2OverlayBuildInputs<'a> {
    pub stock_initrd: &'a [u8],
    pub factory_sector0: &'a [u8; 512],
    pub stage2_overlay: &'a [u8],
    pub action: Stage2OverlayAction,
    pub expected_stock_sha256: Option<Digest>,
}

/// Verified direct Stage 2 initrd + metadata ready for `plan_stock_kexec` + `oc_kexec_jump.ko`.
#[derive(Debug, Clone)]
pub struct Stage2OverlayBuildResult {
    pub initrd: Vec<u8>,
    pub action_overlay_bytes: usize,
    pub stage2_overlay_bytes: usize,
    pub total_bytes: usize,
    pub initrd_sha256: Digest,
}

/// Patch Stock `3.0.35`'s `ATAG_CMDLINE` to launch `/mzd-boot` directly as PID 1, stripping any
/// existing `rdinit=`, `init=`, or `usbcore.authorized_default=` tokens and appending
/// `usbcore.authorized_default=1 rdinit=/mzd-boot` (plus `mzd.bench=1` strictly when explicit
/// `bench_stdin` is requested for bench HIL).
pub fn patch_cmdline_for_stage2_menu(stock_cmdline: &str, bench_stdin: bool) -> String {
    let mut tokens: Vec<&str> = stock_cmdline
        .split_whitespace()
        .filter(|tok| {
            !tok.starts_with("rdinit=")
                && !tok.starts_with("init=")
                && !tok.starts_with("usbcore.authorized_default=")
        })
        .collect();
    if !tokens.iter().any(|t| t.starts_with("console=")) {
        tokens.push("console=ttymxc1,115200");
    }
    tokens.push("usbcore.authorized_default=1");
    tokens.push("rdinit=/mzd-boot");
    if bench_stdin && !tokens.contains(&"mzd.bench=1") {
        tokens.push("mzd.bench=1");
    }
    tokens.join(" ")
}

fn build_stage2_action_env(inputs: &Stage2OverlayBuildInputs<'_>) -> Result<String, KexecError> {
    let mut env_lines = vec![format!(
        "GL_FH_FACTORY_SECTOR0={FLASH_HELPER_DATA_DIR}/factory-sector0.bin"
    )];
    if let Some(stock_sha) = inputs.expected_stock_sha256 {
        env_lines.push(format!("GL_FH_EXPECTED_STOCK_SHA256={stock_sha}"));
    }
    match &inputs.action {
        Stage2OverlayAction::Menu {
            initial_screen,
            bench_stdin,
        } => {
            if !matches!(
                initial_screen.as_str(),
                "menu" | "confirm-install" | "confirm-restore" | "recovery"
            ) {
                return Err(KexecError::InvalidInput(format!(
                    "invalid --initial-screen `{initial_screen}` (expected menu, confirm-install, confirm-restore, or recovery)"
                )));
            }
            env_lines.push("GL_FH_ACTION=stage2-menu".to_string());
            env_lines.push(format!("GL_FH_INITIAL_SCREEN={initial_screen}"));
            if initial_screen == "confirm-install" {
                env_lines.push("GL_FH_CANCEL_EXITS_TO_STOCK=1".to_string());
            }
            if *bench_stdin {
                env_lines.push("GL_FH_BENCH_STDIN=1".to_string());
            }
        }
    }
    Ok(format!("{}\n", env_lines.join("\n")))
}

fn build_stage2_action_overlay(
    factory_sector0: &[u8; 512],
    action_env: &str,
) -> Result<Vec<u8>, KexecError> {
    build_newc_archive(&[
        CpioEntry {
            name: "gl-fh",
            mode: CPIO_MODE_DIR,
            data: &[],
        },
        CpioEntry {
            name: "gl-fh/factory-sector0.bin",
            mode: CPIO_MODE_REG_RO,
            data: factory_sector0,
        },
        CpioEntry {
            name: "gl-fh/action.env",
            mode: CPIO_MODE_REG_RO,
            data: action_env.as_bytes(),
        },
    ])
    .map_err(|e| KexecError::InvalidInput(e.to_string()))
}

/// Build the direct Bone-Stock `74.00.324A` -> Pure-Stock-`3.0.35` Stage 2 initrd.
pub fn build_stage2_overlay_initrd(
    inputs: &Stage2OverlayBuildInputs<'_>,
) -> Result<Stage2OverlayBuildResult, KexecError> {
    if inputs.stock_initrd.len() < 16 {
        return Err(KexecError::InvalidInput(
            "stock_initrd is empty or too small for Stage 2 overlay".to_string(),
        ));
    }
    validate_factory_sector0_for_helper(inputs.factory_sector0)?;

    if inputs.stage2_overlay.len() < 16
        || inputs.stage2_overlay.len() as u64 > MAX_STAGE2_OVERLAY_BYTES
    {
        return Err(KexecError::InvalidInput(format!(
            "stage2_overlay size {} outside [16, {MAX_STAGE2_OVERLAY_BYTES}]",
            inputs.stage2_overlay.len()
        )));
    }
    let overlay_is_newc = inputs.stage2_overlay.starts_with(b"070701")
        || inputs.stage2_overlay.starts_with(b"070702");
    let overlay_is_gzip = inputs.stage2_overlay.starts_with(&[0x1f, 0x8b]);
    if !overlay_is_newc && !overlay_is_gzip {
        return Err(KexecError::InvalidInput(
            "stage2_overlay must be a gzipped or uncompressed SVR4 newc CPIO archive".to_string(),
        ));
    }

    let action_env = build_stage2_action_env(inputs)?;
    let action_overlay = build_stage2_action_overlay(inputs.factory_sector0, &action_env)?;

    let pad1 = concat_pad_len(action_overlay.len());
    let (second, third) = if overlay_is_newc {
        (inputs.stage2_overlay, inputs.stock_initrd)
    } else {
        (inputs.stock_initrd, inputs.stage2_overlay)
    };
    let pad2 = concat_pad_len(second.len());
    let total_bytes = action_overlay
        .len()
        .checked_add(pad1)
        .and_then(|n| n.checked_add(second.len()))
        .and_then(|n| n.checked_add(pad2))
        .and_then(|n| n.checked_add(third.len()))
        .ok_or_else(|| {
            KexecError::InvalidInput("Stage 2 overlay initrd size overflow".to_string())
        })?;
    if total_bytes > MAX_STOCK_INITRD_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "Stage 2 overlay initrd {total_bytes} bytes exceeds max {MAX_STOCK_INITRD_BYTES}"
        )));
    }

    let mut initrd = Vec::with_capacity(total_bytes);
    initrd.extend_from_slice(&action_overlay);
    initrd.resize(initrd.len() + pad1, 0);
    initrd.extend_from_slice(second);
    initrd.resize(initrd.len() + pad2, 0);
    initrd.extend_from_slice(third);

    let initrd_sha256 = Sha256::hash_bytes(&initrd);
    Ok(Stage2OverlayBuildResult {
        initrd,
        action_overlay_bytes: action_overlay.len(),
        stage2_overlay_bytes: inputs.stage2_overlay.len(),
        total_bytes,
        initrd_sha256,
    })
}
