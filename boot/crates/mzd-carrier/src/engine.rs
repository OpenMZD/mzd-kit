// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-brick `.mzd` OS bundle chainload orchestrator (`dry_run` and `execute_boot`).
//!
//! Enforces the full zero-brick safety contract:
//! 1. Open `.mzd` archive (`O_NOFOLLOW`) and parse embedded `manifest.toml` schema v2 (`< 1 ms`).
//! 2. Check FMVSS 111 Reverse GPIO interlock (`defer_on_reverse`) and early-boot
//!    escape hatch (`hold-back`) BEFORE burning an attempt or hashing payloads.
//! 3. Check persisted anti-bootloop attempt budget unless `--no-bootloop-track` is set.
//! 4. Verify SHA-256 of all declared `.mzd` payloads from the exact same open FD (zero reopen
//!    TOCTOU), then close the archive before storage quiesce.
//! 5. Re-check Reverse + Escape Hatch, then atomically decrement & `fsync` `cmu-boot.state`.
//! 6. Quiesce storage (`sync()` + `MS_REMOUNT | MS_RDONLY` on `/tmp/mnt/data_persist`) and
//!    stage `GLK2` payload in DDR3.
//! 7. Final Reverse interlock check, then `SYS_init_module(oc_kexec_jump.ko)`.

use crate::manifest::{BootManifest, EscapeHatch, PayloadKind};
use crate::platform::{ChainloadPlatform, KexecRequest};
use crate::stager::{
    StagedSummary, module_supports_glk2_cached, module_supports_glk2_dtb_r2,
    module_supports_ibc_emu, prepare_cached_stage_payload_with_initramfs,
};
use crate::state::{self, BootState, BootStatus, STATE_SCHEMA_V1, StateError};
use crate::verify::{self, VerificationReport, VerifiedBootPayloads, VerifyError};
use mzd_boot_kexec::kexec::{KexecError, MzdBundleReader};
use std::fmt;
use std::path::Path;

/// Structured reason why the chainloader chose to fall through to stock Mazda Connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallthroughReason {
    BundleOpen(KexecError),
    Integrity(VerifyError),
    AttemptsExhausted { max_attempts: u32, boot_count: u64 },
    CorruptState(String),
    ReverseEngaged,
    ReverseProbeFailed(String),
    EscapeHatchTriggered(EscapeHatch),
    EscapeProbeFailed(String),
    SkipOnceRequested,
    StatePersistFailed(String),
    StorageQuiesceFailed(String),
    KernelStagingFailed(String),
    KexecFailed(String),
}

impl FallthroughReason {
    /// Deterministic process exit code for carrier hook integration.
    pub fn exit_code(&self) -> i32 {
        match self {
            Self::BundleOpen(_) => 10,
            Self::Integrity(_) => 11,
            Self::AttemptsExhausted { .. } | Self::CorruptState(_) => 12,
            Self::ReverseEngaged | Self::ReverseProbeFailed(_) => 13,
            Self::EscapeHatchTriggered(_)
            | Self::EscapeProbeFailed(_)
            | Self::SkipOnceRequested => 14,
            Self::StatePersistFailed(_)
            | Self::StorageQuiesceFailed(_)
            | Self::KernelStagingFailed(_)
            | Self::KexecFailed(_) => 15,
        }
    }

    pub fn code_label(&self) -> &'static str {
        match self {
            Self::BundleOpen(_) => "MANIFEST_INVALID",
            Self::Integrity(_) => "INTEGRITY_FAILED",
            Self::AttemptsExhausted { .. } => "ATTEMPTS_EXHAUSTED",
            Self::CorruptState(_) => "STATE_CORRUPT",
            Self::ReverseEngaged => "REVERSE_ENGAGED",
            Self::ReverseProbeFailed(_) => "REVERSE_PROBE_FAILED",
            Self::EscapeHatchTriggered(_) => "ESCAPE_HATCH_TRIGGERED",
            Self::EscapeProbeFailed(_) => "ESCAPE_PROBE_FAILED",
            Self::SkipOnceRequested => "SKIP_ONCE_REQUESTED",
            Self::StatePersistFailed(_) => "STATE_PERSIST_FAILED",
            Self::StorageQuiesceFailed(_) => "STORAGE_QUIESCE_FAILED",
            Self::KernelStagingFailed(_) => "KERNEL_STAGING_FAILED",
            Self::KexecFailed(_) => "KEXEC_FAILED",
        }
    }
}

impl fmt::Display for FallthroughReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BundleOpen(e) => write!(f, "OS bundle open/manifest validation failed: {e}"),
            Self::Integrity(e) => write!(f, "payload integrity check failed: {e}"),
            Self::AttemptsExhausted {
                max_attempts,
                boot_count,
            } => write!(
                f,
                "anti-bootloop attempts exhausted (0/{max_attempts} remaining after {boot_count} boot(s))"
            ),
            Self::CorruptState(msg) => write!(f, "corrupt boot state: {msg}"),
            Self::ReverseEngaged => {
                write!(f, "Reverse gear GPIO asserted (FMVSS 111 defer_on_reverse)")
            }
            Self::ReverseProbeFailed(msg) => {
                write!(
                    f,
                    "Reverse gear GPIO unreadable (FMVSS 111 fail-closed): {msg}"
                )
            }
            Self::EscapeHatchTriggered(h) => {
                write!(f, "escape hatch `{h}` asserted by user")
            }
            Self::EscapeProbeFailed(msg) => write!(f, "escape hatch probe failed: {msg}"),
            Self::SkipOnceRequested => write!(
                f,
                "one-shot skip_next_boot requested (Reboot to Stock Mazda); cleared for next ignition"
            ),
            Self::StatePersistFailed(msg) => {
                write!(f, "failed to persist/fsync decremented boot counter: {msg}")
            }
            Self::StorageQuiesceFailed(msg) => write!(f, "storage quiesce failed: {msg}"),
            Self::KernelStagingFailed(msg) => write!(f, "DDR3 kernel staging failed: {msg}"),
            Self::KexecFailed(msg) => write!(f, "kexec module handoff failed: {msg}"),
        }
    }
}

/// Result of `dry_run` (zero side effects on disk or hardware).
#[derive(Debug)]
pub enum DryRunOutcome {
    WouldChainload {
        manifest: Box<BootManifest>,
        report: VerificationReport,
        existing_state: Option<BootState>,
        planned_state: BootState,
        reset_for_new_manifest: bool,
    },
    WouldFallthrough {
        reason: FallthroughReason,
        manifest: Option<Box<BootManifest>>,
    },
}

/// Result of `execute_boot`.
#[derive(Debug)]
pub enum BootOutcome {
    /// `SYS_init_module` returned `Ok(())` (in production on ARMv7, jump never returns).
    Chainloaded {
        manifest: Box<BootManifest>,
        report: VerificationReport,
        persisted_state: BootState,
        staged_summary: Option<StagedSummary>,
    },
    /// Safely declined kexec -> fall through to stock Mazda Connect.
    FallthroughToStock { reason: FallthroughReason },
}

pub(crate) fn mzd_parent_dir(mzd_path: &Path) -> &Path {
    mzd_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn plan_dry_run_state(
    boot_dir: &Path,
    manifest: &BootManifest,
    platform: &dyn ChainloadPlatform,
) -> Result<(Option<BootState>, BootState, bool), FallthroughReason> {
    if platform.skip_bootloop_tracking() {
        return Ok((
            None,
            BootState {
                schema: STATE_SCHEMA_V1,
                status: BootStatus::Settled,
                remaining_attempts: manifest.safety.max_unsettled_boots,
                max_attempts: manifest.safety.max_unsettled_boots,
                boot_count: 0,
                manifest_sha256: Some(manifest.fingerprint()),
                skip_next_boot: false,
            },
            false,
        ));
    }
    let existing_state = state::load_state(boot_dir).map_err(map_state_error)?;
    if existing_state.as_ref().is_some_and(|st| st.skip_next_boot) {
        return Err(FallthroughReason::SkipOnceRequested);
    }
    let plan =
        state::plan_next_attempt(existing_state.as_ref(), manifest).map_err(map_state_error)?;
    Ok((existing_state, plan.next_state, plan.reset_for_new_manifest))
}

/// Evaluate the full chainload policy directly against a single-file `.mzd` OS bundle
/// with zero writes to disk or hardware.
pub fn dry_run(mzd_path: &Path, platform: &mut dyn ChainloadPlatform) -> DryRunOutcome {
    let mut reader = match MzdBundleReader::open(mzd_path) {
        Ok(r) => r,
        Err(e) => {
            return DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::BundleOpen(e),
                manifest: None,
            };
        }
    };
    let manifest = reader.manifest().clone();

    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return DryRunOutcome::WouldFallthrough {
            reason,
            manifest: Some(Box::new(manifest)),
        };
    }

    let boot_dir = mzd_parent_dir(mzd_path);
    let (existing_state, planned_state, reset_for_new_manifest) =
        match plan_dry_run_state(boot_dir, &manifest, platform) {
            Ok(v) => v,
            Err(reason) => {
                return DryRunOutcome::WouldFallthrough {
                    reason,
                    manifest: Some(Box::new(manifest)),
                };
            }
        };

    let report = match verify::verify_mzd_streaming_from_reader(mzd_path, &mut reader) {
        Ok(r) => r,
        Err(e) => {
            return DryRunOutcome::WouldFallthrough {
                reason: FallthroughReason::Integrity(e),
                manifest: Some(Box::new(manifest)),
            };
        }
    };

    DryRunOutcome::WouldChainload {
        manifest: Box::new(manifest),
        report,
        existing_state,
        planned_state,
        reset_for_new_manifest,
    }
}

/// Execute the complete zero-brick chainload contract directly from a single-file `.mzd` OS bundle.
pub fn execute_boot(
    mzd_path: &Path,
    module_params: &str,
    platform: &mut dyn ChainloadPlatform,
) -> BootOutcome {
    // 1. Open `.mzd` ZIP and parse embedded `manifest.toml` (< 1 ms, no payload reads yet).
    let mut reader = match MzdBundleReader::open(mzd_path) {
        Ok(r) => r,
        Err(e) => {
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::BundleOpen(e),
            };
        }
    };
    let manifest = reader.manifest().clone();

    // 2. Check Reverse GPIO (FMVSS 111) & Escape Hatch BEFORE burning an attempt or hashing.
    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

    // 3. Check persisted anti-bootloop attempt budget unless `--no-bootloop-track` is set.
    let boot_dir = mzd_parent_dir(mzd_path);
    let skip_bootloop = platform.skip_bootloop_tracking();
    let next_state = match plan_boot_attempt(boot_dir, &manifest, skip_bootloop) {
        Ok(st) => st,
        Err(reason) => return BootOutcome::FallthroughToStock { reason },
    };

    // 4. Verify & load payloads from the exact same open `.mzd` descriptor (zero reopen TOCTOU),
    //    then drop `reader` immediately so no open FD pins the USB mount during quiesce.
    let loaded = match verify::verify_and_load_mzd_boot_payloads_from_reader(mzd_path, &mut reader)
    {
        Ok(v) => v,
        Err(e) => {
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::Integrity(e),
            };
        }
    };
    drop(reader);

    finish_boot_handoff(
        boot_dir,
        manifest,
        loaded,
        next_state,
        skip_bootloop,
        module_params,
        platform,
    )
}

fn finish_boot_handoff(
    boot_dir: &Path,
    manifest: BootManifest,
    loaded: VerifiedBootPayloads,
    next_state: BootState,
    skip_bootloop: bool,
    module_params: &str,
    platform: &mut dyn ChainloadPlatform,
) -> BootOutcome {
    let report = loaded.report;
    let module_bytes = loaded.module_bytes;
    let staged_buffers = loaded.staged_buffers;
    let initramfs_path = loaded.initramfs_path;

    // 4a. Fail closed BEFORE burning an attempt or quiescing storage if --ibc-emu was requested
    //     with an incompatible module or external initramfs.
    if let Err(reason) = validate_ibc_emu_preconditions(&module_bytes, &staged_buffers, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

    // 4b. Re-check Reverse + Escape Hatch AFTER multi-second payload hashing and BEFORE
    //     burning an anti-bootloop attempt (closes FMVSS 111 Reverse TOCTOU race!).
    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

    // 5. ATOMIC COMMIT POINT: decrement & fsync (file + parent dir) BEFORE quiesce & kexec
    //    (skipped for explicit interactive `--no-bootloop-track` launches).
    if !skip_bootloop && let Err(e) = state::save_state_atomic(boot_dir, &next_state) {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StatePersistFailed(e.to_string()),
        };
    }

    // 6. Clean storage quiesce: sync() + remount /tmp/mnt/data_persist RO.
    if let Err(e) = platform.quiesce_storage() {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StorageQuiesceFailed(e.to_string()),
        };
    }

    // 6a. GLK2 cached staging for `oc_kexec_jump.ko`.
    let (vault_staged, staged_summary) =
        match stage_for_glk2(boot_dir, &module_bytes, staged_buffers, platform) {
            Ok(staged) => staged,
            Err(reason) => return BootOutcome::FallthroughToStock { reason },
        };

    // 6b. Final FMVSS 111 Reverse check immediately BEFORE SYS_init_module!
    if let Some(reason) = check_final_reverse_interlock(&manifest, platform) {
        rollback_staged_boot(platform, vault_staged, true);
        return BootOutcome::FallthroughToStock { reason };
    }

    // 7. Invoke SYS_init_module(oc_kexec*.ko) with exact verified module bytes.
    let req = KexecRequest {
        module_bytes: &module_bytes,
        module_path: payload_path(&report, PayloadKind::KexecModule),
        kernel_path: payload_path(&report, PayloadKind::Kernel),
        dtb_path: payload_path(&report, PayloadKind::Dtb),
        initramfs_path: initramfs_path.as_deref(),
        cmdline: manifest.cmdline.as_deref(),
        module_params,
    };

    if let Err(e) = platform.kexec_load_module(&req) {
        rollback_staged_boot(platform, vault_staged, true);
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(e.to_string()),
        };
    }

    BootOutcome::Chainloaded {
        manifest: Box::new(manifest),
        report,
        persisted_state: next_state,
        staged_summary: Some(staged_summary),
    }
}

fn plan_boot_attempt(
    boot_dir: &Path,
    manifest: &BootManifest,
    skip_bootloop: bool,
) -> Result<BootState, FallthroughReason> {
    if skip_bootloop {
        return Ok(BootState {
            schema: STATE_SCHEMA_V1,
            status: BootStatus::Settled,
            remaining_attempts: manifest.safety.max_unsettled_boots,
            max_attempts: manifest.safety.max_unsettled_boots,
            boot_count: 0,
            manifest_sha256: Some(manifest.fingerprint()),
            skip_next_boot: false,
        });
    }
    let existing_state = state::load_state(boot_dir).map_err(map_state_error)?;
    if let Some(ref st) = existing_state
        && st.skip_next_boot
    {
        state::clear_skip_once(boot_dir, st)
            .map_err(|e| FallthroughReason::StatePersistFailed(e.to_string()))?;
        return Err(FallthroughReason::SkipOnceRequested);
    }
    state::plan_next_attempt(existing_state.as_ref(), manifest)
        .map(|p| p.next_state)
        .map_err(map_state_error)
}

fn validate_ibc_emu_preconditions(
    module_bytes: &[u8],
    staged_buffers: &verify::StagedBootBuffers,
    platform: &dyn ChainloadPlatform,
) -> Result<(), FallthroughReason> {
    if platform.ibc_emu_mode().is_enabled() && !module_supports_ibc_emu(module_bytes) {
        return Err(FallthroughReason::KernelStagingFailed(
            "kexec_module does not advertise glkx_ibc_emu=1; refusing --ibc-emu boot".to_string(),
        ));
    }
    if platform.ibc_emu_mode().is_enabled() && staged_buffers.initramfs_bytes.is_some() {
        return Err(FallthroughReason::KernelStagingFailed(
            "external manifest.initramfs is unsupported with --ibc-emu; use embedded-initrd zImage"
                .to_string(),
        ));
    }
    Ok(())
}

fn stage_for_glk2(
    boot_dir: &Path,
    module_bytes: &[u8],
    staged_buffers: verify::StagedBootBuffers,
    platform: &mut dyn ChainloadPlatform,
) -> Result<(bool, StagedSummary), FallthroughReason> {
    let vault_staged = match platform.stage_vault_for_boot(boot_dir) {
        Ok(bytes) => bytes > 0,
        Err(e) => {
            eprintln!(
                "WARN: stage_vault_for_boot failed ({e}); proceeding with /dev/sda4 fallback"
            );
            false
        }
    };

    if !module_supports_glk2_cached(module_bytes) {
        eprintln!(
            "WARN: kexec_module does not advertise glkx_abi=v2_cached; continuing with GLK2 handoff"
        );
    }
    if staged_buffers.initramfs_bytes.is_some() && !module_supports_glk2_dtb_r2(module_bytes) {
        eprintln!(
            "WARN: kexec_module does not advertise glkx_dtb_r2=1; if booting a CONFIG_ARM_ATAG_DTB_COMPAT=y kernel, rebuild oc_kexec_jump.ko so stale 0x10000100 ATAGs cannot override linux,initrd-start"
        );
    }

    match prepare_cached_stage_payload_with_initramfs(
        staged_buffers.kernel_bytes,
        &staged_buffers.dtb_bytes,
        staged_buffers.initramfs_bytes.as_deref(),
        platform.extra_cmdline(),
        platform.ibc_emu_mode(),
    )
    .map_err(|e| e.to_string())
    .and_then(|(stage_plan, prepared)| {
        platform
            .stage_kernel_cached_v2(prepared, &stage_plan)
            .map_err(|e| e.to_string())
    }) {
        Ok(summary) => Ok((vault_staged, summary)),
        Err(msg) => {
            rollback_staged_boot(platform, vault_staged, true);
            Err(FallthroughReason::KernelStagingFailed(msg))
        }
    }
}

fn check_final_reverse_interlock(
    manifest: &BootManifest,
    platform: &mut dyn ChainloadPlatform,
) -> Option<FallthroughReason> {
    if !manifest.safety.defer_on_reverse {
        return None;
    }
    match platform.is_reverse_engaged() {
        Ok(true) => Some(FallthroughReason::ReverseEngaged),
        Ok(false) => None,
        Err(e) => Some(FallthroughReason::ReverseProbeFailed(e.to_string())),
    }
}

fn rollback_staged_boot(
    platform: &mut dyn ChainloadPlatform,
    vault_staged: bool,
    clear_kernel: bool,
) {
    if vault_staged {
        let _ = platform.clear_staged_vault();
    }
    if clear_kernel {
        let _ = platform.clear_staged_kernel();
    }
    let _ = platform.restore_storage();
}

fn check_safety_interlocks(
    manifest: &BootManifest,
    platform: &mut dyn ChainloadPlatform,
) -> Option<FallthroughReason> {
    if manifest.safety.defer_on_reverse {
        match platform.is_reverse_engaged() {
            Ok(true) => return Some(FallthroughReason::ReverseEngaged),
            Ok(false) => {}
            Err(e) => return Some(FallthroughReason::ReverseProbeFailed(e.to_string())),
        }
    }

    if manifest.safety.escape_hatch != EscapeHatch::None {
        match platform.is_escape_hatch_triggered(manifest.safety.escape_hatch) {
            Ok(true) => {
                return Some(FallthroughReason::EscapeHatchTriggered(
                    manifest.safety.escape_hatch,
                ));
            }
            Ok(false) => {}
            Err(e) => return Some(FallthroughReason::EscapeProbeFailed(e.to_string())),
        }
    }

    None
}

fn map_state_error(err: StateError) -> FallthroughReason {
    match err {
        StateError::Exhausted {
            max_attempts,
            boot_count,
        } => FallthroughReason::AttemptsExhausted {
            max_attempts,
            boot_count,
        },
        StateError::InvalidPolicy { reason } => FallthroughReason::CorruptState(reason),
        StateError::Corrupt { path, reason } => {
            FallthroughReason::CorruptState(format!("{}: {reason}", path.display()))
        }
        StateError::Io { path, detail } => {
            FallthroughReason::CorruptState(format!("{}: {detail}", path.display()))
        }
    }
}

fn payload_path(report: &VerificationReport, kind: PayloadKind) -> &Path {
    report
        .payloads
        .iter()
        .find(|p| p.kind == kind)
        .expect("VerificationReport always includes active boot payloads")
        .resolved_path
        .as_path()
}
