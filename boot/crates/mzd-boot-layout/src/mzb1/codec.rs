// SPDX-License-Identifier: GPL-3.0-or-later
//! IEEE CRC-32, binary wire encode/decode, dual-sector arbitration, legacy `v1` upgrade parsers,
//! and the pure-Rust Stage 1 boot-decision mirror for `MZB1 v2`.

#![forbid(unsafe_code)]

use super::{
    Mzb1Arbitration, Mzb1ControlBlock, Mzb1Error, Mzb1NextAction, Mzb1Stage1Decision,
    Mzb1Stage1Target, MZB1_CRC_OFFSET, MZB1_MAGIC, MZB1_MAX_ATTEMPTS_CAP, MZB1_MAX_DATA_PART,
    MZB1_MIN_ATTEMPTS, MZB1_MIN_DATA_PART, MZB1_RC_ABI_TOO_OLD, MZB1_RC_OK,
    MZB1_RC_STRIKE_EXHAUSTED, MZB1_SCHEMA_VER, MZB1_SCHEMA_VER_LEGACY_V1, MZB1_SECTOR_A,
    MZB1_SECTOR_B, MZB1_SIZE, MZB1_STAGE1_ABI_V2, MZB1_TRIAL_PENDING, MZB1_TRIAL_SETTLED,
};
use crate::os_meta::DefaultOs;

/// Pure safe Rust IEEE 802.3 CRC-32 (`0xEDB88320` reflected polynomial, matching `mzb1_crc32_ieee`).
pub fn crc32_ieee(bytes: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in bytes {
        crc ^= u32::from(b);
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

/// Fail-closed detector for a valid-CRC retired legacy `MZB1` `schema_ver == 1` sector
/// (exact mirror of `mzb1.h::mzb1_is_legacy_v1()`).
pub fn is_legacy_v1_sector(buf: &[u8]) -> bool {
    if buf.len() != MZB1_SIZE {
        return false;
    }
    if buf[0..4] != MZB1_MAGIC {
        return false;
    }
    let schema_ver = u16::from_le_bytes([buf[0x004], buf[0x005]]);
    if schema_ver != MZB1_SCHEMA_VER_LEGACY_V1 {
        return false;
    }
    let stored_crc = u32::from_le_bytes([
        buf[MZB1_CRC_OFFSET],
        buf[MZB1_CRC_OFFSET + 1],
        buf[MZB1_CRC_OFFSET + 2],
        buf[MZB1_CRC_OFFSET + 3],
    ]);
    crc32_ieee(&buf[..MZB1_CRC_OFFSET]) == stored_crc
}

/// Extract the highest `seq` among any valid-CRC legacy `MZB1 v1` copies (used to keep monotonic
/// `seq` moving forward when upgrading an existing `v1` car cleanly to `MZB1 v2`).
pub fn max_legacy_v1_seq(copy_a: &[u8; MZB1_SIZE], copy_b: &[u8; MZB1_SIZE]) -> Option<u64> {
    let seq_a = is_legacy_v1_sector(copy_a).then(|| {
        u64::from_le_bytes([
            copy_a[0x008],
            copy_a[0x009],
            copy_a[0x00A],
            copy_a[0x00B],
            copy_a[0x00C],
            copy_a[0x00D],
            copy_a[0x00E],
            copy_a[0x00F],
        ])
    });
    let seq_b = is_legacy_v1_sector(copy_b).then(|| {
        u64::from_le_bytes([
            copy_b[0x008],
            copy_b[0x009],
            copy_b[0x00A],
            copy_b[0x00B],
            copy_b[0x00C],
            copy_b[0x00D],
            copy_b[0x00E],
            copy_b[0x00F],
        ])
    });
    match (seq_a, seq_b) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (Some(a), None) => Some(a),
        (None, Some(b)) => Some(b),
        (None, None) => None,
    }
}

/// Extract preserved eMMC partition geometry, `default_os`, `max_attempts`, and `seq` from a
/// valid-CRC retired legacy `MZB1 v1` sector (`schema_ver == 1`) into a validated `MZB1 v2` block
/// for seamless power-cut-safe `v1 -> v2` in-place upgrade in Stage 2.
pub fn parse_legacy_v1_sector_for_upgrade(buf: &[u8; MZB1_SIZE]) -> Option<Mzb1ControlBlock> {
    if !is_legacy_v1_sector(buf) {
        return None;
    }
    let seq = u64::from_le_bytes(buf[0x008..0x010].try_into().ok()?);
    let default_os = u8_to_default_os(buf[0x012])?;
    let max_attempts = buf[0x014];
    let stage2_part_num = buf[0x016];
    let os_part_num = buf[0x017];
    let p3_start_lba = u64::from_le_bytes(buf[0x020..0x028].try_into().ok()?);
    let p3_sectors = u64::from_le_bytes(buf[0x028..0x030].try_into().ok()?);
    let p4_start_lba = u64::from_le_bytes(buf[0x030..0x038].try_into().ok()?);
    let p4_sectors = u64::from_le_bytes(buf[0x038..0x040].try_into().ok()?);
    let blk = Mzb1ControlBlock {
        schema_ver: MZB1_SCHEMA_VER,
        flags: 0,
        seq: seq.max(1),
        trial_pending: true,
        default_os,
        boot_attempts: 0,
        max_attempts,
        next_action: Mzb1NextAction::None,
        stage2_part_num,
        os_part_num,
        last_stage1_rc: MZB1_RC_OK,
        min_stage1_abi: MZB1_STAGE1_ABI_V2,
        p3_start_lba,
        p3_sectors,
        p4_start_lba,
        p4_sectors,
    };
    blk.validate().ok()?;
    Some(blk)
}

const fn default_os_to_u8(os: DefaultOs) -> u8 {
    match os {
        DefaultOs::Custom => 0,
        DefaultOs::Stock => 1,
    }
}

const fn u8_to_default_os(raw: u8) -> Option<DefaultOs> {
    match raw {
        0 => Some(DefaultOs::Custom),
        1 => Some(DefaultOs::Stock),
        _ => None,
    }
}

impl Mzb1ControlBlock {
    /// Validate all structural invariants before encoding or executing a Stage 1 step.
    pub fn validate(&self) -> Result<(), Mzb1Error> {
        if self.schema_ver != MZB1_SCHEMA_VER {
            return Err(Mzb1Error::UnsupportedSchema(self.schema_ver));
        }
        if self.max_attempts < MZB1_MIN_ATTEMPTS || self.max_attempts > MZB1_MAX_ATTEMPTS_CAP {
            return Err(Mzb1Error::InvalidMaxAttempts(self.max_attempts));
        }
        if self.stage2_part_num < MZB1_MIN_DATA_PART || self.stage2_part_num > MZB1_MAX_DATA_PART {
            return Err(Mzb1Error::InvalidPartitionNum {
                field: "stage2_part_num",
                value: self.stage2_part_num,
            });
        }
        if self.os_part_num < MZB1_MIN_DATA_PART || self.os_part_num > MZB1_MAX_DATA_PART {
            return Err(Mzb1Error::InvalidPartitionNum {
                field: "os_part_num",
                value: self.os_part_num,
            });
        }
        Ok(())
    }

    /// Encode this block into an exact 512-byte little-endian `MZB1 v2` sector with trailing CRC-32.
    pub fn encode(&self) -> Result<[u8; MZB1_SIZE], Mzb1Error> {
        self.validate()?;

        let mut buf = [0u8; MZB1_SIZE];
        buf[0x000..0x004].copy_from_slice(&MZB1_MAGIC);
        buf[0x004..0x006].copy_from_slice(&self.schema_ver.to_le_bytes());
        buf[0x006..0x008].copy_from_slice(&self.flags.to_le_bytes());
        buf[0x008..0x010].copy_from_slice(&self.seq.to_le_bytes());
        buf[0x010] = if self.trial_pending {
            MZB1_TRIAL_PENDING
        } else {
            MZB1_TRIAL_SETTLED
        };
        buf[0x011] = 0; // reserved0 strictly zero
        buf[0x012] = default_os_to_u8(self.default_os);
        buf[0x013] = self.boot_attempts;
        buf[0x014] = self.max_attempts;
        buf[0x015] = self.next_action.as_u8();
        buf[0x016] = self.stage2_part_num;
        buf[0x017] = self.os_part_num;
        buf[0x018..0x01C].copy_from_slice(&self.last_stage1_rc.to_le_bytes());
        buf[0x01C..0x020].copy_from_slice(&self.min_stage1_abi.to_le_bytes());
        buf[0x020..0x028].copy_from_slice(&self.p3_start_lba.to_le_bytes());
        buf[0x028..0x030].copy_from_slice(&self.p3_sectors.to_le_bytes());
        buf[0x030..0x038].copy_from_slice(&self.p4_start_lba.to_le_bytes());
        buf[0x038..0x040].copy_from_slice(&self.p4_sectors.to_le_bytes());
        // Bytes 0x040..0x1FC stay zeroed.

        let crc = crc32_ieee(&buf[..MZB1_CRC_OFFSET]);
        buf[MZB1_CRC_OFFSET..MZB1_SIZE].copy_from_slice(&crc.to_le_bytes());
        Ok(buf)
    }

    /// Decode and strictly validate a 512-byte `MZB1 v2` sector.
    pub fn decode(buf: &[u8]) -> Result<Self, Mzb1Error> {
        if buf.len() != MZB1_SIZE {
            return Err(Mzb1Error::InvalidLength(buf.len()));
        }
        let magic: [u8; 4] = [buf[0], buf[1], buf[2], buf[3]];
        if magic != MZB1_MAGIC {
            return Err(Mzb1Error::BadMagic(magic));
        }

        let stored_crc = u32::from_le_bytes([
            buf[MZB1_CRC_OFFSET],
            buf[MZB1_CRC_OFFSET + 1],
            buf[MZB1_CRC_OFFSET + 2],
            buf[MZB1_CRC_OFFSET + 3],
        ]);
        let calc_crc = crc32_ieee(&buf[..MZB1_CRC_OFFSET]);
        if stored_crc != calc_crc {
            return Err(Mzb1Error::BadCrc {
                expected: calc_crc,
                actual: stored_crc,
            });
        }

        let schema_ver = u16::from_le_bytes([buf[0x004], buf[0x005]]);
        if schema_ver != MZB1_SCHEMA_VER {
            return Err(Mzb1Error::UnsupportedSchema(schema_ver));
        }
        let flags = u16::from_le_bytes([buf[0x006], buf[0x007]]);
        let seq = u64::from_le_bytes([
            buf[0x008], buf[0x009], buf[0x00A], buf[0x00B], buf[0x00C], buf[0x00D], buf[0x00E],
            buf[0x00F],
        ]);

        let trial_pending = match buf[0x010] {
            MZB1_TRIAL_SETTLED => false,
            MZB1_TRIAL_PENDING => true,
            other => return Err(Mzb1Error::InvalidTrialPending(other)),
        };
        if buf[0x011] != 0 {
            return Err(Mzb1Error::NonZeroReserved0(buf[0x011]));
        }
        let default_os =
            u8_to_default_os(buf[0x012]).ok_or(Mzb1Error::InvalidDefaultOs(buf[0x012]))?;
        let boot_attempts = buf[0x013];
        let max_attempts = buf[0x014];
        let next_action =
            Mzb1NextAction::from_u8(buf[0x015]).ok_or(Mzb1Error::InvalidNextAction(buf[0x015]))?;
        let stage2_part_num = buf[0x016];
        let os_part_num = buf[0x017];

        let last_stage1_rc = u32::from_le_bytes([buf[0x018], buf[0x019], buf[0x01A], buf[0x01B]]);
        let min_stage1_abi = u32::from_le_bytes([buf[0x01C], buf[0x01D], buf[0x01E], buf[0x01F]]);
        let p3_start_lba = u64::from_le_bytes([
            buf[0x020], buf[0x021], buf[0x022], buf[0x023], buf[0x024], buf[0x025], buf[0x026],
            buf[0x027],
        ]);
        let p3_sectors = u64::from_le_bytes([
            buf[0x028], buf[0x029], buf[0x02A], buf[0x02B], buf[0x02C], buf[0x02D], buf[0x02E],
            buf[0x02F],
        ]);
        let p4_start_lba = u64::from_le_bytes([
            buf[0x030], buf[0x031], buf[0x032], buf[0x033], buf[0x034], buf[0x035], buf[0x036],
            buf[0x037],
        ]);
        let p4_sectors = u64::from_le_bytes([
            buf[0x038], buf[0x039], buf[0x03A], buf[0x03B], buf[0x03C], buf[0x03D], buf[0x03E],
            buf[0x03F],
        ]);

        let block = Self {
            schema_ver,
            flags,
            seq,
            trial_pending,
            default_os,
            boot_attempts,
            max_attempts,
            next_action,
            stage2_part_num,
            os_part_num,
            last_stage1_rc,
            min_stage1_abi,
            p3_start_lba,
            p3_sectors,
            p4_start_lba,
            p4_sectors,
        };
        block.validate()?;
        Ok(block)
    }

    /// Arbitrate Copy A (`mmcblk0boot1` sector `1`) vs Copy B (sector `5`).
    ///
    /// Selects the CRC-32-valid v2 copy with the highest monotonic `seq`. On exact tie (both valid
    /// with equal `seq`), Copy A wins and the next write targets Copy B.
    pub fn arbitrate(
        copy_a: &[u8; MZB1_SIZE],
        copy_b: &[u8; MZB1_SIZE],
    ) -> Result<Mzb1Arbitration, Mzb1Error> {
        let a = Self::decode(copy_a).ok();
        let b = Self::decode(copy_b).ok();

        match (a, b) {
            (Some(ba), Some(bb)) => {
                if ba.seq >= bb.seq {
                    Ok(Mzb1Arbitration {
                        block: ba,
                        active_sector: MZB1_SECTOR_A,
                        next_write_sector: MZB1_SECTOR_B,
                        copy_a_valid: true,
                        copy_b_valid: true,
                    })
                } else {
                    Ok(Mzb1Arbitration {
                        block: bb,
                        active_sector: MZB1_SECTOR_B,
                        next_write_sector: MZB1_SECTOR_A,
                        copy_a_valid: true,
                        copy_b_valid: true,
                    })
                }
            }
            (Some(ba), None) => Ok(Mzb1Arbitration {
                block: ba,
                active_sector: MZB1_SECTOR_A,
                next_write_sector: MZB1_SECTOR_B,
                copy_a_valid: true,
                copy_b_valid: false,
            }),
            (None, Some(bb)) => Ok(Mzb1Arbitration {
                block: bb,
                active_sector: MZB1_SECTOR_B,
                next_write_sector: MZB1_SECTOR_A,
                copy_a_valid: false,
                copy_b_valid: true,
            }),
            (None, None) => Err(Mzb1Error::NoValidCopy),
        }
    }

    /// Evaluate one Stage 1 boot cycle (exact mirror of `boot/stage1/board/mazda/cmu_gen1/mzb1.h::mzb1_plan_boot()`).
    pub fn evaluate_stage1_boot(
        &self,
        stage1_abi: u32,
        back_held: bool,
    ) -> Result<Mzb1Stage1Decision, Mzb1Error> {
        self.validate()?;

        if back_held {
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_OK,
                },
                next_block: None,
            });
        }

        if self.min_stage1_abi > stage1_abi {
            let mut next = self.clone();
            next.last_stage1_rc = MZB1_RC_ABI_TOO_OLD;
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_ABI_TOO_OLD,
                },
                next_block: Some(next),
            });
        }

        if self.next_action == Mzb1NextAction::BootMenu {
            let mut next = self.clone();
            next.next_action = Mzb1NextAction::None;
            next.last_stage1_rc = MZB1_RC_OK;
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_OK,
                },
                next_block: Some(next),
            });
        }

        if self.next_action == Mzb1NextAction::BootStock
            || (self.default_os == DefaultOs::Stock
                && self.next_action != Mzb1NextAction::BootCustomOnce
                && self.next_action != Mzb1NextAction::InstallComplete)
        {
            let next_block = if self.next_action == Mzb1NextAction::BootStock {
                let mut next = self.clone();
                next.next_action = Mzb1NextAction::None;
                next.last_stage1_rc = MZB1_RC_OK;
                Some(next)
            } else {
                None
            };
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stock,
                next_block,
            });
        }

        let mut next = self.clone();
        let had_install_complete = next.next_action == Mzb1NextAction::InstallComplete;
        let had_action = next.next_action != Mzb1NextAction::None;
        if had_install_complete {
            next.next_action = Mzb1NextAction::None;
            next.trial_pending = true;
            next.boot_attempts = 0;
        } else if next.next_action == Mzb1NextAction::BootCustomOnce {
            next.next_action = Mzb1NextAction::None;
        }

        if !next.trial_pending && next.boot_attempts == 0 {
            let next_block = if had_action || next.last_stage1_rc != MZB1_RC_OK {
                next.last_stage1_rc = MZB1_RC_OK;
                Some(next)
            } else {
                None
            };
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::CustomOs { attempt: 0 },
                next_block,
            });
        }

        if next.boot_attempts >= next.max_attempts {
            next.last_stage1_rc = MZB1_RC_STRIKE_EXHAUSTED;
            return Ok(Mzb1Stage1Decision {
                target: Mzb1Stage1Target::Stage2 {
                    reason_rc: MZB1_RC_STRIKE_EXHAUSTED,
                },
                next_block: Some(next),
            });
        }

        next.boot_attempts = next.boot_attempts.saturating_add(1);
        next.last_stage1_rc = MZB1_RC_OK;
        Ok(Mzb1Stage1Decision {
            target: Mzb1Stage1Target::CustomOs {
                attempt: next.boot_attempts,
            },
            next_block: Some(next),
        })
    }

    /// True when the custom OS is already settled in steady-state (`!trial_pending`,
    /// `boot_attempts == 0`, and `last_stage1_rc == MZB1_RC_OK`), so both Stage 1 and
    /// `mzd-boot mzb1 settle` skip redundant `mmcblk0boot1` flash writes.
    pub const fn is_settled(&self) -> bool {
        !self.trial_pending && self.boot_attempts == 0 && self.last_stage1_rc == MZB1_RC_OK
    }

    /// Settle a confirmed boot (called by the booted OS or `mzd-boot mzb1 settle`):
    /// clears `trial_pending = false`, resets `boot_attempts = 0`, and clears `last_stage1_rc`.
    pub fn mark_boot_settled(&self) -> Result<Self, Mzb1Error> {
        self.validate()?;
        let mut settled = self.clone();
        settled.trial_pending = false;
        settled.boot_attempts = 0;
        settled.last_stage1_rc = MZB1_RC_OK;
        Ok(settled)
    }
}
