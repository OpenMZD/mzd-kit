// SPDX-License-Identifier: GPL-3.0-or-later
//! Immutable Mirrored A/B `MZF1` Factory-Sector-0 Anchor on `/dev/mmcblk0boot1` (Phase 1).
//!
//! Stores the vehicle's own verified 512-byte factory `/dev/ffx00` Sector 0 (`TOOB`), the
//! `boot1` clean-canvas factory fill byte (`0x00` or `0xFF`), and the SHA-256 of protected
//! Stock `3.0.35` sectors `1..=7,788` in two mirrored A/B slots inside `mmcblk0boot1`'s
//! `0x00000..0x00FFF` control region with **zero overlap** against `MZB1 v2` (`sectors 1 & 5`):
//!
//! ```text
//! Offset            Size     Region
//! ----------------------------------------------------------------------------
//! 0x00000..0x001FF  512 B    Reserved (sector 0)
//! 0x00200..0x003FF  512 B    MZB1 v2 Control Block Copy A (sector 1)
//! 0x00400..0x0064F  592 B    MZF1 Factory Sector-0 Anchor Copy A (sectors 2..=3, write-once)
//! 0x00800..0x009FF  512 B    Reserved (sector 4)
//! 0x00A00..0x00BFF  512 B    MZB1 v2 Control Block Copy B (sector 5)
//! 0x00C00..0x00E4F  592 B    MZF1 Factory Sector-0 Anchor Copy B (sectors 6..=7, write-once)
//! ```
//!
//! Safety guarantees:
//! - Written **once** on initial Fast-Boot install, **never overwritten** on OS-to-OS updates
//!   (existing `MZF1` is cross-checked against live Stock sectors `1..=7,788` and preserved).
//! - Read-only fallback to `/lib/stock/ffx00-stock.bin[0..512]` guarantees Zero-USB Uninstall
//!   still succeeds even if `mmcblk0boot1` was wiped or corrupted.
//! - Hardware mode ONLY permits non-symlink `/dev/mmcblk0boot1` (unconditionally rejecting
//!   `mmcblk0` user area, `mmcblk0p*`, `mmcblk0boot0`, `mmcblk0rpmb`, `mtd*`, `spidev*`,
//!   `ocotp`, `nvmem`, and `/dev/mem`), toggles `/sys/block/mmcblk0boot1/force_ro` with an
//!   unconditional RAII re-lock guard, and restores eMMC `PARTITION_ACCESS = 0` after scrub.

mod boot1_io;
mod ops;

pub(crate) use boot1_io::finish_with_emmc_restore;
pub use boot1_io::{
    EmmcUserAreaGuard, read_mzb1_guarded, restore_emmc_user_area_if_linux, update_mzb1_guarded,
    validate_boot1_target_path, write_mzb1_guarded,
};
pub use ops::{
    ensure_mzf1_anchor, read_mzf1_anchor, refresh_mzf1_anchor_from_live_stock,
    resolve_factory_sector0_with_fallback, scrub_boot1_to_factory_fill,
};

use crate::sha256::{Digest, Sha256};
use crate::{OptionA2Error, SECTOR_SIZE, validate_factory_sector0};

/// Magic header for mirrored factory Sector-0 anchor records.
pub const MZF1_MAGIC: [u8; 4] = *b"MZF1";
/// Wire format version for `MZF1`.
pub const MZF1_VERSION: u32 = 1;
/// Exact fixed record size in bytes (`4 + 4 + 1 + 3 + 32 + 32 + 512 + 4 = 592`).
pub const MZF1_RECORD_LEN: usize = 592;
/// Mirrored Copy A offset inside `mmcblk0boot1` control region (`0x00400..0x0064F`).
pub const MZF1_SLOT_A_OFFSET: u64 = 0x00400;
/// Mirrored Copy B offset inside `mmcblk0boot1` control region (`0x00C00..0x00E4F`).
pub const MZF1_SLOT_B_OFFSET: u64 = 0x00C00;
/// Canonical hardware eMMC boot1 device path on Mazda Gen-1 CMU.
pub const DEFAULT_BOOT1_DEVICE: &str = "/dev/mmcblk0boot1";
/// Canonical read-only embedded Stock 3.0.35 fallback image inside Split-TOOB initramfs.
pub const DEFAULT_STOCK_TOOB_FALLBACK: &str = "/lib/stock/ffx00-stock.bin";
/// Post-`switch_root` writable-`/run` copy of the embedded Stock 3.0.35 image (preserved across
/// Path A `mmcblk0p3` `switch_root` when the initramfs is freed).
pub const POST_SWITCH_ROOT_STOCK_TOOB_FALLBACK: &str = "/run/mzd-boot/ffx00-stock.bin";

/// Decoded and integrity-verified `MZF1` factory Sector-0 anchor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzf1Anchor {
    pub boot1_factory_fill: u8,
    pub stock_protected_sha256: Digest,
    pub sector0_sha256: Digest,
    pub factory_sector0: [u8; SECTOR_SIZE],
}

/// Result of reading mirrored A/B `MZF1` slots from `boot1`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzf1AnchorLoad {
    pub anchor: Mzf1Anchor,
    pub slot_a_valid: bool,
    pub slot_b_valid: bool,
}

/// Result of [`ensure_mzf1_anchor`] during install or OS-to-OS overwrite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mzf1AnchorOutcome {
    /// Freshly written to both Copy A (`0x00400`) and Copy B (`0x00C00`).
    WrittenFresh { boot1_factory_fill: u8 },
    /// Existing immutable anchor verified and preserved untouched (optional single-slot heal).
    Preserved {
        boot1_factory_fill: u8,
        healed_slot: bool,
    },
    /// Existing pre-`.up` anchor refreshed in place from live `/dev/ffx00` `FactoryStock` while
    /// preserving the original `boot1_factory_fill`.
    Refreshed { boot1_factory_fill: u8 },
    /// Dry-run plan only; no writes performed.
    DryRun {
        already_present: bool,
        boot1_factory_fill: u8,
    },
}

/// Provenance of a resolved 512-byte factory Sector-0 `TOOB`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FactorySector0Source {
    /// Loaded from mirrored A/B `MZF1` anchor in `mmcblk0boot1`.
    Boot1Mzf1 { boot1_factory_fill: u8 },
    /// Loaded strictly read-only from embedded `/lib/stock/ffx00-stock.bin[0..512]`.
    StockToobFallback,
}

/// Resolved factory Sector-0 payload + provenance for Zero-USB Uninstall.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedFactorySector0 {
    pub factory_sector0: [u8; SECTOR_SIZE],
    pub sector0_sha256: Digest,
    pub stock_protected_sha256: Option<Digest>,
    pub source: FactorySector0Source,
}

/// Summary returned by [`scrub_boot1_to_factory_fill`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Boot1ScrubReport {
    pub dry_run: bool,
    pub size_bytes: u64,
    pub fill_byte: u8,
    pub full_boot1_sha256: Digest,
}

/// Standard IEEE 802.3 CRC-32 (`0xEDB88320` reflected polynomial, pure safe Rust).
pub fn crc32_ieee(data: &[u8]) -> u32 {
    crc32fast::hash(data)
}

impl Mzf1Anchor {
    /// Construct a validated `MZF1` anchor from factory Sector 0, Stock `1..=7,788` SHA-256,
    /// and clean-canvas `boot1` fill byte (`0x00` or `0xFF`).
    pub fn new(
        factory_sector0: [u8; SECTOR_SIZE],
        stock_protected_sha256: Digest,
        boot1_factory_fill: u8,
    ) -> Result<Self, OptionA2Error> {
        if boot1_factory_fill != 0x00 && boot1_factory_fill != 0xff {
            return Err(OptionA2Error::InvalidInput(format!(
                "MZF1 boot1_factory_fill must be 0x00 or 0xff (got 0x{boot1_factory_fill:02x})"
            )));
        }
        validate_factory_sector0(&factory_sector0)?;
        let sector0_sha256 = Sha256::hash_bytes(&factory_sector0);
        Ok(Self {
            boot1_factory_fill,
            stock_protected_sha256,
            sector0_sha256,
            factory_sector0,
        })
    }

    /// Encode this `MZF1` anchor into its exact 592-byte wire representation.
    pub fn encode(&self) -> [u8; MZF1_RECORD_LEN] {
        let mut out = [0u8; MZF1_RECORD_LEN];
        out[0..4].copy_from_slice(&MZF1_MAGIC);
        out[4..8].copy_from_slice(&MZF1_VERSION.to_le_bytes());
        out[8] = self.boot1_factory_fill;
        // out[9..12] = reserved zeros
        out[12..44].copy_from_slice(&self.stock_protected_sha256.0);
        out[44..76].copy_from_slice(&self.sector0_sha256.0);
        out[76..588].copy_from_slice(&self.factory_sector0);
        let crc = crc32_ieee(&out[0..588]);
        out[588..592].copy_from_slice(&crc.to_le_bytes());
        out
    }

    /// Decode and cryptographically verify a 592-byte `MZF1` wire record.
    pub fn decode(raw: &[u8; MZF1_RECORD_LEN]) -> Result<Self, OptionA2Error> {
        if raw[0..4] != MZF1_MAGIC {
            return Err(OptionA2Error::InvalidInput(
                "missing MZF1 magic".to_string(),
            ));
        }
        let ver = u32::from_le_bytes(raw[4..8].try_into().unwrap());
        if ver != MZF1_VERSION {
            return Err(OptionA2Error::InvalidInput(format!(
                "unsupported MZF1 version {ver} (expected {MZF1_VERSION})"
            )));
        }
        let fill = raw[8];
        if fill != 0x00 && fill != 0xff {
            return Err(OptionA2Error::InvalidInput(format!(
                "invalid MZF1 boot1_factory_fill 0x{fill:02x}"
            )));
        }
        if raw[9..12] != [0, 0, 0] {
            return Err(OptionA2Error::InvalidInput(
                "non-zero reserved bytes in MZF1 header".to_string(),
            ));
        }
        let stored_crc = u32::from_le_bytes(raw[588..592].try_into().unwrap());
        let calc_crc = crc32_ieee(&raw[0..588]);
        if stored_crc != calc_crc {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "MZF1 CRC-32 mismatch (stored=0x{stored_crc:08x}, calc=0x{calc_crc:08x})"
            )));
        }
        let mut stock_sha = [0u8; 32];
        stock_sha.copy_from_slice(&raw[12..44]);
        let mut sec0_sha = [0u8; 32];
        sec0_sha.copy_from_slice(&raw[44..76]);
        let mut sec0 = [0u8; SECTOR_SIZE];
        sec0.copy_from_slice(&raw[76..588]);

        let actual_sec0_sha = Sha256::hash_bytes(&sec0);
        if actual_sec0_sha.0 != sec0_sha {
            return Err(OptionA2Error::IntegrityMismatch(format!(
                "MZF1 sector0 SHA-256 mismatch (stored={}, actual={actual_sec0_sha})",
                Digest(sec0_sha)
            )));
        }
        validate_factory_sector0(&sec0)?;

        Ok(Self {
            boot1_factory_fill: fill,
            stock_protected_sha256: Digest(stock_sha),
            sector0_sha256: actual_sec0_sha,
            factory_sector0: sec0,
        })
    }
}
