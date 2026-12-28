// SPDX-License-Identifier: GPL-3.0-or-later
//! Cached userspace `GLK2` / `SP1H` payload assembly and 4x-unrolled word-wise FNV-1a hashing.

use super::{
    AlignedStagePayload, DTB_INPLACE_ZRELADDR_PROP, FNV1A_OFFSET_BASIS, FNV1A_PRIME,
    GLK2_INITRD_HEADROOM_BYTES, GLKX_FLAG_STOCK_PID1, IbcEmuMode, MAX_STAGED_PAYLOAD_BYTES,
    MAX_STOCK_PID1_PAYLOAD_BYTES, MIN_STAGED_PAYLOAD_BYTES, PHYS_LEGACY_ZIMAGE, PHYS_STAGING,
    PreparedCachedPayload, SP1H_ATAGS_OFF, SP1H_MAGIC, SP1H_MAX_ATAGS_BYTES, SP1H_ZIMAGE_OFF,
    StageError, StagedPayloadPlan, align_up_32, align_up_4096, compute_sp1h_header_check,
    dtb_has_chosen_property, plan_staged_payload_from_slices, validate_glk2_flags,
};
use crate::kexec_stock::{
    ATAG_CORE, KexecSegmentSpec, KexecStockPlan, MAX_STOCK_INITRD_BYTES,
    MAX_STOCK_ZIMAGE_WITH_INITRD, PHYS_ATAGS_PAGE, PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE,
};
use crate::verify::{ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC};

fn into_aligned_payload(buf: Vec<u8>) -> Result<AlignedStagePayload, StageError> {
    if (buf.as_ptr() as usize).is_multiple_of(4) {
        return Ok(AlignedStagePayload::Bytes(buf));
    }
    let mut words = Vec::new();
    words
        .try_reserve_exact(buf.len() / 4)
        .map_err(|e| StageError::Io(format!("reserve aligned words buffer: {e}")))?;
    for chunk in buf.as_chunks::<4>().0 {
        words.push(u32::from_le_bytes(*chunk));
    }
    Ok(AlignedStagePayload::Words(words))
}

/// Fast 4x-unrolled word-wise FNV-1a over cached userspace RAM (matches `oc_kexec_jump.c` bit-for-bit).
fn fnv1a_32_words_fast(raw: &[u8]) -> u32 {
    let mut hash = FNV1A_OFFSET_BASIS;
    let (word_chunks, rem) = raw.as_chunks::<4>();
    debug_assert!(rem.is_empty());
    let (quads, tail) = word_chunks.as_chunks::<4>();
    for q in quads {
        hash ^= u32::from_le_bytes(q[0]);
        hash = hash.wrapping_mul(FNV1A_PRIME);
        hash ^= u32::from_le_bytes(q[1]);
        hash = hash.wrapping_mul(FNV1A_PRIME);
        hash ^= u32::from_le_bytes(q[2]);
        hash = hash.wrapping_mul(FNV1A_PRIME);
        hash ^= u32::from_le_bytes(q[3]);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    for w in tail {
        hash ^= u32::from_le_bytes(*w);
        hash = hash.wrapping_mul(FNV1A_PRIME);
    }
    hash
}

/// Assemble a single contiguous, 4-byte-aligned, 32-byte-padded `zImage || dtb || zero_pad`
/// userspace buffer in-place from SHA-256-verified `kernel_bytes` + `dtb_bytes`, computing
/// word-wise FNV-1a (4x unrolled) and detecting `/chosen/greenlight,inplace-zreladdr`.
pub fn prepare_cached_stage_payload(
    mut kernel_bytes: Vec<u8>,
    dtb_bytes: &[u8],
    plan: &StagedPayloadPlan,
) -> Result<PreparedCachedPayload, StageError> {
    if kernel_bytes.len() != plan.kernel_file_len
        || dtb_bytes.len() != plan.dtb_len
        || plan.kernel_staged_len < 48
        || plan.kernel_staged_len > kernel_bytes.len()
        || plan.kernel_staged_len.checked_add(dtb_bytes.len()) != Some(plan.payload_bytes)
        || plan.payload_bytes < MIN_STAGED_PAYLOAD_BYTES
        || plan.payload_bytes > MAX_STAGED_PAYLOAD_BYTES
        || align_up_32(plan.payload_bytes) != Some(plan.payload_aligned_bytes)
    {
        return Err(StageError::IntegrityMismatch(
            "cached stage payload plan does not match verified kernel/dtb buffers".to_string(),
        ));
    }
    if kernel_bytes[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(StageError::InvalidZimageHeader(
            "verified kernel slice missing ARM zImage magic 0x016f2818 at offset 0x24".to_string(),
        ));
    }
    if dtb_bytes.len() < 4 || dtb_bytes[..4] != FDT_MAGIC {
        return Err(StageError::InvalidZimageHeader(
            "verified dtb slice missing FDT magic 0xd00dfeed".to_string(),
        ));
    }

    let in_place_boot = dtb_has_chosen_property(dtb_bytes, DTB_INPLACE_ZRELADDR_PROP);

    // Reuse `kernel_bytes` in-place (zero multi-MiB copy!): truncate any stale appended DTB,
    // reserve exact room for authoritative `dtb_bytes` + <=31 bytes zero padding.
    kernel_bytes.truncate(plan.kernel_staged_len);
    let extra = plan.payload_aligned_bytes - plan.kernel_staged_len;
    kernel_bytes
        .try_reserve_exact(extra)
        .map_err(|e| StageError::Io(format!("reserve {extra} bytes for cached staging: {e}")))?;
    kernel_bytes.extend_from_slice(dtb_bytes);
    kernel_bytes.resize(plan.payload_aligned_bytes, 0u8);

    let buffer = into_aligned_payload(kernel_bytes)?;
    let fnv1a = fnv1a_32_words_fast(buffer.as_bytes());

    Ok(PreparedCachedPayload {
        buffer,
        fnv1a,
        in_place_boot,
        stock_pid1: false,
    })
}

struct InitrdStageLayout {
    initrd_off: usize,
    total_payload: usize,
    payload_aligned_bytes: usize,
    initrd_start: u32,
    initrd_end: u32,
}

fn compute_initrd_stage_layout(
    zlen: usize,
    probe_dtb_len: usize,
    ir_len: usize,
    load_base: u32,
) -> Result<InitrdStageLayout, StageError> {
    let invalid_sz = |payload_bytes: u64| StageError::InvalidSize {
        payload_bytes,
        min: MIN_STAGED_PAYLOAD_BYTES,
        max: MAX_STAGED_PAYLOAD_BYTES,
    };
    let initrd_off_unaligned = zlen
        .checked_add(probe_dtb_len)
        .and_then(|v| v.checked_add(GLK2_INITRD_HEADROOM_BYTES))
        .ok_or_else(|| invalid_sz(u64::MAX))?;
    let initrd_off = align_up_4096(initrd_off_unaligned)
        .ok_or_else(|| invalid_sz(initrd_off_unaligned as u64))?;
    let total_payload = initrd_off
        .checked_add(ir_len)
        .ok_or_else(|| invalid_sz((initrd_off as u64).saturating_add(ir_len as u64)))?;
    if !(MIN_STAGED_PAYLOAD_BYTES..=MAX_STAGED_PAYLOAD_BYTES).contains(&total_payload) {
        return Err(invalid_sz(total_payload as u64));
    }
    let payload_aligned_bytes =
        align_up_32(total_payload).ok_or_else(|| invalid_sz(total_payload as u64))?;
    if payload_aligned_bytes > MAX_STAGED_PAYLOAD_BYTES {
        return Err(invalid_sz(payload_aligned_bytes as u64));
    }
    let initrd_off_u32 = u32::try_from(initrd_off).map_err(|_| invalid_sz(total_payload as u64))?;
    let ir_len_u32 = u32::try_from(ir_len).map_err(|_| invalid_sz(total_payload as u64))?;
    let initrd_start = load_base.checked_add(initrd_off_u32).ok_or_else(|| {
        StageError::IntegrityMismatch("initrd physical start overflow".to_string())
    })?;
    let initrd_end = initrd_start
        .checked_add(ir_len_u32)
        .ok_or_else(|| StageError::IntegrityMismatch("initrd physical end overflow".to_string()))?;

    Ok(InitrdStageLayout {
        initrd_off,
        total_payload,
        payload_aligned_bytes,
        initrd_start,
        initrd_end,
    })
}

/// Assemble a single contiguous, 4-byte-aligned, 32-byte-padded `GLK2` userspace payload with
/// optional `--extra-cmdline` AND optional external `manifest.initramfs` (Phase 5 P1).
pub fn prepare_cached_stage_payload_with_initramfs(
    mut kernel_bytes: Vec<u8>,
    dtb_bytes: &[u8],
    initramfs_bytes: Option<&[u8]>,
    extra_cmdline: Option<&str>,
    ibc_emu: IbcEmuMode,
) -> Result<(StagedPayloadPlan, PreparedCachedPayload), StageError> {
    let extra_trimmed = extra_cmdline.map(str::trim).filter(|s| !s.is_empty());
    let extra_tokens: &[&str] = match extra_trimmed {
        Some(ref s) => std::slice::from_ref(s),
        None => &[],
    };

    let Some(ir) = initramfs_bytes else {
        let patched_dtb_owned;
        let eff_dtb: &[u8] = if !extra_tokens.is_empty() {
            patched_dtb_owned =
                mzd_boot_kexec::fdt::patch_fdt_chosen(dtb_bytes, extra_tokens, None).map_err(
                    |e| {
                        StageError::IntegrityMismatch(format!(
                            "patch staged DTB bootargs ({}): {e}",
                            extra_trimmed.unwrap_or("")
                        ))
                    },
                )?;
            &patched_dtb_owned
        } else {
            dtb_bytes
        };
        let plan = plan_staged_payload_from_slices(&kernel_bytes, eff_dtb)?;
        let prepared = prepare_cached_stage_payload(kernel_bytes, eff_dtb, &plan)?;
        return Ok((plan, prepared));
    };

    if ibc_emu.is_enabled() {
        return Err(StageError::IntegrityMismatch(
            "external manifest.initramfs is unsupported with --ibc-emu; use embedded-initrd zImage"
                .to_string(),
        ));
    }
    if ir.is_empty() {
        return Err(StageError::IntegrityMismatch(
            "external initramfs payload must not be empty".to_string(),
        ));
    }

    let base_plan = plan_staged_payload_from_slices(&kernel_bytes, dtb_bytes)?;
    let in_place_boot = dtb_has_chosen_property(dtb_bytes, DTB_INPLACE_ZRELADDR_PROP);
    let load_base: u32 = if in_place_boot {
        PHYS_STAGING as u32
    } else {
        PHYS_LEGACY_ZIMAGE as u32
    };

    // Pass 1: discover exact patched DTB size with placeholder 32-bit initrd range.
    let probe_dtb = mzd_boot_kexec::fdt::patch_fdt_chosen(
        dtb_bytes,
        extra_tokens,
        Some((load_base, load_base.saturating_add(4))),
    )
    .map_err(|e| {
        StageError::IntegrityMismatch(format!("patch staged DTB for external initramfs: {e}"))
    })?;

    let zlen = base_plan.kernel_staged_len;
    let layout = compute_initrd_stage_layout(zlen, probe_dtb.len(), ir.len(), load_base)?;

    // Pass 2: emit final DTB with authoritative physical linux,initrd-start / linux,initrd-end.
    let final_dtb = mzd_boot_kexec::fdt::patch_fdt_chosen(
        dtb_bytes,
        extra_tokens,
        Some((layout.initrd_start, layout.initrd_end)),
    )
    .map_err(|e| {
        StageError::IntegrityMismatch(format!("patch final staged DTB initrd range: {e}"))
    })?;
    let dtb_end = zlen
        .checked_add(final_dtb.len())
        .ok_or_else(|| StageError::IntegrityMismatch("staged DTB end overflow".to_string()))?;
    if dtb_end.saturating_add(GLK2_INITRD_HEADROOM_BYTES) > layout.initrd_off {
        return Err(StageError::IntegrityMismatch(
            "final patched DTB grew past reserved initrd headroom".to_string(),
        ));
    }
    if dtb_has_chosen_property(&final_dtb, DTB_INPLACE_ZRELADDR_PROP) != in_place_boot {
        return Err(StageError::IntegrityMismatch(
            "DTB inplace-zreladdr capability changed during FDT patching".to_string(),
        ));
    }

    // Assemble contiguous `[ zImage | final_dtb | zero_gap | initramfs | zero_pad_32 ]` in-place.
    kernel_bytes.truncate(zlen);
    let extra = layout.payload_aligned_bytes - zlen;
    kernel_bytes.try_reserve_exact(extra).map_err(|e| {
        StageError::Io(format!(
            "reserve {extra} bytes for GLK2 initramfs staging: {e}"
        ))
    })?;
    kernel_bytes.extend_from_slice(&final_dtb);
    kernel_bytes.resize(layout.initrd_off, 0u8);
    kernel_bytes.extend_from_slice(ir);
    kernel_bytes.resize(layout.payload_aligned_bytes, 0u8);

    let buffer = into_aligned_payload(kernel_bytes)?;
    let fnv1a = fnv1a_32_words_fast(buffer.as_bytes());

    let plan = StagedPayloadPlan {
        kernel_staged_len: zlen,
        kernel_file_len: base_plan.kernel_file_len,
        replaced_embedded_dtb: base_plan.replaced_embedded_dtb,
        dtb_len: final_dtb.len(),
        initrd_offset: Some(layout.initrd_off),
        initrd_len: ir.len(),
        payload_bytes: layout.total_payload,
        payload_aligned_bytes: layout.payload_aligned_bytes,
    };

    Ok((
        plan,
        PreparedCachedPayload {
            buffer,
            fnv1a,
            in_place_boot,
            stock_pid1: false,
        },
    ))
}

/// Walk and validate an ARM ATAGS stream inside `page[SP1H_ATAGS_OFF..]` and return its exact
/// 4-byte-aligned length including the terminating 8-byte `ATAG_NONE` (`[0, 0]`).
fn extract_validated_atags_slice(atags_page: &[u8]) -> Result<&[u8], StageError> {
    if atags_page.len() < SP1H_ATAGS_OFF + 8 {
        return Err(StageError::IntegrityMismatch(
            "ATAGS page too small for SP1H handoff".to_string(),
        ));
    }
    let avail = (atags_page.len() - SP1H_ATAGS_OFF).min(SP1H_MAX_ATAGS_BYTES);
    let region = &atags_page[SP1H_ATAGS_OFF..SP1H_ATAGS_OFF + avail];
    if region.len() < 8 {
        return Err(StageError::IntegrityMismatch(
            "ATAGS region truncated".to_string(),
        ));
    }
    let sz0 = u32::from_le_bytes(region[0..4].try_into().unwrap());
    let tag0 = u32::from_le_bytes(region[4..8].try_into().unwrap());
    if sz0 != 5 || tag0 != ATAG_CORE {
        return Err(StageError::IntegrityMismatch(format!(
            "ATAGS missing ATAG_CORE header (size={sz0}, tag=0x{tag0:08x})"
        )));
    }
    let mut off = 0usize;
    loop {
        if off + 8 > region.len() {
            return Err(StageError::IntegrityMismatch(
                "ATAGS stream missing terminating ATAG_NONE within 3,840 B Page-0 budget"
                    .to_string(),
            ));
        }
        let sz_words = u32::from_le_bytes(region[off..off + 4].try_into().unwrap()) as usize;
        let tag = u32::from_le_bytes(region[off + 4..off + 8].try_into().unwrap());
        if sz_words == 0 {
            if tag != 0 {
                return Err(StageError::IntegrityMismatch(format!(
                    "malformed ATAG_NONE with non-zero tag 0x{tag:08x}"
                )));
            }
            return Ok(&region[..off + 8]);
        }
        if sz_words < 2 {
            return Err(StageError::IntegrityMismatch(format!(
                "invalid ATAG size {sz_words} words (< 2) at offset {off}"
            )));
        }
        let step = sz_words
            .checked_mul(4)
            .ok_or_else(|| StageError::IntegrityMismatch("ATAG step overflow".to_string()))?;
        off = off
            .checked_add(step)
            .ok_or_else(|| StageError::IntegrityMismatch("ATAG offset overflow".to_string()))?;
    }
}

struct StockPid1Layout<'a> {
    atags_slice: &'a [u8],
    zimage: &'a [u8],
    zimage_aligned: usize,
    initrd_seg: Option<&'a KexecSegmentSpec>,
    initrd_off: usize,
    initrd_aligned: usize,
    initrd_raw_len: usize,
    payload_aligned_bytes: usize,
}

fn resolve_stock_pid1_layout(plan: &KexecStockPlan) -> Result<StockPid1Layout<'_>, StageError> {
    let atags_seg = plan
        .segments
        .iter()
        .find(|s| s.name == "ibc-atags" && s.phys_addr == PHYS_ATAGS_PAGE)
        .ok_or_else(|| {
            StageError::IntegrityMismatch("KexecStockPlan missing `ibc-atags` segment".to_string())
        })?;
    let zimage_seg = plan
        .segments
        .iter()
        .find(|s| s.name == "stock-zimage" && s.phys_addr == PHYS_STOCK_ZIMAGE)
        .ok_or_else(|| {
            StageError::IntegrityMismatch(
                "KexecStockPlan missing `stock-zimage` segment".to_string(),
            )
        })?;
    let initrd_seg = plan
        .segments
        .iter()
        .find(|s| s.name == "stock-initrd" && s.phys_addr == PHYS_STOCK_INITRD);

    let atags_slice = extract_validated_atags_slice(&atags_seg.data)?;
    let zimage = &zimage_seg.data;
    if zimage.len() < 48
        || zimage[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE
    {
        return Err(StageError::InvalidZimageHeader(
            "Stock zImage missing ARM zImage magic 0x016f2818 at offset 0x24".to_string(),
        ));
    }
    let zimage_aligned = align_up_32(zimage.len()).ok_or(StageError::InvalidSize {
        payload_bytes: zimage.len() as u64,
        min: 48,
        max: MAX_STOCK_ZIMAGE_WITH_INITRD,
    })?;
    if zimage_aligned > MAX_STOCK_ZIMAGE_WITH_INITRD {
        return Err(StageError::InvalidSize {
            payload_bytes: zimage_aligned as u64,
            min: 48,
            max: MAX_STOCK_ZIMAGE_WITH_INITRD,
        });
    }

    let (initrd_off, initrd_aligned, initrd_raw_len) = match initrd_seg {
        Some(seg) if !seg.data.is_empty() => {
            let ial = align_up_32(seg.data.len()).ok_or(StageError::InvalidSize {
                payload_bytes: seg.data.len() as u64,
                min: 1,
                max: MAX_STOCK_INITRD_BYTES,
            })?;
            if ial > MAX_STOCK_INITRD_BYTES {
                return Err(StageError::InvalidSize {
                    payload_bytes: ial as u64,
                    min: 1,
                    max: MAX_STOCK_INITRD_BYTES,
                });
            }
            let ioff =
                SP1H_ZIMAGE_OFF
                    .checked_add(zimage_aligned)
                    .ok_or(StageError::InvalidSize {
                        payload_bytes: u64::MAX,
                        min: SP1H_ZIMAGE_OFF + 48,
                        max: MAX_STOCK_PID1_PAYLOAD_BYTES,
                    })?;
            (ioff, ial, seg.data.len())
        }
        _ => (0usize, 0usize, 0usize),
    };

    if plan.mach_type == 0 {
        return Err(StageError::IntegrityMismatch(
            "Stock PID-1 mach_type must be non-zero".to_string(),
        ));
    }

    let payload_aligned_bytes = if initrd_aligned > 0 {
        initrd_off.checked_add(initrd_aligned)
    } else {
        SP1H_ZIMAGE_OFF.checked_add(zimage_aligned)
    }
    .ok_or(StageError::InvalidSize {
        payload_bytes: u64::MAX,
        min: SP1H_ZIMAGE_OFF + 48,
        max: MAX_STOCK_PID1_PAYLOAD_BYTES,
    })?;

    validate_glk2_flags(GLKX_FLAG_STOCK_PID1, payload_aligned_bytes)?;

    Ok(StockPid1Layout {
        atags_slice,
        zimage,
        zimage_aligned,
        initrd_seg,
        initrd_off,
        initrd_aligned,
        initrd_raw_len,
        payload_aligned_bytes,
    })
}

/// Assemble a contiguous, 4-byte-aligned, 32-byte-padded `GLKX_FLAG_STOCK_PID1` userspace buffer
/// (`[ SP1H @ +0x00 | ATAGS @ +0x100 | Stock zImage @ +0x1000 | Stock+Stage2 initrd ]`) from a
/// validated [`KexecStockPlan`] for direct Stock `3.0.35` -> Stock `3.0.35` PID-1 handoff.
pub fn prepare_stock_pid1_stage_payload(
    plan: &KexecStockPlan,
) -> Result<(StagedPayloadPlan, PreparedCachedPayload), StageError> {
    let layout = resolve_stock_pid1_layout(plan)?;

    let sp1h_words = [
        SP1H_MAGIC,
        SP1H_ZIMAGE_OFF as u32,
        layout.zimage_aligned as u32,
        layout.initrd_off as u32,
        layout.initrd_aligned as u32,
        layout.atags_slice.len() as u32,
        plan.mach_type,
    ];
    let sp1h_check = compute_sp1h_header_check(sp1h_words);

    let mut buf = Vec::new();
    buf.try_reserve_exact(layout.payload_aligned_bytes)
        .map_err(|e| {
            StageError::Io(format!(
                "reserve {} bytes for GLKX_FLAG_STOCK_PID1 staging: {e}",
                layout.payload_aligned_bytes
            ))
        })?;
    buf.resize(layout.payload_aligned_bytes, 0u8);

    for (idx, word) in sp1h_words.iter().enumerate() {
        buf[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    buf[28..32].copy_from_slice(&sp1h_check.to_le_bytes());
    buf[SP1H_ATAGS_OFF..SP1H_ATAGS_OFF + layout.atags_slice.len()]
        .copy_from_slice(layout.atags_slice);
    buf[SP1H_ZIMAGE_OFF..SP1H_ZIMAGE_OFF + layout.zimage.len()].copy_from_slice(layout.zimage);
    if let Some(seg) = layout.initrd_seg
        && layout.initrd_raw_len > 0
    {
        buf[layout.initrd_off..layout.initrd_off + layout.initrd_raw_len]
            .copy_from_slice(&seg.data);
    }

    let buffer = into_aligned_payload(buf)?;
    let fnv1a = fnv1a_32_words_fast(buffer.as_bytes());

    let staged_plan = StagedPayloadPlan {
        kernel_staged_len: layout.zimage.len(),
        kernel_file_len: layout.zimage.len(),
        replaced_embedded_dtb: false,
        dtb_len: 0,
        initrd_offset: (layout.initrd_raw_len > 0).then_some(layout.initrd_off),
        initrd_len: layout.initrd_raw_len,
        payload_bytes: layout.payload_aligned_bytes,
        payload_aligned_bytes: layout.payload_aligned_bytes,
    };

    Ok((
        staged_plan,
        PreparedCachedPayload {
            buffer,
            fnv1a,
            in_place_boot: false,
            stock_pid1: true,
        },
    ))
}
