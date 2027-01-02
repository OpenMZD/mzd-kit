// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared `MZB1` v2 512-byte atomic single-slot boot-control block for
//! Two-Stage `mzd-boot` (Issue #38).
//!
//! Storage layout inside eMMC hardware partition 2 (`/dev/mmcblk0boot1`, `1,024 KiB` on
//! Mazda Connect Gen-1 `MMC04G`):
//! - Sector `0` (`0x0000`) & Sector `4` (`0x0800`): reserved (retired legacy `GLC1`)
//! - **Sector `1` (`0x0200`) & Sector `5` (`0x0A00`): `MZB1` Copy A & Copy B** (this module)
//! - Sectors `2..=3` (`0x0400..0x07FF`) & `6..=7` (`0x0C00..0x0FFF`): `MZF1` factory anchor
//!
//! Invariants:
//! - Stage 1 NEVER writes `ext4` on `mmcblk0p3`/`mmcblk0p4`; ALL boot-counter increments,
//!   one-shot action clears, and 3-strike Stage 2 fallbacks are single-sector (`512 B`) atomic
//!   writes alternating between Copy A (sector `1`) and Copy B (sector `5`).
//! - Steady-state settled boots (`!trial_pending && boot_attempts == 0 && last_stage1_rc == OK`
//!   with `next_action == None`) perform **ZERO `mmcblk0boot1` writes**.
//! - Dual-sector arbitration always picks the CRC-32-valid v2 copy with the highest monotonic
//!   `seq: u64`; a power cut mid-write can corrupt at most one copy while the opposite sector
//!   remains intact.
//! - Binary wire layout matches `boot/stage1/board/mazda/cmu_gen1/mzb1.h` byte-for-byte
//!   (enforced by C11 `_Static_assert` + `mzb1_v2_test.c`, golden IEEE CRC-32 `0xDCDC286A`,
//!   and the `mzb1.h` ABI contract test).

#![forbid(unsafe_code)]

mod codec;
#[cfg(test)]
mod tests;

pub use codec::crc32_ieee;

use crate::os_meta::DefaultOs;

/// 4-byte ASCII magic (`"MZB1"`, `0x31425A4D` little-endian).
pub const MZB1_MAGIC: [u8; 4] = *b"MZB1";
/// Current single-slot `MZB1` binary schema version.
pub const MZB1_SCHEMA_VER: u16 = 2;
/// Exact on-disk sector size in bytes (`512 B`).
pub const MZB1_SIZE: usize = 512;
/// Offset of the trailing IEEE 802.3 CRC-32 field (`508`).
pub const MZB1_CRC_OFFSET: usize = 508;

/// `mmcblk0boot1` (eMMC hardware partition 2) sector indices for redundant `MZB1` copies.
pub const MZB1_SECTOR_A: u64 = 1;
pub const MZB1_SECTOR_B: u64 = 5;
/// Byte offsets inside `/dev/mmcblk0boot1` corresponding to sectors `1` and `5`.
pub const MZB1_OFFSET_A: u64 = MZB1_SECTOR_A * 512;
pub const MZB1_OFFSET_B: u64 = MZB1_SECTOR_B * 512;

/// Reserved `boot1` sectors owned by sibling headers (compile-time disjointness proof).
const BOOT1_RESERVED_LEGACY_A: u64 = 0;
const BOOT1_RESERVED_LEGACY_B: u64 = 4;
const BOOT1_RESERVED_ANCHOR_A_START: u64 = 2;
const BOOT1_RESERVED_ANCHOR_A_END: u64 = 3;
const BOOT1_RESERVED_ANCHOR_B_START: u64 = 6;
const BOOT1_RESERVED_ANCHOR_B_END: u64 = 7;

const _: () = {
    assert!(MZB1_SECTOR_A != BOOT1_RESERVED_LEGACY_A);
    assert!(MZB1_SECTOR_A != BOOT1_RESERVED_LEGACY_B);
    assert!(
        MZB1_SECTOR_A < BOOT1_RESERVED_ANCHOR_A_START
            || MZB1_SECTOR_A > BOOT1_RESERVED_ANCHOR_A_END
    );
    assert!(
        MZB1_SECTOR_A < BOOT1_RESERVED_ANCHOR_B_START
            || MZB1_SECTOR_A > BOOT1_RESERVED_ANCHOR_B_END
    );
    assert!(MZB1_SECTOR_B != BOOT1_RESERVED_LEGACY_A);
    assert!(MZB1_SECTOR_B != BOOT1_RESERVED_LEGACY_B);
    assert!(
        MZB1_SECTOR_B < BOOT1_RESERVED_ANCHOR_A_START
            || MZB1_SECTOR_B > BOOT1_RESERVED_ANCHOR_A_END
    );
    assert!(
        MZB1_SECTOR_B < BOOT1_RESERVED_ANCHOR_B_START
            || MZB1_SECTOR_B > BOOT1_RESERVED_ANCHOR_B_END
    );
    assert!(MZB1_SECTOR_A != MZB1_SECTOR_B);
    assert!(MZB1_OFFSET_A == 0x200);
    assert!(MZB1_OFFSET_B == 0xA00);
};

/// Optional Stage 1 flag: emit verbose UART2 diagnostics during boot.
pub const MZB1_FLAG_VERBOSE_UART: u16 = 0x0001;
/// Mask of all currently defined `flags` bits.
pub const MZB1_FLAGS_KNOWN_MASK: u16 = MZB1_FLAG_VERBOSE_UART;

/// Wire encoding for `trial_pending` at offset `0x010`.
pub const MZB1_TRIAL_SETTLED: u8 = 0;
pub const MZB1_TRIAL_PENDING: u8 = 1;

/// Default and permitted range for `max_attempts` (3-strike Stage 2 recovery).
pub const MZB1_DEFAULT_MAX_ATTEMPTS: u8 = 3;
pub const MZB1_MIN_ATTEMPTS: u8 = 1;
pub const MZB1_MAX_ATTEMPTS_CAP: u8 = 10;

/// Default MBR partition numbers (`p3` = 16 MiB kernel-RO Stage 2 + factory backups;
/// `p4` = ~1.97 GiB writable custom OS sandbox).
pub const MZB1_DEFAULT_STAGE2_PART: u8 = 3;
pub const MZB1_DEFAULT_OS_PART: u8 = 4;
pub const MZB1_MIN_DATA_PART: u8 = 3;
pub const MZB1_MAX_DATA_PART: u8 = 4;

/// Current Stage 1 ABI version understood by single-slot `boot/stage1/` (`MZB1 v2`).
pub const MZB1_STAGE1_ABI_V2: u32 = 2;

/// Stage 1 `last_stage1_rc` diagnostic codes persisted in `MZB1 v2`.
pub const MZB1_RC_OK: u32 = 0;
// 1 reserved (retired v1 MZB1_RC_ROLLED_BACK)
pub const MZB1_RC_STRIKE_EXHAUSTED: u32 = 2;
pub const MZB1_RC_OS_LOAD_ERR: u32 = 3;
pub const MZB1_RC_ABI_TOO_OLD: u32 = 4;
pub const MZB1_RC_STAGE2_LOAD_ERR: u32 = 5;
pub const MZB1_RC_STOCK_LOAD_ERR: u32 = 6;

/// Golden cross-language IEEE 802.3 CRC-32 locked between `mzb1.h` (`mzb1_v2_test.c`) and Rust.
pub const MZB1_GOLDEN_V2_CRC32: u32 = 0xDCDC_286A;

/// One-shot Stage 1 directive written by Stage 2 or a running OS.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Mzb1NextAction {
    /// Normal policy (`default_os` + settled/trial custom OS).
    None = 0,
    /// Clear directive atomically and enter Stage 2 interactive Boot Menu.
    BootMenu = 1,
    /// Clear directive atomically and boot factory Mazda Connect once.
    BootStock = 2,
    /// Clear directive atomically and boot custom OS once (even if `default_os == Stock`).
    BootCustomOnce = 3,
    /// Clear directive atomically, arm `trial_pending = true`, reset `boot_attempts = 0`, and boot custom OS.
    InstallComplete = 4,
}

impl Mzb1NextAction {
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::None),
            1 => Some(Self::BootMenu),
            2 => Some(Self::BootStock),
            3 => Some(Self::BootCustomOnce),
            4 => Some(Self::InstallComplete),
            _ => None,
        }
    }

    pub const fn as_u8(self) -> u8 {
        self as u8
    }
}

/// Errors returned while validating, encoding, decoding, or arbitrating `MZB1 v2` blocks.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Mzb1Error {
    #[error("MZB1 sector must be {MZB1_SIZE} bytes, got {0}")]
    InvalidLength(usize),
    #[error("MZB1 bad magic: {0:02x?}")]
    BadMagic([u8; 4]),
    #[error("MZB1 unsupported schema_ver={0}")]
    UnsupportedSchema(u16),
    #[error("MZB1 CRC-32 mismatch: expected 0x{expected:08x}, got 0x{actual:08x}")]
    BadCrc { expected: u32, actual: u32 },
    #[error("MZB1 invalid trial_pending={0} (expected 0 or 1)")]
    InvalidTrialPending(u8),
    #[error("MZB1 reserved0 must be 0, got 0x{0:02x}")]
    NonZeroReserved0(u8),
    #[error("MZB1 invalid default_os={0}")]
    InvalidDefaultOs(u8),
    #[error("MZB1 invalid next_action={0}")]
    InvalidNextAction(u8),
    #[error(
        "MZB1 invalid max_attempts={0} (expected {MZB1_MIN_ATTEMPTS}..={MZB1_MAX_ATTEMPTS_CAP})"
    )]
    InvalidMaxAttempts(u8),
    #[error("MZB1 invalid {field}={value} (expected {MZB1_MIN_DATA_PART}..={MZB1_MAX_DATA_PART})")]
    InvalidPartitionNum { field: &'static str, value: u8 },
    #[error("MZB1 monotonic seq overflow")]
    SeqOverflow,
    #[error("MZB1 neither sector 1 nor sector 5 contains a valid v2 copy")]
    NoValidCopy,
}

/// Validated high-level single-slot `MZB1 v2` boot-control block.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1ControlBlock {
    pub schema_ver: u16,
    pub flags: u16,
    pub seq: u64,
    /// `false` = settled steady-state (zero `boot1` writes on boot); `true` = active 3-strike trial.
    pub trial_pending: bool,
    pub default_os: DefaultOs,
    pub boot_attempts: u8,
    pub max_attempts: u8,
    pub next_action: Mzb1NextAction,
    pub stage2_part_num: u8,
    pub os_part_num: u8,
    pub last_stage1_rc: u32,
    pub min_stage1_abi: u32,
    pub p3_start_lba: u64,
    pub p3_sectors: u64,
    pub p4_start_lba: u64,
    pub p4_sectors: u64,
}

impl Default for Mzb1ControlBlock {
    fn default() -> Self {
        Self {
            schema_ver: MZB1_SCHEMA_VER,
            flags: 0,
            seq: 1,
            trial_pending: false,
            default_os: DefaultOs::Custom,
            boot_attempts: 0,
            max_attempts: MZB1_DEFAULT_MAX_ATTEMPTS,
            next_action: Mzb1NextAction::None,
            stage2_part_num: MZB1_DEFAULT_STAGE2_PART,
            os_part_num: MZB1_DEFAULT_OS_PART,
            last_stage1_rc: MZB1_RC_OK,
            min_stage1_abi: MZB1_STAGE1_ABI_V2,
            p3_start_lba: 0,
            p3_sectors: 0,
            p4_start_lba: 0,
            p4_sectors: 0,
        }
    }
}

/// Result of arbitrating redundant `MZB1 v2` Copy A (sector `1`) and Copy B (sector `5`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Mzb1Arbitration {
    /// Winning valid `MZB1 v2` block (highest monotonic `seq`).
    pub block: Mzb1ControlBlock,
    /// `mmcblk0boot1` sector (`1` or `5`) holding the winning copy.
    pub active_sector: u64,
    /// Opposite `mmcblk0boot1` sector (`5` or `1`) where the next atomic update must be written.
    pub next_write_sector: u64,
    /// Whether Copy A (sector `1`) passed magic/schema/CRC validation.
    pub copy_a_valid: bool,
    /// Whether Copy B (sector `5`) passed magic/schema/CRC validation.
    pub copy_b_valid: bool,
}

impl Mzb1Arbitration {
    /// True if exactly one copy was valid and the sibling sector was blank or torn.
    pub const fn has_torn_sibling(&self) -> bool {
        self.copy_a_valid ^ self.copy_b_valid
    }

    /// Increment `seq` monotonically, validate `updated`, and encode a 512-byte sector targeting
    /// `self.next_write_sector` (`1 <-> 5`).
    pub fn prepare_next_write(
        &self,
        mut updated: Mzb1ControlBlock,
    ) -> Result<(u64, [u8; MZB1_SIZE]), Mzb1Error> {
        let next_seq = self
            .block
            .seq
            .checked_add(1)
            .ok_or(Mzb1Error::SeqOverflow)?;
        updated.seq = next_seq;
        let bytes = updated.encode()?;
        Ok((self.next_write_sector, bytes))
    }
}
