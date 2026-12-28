// SPDX-License-Identifier: GPL-3.0-or-later
//! `zImage` + DTB staging preflight planning and pure-Rust FDT `/chosen` property inspection.

use super::{
    MAX_STAGED_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, StageError, StagedPayloadPlan, align_up_32,
};
use crate::verify::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC, MAX_DTB_BYTES, MAX_KERNEL_BYTES,
};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

/// Inspect `kernel` and `dtb` open file descriptors (already opened with `openat(O_NOFOLLOW)`)
/// and compute the exact staging plan without allocating payload buffers (used by `verify`/`dry-run`).
pub fn plan_staged_payload(
    kernel_file: &mut File,
    dtb_file: &mut File,
) -> Result<StagedPayloadPlan, StageError> {
    let kernel_len_u64 = kernel_file
        .metadata()
        .map_err(|e| StageError::Io(format!("fstat kernel: {e}")))?
        .len();
    let dtb_len_u64 = dtb_file
        .metadata()
        .map_err(|e| StageError::Io(format!("fstat dtb: {e}")))?
        .len();

    validate_kernel_and_dtb_sizes(kernel_len_u64, dtb_len_u64)?;

    dtb_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| StageError::Io(format!("seek dtb start: {e}")))?;
    let mut dtb_magic = [0u8; 4];
    dtb_file
        .read_exact(&mut dtb_magic)
        .map_err(|e| StageError::Io(format!("read dtb FDT magic: {e}")))?;
    if dtb_magic != FDT_MAGIC {
        return Err(StageError::InvalidZimageHeader(
            "dtb missing FDT magic 0xd00dfeed".to_string(),
        ));
    }

    kernel_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| StageError::Io(format!("seek kernel start: {e}")))?;
    let mut hdr = [0u8; 48];
    kernel_file
        .read_exact(&mut hdr)
        .map_err(|e| StageError::Io(format!("read kernel zImage header: {e}")))?;

    if hdr[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(StageError::InvalidZimageHeader(
            "decoupled oc_kexec_jump.ko requires ARM zImage magic 0x016f2818 at offset 0x24"
                .to_string(),
        ));
    }

    let z_start = u32::from_le_bytes(hdr[0x28..0x2c].try_into().unwrap());
    let z_end = u32::from_le_bytes(hdr[0x2c..0x30].try_into().unwrap());
    let mut kernel_staged_u64 = kernel_len_u64;
    let mut replaced_embedded_dtb = false;

    if z_end > z_start {
        let zsz = u64::from(z_end - z_start);
        if zsz >= 48 && zsz < kernel_len_u64 && kernel_len_u64 - zsz >= 4 {
            kernel_file
                .seek(SeekFrom::Start(zsz))
                .map_err(|e| StageError::Io(format!("seek kernel zImage end: {e}")))?;
            let mut tail_magic = [0u8; 4];
            kernel_file
                .read_exact(&mut tail_magic)
                .map_err(|e| StageError::Io(format!("read appended DTB magic: {e}")))?;
            if tail_magic == FDT_MAGIC {
                kernel_staged_u64 = zsz;
                replaced_embedded_dtb = true;
            }
        }
    }

    kernel_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| StageError::Io(format!("rewind kernel: {e}")))?;
    dtb_file
        .seek(SeekFrom::Start(0))
        .map_err(|e| StageError::Io(format!("rewind dtb: {e}")))?;

    let to_usize = |bytes: u64| {
        usize::try_from(bytes).map_err(|_| StageError::InvalidSize {
            payload_bytes: bytes,
            min: MIN_STAGED_PAYLOAD_BYTES,
            max: MAX_STAGED_PAYLOAD_BYTES,
        })
    };

    finalize_staged_plan(
        to_usize(kernel_len_u64)?,
        to_usize(kernel_staged_u64)?,
        replaced_embedded_dtb,
        to_usize(dtb_len_u64)?,
    )
}

/// Compute the exact staging plan directly from already-verified in-memory `kernel` + `dtb` slices
/// (zero extra SD reads or seeks).
pub fn plan_staged_payload_from_slices(
    kernel: &[u8],
    dtb: &[u8],
) -> Result<StagedPayloadPlan, StageError> {
    validate_kernel_and_dtb_sizes(kernel.len() as u64, dtb.len() as u64)?;
    if dtb[..4] != FDT_MAGIC {
        return Err(StageError::InvalidZimageHeader(
            "dtb missing FDT magic 0xd00dfeed".to_string(),
        ));
    }
    if kernel[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(StageError::InvalidZimageHeader(
            "decoupled oc_kexec_jump.ko requires ARM zImage magic 0x016f2818 at offset 0x24"
                .to_string(),
        ));
    }

    let z_start = u32::from_le_bytes(kernel[0x28..0x2c].try_into().unwrap());
    let z_end = u32::from_le_bytes(kernel[0x2c..0x30].try_into().unwrap());
    let mut kernel_staged_len = kernel.len();
    let mut replaced_embedded_dtb = false;

    if z_end > z_start {
        let zsz = (z_end - z_start) as usize;
        if zsz >= 48
            && zsz < kernel.len()
            && kernel.len() - zsz >= 4
            && kernel[zsz..zsz + 4] == FDT_MAGIC
        {
            kernel_staged_len = zsz;
            replaced_embedded_dtb = true;
        }
    }

    finalize_staged_plan(
        kernel.len(),
        kernel_staged_len,
        replaced_embedded_dtb,
        dtb.len(),
    )
}

fn validate_kernel_and_dtb_sizes(kernel_len_u64: u64, dtb_len_u64: u64) -> Result<(), StageError> {
    if kernel_len_u64 < 48 {
        return Err(StageError::InvalidZimageHeader(format!(
            "kernel too small ({kernel_len_u64} bytes; need >= 48 for ARM zImage header)"
        )));
    }
    if kernel_len_u64 > MAX_KERNEL_BYTES {
        return Err(StageError::InvalidSize {
            payload_bytes: kernel_len_u64,
            min: MIN_STAGED_PAYLOAD_BYTES,
            max: MAX_KERNEL_BYTES as usize,
        });
    }
    if dtb_len_u64 < 4 {
        return Err(StageError::InvalidZimageHeader(format!(
            "dtb too small ({dtb_len_u64} bytes)"
        )));
    }
    if dtb_len_u64 > MAX_DTB_BYTES {
        return Err(StageError::InvalidSize {
            payload_bytes: dtb_len_u64,
            min: 4,
            max: MAX_DTB_BYTES as usize,
        });
    }
    Ok(())
}

fn finalize_staged_plan(
    kernel_file_len: usize,
    kernel_staged_len: usize,
    replaced_embedded_dtb: bool,
    dtb_len: usize,
) -> Result<StagedPayloadPlan, StageError> {
    let payload_bytes_u64 = (kernel_staged_len as u64).saturating_add(dtb_len as u64);
    if payload_bytes_u64 < MIN_STAGED_PAYLOAD_BYTES as u64
        || payload_bytes_u64 > MAX_STAGED_PAYLOAD_BYTES as u64
    {
        return Err(StageError::InvalidSize {
            payload_bytes: payload_bytes_u64,
            min: MIN_STAGED_PAYLOAD_BYTES,
            max: MAX_STAGED_PAYLOAD_BYTES,
        });
    }

    let payload_bytes = kernel_staged_len
        .checked_add(dtb_len)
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
        kernel_file_len,
        replaced_embedded_dtb,
        dtb_len,
        initrd_offset: None,
        initrd_len: 0,
        payload_bytes,
        payload_aligned_bytes,
    })
}

/// Strictly walk a Devicetree Blob (FDT v16/v17) and return `true` iff boolean/value property
/// `prop_name` exists directly under `/chosen` (e.g. `greenlight,inplace-zreladdr`).
///
/// Pure Rust, zero external crates, strictly bounds-checked against malformed/truncated DTBs.
pub fn dtb_has_chosen_property(dtb: &[u8], prop_name: &str) -> bool {
    const FDT_HEADER_LEN: usize = 40;
    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_NOP: u32 = 4;
    const FDT_END: u32 = 9;

    if dtb.len() < FDT_HEADER_LEN || dtb[0..4] != FDT_MAGIC {
        return false;
    }
    let rd_be32 = |off: usize| -> Option<u32> {
        let bytes: [u8; 4] = dtb.get(off..off + 4)?.try_into().ok()?;
        Some(u32::from_be_bytes(bytes))
    };

    let Some(totalsize) = rd_be32(4).map(|v| v as usize) else {
        return false;
    };
    let Some(off_struct) = rd_be32(8).map(|v| v as usize) else {
        return false;
    };
    let Some(off_strings) = rd_be32(12).map(|v| v as usize) else {
        return false;
    };
    let Some(version) = rd_be32(20) else {
        return false;
    };
    let Some(size_strings) = rd_be32(32).map(|v| v as usize) else {
        return false;
    };
    let Some(size_struct) = rd_be32(36).map(|v| v as usize) else {
        return false;
    };

    if version < 16 || totalsize > dtb.len() || totalsize < FDT_HEADER_LEN {
        return false;
    }
    let Some(struct_end) = off_struct.checked_add(size_struct) else {
        return false;
    };
    let Some(strings_end) = off_strings.checked_add(size_strings) else {
        return false;
    };
    if struct_end > totalsize || strings_end > totalsize || !off_struct.is_multiple_of(4) {
        return false;
    }
    let strings = &dtb[off_strings..strings_end];

    let mut pos = off_struct;
    let mut depth = 0usize;
    let mut in_chosen = false;

    while pos + 4 <= struct_end {
        let Some(token) = rd_be32(pos) else {
            return false;
        };
        pos += 4;
        match token {
            FDT_BEGIN_NODE => {
                let Some(rel_nul) = dtb[pos..struct_end].iter().position(|&b| b == 0) else {
                    return false;
                };
                let name = std::str::from_utf8(&dtb[pos..pos + rel_nul]).unwrap_or("");
                let name_padded = (rel_nul + 1 + 3) & !3;
                pos = match pos.checked_add(name_padded) {
                    Some(next) if next <= struct_end => next,
                    _ => return false,
                };
                depth += 1;
                if depth == 2 && name == "chosen" {
                    in_chosen = true;
                }
            }
            FDT_END_NODE => {
                if depth == 0 {
                    return false;
                }
                if depth == 2 {
                    in_chosen = false;
                }
                depth -= 1;
            }
            FDT_PROP => {
                let Some(prop_len) = rd_be32(pos).map(|v| v as usize) else {
                    return false;
                };
                let Some(nameoff) = rd_be32(pos + 4).map(|v| v as usize) else {
                    return false;
                };
                pos += 8;
                let padded_len = match prop_len.checked_add(3) {
                    Some(v) => v & !3,
                    None => return false,
                };
                if pos.checked_add(padded_len).is_none_or(|e| e > struct_end) {
                    return false;
                }
                if in_chosen
                    && depth == 2
                    && nameoff < strings.len()
                    && let Some(nul) = strings[nameoff..].iter().position(|&b| b == 0)
                    && let Ok(found) = std::str::from_utf8(&strings[nameoff..nameoff + nul])
                    && found == prop_name
                {
                    return true;
                }
                pos += padded_len;
            }
            FDT_NOP => {}
            FDT_END => break,
            _ => return false,
        }
    }
    false
}
