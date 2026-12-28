// SPDX-License-Identifier: GPL-3.0-or-later
//! ARMv7 MMU-off hardware-quiesce shim and Stock IBC 1.68.21 ATAGS builder.

#![forbid(unsafe_code)]

use super::{
    KexecError, ATAGS_PAGE_OFFSET, ATAG_CMDLINE, ATAG_CORE, ATAG_INITRD2, ATAG_MEM, ATAG_NONE,
    ATAG_RAMDISK, ATAG_REVISION, KEXEC_PAGE_SIZE, MAX_STOCK_CMDLINE_BYTES, PHYS_DRAM_BASE,
};

/// Exact byte length of the ARMv7 MMU-off hardware-quiesce + register-fixup shim
/// (`279` instruction/literal words + `3` parameterized tail words = `1128` bytes).
pub const ARM_SHIM_BYTES: usize = 1128;

/// Verified ARMv7 MMU-off hardware-quiesce + register-fixup shim body.
/// Quiesces WDI, USB VBUS/OTG/H1/PHY, SDMA, uSDHC3, IPU1/2 (+ GPU/VPU), LVDS/UART1,
/// GIC pending IRQs, unmasks GPC_IMR1..4, drains UART2 (`[KS]\r\n`), flushes I-cache,
/// and loads `r0=0`, `r1=mach_type`, `r2=arg_phys`, `pc=entry_phys`.
pub(super) const ARM_SHIM_BODY_WORDS: [u32; 279] = [
    0xf10c_00c0,
    0xe59f_43f8,
    0xe594_3000,
    0xe383_3502,
    0xe3c3_3102,
    0xe584_3000,
    0xe594_3004,
    0xe383_3502,
    0xe383_3102,
    0xe584_3004,
    0xe59f_43d8,
    0xe594_3000,
    0xe3c3_3902,
    0xe584_3000,
    0xe594_3004,
    0xe383_3902,
    0xe584_3004,
    0xf57f_f04f,
    0xe59f_43bc,
    0xe594_3074,
    0xe59f_23b8,
    0xe183_3002,
    0xe584_3074,
    0xe594_307c,
    0xe383_30c0,
    0xe383_340f,
    0xe584_307c,
    0xe594_3080,
    0xe383_30c3,
    0xe584_3080,
    0xf57f_f04f,
    0xf57f_f06f,
    0xe59f_538c,
    0xe595_3184,
    0xe3c3_3502,
    0xe585_3184,
    0xe595_3384,
    0xe3c3_3502,
    0xe585_3384,
    0xf57f_f04f,
    0xe59f_6370,
    0xe303_3040,
    0xe586_3010,
    0xe586_3020,
    0xf57f_f04f,
    0xe59f_2360,
    0xe596_3010,
    0xe596_1020,
    0xe003_3001,
    0xe313_0102,
    0x1a00_0001,
    0xe252_2001,
    0x1aff_fff8,
    0xe595_3140,
    0xe3c3_3001,
    0xe585_3140,
    0xe595_3340,
    0xe3c3_3001,
    0xe585_3340,
    0xf57f_f04f,
    0xe59f_2328,
    0xe252_2001,
    0x1aff_fffd,
    0xe3a0_3002,
    0xe585_3140,
    0xe585_3340,
    0xf57f_f04f,
    0xe59f_2310,
    0xe595_3140,
    0xe595_1340,
    0xe183_3001,
    0xe313_0002,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fff8,
    0xe301_3280,
    0xe585_3800,
    0xe585_3804,
    0xe59f_62e8,
    0xe286_7a01,
    0xe3a0_3101,
    0xe586_3038,
    0xe587_3038,
    0xf57f_f04f,
    0xe3a0_3701,
    0xe586_3098,
    0xe587_3098,
    0xf57f_f04f,
    0xe3a0_3102,
    0xe586_3034,
    0xe587_3034,
    0xf57f_f04f,
    0xe59f_52b4,
    0xe3e0_3000,
    0xe585_3008,
    0xe3a0_3000,
    0xe585_300c,
    0xe585_3000,
    0xe585_3038,
    0xe3a0_3001,
    0xe585_3024,
    0xf57f_f04f,
    0xe59f_2284,
    0xe595_3024,
    0xe313_0001,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe59f_5278,
    0xe3a0_3000,
    0xe585_3034,
    0xe585_3038,
    0xe3e0_3000,
    0xe585_3030,
    0xe595_302c,
    0xe383_3401,
    0xe585_302c,
    0xf57f_f04f,
    0xe59f_2244,
    0xe595_302c,
    0xe313_0401,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe3a0_3000,
    0xe585_3034,
    0xe585_3038,
    0xe3e0_3000,
    0xe585_3030,
    0xf57f_f04f,
    0xe59f_5224,
    0xe59f_6224,
    0xe595_3000,
    0xe183_3006,
    0xe585_3000,
    0xf57f_f04f,
    0xe59f_21f4,
    0xe595_3000,
    0xe113_0006,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe59f_61fc,
    0xe596_3000,
    0xe3a0_2c3e,
    0xe113_0002,
    0x0a00_0013,
    0xe594_306c,
    0xe383_340f,
    0xe584_306c,
    0xe594_3074,
    0xe383_3103,
    0xe584_3074,
    0xe594_3080,
    0xe383_3903,
    0xe584_3080,
    0xf57f_f04f,
    0xe595_3000,
    0xe383_3016,
    0xe585_3000,
    0xf57f_f04f,
    0xe59f_2190,
    0xe595_3000,
    0xe313_0016,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe59f_519c,
    0xe595_3000,
    0xe3c3_3601,
    0xe585_3000,
    0xe595_3004,
    0xe383_3601,
    0xe585_3004,
    0xe59f_5184,
    0xe595_3080,
    0xe313_0001,
    0x0a00_0006,
    0xe3a0_3001,
    0xe585_3080,
    0xe3a0_3000,
    0xe585_308c,
    0xe30f_3fff,
    0xe585_3094,
    0xe585_3098,
    0xe59f_515c,
    0xe3a0_3003,
    0xe585_3284,
    0xe3a0_3001,
    0xe585_3920,
    0xf57f_f04f,
    0xe59f_5148,
    0xe3a0_3000,
    0xe585_3000,
    0xe595_1004,
    0xe201_101f,
    0xe281_1001,
    0xe351_0008,
    0x83a0_1008,
    0xe285_6d06,
    0xe285_7d0a,
    0xe3e0_3000,
    0xe486_3004,
    0xe487_3004,
    0xe251_1001,
    0x1aff_fffb,
    0xe59f_5110,
    0xe3a0_3000,
    0xe585_3000,
    0xe59f_5108,
    0xe3a0_3000,
    0xe585_3008,
    0xe585_300c,
    0xe585_3010,
    0xe585_3014,
    0xf57f_f04f,
    0xf57f_f06f,
    0xe59f_70ec,
    0xe597_3080,
    0xe313_0001,
    0x0a00_0011,
    0xe28f_6080,
    0xe3a0_1006,
    0xe59f_20a0,
    0xe597_30b4,
    0xe313_0010,
    0x0a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe4d6_3001,
    0xe587_3040,
    0xe251_1001,
    0x1aff_fff5,
    0xe59f_2070,
    0xe597_3098,
    0xe313_0008,
    0x1a00_0001,
    0xe252_2001,
    0x1aff_fffa,
    0xe3a0_3001,
    0xe587_3080,
    0xe3a0_3000,
    0xe587_308c,
    0xe30f_3fff,
    0xe587_3094,
    0xe587_3098,
    0xf57f_f04f,
    0xe3a0_0000,
    0xee07_0f15,
    0xee07_0fd5,
    0xf57f_f04f,
    0xf57f_f06f,
    0xe59f_1064,
    0xe59f_2064,
    0xe59f_f064,
    0x5d53_4b5b,
    0x0000_0a0d,
    0x020a_4000,
    0x020a_8000,
    0x020c_4000,
    0x0000_0fff,
    0x0218_4000,
    0x020c_8000,
    0x0003_0d40,
    0x0000_c350,
    0x0001_86a0,
    0x020c_9000,
    0x020e_c000,
    0x0219_8000,
    0x020d_8000,
    0x0000_1008,
    0x020c_8140,
    0x020a_c000,
    0x0202_0000,
    0x020e_0000,
    0x00a0_1000,
    0x00a0_0100,
    0x020d_c000,
    0x021e_8000,
];

/// Build the verified 1128-byte ARMv7 MMU-off hardware-quiesce + register-fixup shim.
pub fn build_arm_kexec_shim(
    mach_type: u32,
    arg_phys: u32,
    entry_phys: u32,
) -> [u8; ARM_SHIM_BYTES] {
    debug_assert_eq!((ARM_SHIM_BODY_WORDS.len() + 3) * 4, ARM_SHIM_BYTES);
    let mut out = [0u8; ARM_SHIM_BYTES];
    for (idx, word) in ARM_SHIM_BODY_WORDS.iter().enumerate() {
        out[idx * 4..idx * 4 + 4].copy_from_slice(&word.to_le_bytes());
    }
    let tail_off = ARM_SHIM_BODY_WORDS.len() * 4;
    out[tail_off..tail_off + 4].copy_from_slice(&mach_type.to_le_bytes());
    out[tail_off + 4..tail_off + 8].copy_from_slice(&arg_phys.to_le_bytes());
    out[tail_off + 8..tail_off + 12].copy_from_slice(&entry_phys.to_le_bytes());
    out
}

/// Build the 4 KiB Segment-0 page containing exact IBC 1.68.21 ATAGS at offset `0x100`.
pub fn build_ibc_atags_page(
    revision: u32,
    mem_size_bytes: u32,
    initrd: Option<(u32, u32)>,
    cmdline: &str,
) -> Result<Vec<u8>, KexecError> {
    if mem_size_bytes < 64 * 1024 * 1024 || mem_size_bytes % (1024 * 1024) != 0 {
        return Err(KexecError::InvalidInput(format!(
            "invalid mem_size_bytes 0x{mem_size_bytes:08x}"
        )));
    }
    if cmdline.len() > MAX_STOCK_CMDLINE_BYTES {
        return Err(KexecError::InvalidInput(format!(
            "cmdline too long ({} bytes > {MAX_STOCK_CMDLINE_BYTES})",
            cmdline.len()
        )));
    }
    if cmdline.bytes().any(|b| !(0x20..=0x7e).contains(&b)) {
        return Err(KexecError::InvalidInput(
            "cmdline must contain only printable ASCII without NUL bytes".to_string(),
        ));
    }

    let mut page = vec![0u8; KEXEC_PAGE_SIZE];
    let mut pos = ATAGS_PAGE_OFFSET;

    fn push_u32(page: &mut [u8], pos: &mut usize, val: u32) -> Result<(), KexecError> {
        if *pos + 4 > page.len() {
            return Err(KexecError::InvalidInput(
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

    // ATAG_INITRD2 (4 words)
    let (initrd_start, initrd_size) = initrd.unwrap_or((0, 0));
    push_u32(&mut page, &mut pos, 4)?;
    push_u32(&mut page, &mut pos, ATAG_INITRD2)?;
    push_u32(&mut page, &mut pos, initrd_start)?;
    push_u32(&mut page, &mut pos, initrd_size)?;

    if !cmdline.is_empty() {
        let raw_len = cmdline.len() + 1;
        let padded_len = (raw_len + 3) & !3;
        let words = 2 + (padded_len / 4);
        push_u32(&mut page, &mut pos, words as u32)?;
        push_u32(&mut page, &mut pos, ATAG_CMDLINE)?;
        if pos + padded_len > page.len() {
            return Err(KexecError::InvalidInput(
                "ATAG_CMDLINE overflows 4 KiB page".to_string(),
            ));
        }
        page[pos..pos + cmdline.len()].copy_from_slice(cmdline.as_bytes());
        pos += padded_len;
    }

    // ATAG_NONE
    push_u32(&mut page, &mut pos, 0)?;
    push_u32(&mut page, &mut pos, ATAG_NONE)?;
    Ok(page)
}
