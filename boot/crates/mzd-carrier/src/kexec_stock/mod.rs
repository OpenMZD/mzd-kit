// SPDX-License-Identifier: GPL-3.0-or-later
//! Pure-Rust Linux ARMv7 `SYS_kexec_load` + 1128-byte hardware-quiesce & register-fixup shim
//! for **Linux 7 -> Stock 3.0.35** 1-command software undo (Phase 2 Gate 2A/2B, #46/#53).
//!
//! Zero flash writes occur here; this module only reads verified backup files from
//! removable media/RAM and invokes standard `SYS_kexec_load` + `LINUX_REBOOT_CMD_KEXEC`.

mod lvds;
mod shim;
mod toob;
mod transport;

#[cfg(target_os = "linux")]
pub use lvds::blank_lvds_backlight_with_stopped_count;
pub use lvds::{
    LVDS_BACKLIGHT_BLANK_CMD, LVDS_DESER_HDCP_OFF_CMD, LVDS_PRE_KEXEC_FRAME_GAP_MS,
    LVDS_PRE_KEXEC_HDCP_OFF_PASSES, LVDS_SER_HDCP_OFF_CMD, LvdsServicePauseGuard,
    STOCK_LVDS_SERVICE_COMM, blank_lvds_backlight_best_effort, discover_pids_by_comm,
    run_lvds_pre_kexec_disarm,
};
pub use shim::{ARM_SHIM_BYTES, build_arm_kexec_shim};
pub use toob::{
    ExtractedToobStock, extract_stock_from_toob_bytes, extract_stock_from_toob_image,
    read_regular_bounded, switch_emmc_to_user_area,
};
#[cfg(not(target_os = "linux"))]
pub use transport::HostStubKexecTransport;
#[cfg(target_os = "linux")]
pub use transport::LinuxKexecTransport;
pub use transport::{
    KexecTransport, MockKexecTransport, execute_stock_kexec, execute_stock_pid1_via_module,
    native_kexec_transport,
};

use crate::sha256::{Digest, Sha256};
use crate::verify::{ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET};
use std::fmt;

/// ARMv7 page alignment required by Linux `kernel/kexec_core.c:sanity_check_segment_list`.
pub const KEXEC_PAGE_SIZE: usize = 4096;
/// i.MX6Q DDR3 physical base address.
pub const PHYS_DRAM_BASE: u32 = 0x1000_0000;
/// Page-aligned physical base for Segment 0 (holds ATAGS at offset `+0x100`).
pub const PHYS_ATAGS_PAGE: u32 = 0x1000_0000;
/// Byte offset of IBC ATAGS inside Segment 0 (`0x10000100`).
pub const ATAGS_PAGE_OFFSET: usize = 0x100;
/// Exact physical address of IBC ATAGS (`0x10000100`).
pub const PHYS_ATAGS_ADDR: u32 = PHYS_ATAGS_PAGE + ATAGS_PAGE_OFFSET as u32;
/// Page-aligned physical entry address for the 1128-byte ARMv7 hardware-quiesce + register-fixup shim.
/// Placed at `0x10003000` (above ATAGS `0x10000000..0x10000fff` and strictly below Stock
/// 3.0.35 `head.S` L1 page tables `0x10004000..0x10007fff`).
pub const PHYS_SHIM_PAGE: u32 = 0x1000_3000;
/// Standard ARM Linux `zImage` physical load address (`bank[0].start + 0x8000`).
pub const PHYS_STOCK_ZIMAGE: u32 = 0x1000_8000;
/// IBC 1.68.21 `type=1` initrd physical load address (`bank[0].start + 0x800000`).
pub const PHYS_STOCK_INITRD: u32 = 0x1080_0000;

/// Default Mazda Gen-1 `MACH_TYPE_MX6Q_ARM2` passed in `r1` by IBC 1.68.21 (`3837`).
pub const DEFAULT_STOCK_MACH_TYPE: u32 = 0x0000_0efd;
/// Default `ATAG_REVISION` emitted by IBC 1.68.21 (`0x00063000`, i.MX6Q).
pub const DEFAULT_STOCK_ATAG_REVISION: u32 = 0x0006_3000;
/// Default DDR3 bank size (`1 GiB`).
pub const DEFAULT_STOCK_MEM_SIZE_BYTES: u32 = 0x4000_0000;

/// Maximum Stock `zImage` size when `initrd` is loaded at `0x10800000` (`8 MiB - 32 KiB`).
pub const MAX_STOCK_ZIMAGE_WITH_INITRD: usize = (PHYS_STOCK_INITRD - PHYS_STOCK_ZIMAGE) as usize;
/// Maximum Stock `zImage` size when no separate `initrd` is loaded (`24 MiB`).
pub const MAX_STOCK_ZIMAGE_SOLO: usize = 24 * 1024 * 1024;
/// Maximum Stock `initrd` size (`32 MiB`).
pub const MAX_STOCK_INITRD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum cmdline string length in `ATAG_CMDLINE` (fits easily in 4 KiB page).
pub const MAX_STOCK_CMDLINE_BYTES: usize = 1024;
/// Maximum readable `ffx00` backup image size for `--ffx00-image` extraction (`32 MiB`).
pub const MAX_TOOB_IMAGE_BYTES: u64 = 32 * 1024 * 1024;

/// `uapi/linux/kexec.h`: `KEXEC_ARCH_ARM = (40 << 16)`.
pub const KEXEC_ARCH_ARM: usize = 40 << 16;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC1`.
pub const LINUX_REBOOT_MAGIC1: u32 = 0xfee1_dead;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_MAGIC2`.
pub const LINUX_REBOOT_MAGIC2: u32 = 672_274_793;
/// `uapi/linux/reboot.h`: `LINUX_REBOOT_CMD_KEXEC`.
pub const LINUX_REBOOT_CMD_KEXEC: u32 = 0x4558_4543;

/// Default internal eMMC user-area device node checked before `reboot(KEXEC)` to switch
/// `EXT_CSD[179] PARTITION_ACCESS` back from `2` (`mmcblk0boot1`) to `0` (user area).
pub const DEFAULT_EMMC_USER_DEV: &str = "/dev/mmcblk0";

/// Standard ARM ATAG constants (`arch/arm/include/uapi/asm/setup.h`).
pub const ATAG_NONE: u32 = 0x0000_0000;
pub const ATAG_CORE: u32 = 0x5441_0001;
pub const ATAG_MEM: u32 = 0x5441_0002;
pub const ATAG_RAMDISK: u32 = 0x5441_0004;
pub const ATAG_REVISION: u32 = 0x5441_0007;
pub const ATAG_CMDLINE: u32 = 0x5441_0009;
pub const ATAG_INITRD2: u32 = 0x5442_0005;

/// Errors produced while preparing or executing `kexec-stock`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KexecStockError {
    InvalidInput(String),
    IntegrityMismatch(String),
    Io(String),
    Syscall(String),
    UnsupportedHost(String),
}

impl fmt::Display for KexecStockError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidInput(s) => write!(f, "invalid kexec-stock input: {s}"),
            Self::IntegrityMismatch(s) => write!(f, "kexec-stock integrity check failed: {s}"),
            Self::Io(s) => write!(f, "kexec-stock I/O error: {s}"),
            Self::Syscall(s) => write!(f, "kexec-stock syscall failed: {s}"),
            Self::UnsupportedHost(s) => write!(f, "kexec-stock unsupported host: {s}"),
        }
    }
}

impl std::error::Error for KexecStockError {}

/// Verified Stock 3.0.35 payloads ready to stage into `SYS_kexec_load`.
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

/// One validated, page-aligned `kexec_load` memory segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KexecSegmentSpec {
    pub name: &'static str,
    pub phys_addr: u32,
    pub mem_size: usize,
    pub data: Vec<u8>,
}

/// Fully validated, ready-to-load `kexec-stock` plan.
#[derive(Debug, Clone)]
pub struct KexecStockPlan {
    pub entry_phys: u32,
    pub arch_flags: usize,
    pub mach_type: u32,
    pub atags_phys: u32,
    pub zimage_phys: u32,
    pub zimage_sha256: Digest,
    pub initrd_sha256: Option<Digest>,
    pub segments: Vec<KexecSegmentSpec>,
}

/// Round `len` up to the next 4 KiB page boundary (`None` on overflow).
pub const fn align_up_page(len: usize) -> Option<usize> {
    match len.checked_add(KEXEC_PAGE_SIZE - 1) {
        Some(v) => Some(v & !(KEXEC_PAGE_SIZE - 1)),
        None => None,
    }
}

/// Build the 4 KiB Segment-0 page containing exact IBC 1.68.21 ATAGS at byte offset `0x100`
/// (which lands at physical `0x10000100`).
pub fn build_ibc_atags_page(
    revision: u32,
    mem_size_bytes: u32,
    initrd: Option<(u32, u32)>,
    cmdline: &str,
) -> Result<Vec<u8>, KexecStockError> {
    if mem_size_bytes < 64 * 1024 * 1024 || !mem_size_bytes.is_multiple_of(1024 * 1024) {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid mem_size_bytes 0x{mem_size_bytes:08x} (expected MiB-aligned >= 64 MiB)"
        )));
    }
    if cmdline.len() > MAX_STOCK_CMDLINE_BYTES {
        return Err(KexecStockError::InvalidInput(format!(
            "cmdline too long ({} bytes > max {MAX_STOCK_CMDLINE_BYTES})",
            cmdline.len()
        )));
    }
    if cmdline.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(KexecStockError::InvalidInput(
            "cmdline must contain only printable ASCII without NUL bytes".to_string(),
        ));
    }

    let mut page = vec![0u8; KEXEC_PAGE_SIZE];
    let mut pos = ATAGS_PAGE_OFFSET;

    fn push_u32(page: &mut [u8], pos: &mut usize, val: u32) -> Result<(), KexecStockError> {
        if *pos + 4 > page.len() {
            return Err(KexecStockError::InvalidInput(
                "ATAGS payload overflows 4 KiB page".to_string(),
            ));
        }
        page[*pos..*pos + 4].copy_from_slice(&val.to_le_bytes());
        *pos += 4;
        Ok(())
    }

    // ATAG_CORE (5 words)
    push_u32(&mut page, &mut pos, 5)?;
    push_u32(&mut page, &mut pos, ATAG_CORE)?;
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, KEXEC_PAGE_SIZE as u32)?;
    push_u32(&mut page, &mut pos, 0)?;

    // ATAG_REVISION (3 words)
    push_u32(&mut page, &mut pos, 3)?;
    push_u32(&mut page, &mut pos, ATAG_REVISION)?;
    push_u32(&mut page, &mut pos, revision)?;

    // ATAG_MEM (4 words)
    push_u32(&mut page, &mut pos, 4)?;
    push_u32(&mut page, &mut pos, ATAG_MEM)?;
    push_u32(&mut page, &mut pos, mem_size_bytes)?;
    push_u32(&mut page, &mut pos, PHYS_DRAM_BASE)?;

    // ATAG_RAMDISK (5 words)
    push_u32(&mut page, &mut pos, 5)?;
    push_u32(&mut page, &mut pos, ATAG_RAMDISK)?;
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, KEXEC_PAGE_SIZE as u32)?;
    push_u32(&mut page, &mut pos, 0)?;

    // ATAG_INITRD2 (4 words — matches IBC 1.68.21 unconditionally)
    let (initrd_start, initrd_size) = initrd.unwrap_or((0, 0));
    push_u32(&mut page, &mut pos, 4)?;
    push_u32(&mut page, &mut pos, ATAG_INITRD2)?;
    push_u32(&mut page, &mut pos, initrd_start)?;
    push_u32(&mut page, &mut pos, initrd_size)?;

    // ATAG_CMDLINE (2 header words + 4-byte-padded NUL-terminated string)
    if !cmdline.is_empty() {
        let raw_len = cmdline.len() + 1; // include NUL terminator
        let padded_len = (raw_len + 3) & !3;
        let words = 2 + (padded_len / 4);
        push_u32(&mut page, &mut pos, words as u32)?;
        push_u32(&mut page, &mut pos, ATAG_CMDLINE)?;
        if pos + padded_len > page.len() {
            return Err(KexecStockError::InvalidInput(
                "ATAG_CMDLINE overflows 4 KiB page".to_string(),
            ));
        }
        page[pos..pos + cmdline.len()].copy_from_slice(cmdline.as_bytes());
        pos += padded_len;
    }

    // ATAG_NONE (2 zero words)
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, ATAG_NONE)?;

    Ok(page)
}

/// Validate all Stock 3.0.35 inputs and assemble a verified, page-aligned, non-overlapping
/// [`KexecStockPlan`] matching Linux `kernel/kexec_core.c` constraints.
pub fn plan_stock_kexec(inputs: StockKexecInputs) -> Result<KexecStockPlan, KexecStockError> {
    if inputs.zimage.len() < 48 {
        return Err(KexecStockError::InvalidInput(format!(
            "Stock zImage too small ({} bytes; need >= 48)",
            inputs.zimage.len()
        )));
    }
    if inputs.zimage[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4] != ARM_ZIMAGE_MAGIC_LE {
        return Err(KexecStockError::InvalidInput(
            "Stock zImage missing ARM zImage magic 0x016f2818 at offset 0x24".to_string(),
        ));
    }

    let zimage_max = if inputs.initrd.is_some() {
        MAX_STOCK_ZIMAGE_WITH_INITRD
    } else {
        MAX_STOCK_ZIMAGE_SOLO
    };
    if inputs.zimage.len() > zimage_max {
        return Err(KexecStockError::InvalidInput(format!(
            "Stock zImage size {} bytes exceeds safe ceiling {zimage_max} bytes",
            inputs.zimage.len()
        )));
    }

    let zimage_sha256 = Sha256::hash_bytes(&inputs.zimage);
    if let Some(expected) = inputs.expected_zimage_sha256
        && zimage_sha256 != expected
    {
        return Err(KexecStockError::IntegrityMismatch(format!(
            "Stock zImage SHA-256 mismatch: got {zimage_sha256}, expected {expected}"
        )));
    }

    let (initrd_spec, initrd_atag, initrd_sha256) = match inputs.initrd {
        Some(buf) => {
            if buf.is_empty() || buf.len() > MAX_STOCK_INITRD_BYTES {
                return Err(KexecStockError::InvalidInput(format!(
                    "Stock initrd size {} bytes outside [1, {MAX_STOCK_INITRD_BYTES}]",
                    buf.len()
                )));
            }
            let digest = Sha256::hash_bytes(&buf);
            if let Some(expected) = inputs.expected_initrd_sha256
                && digest != expected
            {
                return Err(KexecStockError::IntegrityMismatch(format!(
                    "Stock initrd SHA-256 mismatch: got {digest}, expected {expected}"
                )));
            }
            let mem_size = align_up_page(buf.len())
                .ok_or_else(|| KexecStockError::InvalidInput("initrd size overflow".to_string()))?;
            let atag_size = u32::try_from(buf.len())
                .map_err(|_| KexecStockError::InvalidInput("initrd exceeds u32".to_string()))?;
            (
                Some(KexecSegmentSpec {
                    name: "stock-initrd",
                    phys_addr: PHYS_STOCK_INITRD,
                    mem_size,
                    data: buf,
                }),
                Some((PHYS_STOCK_INITRD, atag_size)),
                Some(digest),
            )
        }
        None => {
            if inputs.expected_initrd_sha256.is_some() {
                return Err(KexecStockError::InvalidInput(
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
        .ok_or_else(|| KexecStockError::InvalidInput("zImage size overflow".to_string()))?;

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

    Ok(KexecStockPlan {
        entry_phys: PHYS_SHIM_PAGE,
        arch_flags: KEXEC_ARCH_ARM,
        mach_type: inputs.mach_type,
        atags_phys: PHYS_ATAGS_ADDR,
        zimage_phys: PHYS_STOCK_ZIMAGE,
        zimage_sha256,
        initrd_sha256,
        segments,
    })
}

/// Enforce every `kernel/kexec_core.c:sanity_check_segment_list` invariant up front.
pub fn validate_kexec_segments(segments: &[KexecSegmentSpec]) -> Result<(), KexecStockError> {
    if segments.is_empty() || segments.len() > 16 {
        return Err(KexecStockError::InvalidInput(format!(
            "invalid kexec segment count {} (must be 1..=16)",
            segments.len()
        )));
    }
    for (idx, seg) in segments.iter().enumerate() {
        if !(seg.phys_addr as usize).is_multiple_of(KEXEC_PAGE_SIZE)
            || !seg.mem_size.is_multiple_of(KEXEC_PAGE_SIZE)
            || seg.mem_size == 0
            || seg.data.len() > seg.mem_size
        {
            return Err(KexecStockError::InvalidInput(format!(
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
            .ok_or_else(|| KexecStockError::InvalidInput("segment end overflow".to_string()))?;
        for prev in &segments[..idx] {
            let pstart = u64::from(prev.phys_addr);
            let pend = pstart + prev.mem_size as u64;
            if mend > pstart && mstart < pend {
                return Err(KexecStockError::InvalidInput(format!(
                    "kexec segment overlap between {} [0x{:08x}..0x{:08x}) and {} [0x{:08x}..0x{:08x})",
                    prev.name, pstart, pend, seg.name, mstart, mend
                )));
            }
        }
    }
    Ok(())
}
