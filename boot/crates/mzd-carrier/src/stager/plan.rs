// SPDX-License-Identifier: GPL-3.0-or-later
//! `zImage` + DTB staging preflight planning delegating to canonical `mzd-boot-kexec` FDT/zImage parsers.

use super::{
    MAX_STAGED_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, StageError, StagedPayloadPlan, align_up_32,
};
use crate::verify::{MAX_DTB_BYTES, MAX_KERNEL_BYTES};
use mzd_boot_kexec::fdt::{FDT_MAGIC, read_chosen_property};
use mzd_boot_kexec::zimage::strip_appended_dtb_len;

/// Compute the exact staging plan directly from already-verified in-memory `kernel` + `dtb` slices.
pub fn plan_staged_payload_from_slices(
    kernel: &[u8],
    dtb: &[u8],
) -> Result<StagedPayloadPlan, StageError> {
    if kernel.len() as u64 > MAX_KERNEL_BYTES {
        return Err(StageError::InvalidSize {
            payload_bytes: kernel.len() as u64,
            min: MIN_STAGED_PAYLOAD_BYTES,
            max: MAX_KERNEL_BYTES as usize,
        });
    }
    if dtb.len() < 4 {
        return Err(StageError::InvalidZimageHeader(format!(
            "dtb too small ({} bytes)",
            dtb.len()
        )));
    }
    if dtb.len() as u64 > MAX_DTB_BYTES {
        return Err(StageError::InvalidSize {
            payload_bytes: dtb.len() as u64,
            min: 4,
            max: MAX_DTB_BYTES as usize,
        });
    }
    if dtb[..4] != FDT_MAGIC {
        return Err(StageError::InvalidZimageHeader(
            "dtb missing FDT magic 0xd00dfeed".to_string(),
        ));
    }

    let (kernel_staged_len, replaced_embedded_dtb) =
        strip_appended_dtb_len(kernel).map_err(|e| StageError::InvalidZimageHeader(e.0))?;

    let payload_bytes_u64 = (kernel_staged_len as u64).saturating_add(dtb.len() as u64);
    if payload_bytes_u64 < MIN_STAGED_PAYLOAD_BYTES as u64
        || payload_bytes_u64 > MAX_STAGED_PAYLOAD_BYTES as u64
    {
        return Err(StageError::InvalidSize {
            payload_bytes: payload_bytes_u64,
            min: MIN_STAGED_PAYLOAD_BYTES,
            max: MAX_STAGED_PAYLOAD_BYTES,
        });
    }

    let payload_bytes =
        kernel_staged_len
            .checked_add(dtb.len())
            .ok_or(StageError::InvalidSize {
                payload_bytes: payload_bytes_u64,
                min: MIN_STAGED_PAYLOAD_BYTES,
                max: MAX_STAGED_PAYLOAD_BYTES,
            })?;
    let payload_aligned_bytes = align_up_32(payload_bytes).ok_or(StageError::InvalidSize {
        payload_bytes: payload_bytes_u64,
        min: MIN_STAGED_PAYLOAD_BYTES,
        max: MAX_STAGED_PAYLOAD_BYTES,
    })?;

    Ok(StagedPayloadPlan {
        kernel_staged_len,
        kernel_file_len: kernel.len(),
        replaced_embedded_dtb,
        dtb_len: dtb.len(),
        initrd_offset: None,
        initrd_len: 0,
        payload_bytes,
        payload_aligned_bytes,
    })
}

/// Return `true` iff property `prop_name` exists directly under `/chosen` in a valid FDT v17 DTB.
pub fn dtb_has_chosen_property(dtb: &[u8], prop_name: &str) -> bool {
    read_chosen_property(dtb, prop_name)
        .ok()
        .flatten()
        .is_some()
}
