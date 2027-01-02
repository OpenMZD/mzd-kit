// SPDX-License-Identifier: GPL-3.0-or-later
//! Streaming `.mzd` OS bundle SHA-256 verification and single-pass `GLK2` payload loader.
//!
//! Guarantees:
//! - Opens each `.mzd` archive once via [`MzdBundleReader`] (`O_NOFOLLOW`, bounded ZIP entries,
//!   validated `manifest.toml` schema v2) with zero check-then-open reopen TOCTOU windows.
//! - Rejects empty (0-byte) or oversized entries, enforces strict per-payload size caps
//!   (`kexec_module <= 512 KiB`, `dtb <= 4 MiB`, `kernel <= 64 MiB`, `initramfs <= 256 MiB`,
//!   `stage1_bin <= 256 KiB`, `stage2_overlay <= 12 MiB`), and verifies constant-time SHA-256
//!   plus binary header magic (`\x7fELF`, FDT `0xd00dfeed`, ARM `zImage` `0x016f2818`).
//! - Streams large install-only payloads (`boot/loader.bin`, `boot/recovery.cpio.*`,
//!   `boot/early-init.cpio.*`) in a heap-allocated 64 KiB buffer (safe under Stock `3.0.35`'s
//!   128 KiB `RLIMIT_STACK`).

use crate::manifest::{BootManifest, KexecMode, PayloadKind, SafeRelPath};
use crate::sha256::{Digest, Sha256};
use crate::stager::{
    MAX_STAGED_JUMP_MODULE_BYTES, MAX_STAGED_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, StageError,
    StagedPayloadPlan, plan_staged_payload_from_slices,
};
use mzd_boot_kexec::kexec::{KexecError, MzdBundleReader};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

/// Maximum decoupled `oc_kexec_jump.ko` size accepted into memory (512 KiB).
pub const MAX_KEXEC_MODULE_BYTES: u64 = MAX_STAGED_JUMP_MODULE_BYTES;
/// Maximum `zImage` kernel size (64 MiB).
pub const MAX_KERNEL_BYTES: u64 = 64 * 1024 * 1024;
/// Maximum compiled Device Tree Blob size (4 MiB).
pub const MAX_DTB_BYTES: u64 = 4 * 1024 * 1024;
/// Maximum `initramfs.cpio.*` size (256 MiB).
pub const MAX_INITRAMFS_BYTES: u64 = 256 * 1024 * 1024;
/// Maximum Stage 1 bare-metal Bootloader (`boot/loader.bin`) size (256 KiB).
pub const MAX_STAGE1_BIN_BYTES: u64 = 256 * 1024;
/// Maximum Stock-`3.0.35` Boot Menu / Recovery (`boot/recovery.cpio.*`) size (12 MiB).
pub const MAX_STAGE2_OVERLAY_BYTES: u64 = 12 * 1024 * 1024;

/// ELF magic (`\x7fELF`) required at offset 0 for `kexec_module` (`boot/kexec.ko`).
pub const ELF_MAGIC: [u8; 4] = [0x7f, b'E', b'L', b'F'];
/// Flattened Device Tree (FDT) big-endian magic (`0xd00dfeed`) required at offset 0 for `dtb`.
pub const FDT_MAGIC: [u8; 4] = [0xd0, 0x0d, 0xfe, 0xed];
/// ARM Linux `zImage` little-endian magic (`0x016f2818`) at byte offset `0x24` (36..40).
pub const ARM_ZIMAGE_MAGIC_OFFSET: usize = 0x24;
pub const ARM_ZIMAGE_MAGIC_LE: [u8; 4] = [0x18, 0x28, 0x6f, 0x01];
/// Legacy U-Boot `uImage` big-endian magic (`0x27051956`) at offset 0.
pub const UIMAGE_MAGIC_BE: [u8; 4] = [0x27, 0x05, 0x19, 0x56];

/// Validate payload binary header magic (ELF for `kexec_module`, FDT for `dtb`,
/// ARM `zImage` for `kernel`/`stage1_bin`, gzip/CPIO for `stage2_overlay`) from the first
/// >= 40 bytes of the payload.
pub fn validate_payload_magic(
    kind: PayloadKind,
    rel: &SafeRelPath,
    header: &[u8],
) -> Result<(), VerifyError> {
    let invalid = |expected: &'static str| VerifyError::InvalidMagic {
        kind,
        rel_path: rel.as_str().to_string(),
        expected,
    };
    let has_arm_zimage = || {
        header.len() >= ARM_ZIMAGE_MAGIC_OFFSET + 4
            && header[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] == ARM_ZIMAGE_MAGIC_LE
    };
    match kind {
        PayloadKind::KexecModule => (header.len() >= 4 && header[..4] == ELF_MAGIC)
            .then_some(())
            .ok_or_else(|| invalid("ELF header (\\x7fELF)")),
        PayloadKind::Dtb => (header.len() >= 4 && header[..4] == FDT_MAGIC)
            .then_some(())
            .ok_or_else(|| invalid("FDT DTB magic (0xd00dfeed)")),
        PayloadKind::Kernel => has_arm_zimage()
            .then_some(())
            .ok_or_else(|| invalid("ARM zImage magic (0x016f2818 @ 0x24)")),
        PayloadKind::Stage1Bin => has_arm_zimage()
            .then_some(())
            .ok_or_else(|| invalid("Stage 1 ARM zImage header (0x016f2818 @ 0x24)")),
        PayloadKind::Stage2Overlay => {
            let is_gzip = header.len() >= 2 && header[0] == 0x1f && header[1] == 0x8b;
            let is_cpio =
                header.len() >= 6 && (&header[..6] == b"070701" || &header[..6] == b"070702");
            (is_gzip || is_cpio)
                .then_some(())
                .ok_or_else(|| invalid("gzip (1f 8b) or newc CPIO (070701/070702)"))
        }
        PayloadKind::Initramfs | PayloadKind::SlotInitramfs => Ok(()),
    }
}

/// Return the hard safety size cap for a given payload slot.
pub fn max_bytes_for_payload(kind: PayloadKind) -> u64 {
    max_bytes_for_manifest_payload(kind, KexecMode::Staged)
}

/// Return the hard safety size cap for a payload slot under a specific [`KexecMode`].
pub fn max_bytes_for_manifest_payload(kind: PayloadKind, _mode: KexecMode) -> u64 {
    match kind {
        PayloadKind::KexecModule => MAX_STAGED_JUMP_MODULE_BYTES,
        PayloadKind::Kernel => MAX_KERNEL_BYTES,
        PayloadKind::Dtb => MAX_DTB_BYTES,
        PayloadKind::Stage1Bin => MAX_STAGE1_BIN_BYTES,
        PayloadKind::Stage2Overlay => MAX_STAGE2_OVERLAY_BYTES,
        PayloadKind::Initramfs | PayloadKind::SlotInitramfs => MAX_INITRAMFS_BYTES,
    }
}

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
    #[error("payload `{kind}` ({rel_path}) is empty (0 bytes)")]
    EmptyPayload { kind: PayloadKind, rel_path: String },
    #[error("payload `{kind}` size {size} bytes exceeds safety limit of {limit} bytes")]
    TooLarge {
        kind: PayloadKind,
        size: u64,
        limit: u64,
    },
    #[error("invalid binary header magic for `{kind}` ({rel_path}): expected {expected}")]
    InvalidMagic {
        kind: PayloadKind,
        rel_path: String,
        expected: &'static str,
    },
    #[error("SHA-256 mismatch for `{kind}` ({rel_path}): expected {expected}, got {actual}")]
    HashMismatch {
        kind: PayloadKind,
        rel_path: String,
        expected: Digest,
        actual: Digest,
    },
    #[error("bundle verification failed for `{kind}` at {}: {source}", path.display())]
    Bundle {
        kind: PayloadKind,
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
    pub plan: StagedPayloadPlan,
}

/// Result of [`verify_and_load_mzd_boot_payloads`] for live `execute_boot()`.
#[derive(Debug)]
pub struct VerifiedBootPayloads {
    /// Payloads cryptographically verified with SHA-256 during this boot.
    pub report: VerificationReport,
    /// Exact verified bytes of `boot/kexec.ko` (zero-TOCTOU).
    pub module_bytes: Vec<u8>,
    /// Pre-verified RAM buffers for `GLK2` cached staging (`kernel_bytes` + `dtb_bytes` + `plan`).
    pub staged_buffers: StagedBootBuffers,
    /// Display path (`<bundle.mzd>#<rel>`) of optional `os/initramfs.cpio.*`.
    pub initramfs_path: Option<PathBuf>,
}

/// Stream-hash a reader while capturing up to the first 64 header bytes in a single pass.
fn hash_reader_with_header<R: Read>(reader: &mut R) -> io::Result<(Digest, u64, [u8; 64], usize)> {
    let mut hasher = Sha256::new();
    // Heap-allocated to stay well inside Stock Linux 3.0.35's 128 KiB `RLIMIT_STACK`.
    let mut buf = vec![0u8; 64 * 1024];
    let mut header = [0u8; 64];
    let mut header_len = 0usize;
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        if header_len < header.len() {
            let take = (header.len() - header_len).min(n);
            header[header_len..header_len + take].copy_from_slice(&buf[..take]);
            header_len += take;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    Ok((hasher.finalize(), total, header, header_len))
}

fn mzd_entry_display_path(mzd_path: &Path, rel: &SafeRelPath) -> PathBuf {
    PathBuf::from(format!("{}#{rel}", mzd_path.display()))
}

fn map_staged_preflight_error(
    mzd_path: &Path,
    manifest: &BootManifest,
    err: StageError,
) -> VerifyError {
    match err {
        StageError::InvalidSize { payload_bytes, .. } => {
            if payload_bytes > MAX_STAGED_PAYLOAD_BYTES as u64 {
                VerifyError::TooLarge {
                    kind: PayloadKind::Kernel,
                    size: payload_bytes,
                    limit: MAX_STAGED_PAYLOAD_BYTES as u64,
                }
            } else {
                VerifyError::InvalidMagic {
                    kind: PayloadKind::Kernel,
                    rel_path: manifest.kernel.as_str().to_string(),
                    expected: "staged zImage+dtb payload >= 4096 bytes",
                }
            }
        }
        StageError::InvalidZimageHeader(_) => VerifyError::InvalidMagic {
            kind: PayloadKind::Kernel,
            rel_path: manifest.kernel.as_str().to_string(),
            expected: "ARM zImage magic (0x016f2818 @ 0x24) required by oc_kexec_jump.ko",
        },
        other => VerifyError::Bundle {
            kind: PayloadKind::Kernel,
            path: mzd_entry_display_path(mzd_path, &manifest.kernel),
            source: KexecError::InvalidInput(format!(
                "{other} (staged payload must be {MIN_STAGED_PAYLOAD_BYTES}..={MAX_STAGED_PAYLOAD_BYTES} bytes)"
            )),
        },
    }
}

fn stream_verify_mzd_entry(
    reader: &mut MzdBundleReader,
    mzd_path: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
    expected: Digest,
    limit: u64,
) -> Result<VerifiedPayload, VerifyError> {
    let resolved = mzd_entry_display_path(mzd_path, rel);
    let (actual, size_bytes, header, header_len) = reader
        .with_entry_reader(rel.as_str(), limit, |r, _| {
            hash_reader_with_header(&mut { r })
                .map_err(|e| KexecError::Io(format!("stream `{rel}`: {e}")))
        })
        .map_err(|source| VerifyError::Bundle {
            kind,
            path: resolved.clone(),
            source,
        })?;
    if size_bytes == 0 {
        return Err(VerifyError::EmptyPayload {
            kind,
            rel_path: rel.as_str().to_string(),
        });
    }
    if !actual.ct_eq(&expected) {
        return Err(VerifyError::HashMismatch {
            kind,
            rel_path: rel.as_str().to_string(),
            expected,
            actual,
        });
    }
    validate_payload_magic(kind, rel, &header[..header_len])?;
    Ok(VerifiedPayload {
        kind,
        rel_path: rel.clone(),
        resolved_path: resolved,
        size_bytes,
        sha256: actual,
    })
}

fn load_and_verify_mzd_entry(
    reader: &mut MzdBundleReader,
    mzd_path: &Path,
    kind: PayloadKind,
    rel: &SafeRelPath,
    expected: Digest,
    limit: u64,
) -> Result<(VerifiedPayload, Vec<u8>), VerifyError> {
    let resolved = mzd_entry_display_path(mzd_path, rel);
    let never_cancel = AtomicBool::new(false);
    let buf = reader
        .read_entry_bounded(rel.as_str(), limit, &never_cancel)
        .map_err(|source| VerifyError::Bundle {
            kind,
            path: resolved.clone(),
            source,
        })?;
    if buf.is_empty() {
        return Err(VerifyError::EmptyPayload {
            kind,
            rel_path: rel.as_str().to_string(),
        });
    }
    let size_bytes = buf.len() as u64;
    let actual = Sha256::hash_bytes(&buf);
    if size_bytes == 0 {
        return Err(VerifyError::EmptyPayload {
            kind,
            rel_path: rel.as_str().to_string(),
        });
    }
    if !actual.ct_eq(&expected) {
        return Err(VerifyError::HashMismatch {
            kind,
            rel_path: rel.as_str().to_string(),
            expected,
            actual,
        });
    }
    validate_payload_magic(kind, rel, &buf)?;
    Ok((
        VerifiedPayload {
            kind,
            rel_path: rel.clone(),
            resolved_path: resolved,
            size_bytes,
            sha256: actual,
        },
        buf,
    ))
}

/// Stream-verify all declared payloads inside an already-open `.mzd` bundle plus `GLK2` staging
/// preflight (zero reopen TOCTOU; streams large `initramfs` / `recovery` / `early-init` in 64 KiB).
pub(crate) fn verify_mzd_streaming_from_reader(
    mzd_path: &Path,
    reader: &mut MzdBundleReader,
) -> Result<VerificationReport, VerifyError> {
    let manifest = reader.manifest().clone();
    let mut verified = Vec::with_capacity(4);
    let mut total_bytes = 0u64;
    let mut kernel_bytes: Option<Vec<u8>> = None;
    let mut dtb_bytes: Option<Vec<u8>> = None;

    for (kind, rel, expected) in manifest.payloads() {
        let limit = max_bytes_for_manifest_payload(kind, manifest.kexec_mode);
        let item = if matches!(kind, PayloadKind::Kernel | PayloadKind::Dtb) {
            let (item, buf) =
                load_and_verify_mzd_entry(reader, mzd_path, kind, rel, expected, limit)?;
            if kind == PayloadKind::Kernel {
                kernel_bytes = Some(buf);
            } else {
                dtb_bytes = Some(buf);
            }
            item
        } else {
            stream_verify_mzd_entry(reader, mzd_path, kind, rel, expected, limit)?
        };
        total_bytes = total_bytes.saturating_add(item.size_bytes);
        verified.push(item);
    }

    let kb = kernel_bytes.expect("PayloadKind::Kernel is always verified");
    let db = dtb_bytes.expect("PayloadKind::Dtb is always verified");
    plan_staged_payload_from_slices(&kb, &db)
        .map_err(|err| map_staged_preflight_error(mzd_path, &manifest, err))?;

    Ok(VerificationReport {
        payloads: verified,
        total_bytes,
    })
}

/// Verify all declared payloads inside a single-file `.mzd` OS bundle (streaming large payloads).
pub fn verify_mzd_streaming(
    mzd_path: &Path,
) -> Result<(BootManifest, VerificationReport), VerifyError> {
    let mut reader = MzdBundleReader::open(mzd_path).map_err(|source| VerifyError::Bundle {
        kind: PayloadKind::Kernel,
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
    let mut verified = Vec::with_capacity(4);
    let mut total_bytes = 0u64;
    let mut kexec_bytes: Option<Vec<u8>> = None;
    let mut kernel_bytes: Option<Vec<u8>> = None;
    let mut dtb_bytes: Option<Vec<u8>> = None;
    let mut initramfs_bytes: Option<Vec<u8>> = None;
    let mut initramfs_path: Option<PathBuf> = None;

    for (kind, rel, expected) in manifest.payloads() {
        let base_limit = max_bytes_for_manifest_payload(kind, manifest.kexec_mode);
        let limit = if kind == PayloadKind::Initramfs {
            base_limit.min(MAX_STAGED_PAYLOAD_BYTES as u64)
        } else {
            base_limit
        };
        if matches!(
            kind,
            PayloadKind::Stage1Bin | PayloadKind::Stage2Overlay | PayloadKind::SlotInitramfs
        ) {
            let item = stream_verify_mzd_entry(reader, mzd_path, kind, rel, expected, limit)?;
            total_bytes = total_bytes.saturating_add(item.size_bytes);
            verified.push(item);
            continue;
        }
        let (item, buf) = load_and_verify_mzd_entry(reader, mzd_path, kind, rel, expected, limit)?;
        match kind {
            PayloadKind::KexecModule => kexec_bytes = Some(buf),
            PayloadKind::Kernel => kernel_bytes = Some(buf),
            PayloadKind::Dtb => dtb_bytes = Some(buf),
            PayloadKind::Initramfs => {
                initramfs_path = Some(item.resolved_path.clone());
                initramfs_bytes = Some(buf);
            }
            PayloadKind::Stage1Bin | PayloadKind::Stage2Overlay | PayloadKind::SlotInitramfs => {
                unreachable!("handled via streaming path above")
            }
        }
        total_bytes = total_bytes.saturating_add(item.size_bytes);
        verified.push(item);
    }

    let module_bytes = kexec_bytes.ok_or_else(|| VerifyError::Missing {
        kind: PayloadKind::KexecModule,
        path: mzd_path.to_path_buf(),
    })?;
    let kb = kernel_bytes.expect("PayloadKind::Kernel is always verified");
    let db = dtb_bytes.expect("PayloadKind::Dtb is always verified");
    let plan = plan_staged_payload_from_slices(&kb, &db)
        .map_err(|err| map_staged_preflight_error(mzd_path, &manifest, err))?;

    Ok(VerifiedBootPayloads {
        report: VerificationReport {
            payloads: verified,
            total_bytes,
        },
        module_bytes,
        staged_buffers: StagedBootBuffers {
            kernel_bytes: kb,
            dtb_bytes: db,
            initramfs_bytes,
            plan,
        },
        initramfs_path,
    })
}

/// Open, verify, and load active `GLK2` boot payloads directly from a single-file `.mzd` OS bundle.
pub fn verify_and_load_mzd_boot_payloads(
    mzd_path: &Path,
) -> Result<(BootManifest, VerifiedBootPayloads), VerifyError> {
    let mut reader = MzdBundleReader::open(mzd_path).map_err(|source| VerifyError::Bundle {
        kind: PayloadKind::Kernel,
        path: mzd_path.to_path_buf(),
        source,
    })?;
    let manifest = reader.manifest().clone();
    let payloads = verify_and_load_mzd_boot_payloads_from_reader(mzd_path, &mut reader)?;
    Ok((manifest, payloads))
}
