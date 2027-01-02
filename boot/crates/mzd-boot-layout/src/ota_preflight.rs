// SPDX-License-Identifier: GPL-3.0-or-later
//! Authoritative Two-Stage `mmcblk0p4` OTA staging headroom math and path constants.
//!
//! Single source of truth shared across `mzd-boot-layout`, `mzd-boot-kexec`, and `mzd-boot-cli`
//! so Guest OSes (such as `greenlight` Companion) enforce EU `512 MiB` `p4` free-space budgets
//! upfront before accepting `.mzd` uploads.

use crate::MIB;

/// Canonical runtime mountpoint of `mmcblk0p4` on Mazda Connect Gen-1.
pub const DEFAULT_P4_MOUNT: &str = "/mnt/p3-persist";

/// Relative path under `p4` where Guests stage an uploaded `.mzd` update bundle
/// (bind-mounted at `/var/lib/mzd/staged-update.mzd`).
pub const P4_STAGED_UPDATE_PERSIST_REL: &str = "mzd-boot/persist/mzd/staged-update.mzd";

/// Relative path under `p4` where `mzdd` promotes a verified `.mzd` bundle for Stage 2.
pub const P4_STAGED_UPDATE_ROOT_REL: &str = "mzd-boot/staged-update.mzd";

/// Relative path under `p4` used by `mzdd` as a quarantine slot during bundle verification.
pub const P4_STAGED_UPDATE_VERIFYING_REL: &str = "mzd-boot/staged-update.verifying.mzd";

/// Filename prefix for interrupted in-flight `.mzd` upload temp files under `mzd-boot/persist/mzd/`.
pub const P4_STAGED_UPDATE_TMP_PREFIX: &str = ".staged-update.mzd.tmp.";

/// Relative path under `p4` where Stage 2 persists its latest diagnostic failure summary.
pub const P4_LAST_BOOT_ERROR_REL: &str = "mzd-boot/persist/mzd/last-boot-error.txt";

/// Relative path under `p4` proving a Two-Stage OS installation is mounted.
pub const P4_OS_META_REL: &str = "mzd-boot/os/meta.toml";

/// Hard read ceiling matching Stage 2 `mzd-boot`'s `last-boot-error.txt` cap (`4 KiB`).
pub const MAX_LAST_BOOT_ERROR_BYTES: usize = 4096;

/// Maximum accepted single-file `.mzd` OTA bundle size (`64 MiB`).
pub const MAX_STAGED_UPDATE_MZD_BYTES: u64 = 64 * MIB;

/// Conservative expansion ratio from a Zstd-19 `.mzd` bundle to its extracted `p4:/mzd-boot/os.next/` tree.
pub const ESTIMATED_UNCOMPRESSED_OS_RATIO: u64 = 3;

/// Extra `p4` ext4/journal safety reserve above `staged.mzd + estimated_uncompressed_os` (`32 MiB`).
pub const STAGED_UPDATE_SPACE_MARGIN_BYTES: u64 = 32 * MIB;

/// Compute the free bytes required on `p4` BEFORE accepting an `.mzd` upload of `mzd_bytes`:
/// `1x staged.mzd + 3x estimated uncompressed os.next + 32 MiB` safety reserve (`4*N + 32 MiB`).
///
/// Because `statvfs(p4)` already accounts for live `p4:/mzd-boot/os/` and `p4:/mzd-boot/persist/`,
/// enforcing this upfront guarantees `os/` + `os.next/` + `staged-update.mzd` + `persist/` fit
/// simultaneously on EU `512 MiB` `p4` partitions without failing mid-Stage-2 with `ENOSPC`.
pub const fn required_p4_free_bytes_for_mzd(mzd_bytes: u64) -> u64 {
    mzd_bytes
        .saturating_add(mzd_bytes.saturating_mul(ESTIMATED_UNCOMPRESSED_OS_RATIO))
        .saturating_add(STAGED_UPDATE_SPACE_MARGIN_BYTES)
}

/// Structured result of Two-Stage `p4` OTA staging preflight.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagePreflightReport {
    pub ok: bool,
    pub bundle_bytes: u64,
    pub required_bytes: u64,
    pub available_bytes: u64,
    pub fs_available_bytes: u64,
    pub reclaimable_staged_bytes: u64,
    pub shortfall_bytes: u64,
    pub reason: Option<String>,
}

impl StagePreflightReport {
    /// Construct a fail-closed preflight rejection before filesystem space evaluation
    /// (e.g. Live-USB mode, unmounted/RO `p4`, or unsafe symlink path).
    pub fn rejected(bundle_bytes: u64, reason: impl Into<String>) -> Self {
        let required_bytes = required_p4_free_bytes_for_mzd(bundle_bytes);
        Self {
            ok: false,
            bundle_bytes,
            required_bytes,
            available_bytes: 0,
            fs_available_bytes: 0,
            reclaimable_staged_bytes: 0,
            shortfall_bytes: required_bytes,
            reason: Some(reason.into()),
        }
    }
}

/// Pure `p4` OTA free-space evaluation crediting `reclaimable_staged_bytes` (existing
/// `staged-update.mzd` and interrupted `.staged-update.mzd.tmp.*` files that will be replaced)
/// toward `fs_available_bytes`.
pub fn evaluate_stage_preflight(
    bundle_bytes: u64,
    fs_available_bytes: u64,
    reclaimable_staged_bytes: u64,
) -> StagePreflightReport {
    let required_bytes = required_p4_free_bytes_for_mzd(bundle_bytes);
    let available_bytes = fs_available_bytes.saturating_add(reclaimable_staged_bytes);
    if bundle_bytes == 0 {
        return StagePreflightReport {
            ok: false,
            bundle_bytes,
            required_bytes,
            available_bytes,
            fs_available_bytes,
            reclaimable_staged_bytes,
            shortfall_bytes: 0,
            reason: Some("bundle size must be greater than 0 bytes".to_string()),
        };
    }
    if bundle_bytes > MAX_STAGED_UPDATE_MZD_BYTES {
        return StagePreflightReport {
            ok: false,
            bundle_bytes,
            required_bytes,
            available_bytes,
            fs_available_bytes,
            reclaimable_staged_bytes,
            shortfall_bytes: required_bytes.saturating_sub(available_bytes),
            reason: Some(format!(
                "bundle size ({bundle_bytes} bytes) exceeds {} MiB staged-update limit",
                MAX_STAGED_UPDATE_MZD_BYTES / MIB
            )),
        };
    }
    let shortfall_bytes = required_bytes.saturating_sub(available_bytes);
    if shortfall_bytes == 0 {
        StagePreflightReport {
            ok: true,
            bundle_bytes,
            required_bytes,
            available_bytes,
            fs_available_bytes,
            reclaimable_staged_bytes,
            shortfall_bytes: 0,
            reason: None,
        }
    } else {
        StagePreflightReport {
            ok: false,
            bundle_bytes,
            required_bytes,
            available_bytes,
            fs_available_bytes,
            reclaimable_staged_bytes,
            shortfall_bytes,
            reason: Some(format!(
                "insufficient p4 free space: {} MiB available ({} MiB free + {} MiB reclaimable), {} MiB required ({} MiB shortfall)",
                available_bytes / MIB,
                fs_available_bytes / MIB,
                reclaimable_staged_bytes / MIB,
                required_bytes.div_ceil(MIB),
                shortfall_bytes.div_ceil(MIB),
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn required_p4_free_space_matches_eu_512mib_headroom_formula() {
        assert_eq!(ESTIMATED_UNCOMPRESSED_OS_RATIO, 3);
        assert_eq!(STAGED_UPDATE_SPACE_MARGIN_BYTES, 32 * MIB);
        assert_eq!(required_p4_free_bytes_for_mzd(0), 32 * MIB);
        assert_eq!(required_p4_free_bytes_for_mzd(40 * MIB), 192 * MIB);
        assert_eq!(required_p4_free_bytes_for_mzd(55 * MIB), 252 * MIB);
        assert_eq!(required_p4_free_bytes_for_mzd(u64::MAX), u64::MAX);
    }

    #[test]
    fn evaluate_stage_preflight_credits_reclaimable_and_enforces_bounds() {
        // 40 MiB bundle needs 192 MiB; 160 MiB free alone fails with 32 MiB shortfall.
        let low = evaluate_stage_preflight(40 * MIB, 160 * MIB, 0);
        assert!(!low.ok);
        assert_eq!(low.required_bytes, 192 * MIB);
        assert_eq!(low.available_bytes, 160 * MIB);
        assert_eq!(low.shortfall_bytes, 32 * MIB);
        assert!(low.reason.as_deref().unwrap().contains("32 MiB shortfall"));

        // Crediting a 40 MiB existing staged-update.mzd lifts available to 200 MiB -> PASS.
        let ok = evaluate_stage_preflight(40 * MIB, 160 * MIB, 40 * MIB);
        assert!(ok.ok);
        assert_eq!(ok.available_bytes, 200 * MIB);
        assert_eq!(ok.shortfall_bytes, 0);
        assert_eq!(ok.reason, None);

        // Zero-byte and >64 MiB bundles fail closed.
        assert!(!evaluate_stage_preflight(0, 500 * MIB, 0).ok);
        let huge = evaluate_stage_preflight(65 * MIB, 1024 * MIB, 0);
        assert!(!huge.ok);
        assert!(huge.reason.as_deref().unwrap().contains("64 MiB"));
    }
}
