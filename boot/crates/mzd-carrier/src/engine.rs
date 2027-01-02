// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-brick `.mzd` OS bundle chainload orchestrator (`dry_run` and `execute_boot`).

use crate::manifest::{BootManifest, EscapeHatch, PayloadKind};
use crate::platform::{CarrierPlatform, KexecRequest};
use crate::stager::{
    StagedSummary, module_supports_glk2_cached, module_supports_glk2_dtb_r2,
    prepare_cached_stage_payload_with_initramfs,
};
use crate::verify::{self, VerificationReport, VerifiedBootPayloads, VerifyError};
use mzd_boot_kexec::kexec::{KexecError, MzdBundleReader};
use std::fmt;
use std::path::Path;

/// Structured reason why the chainloader chose to fall through to stock Mazda Connect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FallthroughReason {
    BundleOpen(KexecError),
    Integrity(VerifyError),
    ReverseEngaged,
    ReverseProbeFailed(String),
    EscapeHatchTriggered(EscapeHatch),
    EscapeProbeFailed(String),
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
            Self::ReverseEngaged | Self::ReverseProbeFailed(_) => 13,
            Self::EscapeHatchTriggered(_) | Self::EscapeProbeFailed(_) => 14,
            Self::StorageQuiesceFailed(_) | Self::KernelStagingFailed(_) | Self::KexecFailed(_) => {
                15
            }
        }
    }

    pub fn code_label(&self) -> &'static str {
        match self {
            Self::BundleOpen(_) => "MANIFEST_INVALID",
            Self::Integrity(_) => "INTEGRITY_FAILED",
            Self::ReverseEngaged => "REVERSE_ENGAGED",
            Self::ReverseProbeFailed(_) => "REVERSE_PROBE_FAILED",
            Self::EscapeHatchTriggered(_) => "ESCAPE_HATCH_TRIGGERED",
            Self::EscapeProbeFailed(_) => "ESCAPE_PROBE_FAILED",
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
    },
    WouldFallthrough {
        reason: FallthroughReason,
        manifest: Option<Box<BootManifest>>,
    },
}

/// Result of `execute_boot`.
#[derive(Debug)]
pub enum BootOutcome {
    Chainloaded {
        manifest: Box<BootManifest>,
        report: VerificationReport,
        staged_summary: Option<StagedSummary>,
    },
    FallthroughToStock {
        reason: FallthroughReason,
    },
}

/// Evaluate the full chainload policy directly against a single-file `.mzd` OS bundle
/// with zero writes to disk or hardware.
pub fn dry_run(mzd_path: &Path, platform: &mut CarrierPlatform) -> DryRunOutcome {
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
    }
}

/// Execute the complete zero-brick chainload contract directly from a single-file `.mzd` OS bundle.
pub fn execute_boot(
    mzd_path: &Path,
    module_params: &str,
    platform: &mut CarrierPlatform,
) -> BootOutcome {
    let mut reader = match MzdBundleReader::open(mzd_path) {
        Ok(r) => r,
        Err(e) => {
            return BootOutcome::FallthroughToStock {
                reason: FallthroughReason::BundleOpen(e),
            };
        }
    };
    let manifest = reader.manifest().clone();

    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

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

    finish_boot_handoff(manifest, loaded, module_params, platform)
}

fn finish_boot_handoff(
    manifest: BootManifest,
    loaded: VerifiedBootPayloads,
    module_params: &str,
    platform: &mut CarrierPlatform,
) -> BootOutcome {
    let report = loaded.report;
    let module_bytes = loaded.module_bytes;
    let staged_buffers = loaded.staged_buffers;

    if let Some(reason) = check_safety_interlocks(&manifest, platform) {
        return BootOutcome::FallthroughToStock { reason };
    }

    if let Err(e) = platform.quiesce_storage() {
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::StorageQuiesceFailed(e.to_string()),
        };
    }

    let staged_summary = match stage_for_glk2(&module_bytes, staged_buffers, platform) {
        Ok(staged) => staged,
        Err(reason) => return BootOutcome::FallthroughToStock { reason },
    };

    if let Some(reason) = check_final_reverse_interlock(&manifest, platform) {
        rollback_staged_boot(platform, true);
        return BootOutcome::FallthroughToStock { reason };
    }

    let req = KexecRequest {
        module_bytes: &module_bytes,
        module_path: payload_path(&report, PayloadKind::KexecModule),
        module_params,
    };

    if let Err(e) = platform.kexec_load_module(&req) {
        rollback_staged_boot(platform, true);
        return BootOutcome::FallthroughToStock {
            reason: FallthroughReason::KexecFailed(e.to_string()),
        };
    }

    BootOutcome::Chainloaded {
        manifest: Box::new(manifest),
        report,
        staged_summary: Some(staged_summary),
    }
}

fn stage_for_glk2(
    module_bytes: &[u8],
    staged_buffers: verify::StagedBootBuffers,
    platform: &mut CarrierPlatform,
) -> Result<StagedSummary, FallthroughReason> {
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
    )
    .map_err(|e| e.to_string())
    .and_then(|(stage_plan, prepared)| {
        platform
            .stage_kernel_cached_v2(prepared, &stage_plan)
            .map_err(|e| e.to_string())
    }) {
        Ok(summary) => Ok(summary),
        Err(msg) => {
            rollback_staged_boot(platform, true);
            Err(FallthroughReason::KernelStagingFailed(msg))
        }
    }
}

fn check_final_reverse_interlock(
    manifest: &BootManifest,
    platform: &mut CarrierPlatform,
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

fn rollback_staged_boot(platform: &mut CarrierPlatform, clear_kernel: bool) {
    if clear_kernel {
        let _ = platform.clear_staged_kernel();
    }
    let _ = platform.restore_storage();
}

fn check_safety_interlocks(
    manifest: &BootManifest,
    platform: &mut CarrierPlatform,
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

fn payload_path(report: &VerificationReport, kind: PayloadKind) -> &Path {
    report
        .payloads
        .iter()
        .find(|p| p.kind == kind)
        .expect("VerificationReport always includes active boot payloads")
        .resolved_path
        .as_path()
}
