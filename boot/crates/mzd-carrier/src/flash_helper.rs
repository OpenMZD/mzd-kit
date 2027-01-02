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

/// Stage 2 interactive PID-1 executable path inside `stage2-overlay.cpio[.gz]`.
pub const STAGE2_INIT_PATH: &str = "/mzd-boot";
/// Dedicated overlay directory (disjoint from all 55 entries in Stock 3.0.35's initrd).
pub const FLASH_HELPER_DATA_DIR: &str = "/gl-fh";
/// Maximum bounded size for `stage2-overlay.cpio[.gz]` (`12 MiB`).
pub const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

const CPIO_NEWC_HDR_LEN: usize = 110;
const CPIO_MODE_DIR: u32 = 0o040_755;
const CPIO_MODE_REG_RO: u32 = 0o100_444;

const fn align4(n: usize) -> usize {
    (n + 3) & !3
}

fn validate_scratch_dev_hint(raw: &str) -> Result<(), KexecError> {
    let valid = raw.starts_with("/dev/sd")
        && raw.len() >= 8
        && raw.len() <= 9
        && matches!(raw.as_bytes()[7], b'a'..=b'd')
        && (raw.len() == 8 || matches!(raw.as_bytes()[8], b'1'..=b'4'));
    if !valid {
        return Err(KexecError::InvalidInput(format!(
            "invalid --scratch-dev `{raw}` (expected /dev/sd[a-d] or /dev/sd[a-d][1-4])"
        )));
    }
    Ok(())
}

/// Validate a 512-byte factory Stock 3.0.35 sector-0 `TOOB` dynamically against `Ffx00Layout`
/// invariants (accepting `74.00.324A` `7,784` sectors, 4A ADR `74.00.333A` `7,786` / `7,791`
/// sectors, and any other valid factory Stock layout while rejecting Stage 1 / Option A2 tables).
pub fn validate_factory_sector0_for_helper(sector0: &[u8; 512]) -> Result<(), KexecError> {
    const STOCK_KERNEL_MAX_START_SECTOR: u32 = 512;
    const STOCK_TAIL_GUARD_SECTORS: u32 = 5;
    const FFX00_MAX_SAFE_END_SECTORS: u32 = 262_144 - 64;

    let magic = u32::from_le_bytes(sector0[0..4].try_into().unwrap());
    if magic != 0x424f_4f54 {
        return Err(KexecError::InvalidInput(format!(
            "factory sector 0 missing TOOB magic (got 0x{magic:08x})"
        )));
    }
    let count = u32::from_le_bytes(sector0[4..8].try_into().unwrap()) as usize;
    if count == 0 || count > 22 {
        return Err(KexecError::InvalidInput(format!(
            "factory sector 0 invalid entry count {count}"
        )));
    }
    let mut has_kernel = false;
    let mut max_end_excl = 0u32;
    for i in 0..count {
        let off = 0x40 + i * 20;
        let kind = u32::from_le_bytes(sector0[off..off + 4].try_into().unwrap());
        let esz = u32::from_le_bytes(sector0[off + 4..off + 8].try_into().unwrap());
        let payload_bytes = u32::from_le_bytes(sector0[off + 8..off + 12].try_into().unwrap());
        let start = u32::from_le_bytes(sector0[off + 12..off + 16].try_into().unwrap());
        let nsec = u32::from_le_bytes(sector0[off + 16..off + 20].try_into().unwrap());
        let end = start
            .checked_add(nsec)
            .ok_or_else(|| KexecError::InvalidInput("factory sector 0 overflow".to_string()))?;
        if esz != 20
            || start < 1
            || nsec == 0
            || payload_bytes == 0
            || u64::from(payload_bytes) > u64::from(nsec) * 512
            || end > FFX00_MAX_SAFE_END_SECTORS
        {
            return Err(KexecError::InvalidInput(format!(
                "factory sector 0 entry[{i}] invalid geometry [{start}..{end}) payload={payload_bytes}"
            )));
        }
        if kind == 0 {
            if start >= STOCK_KERNEL_MAX_START_SECTOR {
                return Err(KexecError::InvalidInput(format!(
                    "factory sector 0 type=0 kernel starts at {start} >= {STOCK_KERNEL_MAX_START_SECTOR} (not a factory Stock TOOB)"
                )));
            }
            has_kernel = true;
        }
        max_end_excl = max_end_excl.max(end);
    }
    if !has_kernel {
        return Err(KexecError::InvalidInput(
            "factory sector 0 missing type=0 kernel entry".to_string(),
        ));
    }
    if max_end_excl.saturating_add(STOCK_TAIL_GUARD_SECTORS) >= FFX00_MAX_SAFE_END_SECTORS {
        return Err(KexecError::InvalidInput(format!(
            "factory sector 0 end {max_end_excl} leaves insufficient IBC tail headroom"
        )));
    }
    Ok(())
}

fn append_newc_entry(out: &mut Vec<u8>, ino: u32, mode: u32, nlink: u32, name: &str, data: &[u8]) {
    let name_bytes = name.as_bytes();
    let namesize = name_bytes.len() + 1;
    let filesize = data.len();
    let hdr = format!(
        "070701{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}{:08x}",
        ino,
        mode,
        0u32,
        0u32,
        nlink,
        0u32,
        filesize as u32,
        0u32,
        0u32,
        0u32,
        0u32,
        namesize as u32,
        0u32,
    );
    debug_assert_eq!(hdr.len(), CPIO_NEWC_HDR_LEN);
    out.extend_from_slice(hdr.as_bytes());
    out.extend_from_slice(name_bytes);
    out.push(0);
    let hdr_pad = align4(CPIO_NEWC_HDR_LEN + namesize) - (CPIO_NEWC_HDR_LEN + namesize);
    out.resize(out.len() + hdr_pad, 0);
    out.extend_from_slice(data);
    let data_pad = align4(filesize) - filesize;
    out.resize(out.len() + data_pad, 0);
}

/// Requested direct Pure-Stock-`3.0.35` Stage 2 overlay action (`#37 + #38`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Stage2OverlayAction {
    /// Launch interactive `/mzd-boot` Stage 2 UI on Stock `3.0.35` `/dev/fb0`.
    Menu {
        initial_screen: String,
        bench_stdin: bool,
    },
    /// Directly resume/execute `path-a-uninstall` via `/mzd-boot` inside Stock `3.0.35` PID 1.
    PathAUninstall {
        os_name: Option<String>,
        scratch_dev: Option<String>,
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
    pub stage2_overlay_sha256: Digest,
    pub factory_sector0_sha256: Digest,
}

fn sanitize_stage2_os_name(raw: Option<&str>) -> Option<String> {
    raw.and_then(|s| {
        let cleaned: String = s
            .trim()
            .chars()
            .filter(|c| {
                c.is_ascii()
                    && (0x20..=0x7e).contains(&(*c as u32))
                    && !matches!(c, '\'' | '"' | '`' | '$' | '\\' | ';' | '|' | '&')
            })
            .take(40)
            .collect();
        if cleaned.is_empty() {
            None
        } else {
            Some(cleaned)
        }
    })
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
        Stage2OverlayAction::PathAUninstall {
            os_name,
            scratch_dev,
        } => {
            if let Some(dev) = scratch_dev {
                validate_scratch_dev_hint(dev)?;
            }
            env_lines.push("GL_FH_ACTION=path-a-uninstall".to_string());
            if let Some(name) = sanitize_stage2_os_name(os_name.as_deref()) {
                env_lines.push(format!("GL_FH_OS_NAME={name}"));
            }
            if let Some(dev) = scratch_dev {
                env_lines.push(format!("GL_FH_SCRATCH_DEV={dev}"));
            }
        }
    }
    Ok(format!("{}\n", env_lines.join("\n")))
}

fn build_stage2_action_overlay(factory_sector0: &[u8; 512], action_env: &str) -> Vec<u8> {
    let mut overlay = Vec::with_capacity(2048);
    let mut ino = 1u32;
    let mut add = |mode: u32, nlink: u32, name: &str, data: &[u8]| {
        append_newc_entry(&mut overlay, ino, mode, nlink, name, data);
        ino = ino.wrapping_add(1);
    };
    add(CPIO_MODE_DIR, 2, "gl-fh", &[]);
    add(
        CPIO_MODE_REG_RO,
        1,
        "gl-fh/factory-sector0.bin",
        factory_sector0,
    );
    add(
        CPIO_MODE_REG_RO,
        1,
        "gl-fh/action.env",
        action_env.as_bytes(),
    );
    append_newc_entry(&mut overlay, 0, 0, 1, "TRAILER!!!", &[]);
    overlay
}

/// Build the direct Bone-Stock `74.00.324A` -> Pure-Stock-`3.0.35` Stage 2 initrd combining:
/// 1. Tiny uncompressed `newc` action overlay (`/gl-fh/factory-sector0.bin` + `/gl-fh/action.env`)
/// 2. Verified Stock `3.0.35` `stock_initrd` (carrying the vehicle's own FlashFX modules)
/// 3. Verified `stage2-overlay.cpio[.gz]` (carrying `/mzd-boot`, `/bin/mzd-carrier`, and
///    `/lib/mzd-boot/oc_kexec_jump.ko`)
///
/// Ordering honors Linux `3.0.35` `init/initramfs.c::unpack_to_rootfs`: uncompressed `newc`
/// segments precede gzip streams whenever possible, and gzipped `stage2-overlay.cpio.gz` follows
/// `stock_initrd` with 4-byte zero padding (matching `#38` Stage 1's exact concatenation order).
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

    let factory_sector0_sha256 = Sha256::hash_bytes(inputs.factory_sector0);
    let stage2_overlay_sha256 = Sha256::hash_bytes(inputs.stage2_overlay);
    let action_env = build_stage2_action_env(inputs)?;
    let action_overlay = build_stage2_action_overlay(inputs.factory_sector0, &action_env);

    let pad1 = align4(action_overlay.len()) - action_overlay.len();
    let (second, third) = if overlay_is_newc {
        (inputs.stage2_overlay, inputs.stock_initrd)
    } else {
        (inputs.stock_initrd, inputs.stage2_overlay)
    };
    let pad2 = align4(second.len()) - second.len();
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
        stage2_overlay_sha256,
        factory_sector0_sha256,
    })
}
