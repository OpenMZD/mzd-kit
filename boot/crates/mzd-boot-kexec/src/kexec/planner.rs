// SPDX-License-Identifier: GPL-3.0-or-later
//! ARMv7 `SYS_kexec_load` segment validation and Linux-DT / Stock-ATAGS load planning.

#![forbid(unsafe_code)]

use super::shim::{build_arm_kexec_shim, build_ibc_atags_page};
use super::{
    KexecError, KexecPlan, KexecSegmentSpec, KexecTarget, DEFAULT_STOCK_ATAG_REVISION,
    DEFAULT_STOCK_MACH_TYPE, DEFAULT_STOCK_MEM_SIZE_BYTES, DT_BOOT_MACH_TYPE, KEXEC_ARCH_ARM,
    KEXEC_PAGE_SIZE, MAX_LINUX_DTB_BYTES, MAX_LINUX_INITRD_BYTES, MAX_STOCK_INITRD_BYTES,
    MAX_STOCK_ZIMAGE_SOLO, MAX_STOCK_ZIMAGE_WITH_INITRD, PHYS_ATAGS_ADDR, PHYS_ATAGS_PAGE,
    PHYS_DRAM_BASE, PHYS_DRAM_END, PHYS_KEXEC_VAULT_END, PHYS_KEXEC_VAULT_START, PHYS_LINUX_DTB,
    PHYS_LINUX_INITRD, PHYS_LINUX_ZIMAGE, PHYS_LVDS_FB0_END, PHYS_LVDS_FB0_START, PHYS_SHIM_PAGE,
    PHYS_STOCK_INITRD, PHYS_STOCK_ZIMAGE,
};
use crate::sha256::{Digest, Sha256};
use crate::toob::extract_stock_from_toob_image;
use crate::zimage::{validate_zimage_header, MAX_ZIMAGE_BYTES, MIN_ZIMAGE_BYTES};
use std::path::Path;

/// Configurable Stock `3.0.35` inputs for [`plan_stock_kexec_with_inputs`].
#[derive(Debug, Clone)]
pub struct StockKexecInputs {
    pub zimage: Vec<u8>,
    pub initrd: Option<Vec<u8>>,
    pub cmdline: String,
    pub mach_type: u32,
    pub revision: u32,
    pub mem_size_bytes: u32,
    pub expected_zimage_sha256: Option<Digest>,
    pub expected_initrd_sha256: Option<Digest>,
}

/// Round `len` up to the next 4 KiB page boundary (`None` on overflow).
pub const fn align_up_page(len: usize) -> Option<usize> {
    match len.checked_add(KEXEC_PAGE_SIZE - 1) {
        Some(v) => Some(v & !(KEXEC_PAGE_SIZE - 1)),
        None => None,
    }
}

/// Validate every `kernel/kexec_core.c` invariant + reserved carveout exclusion.
pub fn validate_kexec_segments(segments: &[KexecSegmentSpec]) -> Result<(), KexecError> {
    if segments.is_empty() || segments.len() > 16 {
        return Err(KexecError::InvalidInput(format!(
            "invalid kexec segment count {} (must be 1..=16)",
            segments.len()
        )));
    }
    for (idx, seg) in segments.iter().enumerate() {
        if (seg.phys_addr as usize) % KEXEC_PAGE_SIZE != 0
            || seg.mem_size % KEXEC_PAGE_SIZE != 0
            || seg.mem_size == 0
            || seg.data.len() > seg.mem_size
        {
            return Err(KexecError::InvalidInput(format!(
                "segment {} ({}) violates page alignment or bufsz<=memsz: phys=0x{:08x} bufsz={} memsz={}",
                idx,
                seg.name,
                seg.phys_addr,
                seg.data.len(),
                seg.mem_size
            )));
        }
        let mstart = u64::from(seg.phys_addr);
        let mend = mstart
            .checked_add(seg.mem_size as u64)
            .ok_or_else(|| KexecError::InvalidInput("segment end overflow".to_string()))?;

        // Enforce i.MX6Q 1 GiB DDR3 bounds [0x1000_0000..0x5000_0000).
        if mstart < u64::from(PHYS_DRAM_BASE) || mend > u64::from(PHYS_DRAM_END) {
            return Err(KexecError::InvalidInput(format!(
                "segment {} [0x{:08x}..0x{:08x}) outside i.MX6Q DDR3 [0x{:08x}..0x{:08x})",
                seg.name, mstart, mend, PHYS_DRAM_BASE, PHYS_DRAM_END
            )));
        }

        // Refuse any overlap with reserved lvds_fb0 or kexec_vault carveouts.
        for (rname, rstart, rend) in [
            (
                "lvds_fb0",
                u64::from(PHYS_LVDS_FB0_START),
                u64::from(PHYS_LVDS_FB0_END),
            ),
            (
                "kexec_vault",
                u64::from(PHYS_KEXEC_VAULT_START),
                u64::from(PHYS_KEXEC_VAULT_END),
            ),
        ] {
            if mend > rstart && mstart < rend {
                return Err(KexecError::InvalidInput(format!(
                    "segment {} [0x{:08x}..0x{:08x}) overlaps reserved {rname} [0x{:08x}..0x{:08x})",
                    seg.name, mstart, mend, rstart, rend
                )));
            }
        }

        for prev in &segments[..idx] {
            let pstart = u64::from(prev.phys_addr);
            let pend = pstart + prev.mem_size as u64;
            if mend > pstart && mstart < pend {
                return Err(KexecError::InvalidInput(format!(
                    "kexec segment overlap between {} [0x{:08x}..0x{:08x}) and {} [0x{:08x}..0x{:08x})",
                    prev.name, pstart, pend, seg.name, mstart, mend
                )));
            }
        }
    }
    Ok(())
}

/// Plan a Linux-to-Linux ARMv7 DT `SYS_kexec_load` (Fast USB Live-CD Dev Boot).
///
/// Stages the hardware-quiesce shim at `0x1000_3000`, `zImage || patched_dtb` at
/// `0x1200_0000`, `patched_dtb` at `0x1B00_0000` (passed in `r2`), and optional
/// separate `initramfs` at `0x1C00_0000`.
pub fn plan_linux_kexec(
    spliced_zimage: Vec<u8>,
    patched_dtb: Vec<u8>,
    initramfs: Option<Vec<u8>>,
) -> Result<KexecPlan, KexecError> {
    validate_zimage_header(&spliced_zimage)
        .map_err(|e| KexecError::InvalidInput(format!("Live-USB zImage: {e}")))?;
    if spliced_zimage.len() > MAX_ZIMAGE_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "spliced zImage {} bytes exceeds {} ceiling",
            spliced_zimage.len(),
            MAX_ZIMAGE_BYTES
        )));
    }
    if patched_dtb.len() < 40 || patched_dtb.len() > MAX_LINUX_DTB_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "patched DTB {} bytes outside [40, {MAX_LINUX_DTB_BYTES}]",
            patched_dtb.len()
        )));
    }

    let kernel_sha256 = Sha256::hash_bytes(&spliced_zimage);
    let dtb_sha256 = Sha256::hash_bytes(&patched_dtb);
    let shim = build_arm_kexec_shim(DT_BOOT_MACH_TYPE, PHYS_LINUX_DTB, PHYS_LINUX_ZIMAGE);

    let zimage_memsz = align_up_page(spliced_zimage.len())
        .ok_or_else(|| KexecError::InvalidInput("zImage memsz overflow".to_string()))?;
    let dtb_memsz = align_up_page(patched_dtb.len())
        .ok_or_else(|| KexecError::InvalidInput("DTB memsz overflow".to_string()))?;

    let mut segments = vec![
        KexecSegmentSpec {
            name: "arm-kexec-shim",
            phys_addr: PHYS_SHIM_PAGE,
            mem_size: KEXEC_PAGE_SIZE,
            data: shim.to_vec(),
        },
        KexecSegmentSpec {
            name: "live-zimage-dtb",
            phys_addr: PHYS_LINUX_ZIMAGE,
            mem_size: zimage_memsz,
            data: spliced_zimage,
        },
        KexecSegmentSpec {
            name: "live-dtb",
            phys_addr: PHYS_LINUX_DTB,
            mem_size: dtb_memsz,
            data: patched_dtb,
        },
    ];

    let initrd_sha256 = match initramfs {
        Some(buf) => {
            if buf.is_empty() || buf.len() > MAX_LINUX_INITRD_BYTES {
                return Err(KexecError::InvalidInput(format!(
                    "Live-USB initramfs {} bytes outside [1, {MAX_LINUX_INITRD_BYTES}]",
                    buf.len()
                )));
            }
            let digest = Sha256::hash_bytes(&buf);
            let mem_size = align_up_page(buf.len())
                .ok_or_else(|| KexecError::InvalidInput("initramfs memsz overflow".to_string()))?;
            segments.push(KexecSegmentSpec {
                name: "live-initramfs",
                phys_addr: PHYS_LINUX_INITRD,
                mem_size,
                data: buf,
            });
            Some(digest)
        }
        None => None,
    };

    validate_kexec_segments(&segments)?;
    Ok(KexecPlan {
        target: KexecTarget::LinuxDeviceTree,
        entry_phys: PHYS_SHIM_PAGE,
        arch_flags: KEXEC_ARCH_ARM,
        mach_type: DT_BOOT_MACH_TYPE,
        arg_phys: PHYS_LINUX_DTB,
        kernel_phys: PHYS_LINUX_ZIMAGE,
        kernel_sha256,
        dtb_sha256: Some(dtb_sha256),
        initrd_sha256,
        segments,
    })
}

/// Plan a Linux-to-Stock-3.0.35 ATAGS `SYS_kexec_load` from extracted `"TOOB"` payloads
/// using Mazda Gen-1 IBC 1.68.21 defaults.
pub fn plan_stock_kexec(
    zimage: Vec<u8>,
    initrd: Option<Vec<u8>>,
    cmdline: &str,
) -> Result<KexecPlan, KexecError> {
    plan_stock_kexec_with_inputs(StockKexecInputs {
        zimage,
        initrd,
        cmdline: cmdline.to_string(),
        mach_type: DEFAULT_STOCK_MACH_TYPE,
        revision: DEFAULT_STOCK_ATAG_REVISION,
        mem_size_bytes: DEFAULT_STOCK_MEM_SIZE_BYTES,
        expected_zimage_sha256: None,
        expected_initrd_sha256: None,
    })
}

/// Plan a Stock `3.0.35` ATAGS `SYS_kexec_load` with explicit machine/ATAGS overrides and
/// optional SHA-256 verification.
pub fn plan_stock_kexec_with_inputs(inputs: StockKexecInputs) -> Result<KexecPlan, KexecError> {
    if inputs.zimage.len() < MIN_ZIMAGE_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "Stock zImage too small ({} bytes)",
            inputs.zimage.len()
        )));
    }
    validate_zimage_header(&inputs.zimage)
        .map_err(|e| KexecError::InvalidInput(format!("Stock zImage: {e}")))?;

    let zimage_max = if inputs.initrd.is_some() {
        MAX_STOCK_ZIMAGE_WITH_INITRD
    } else {
        MAX_STOCK_ZIMAGE_SOLO
    };
    if inputs.zimage.len() > zimage_max {
        return Err(KexecError::InvalidInput(format!(
            "Stock zImage {} bytes exceeds ceiling {zimage_max}",
            inputs.zimage.len()
        )));
    }

    let kernel_sha256 = Sha256::hash_bytes(&inputs.zimage);
    if let Some(expected) = inputs.expected_zimage_sha256 {
        if kernel_sha256 != expected {
            return Err(KexecError::IntegrityMismatch(format!(
                "Stock zImage SHA-256 mismatch: got {kernel_sha256}, expected {expected}"
            )));
        }
    }

    let (initrd_spec, initrd_atag, initrd_sha256) = match inputs.initrd {
        Some(buf) => {
            if buf.is_empty() || buf.len() > MAX_STOCK_INITRD_BYTES {
                return Err(KexecError::InvalidInput(format!(
                    "Stock initrd {} bytes outside [1, {MAX_STOCK_INITRD_BYTES}]",
                    buf.len()
                )));
            }
            let digest = Sha256::hash_bytes(&buf);
            if let Some(expected) = inputs.expected_initrd_sha256 {
                if digest != expected {
                    return Err(KexecError::IntegrityMismatch(format!(
                        "Stock initrd SHA-256 mismatch: got {digest}, expected {expected}"
                    )));
                }
            }
            let mem_size = align_up_page(buf.len())
                .ok_or_else(|| KexecError::InvalidInput("Stock initrd overflow".to_string()))?;
            let atag_sz = u32::try_from(buf.len())
                .map_err(|_| KexecError::InvalidInput("Stock initrd > u32".to_string()))?;
            (
                Some(KexecSegmentSpec {
                    name: "stock-initrd",
                    phys_addr: PHYS_STOCK_INITRD,
                    mem_size,
                    data: buf,
                }),
                Some((PHYS_STOCK_INITRD, atag_sz)),
                Some(digest),
            )
        }
        None => {
            if inputs.expected_initrd_sha256.is_some() {
                return Err(KexecError::InvalidInput(
                    "--initrd-sha256 was provided without --initrd".to_string(),
                ));
            }
            (None, None, None)
        }
    };

    let atags_page = build_ibc_atags_page(
        inputs.revision,
        inputs.mem_size_bytes,
        initrd_atag,
        &inputs.cmdline,
    )?;
    let shim = build_arm_kexec_shim(inputs.mach_type, PHYS_ATAGS_ADDR, PHYS_STOCK_ZIMAGE);
    let zimage_memsz = align_up_page(inputs.zimage.len())
        .ok_or_else(|| KexecError::InvalidInput("Stock zImage overflow".to_string()))?;

    let mut segments = vec![
        KexecSegmentSpec {
            name: "ibc-atags",
            phys_addr: PHYS_ATAGS_PAGE,
            mem_size: KEXEC_PAGE_SIZE,
            data: atags_page,
        },
        KexecSegmentSpec {
            name: "arm-kexec-shim",
            phys_addr: PHYS_SHIM_PAGE,
            mem_size: KEXEC_PAGE_SIZE,
            data: shim.to_vec(),
        },
        KexecSegmentSpec {
            name: "stock-zimage",
            phys_addr: PHYS_STOCK_ZIMAGE,
            mem_size: zimage_memsz,
            data: inputs.zimage,
        },
    ];
    if let Some(ird) = initrd_spec {
        segments.push(ird);
    }
    validate_kexec_segments(&segments)?;

    Ok(KexecPlan {
        target: KexecTarget::StockAtags,
        entry_phys: PHYS_SHIM_PAGE,
        arch_flags: KEXEC_ARCH_ARM,
        mach_type: inputs.mach_type,
        arg_phys: PHYS_ATAGS_ADDR,
        kernel_phys: PHYS_STOCK_ZIMAGE,
        kernel_sha256,
        dtb_sha256: None,
        initrd_sha256,
        segments,
    })
}

/// Plan Stock Mazda 3.0.35 kexec directly from a preserved factory `ffx00` backup image.
pub fn plan_stock_kexec_from_toob_file(toob_path: &Path) -> Result<KexecPlan, KexecError> {
    let extracted = extract_stock_from_toob_image(toob_path)
        .map_err(|e| KexecError::InvalidInput(format!("extract Stock TOOB: {e}")))?;
    plan_stock_kexec(extracted.zimage, extracted.initrd, &extracted.cmdline)
}
