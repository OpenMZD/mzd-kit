// SPDX-License-Identifier: GPL-3.0-or-later
//! Deterministic [`MockPlatform`] implementation of [`ChainloadPlatform`] for exhaustive testing.

use super::{ChainloadPlatform, KexecRequest, PlatformError};
use crate::manifest::EscapeHatch;
use crate::sha256::{Digest, Sha256};
use crate::stager::{
    AlignedStagePayload, GLKX_FLAG_STOCK_PID1, IbcEmuMode, MockStagingRegion,
    PreparedCachedPayload, StagedPayloadPlan, StagedSummary, clear_handoff_header,
    resolve_glk2_flags, write_glk2_handoff_header_with_flags,
};
use crate::state::state_file_path;
use crate::vault::{
    DEFAULT_VAULT_CACHE_FILENAME, LEGACY_VAULT_CACHE_FILENAME, load_vault_cache_file, zeroize_bytes,
};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};

/// Recorded platform call events for deterministic ordering assertions in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlatformEvent {
    CheckReverse,
    CheckEscapeHatch(EscapeHatch),
    QuiesceStorage,
    RestoreStorage,
    StageKernelCachedV2 {
        payload_bytes: usize,
        fnv1a: u32,
        in_place_boot: bool,
    },
    ClearStagedKernel,
    StageVaultForBoot {
        vault_bytes: usize,
    },
    ClearStagedVault,
    KexecLoadModule {
        module_len: usize,
        module_sha256: Digest,
    },
}

/// Deterministic mock implementation of [`ChainloadPlatform`] for exhaustive testing.
#[derive(Debug)]
pub struct MockPlatform {
    /// Optional per-call queue for `is_reverse_engaged()` (pops front each call; falls back to `reverse_result`).
    pub reverse_sequence: VecDeque<Result<bool, PlatformError>>,
    pub reverse_result: Result<bool, PlatformError>,
    pub escape_sequence: VecDeque<Result<bool, PlatformError>>,
    pub escape_result: Result<bool, PlatformError>,
    pub quiesce_result: Result<(), PlatformError>,
    pub restore_result: Result<(), PlatformError>,
    /// Optional forced error/override for `stage_kernel_cached_v2()`. When `None`, writes the
    /// real 32-byte `"GLK2"` descriptor into `mock_ddr3` and pins the payload buffer!
    pub stage_result: Option<Result<StagedSummary, PlatformError>>,
    /// Populated by `stage_kernel_cached_v2()` with the 8 KiB `[PHYS_TRAMP..]` header window.
    pub mock_ddr3: Option<MockStagingRegion>,
    pub kexec_result: Result<(), PlatformError>,
    /// Optional boot dir whose `cmu-boot.state` is snapshotted right at quiesce & kexec!
    pub inspect_boot_dir: Option<PathBuf>,
    pub events: Vec<PlatformEvent>,
    pub state_snapshot_at_quiesce: Option<String>,
    pub state_snapshot_at_kexec: Option<String>,
    pub last_kexec_bytes: Option<Vec<u8>>,
    pub last_kexec_cmdline: Option<String>,
    pub last_kexec_params: Option<String>,
    /// Populated by `stage_vault_for_boot()` when `<boot_dir>/mzd-vault.bin` (or legacy fallback) is present.
    pub mock_vault_blob: Option<Vec<u8>>,
    /// Held alive across `kexec_load_module()` in `GLK2` v2 cached mode (dropped on `clear_staged_kernel`).
    pub mock_pinned_v2_payload: Option<AlignedStagePayload>,
    /// Records whether `mock_pinned_v2_payload` was still live when `kexec_load_module()` ran.
    pub v2_payload_live_at_kexec: bool,
    /// Opt-in Gate 2A RAM-only IBC 1.68.21 emulation mode for mock testing.
    pub ibc_emu_mode: IbcEmuMode,
    /// Optional extra kernel cmdline tokens appended into staged DTB `/chosen/bootargs` in RAM.
    pub extra_cmdline: Option<String>,
    /// Bypass `cmu-boot.state` checks/writes (`--no-bootloop-track`) for mock testing.
    pub skip_bootloop_tracking: bool,
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self {
            reverse_sequence: VecDeque::new(),
            reverse_result: Ok(false),
            escape_sequence: VecDeque::new(),
            escape_result: Ok(false),
            quiesce_result: Ok(()),
            restore_result: Ok(()),
            stage_result: None,
            mock_ddr3: None,
            kexec_result: Ok(()),
            inspect_boot_dir: None,
            events: Vec::new(),
            state_snapshot_at_quiesce: None,
            state_snapshot_at_kexec: None,
            last_kexec_bytes: None,
            last_kexec_cmdline: None,
            last_kexec_params: None,
            mock_vault_blob: None,
            mock_pinned_v2_payload: None,
            v2_payload_live_at_kexec: false,
            ibc_emu_mode: IbcEmuMode::Disabled,
            extra_cmdline: None,
            skip_bootloop_tracking: false,
        }
    }
}

impl MockPlatform {
    pub fn with_state_inspection(boot_dir: &Path) -> Self {
        Self {
            inspect_boot_dir: Some(boot_dir.to_path_buf()),
            ..Self::default()
        }
    }
}

impl ChainloadPlatform for MockPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        self.events.push(PlatformEvent::CheckReverse);
        if let Some(next) = self.reverse_sequence.pop_front() {
            return next;
        }
        self.reverse_result.clone()
    }

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        self.events.push(PlatformEvent::CheckEscapeHatch(hatch));
        if let Some(next) = self.escape_sequence.pop_front() {
            return next;
        }
        self.escape_result.clone()
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::QuiesceStorage);
        if let Some(ref dir) = self.inspect_boot_dir {
            self.state_snapshot_at_quiesce = fs::read_to_string(state_file_path(dir)).ok();
        }
        self.quiesce_result.clone()
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::RestoreStorage);
        self.restore_result.clone()
    }

    fn stage_kernel_cached_v2(
        &mut self,
        prepared: PreparedCachedPayload,
        plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        if let Some(ref forced) = self.stage_result {
            let res = forced.clone();
            if let Ok(summary) = res {
                self.events.push(PlatformEvent::StageKernelCachedV2 {
                    payload_bytes: summary.payload_bytes,
                    fnv1a: summary.fnv1a,
                    in_place_boot: summary.in_place_boot,
                });
            }
            return res;
        }
        // Only map header pages (8 KiB), never full payload DDR3!
        let mut region = MockStagingRegion::for_header();
        let synthetic_vaddr: u32 = 0x1000_4000;
        if prepared.stock_pid1 && self.ibc_emu_mode.is_enabled() {
            return Err(PlatformError::KernelStaging(
                "GLKX_FLAG_STOCK_PID1 is mutually exclusive with IBC emulation".to_string(),
            ));
        }
        let flags = if prepared.stock_pid1 {
            GLKX_FLAG_STOCK_PID1
        } else {
            resolve_glk2_flags(prepared.in_place_boot, self.ibc_emu_mode)
        };
        let summary = write_glk2_handoff_header_with_flags(
            &mut region,
            plan,
            prepared.fnv1a,
            synthetic_vaddr,
            flags,
            std::process::id(),
        )
        .map_err(|e| PlatformError::KernelStaging(e.to_string()))?;
        self.mock_ddr3 = Some(region);
        self.mock_pinned_v2_payload = Some(prepared.buffer);
        self.events.push(PlatformEvent::StageKernelCachedV2 {
            payload_bytes: summary.payload_bytes,
            fnv1a: summary.fnv1a,
            in_place_boot: summary.in_place_boot,
        });
        Ok(summary)
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::ClearStagedKernel);
        self.mock_pinned_v2_payload = None;
        if let Some(ref mut region) = self.mock_ddr3 {
            clear_handoff_header(region);
        }
        Ok(())
    }

    fn stage_vault_for_boot(&mut self, boot_dir: &Path) -> Result<usize, PlatformError> {
        let primary = boot_dir.join(DEFAULT_VAULT_CACHE_FILENAME);
        let cand = if primary.exists() {
            primary
        } else {
            let legacy = boot_dir.join(LEGACY_VAULT_CACHE_FILENAME);
            if legacy.exists() { legacy } else { primary }
        };
        let blob = if cand.exists() {
            load_vault_cache_file(&cand).ok()
        } else {
            None
        };
        let vault_bytes = blob.as_ref().map_or(0, Vec::len);
        self.mock_vault_blob = blob;
        if vault_bytes > 0 {
            self.events
                .push(PlatformEvent::StageVaultForBoot { vault_bytes });
        }
        Ok(vault_bytes)
    }

    fn clear_staged_vault(&mut self) -> Result<(), PlatformError> {
        if let Some(ref mut b) = self.mock_vault_blob {
            zeroize_bytes(b);
            self.events.push(PlatformEvent::ClearStagedVault);
        }
        self.mock_vault_blob = None;
        Ok(())
    }

    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        let digest = Sha256::hash_bytes(req.module_bytes);
        self.v2_payload_live_at_kexec = self.mock_pinned_v2_payload.is_some();
        self.events.push(PlatformEvent::KexecLoadModule {
            module_len: req.module_bytes.len(),
            module_sha256: digest,
        });
        if let Some(ref dir) = self.inspect_boot_dir {
            self.state_snapshot_at_kexec = fs::read_to_string(state_file_path(dir)).ok();
        }
        self.last_kexec_bytes = Some(req.module_bytes.to_vec());
        self.last_kexec_cmdline = req.cmdline.map(str::to_string);
        self.last_kexec_params = Some(req.module_params.to_string());
        self.kexec_result.clone()
    }

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.extra_cmdline.as_deref()
    }

    fn skip_bootloop_tracking(&self) -> bool {
        self.skip_bootloop_tracking
    }
}
