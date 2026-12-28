// SPDX-License-Identifier: GPL-3.0-or-later
//! Strictly read-only Guard #3 CMU storage probing (`mmcblk0` MBR, `mmcblk0boot1` state, and
//! `/dev/ffx00` geometry/sector-0 classification).

use mzd_boot_layout::classifier::{
    Boot1ProbeState, CmuStorageSnapshot, CmuStorageState, classify_cmu_storage,
};
use mzd_boot_layout::mzb1_io::{has_legacy_v1_mzb1_on_boot1, read_mzb1_from_boot1};
use std::fs::OpenOptions;
use std::io::Read;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

pub(crate) fn read_prefix_512_nofollow(path: &Path) -> Option<[u8; 512]> {
    let mut file = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
        .ok()?;
    let mut buf = [0u8; 512];
    file.read_exact(&mut buf).ok()?;
    Some(buf)
}

/// Strictly read-only probe of `/dev/mmcblk0boot1` (or an offline regular-file fixture) into
/// [`Boot1ProbeState`] for upfront Guard #3 classification.
pub fn probe_boot1_state(boot1_path: Option<&Path>, allow_regular_file: bool) -> Boot1ProbeState {
    let Some(path) = boot1_path else {
        return Boot1ProbeState::Unavailable;
    };
    let mut file = match OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path)
    {
        Ok(f) => f,
        Err(_) => return Boot1ProbeState::Unavailable,
    };

    // Heap-allocated 64 KiB buffer to stay safely within Stock 3.0.35's 128 KiB stack limit.
    let mut buf = vec![0u8; 65_536];
    let mut total: u64 = 0;
    let mut all_zero = true;
    let mut all_ff = true;
    let mut first4 = [0u8; 4];
    let mut have_first4 = 0usize;

    loop {
        let n = match file.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) => return Boot1ProbeState::Unavailable,
        };
        if have_first4 < 4 {
            let take = (4 - have_first4).min(n);
            first4[have_first4..have_first4 + take].copy_from_slice(&buf[..take]);
            have_first4 += take;
        }
        if all_zero && buf[..n].iter().any(|&b| b != 0x00) {
            all_zero = false;
        }
        if all_ff && buf[..n].iter().any(|&b| b != 0xff) {
            all_ff = false;
        }
        total = total.saturating_add(n as u64);
        if total > crate::preflight::MAX_BOOT1_BYTES {
            return Boot1ProbeState::Unavailable;
        }
    }

    if total < crate::preflight::MIN_BOOT1_BYTES {
        return Boot1ProbeState::TooSmall { bytes: total };
    }
    if all_zero || all_ff {
        return Boot1ProbeState::Blank;
    }
    if read_mzb1_from_boot1(path, allow_regular_file)
        .ok()
        .flatten()
        .is_some()
    {
        return Boot1ProbeState::HasMzb1;
    }
    if has_legacy_v1_mzb1_on_boot1(path, allow_regular_file).unwrap_or(false) {
        return Boot1ProbeState::HasLegacyMzb1V1;
    }
    if crate::mzf1::read_mzf1_anchor(path).ok().flatten().is_some() {
        return Boot1ProbeState::HasLegacyGreenlight;
    }
    if crate::preflight::DEFAULT_GREENLIGHT_BOOT1_MAGICS
        .iter()
        .any(|m| m.as_slice() == first4.as_slice())
    {
        return Boot1ProbeState::HasLegacyGreenlight;
    }
    Boot1ProbeState::UnknownNonZero { first4 }
}

/// Strictly read-only file-level storage probe feeding [`classify_cmu_storage`].
pub fn probe_cmu_storage_from_paths(
    emmc_path: &Path,
    emmc_total_sectors: u64,
    boot1_path: Option<&Path>,
    ffx00_path: &Path,
    allow_regular_file: bool,
    has_incomplete_recovery_journal: bool,
) -> CmuStorageState {
    let emmc_mbr = read_prefix_512_nofollow(emmc_path);
    let boot1 = probe_boot1_state(boot1_path, allow_regular_file);
    let ffx00_sector0 = read_prefix_512_nofollow(ffx00_path);
    let ffx00_total_sectors = crate::probe_block_device_size_bytes_ro(ffx00_path)
        .ok()
        .and_then(|bytes| (bytes % 512 == 0).then_some(bytes / 512))
        .and_then(|secs| u32::try_from(secs).ok());
    classify_cmu_storage(&CmuStorageSnapshot {
        emmc_total_sectors,
        emmc_mbr,
        boot1,
        ffx00_total_sectors,
        ffx00_sector0,
        has_incomplete_recovery_journal,
    })
}
