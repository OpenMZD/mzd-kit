// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-pass `.mzd` OS bundle verification and `GLK2` boot payload loader delegating directly
//! to [`mzd_boot_kexec::kexec::MzdBundleReader`].

use crate::manifest::{BootManifest, PayloadKind, SafeRelPath};
use crate::sha256::Digest;
use crate::stager::{
    MAX_STAGED_JUMP_MODULE_BYTES, MAX_STAGED_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, StageError,
    plan_staged_payload_from_slices,
};
use mzd_boot_kexec::kexec::{KexecError, MzdBundleReader, VerifiedBundleReport};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

pub use mzd_boot_kexec::fdt::FDT_MAGIC;
pub use mzd_boot_kexec::zimage::{ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET};

/// ELF magic (`\x7fELF`) required at offset 0 for `kexec_module` (`boot/kexec.ko`).
pub const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];

/// Maximum decoupled `oc_kexec_jump.ko` size accepted into memory (512 KiB).
pub const MAX_KEXEC_MODULE_BYTES: u64 = MAX_STAGED_JUMP_MODULE_BYTES;
/// Maximum `zImage` kernel size (64 MiB).
pub const MAX_KERNEL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum compiled Device Tree Blob size (2 MiB, matching `mzd-boot-kexec`).
pub const MAX_DTB_BYTES: u64 = mzd_boot_kexec::fdt::FDT_MAX_BYTES as u64;
/// Maximum `initramfs.cpio.*` size (64 MiB).
pub const MAX_INITRAMFS_BYTES: u64 = mzd_boot_kexec::kexec::MAX_LINUX_INITRD_BYTES as u64;

/// Verified metadata for a single chainload payload inside a `.mzd` OS bundle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedPayload {
    pub kind: PayloadKind,
    pub rel_path: SafeRelPath,
    pub resolved_path: PathBuf,
    pub size_bytes: u64,
    pub sha256: Digest,
}

/// Complete integrity verification report for all declared `.mzd` payloads.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerificationReport {
    pub payloads: Vec<VerifiedPayload>,
    pub total_bytes: u64,
}

/// Failure during `.mzd` payload verification or `GLK2` staging preflight (always fail-closed).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum VerifyError {
    #[error("missing required payload `{kind}` in {}", path.display())]
    Missing { kind: PayloadKind, path: PathBuf },
    #[error("payload `{kind}` size {size} bytes exceeds safety limit of {limit} bytes")]
    TooLarge {
        kind: PayloadKind,
        size: u64,
        limit: u64,
    },
    #[error("failed to open OS bundle {}: {source}", path.display())]
    BundleOpen {
        path: PathBuf,
        #[source]
        source: KexecError,
    },
    #[error("bundle verification failed for {}: {source}", path.display())]
    Bundle {
        path: PathBuf,
        #[source]
        source: KexecError,
    },
}

/// SHA-256-verified in-memory `kernel` + `dtb` (+ optional external `initramfs`) buffers
/// prepared for zero-TOCTOU, single-pass DDR3 staging in `GLK2`.
#[derive(Debug, Clone)]
pub struct StagedBootBuffers {
    pub kernel_bytes: Vec<u8>,
    pub dtb_bytes: Vec<u8>,
    pub initramfs_bytes: Option<Vec<u8>>,
}

/// Result of [`verify_and_load_mzd_boot_payloads`] for live `execute_boot()`.
#[derive(Debug)]
pub struct VerifiedBootPayloads {
    pub report: VerificationReport,
    pub module_bytes: Vec<u8>,
    pub staged_buffers: StagedBootBuffers,
}

fn mzd_entry_display_path(mzd_path: &Path, rel: &SafeRelPath) -> PathBuf {
    PathBuf::from(format!("{}#{rel}", mzd_path.display()))
}

fn build_verification_report(
    mzd_path: &Path,
    manifest: &BootManifest,
    rep: &VerifiedBundleReport,
) -> VerificationReport {
    let mut payloads = Vec::with_capacity(4);
    let mut total_bytes = 0u64;
    for (kind, rel, expected) in manifest.payloads() {
        let size = match kind {
            PayloadKind::KexecModule => rep.kexec_module_bytes.unwrap_or(0) as u64,
            PayloadKind::Kernel => rep.kernel_bytes as u64,
            PayloadKind::Dtb => rep.dtb_bytes as u64,
            PayloadKind::Initramfs => rep.initramfs_bytes.unwrap_or(0) as u64,
            PayloadKind::Stage1Bin => rep.stage1_bin_bytes.unwrap_or(0) as u64,
            PayloadKind::Stage2Overlay => rep.stage2_overlay_bytes.unwrap_or(0) as u64,
            PayloadKind::SlotInitramfs => rep.slot_initramfs_bytes.unwrap_or(0) as u64,
        };
        total_bytes = total_bytes.saturating_add(size);
        payloads.push(VerifiedPayload {
            kind,
            rel_path: rel.clone(),
            resolved_path: mzd_entry_display_path(mzd_path, rel),
            size_bytes: size,
            sha256: expected,
        });
    }
    VerificationReport {
        payloads,
        total_bytes,
    }
}

fn map_staged_preflight_error(mzd_path: &Path, err: StageError) -> VerifyError {
    match err {
        StageError::InvalidSize { payload_bytes, .. }
            if payload_bytes > MAX_STAGED_PAYLOAD_BYTES as u64 =>
        {
            VerifyError::TooLarge {
                kind: PayloadKind::Kernel,
                size: payload_bytes,
                limit: MAX_STAGED_PAYLOAD_BYTES as u64,
            }
        }
        other => VerifyError::Bundle {
            path: mzd_path.to_path_buf(),
            source: KexecError::InvalidInput(format!(
                "{other} (staged payload must be {MIN_STAGED_PAYLOAD_BYTES}..={MAX_STAGED_PAYLOAD_BYTES} bytes)"
            )),
        },
    }
}

/// Stream-verify all declared payloads inside an already-open `.mzd` bundle plus `GLK2` staging
/// preflight (zero reopen TOCTOU; streams large `initramfs` / `recovery` / `early-init` in 64 KiB).
pub(crate) fn verify_mzd_streaming_from_reader(
    mzd_path: &Path,
    reader: &mut MzdBundleReader,
) -> Result<VerificationReport, VerifyError> {
    let manifest = reader.manifest().clone();
    let never_cancel = AtomicBool::new(false);
    let (rep, retained) = reader
        .verify_and_retain_boot_payloads(false, &never_cancel)
        .map_err(|source| VerifyError::Bundle {
            path: mzd_path.to_path_buf(),
            source,
        })?;

    let kb = retained
        .kernel
        .expect("MzdBundleReader always retains verified kernel");
    let db = retained
        .dtb
        .expect("MzdBundleReader always retains verified dtb");
    plan_staged_payload_from_slices(&kb, &db)
        .map_err(|err| map_staged_preflight_error(mzd_path, err))?;

    Ok(build_verification_report(mzd_path, &manifest, &rep))
}

/// Verify all declared payloads inside a single-file `.mzd` OS bundle (streaming large payloads).
pub fn verify_mzd_streaming(
    mzd_path: &Path,
) -> Result<(BootManifest, VerificationReport), VerifyError> {
    let mut reader = MzdBundleReader::open(mzd_path).map_err(|source| VerifyError::BundleOpen {
        path: mzd_path.to_path_buf(),
        source,
    })?;
    let manifest = reader.manifest().clone();
    let report = verify_mzd_streaming_from_reader(mzd_path, &mut reader)?;
    Ok((manifest, report))
}

/// Verify and load active `GLK2` boot payloads directly from an already-open `.mzd` bundle
/// in a single zero-TOCTOU pass (no temporary files written to disk).
pub(crate) fn verify_and_load_mzd_boot_payloads_from_reader(
    mzd_path: &Path,
    reader: &mut MzdBundleReader,
) -> Result<VerifiedBootPayloads, VerifyError> {
    let manifest = reader.manifest().clone();
    if manifest.kexec_module.is_none() || manifest.sha256.kexec_module.is_none() {
        return Err(VerifyError::Missing {
            kind: PayloadKind::KexecModule,
            path: mzd_path.to_path_buf(),
        });
    }
    let never_cancel = AtomicBool::new(false);
    let (rep, retained) = reader
        .verify_and_retain_boot_payloads(true, &never_cancel)
        .map_err(|source| VerifyError::Bundle {
            path: mzd_path.to_path_buf(),
            source,
        })?;

    let module_bytes = retained.kexec_module.ok_or_else(|| VerifyError::Missing {
        kind: PayloadKind::KexecModule,
        path: mzd_path.to_path_buf(),
    })?;
    if module_bytes.len() as u64 > MAX_KEXEC_MODULE_BYTES {
        return Err(VerifyError::TooLarge {
            kind: PayloadKind::KexecModule,
            size: module_bytes.len() as u64,
            limit: MAX_KEXEC_MODULE_BYTES,
        });
    }
    let kb = retained
        .kernel
        .expect("MzdBundleReader always retains verified kernel");
    let db = retained
        .dtb
        .expect("MzdBundleReader always retains verified dtb");
    if let Some(ref ir) = retained.initramfs
        && ir.len() > MAX_STAGED_PAYLOAD_BYTES
    {
        return Err(VerifyError::TooLarge {
            kind: PayloadKind::Initramfs,
            size: ir.len() as u64,
            limit: MAX_STAGED_PAYLOAD_BYTES as u64,
        });
    }
    plan_staged_payload_from_slices(&kb, &db)
        .map_err(|err| map_staged_preflight_error(mzd_path, err))?;

    Ok(VerifiedBootPayloads {
        report: build_verification_report(mzd_path, &manifest, &rep),
        module_bytes,
        staged_buffers: StagedBootBuffers {
            kernel_bytes: kb,
            dtb_bytes: db,
            initramfs_bytes: retained.initramfs,
        },
    })
}

/// Open, verify, and load active `GLK2` boot payloads directly from a single-file `.mzd` OS bundle.
pub fn verify_and_load_mzd_boot_payloads(
    mzd_path: &Path,
) -> Result<(BootManifest, VerifiedBootPayloads), VerifyError> {
    let mut reader = MzdBundleReader::open(mzd_path).map_err(|source| VerifyError::BundleOpen {
        path: mzd_path.to_path_buf(),
        source,
    })?;
    let manifest = reader.manifest().clone();
    let payloads = verify_and_load_mzd_boot_payloads_from_reader(mzd_path, &mut reader)?;
    Ok((manifest, payloads))
}
