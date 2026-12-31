// SPDX-License-Identifier: GPL-3.0-or-later
//! ELF32 ARMv7 parsing and ABI rule auditors for `mzd-check elf`, backed by `goblin`.

use super::{ElfCheckReport, GlibcVersion};
use goblin::container::{Container, Ctx, Endian};
use goblin::elf::Elf;
use goblin::elf::header::{EM_ARM, ET_DYN, ET_EXEC};
use goblin::elf::program_header::{PF_R, PF_W, PF_X, PT_DYNAMIC, PT_GNU_STACK, PT_INTERP};
use goblin::elf::section_header::{
    SHN_UNDEF, SHT_DYNAMIC, SHT_DYNSYM, SHT_GNU_VERNEED, SHT_SYMTAB,
};
use goblin::elf::sym::Symtab;
use goblin::strtab::Strtab;

const EF_ARM_EABIMASK: u32 = 0xFF00_0000;
const EF_ARM_EABI_VER5: u32 = 0x0500_0000;
const EF_ARM_ABI_FLOAT_HARD: u32 = 0x0000_0400;
const SHT_ARM_ATTRIBUTES: u32 = 0x7000_0003;
const DT_NEEDED: u32 = 1;

fn read_u16(b: &[u8], off: usize) -> Option<u16> {
    Some(u16::from_le_bytes(b.get(off..off + 2)?.try_into().ok()?))
}

fn read_u32(b: &[u8], off: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(off..off + 4)?.try_into().ok()?))
}

fn read_cstr(table: &[u8], off: usize) -> Option<&str> {
    let slice = table.get(off..)?;
    let end = slice.iter().position(|&b| b == 0).unwrap_or(slice.len());
    std::str::from_utf8(&slice[..end]).ok()
}

fn read_uleb128(data: &[u8], pos: &mut usize) -> Option<u64> {
    let mut result = 0u64;
    let mut shift = 0u32;
    loop {
        let byte = *data.get(*pos)?;
        *pos += 1;
        result |= u64::from(byte & 0x7F) << shift;
        if (byte & 0x80) == 0 {
            return Some(result);
        }
        shift += 7;
        if shift >= 64 {
            return None;
        }
    }
}

fn parse_glibc_version(sym: &str) -> Option<GlibcVersion> {
    let rest = sym.strip_prefix("GLIBC_")?;
    let mut parts = rest.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch = match parts.next() {
        Some(p) => p.parse::<u32>().ok()?,
        None => 0,
    };
    Some(GlibcVersion(major, minor, patch))
}

fn is_banned_x11_lib(lib: &str) -> bool {
    const X11_PREFIXES: &[&str] = &[
        "libX11",
        "libxcb",
        "libXext",
        "libXcursor",
        "libXi",
        "libXrandr",
        "libXfixes",
        "libXrender",
        "libXau",
        "libXdmcp",
        "libXinerama",
        "libXxf86vm",
        "libXcomposite",
        "libXdamage",
    ];
    X11_PREFIXES.iter().any(|p| lib.starts_with(p))
}

fn record_needed_lib(lib: &str, report: &mut ElfCheckReport) {
    report.needed_libs.push(lib.to_string());
    if lib.starts_with("libatomic") {
        report.violations.push(format!(
            "forbidden DT_NEEDED `{lib}` (64-bit software atomics prohibited on ARMv7 CMU)"
        ));
    }
    if is_banned_x11_lib(lib) {
        report.violations.push(format!(
            "forbidden X11 DT_NEEDED `{lib}` (mzd-kit is strictly zero-X11)"
        ));
    }
}

fn record_glibc_name(name: &str, max_glibc: GlibcVersion, report: &mut ElfCheckReport) {
    let Some(ver) = parse_glibc_version(name) else {
        return;
    };
    if report.max_glibc_found.is_none_or(|cur| ver > cur) {
        report.max_glibc_found = Some(ver);
    }
    if ver > max_glibc {
        report.violations.push(format!(
            "GLIBC version `{name}` exceeds target ceiling GLIBC_{max_glibc}"
        ));
    }
}

pub(super) fn parse_arm_elf<'a>(bytes: &'a [u8], report: &mut ElfCheckReport) -> Option<Elf<'a>> {
    let elf = match Elf::parse(bytes) {
        Ok(e) => e,
        Err(_) => {
            report.violations.push("not an ELF binary".to_string());
            return None;
        }
    };
    if elf.is_64 || !elf.little_endian {
        report
            .violations
            .push("ELF must be 32-bit little-endian (ELFCLASS32 / ELFDATA2LSB)".to_string());
        return None;
    }
    if elf.header.e_machine != EM_ARM {
        report.violations.push(format!(
            "ELF machine {} != EM_ARM (40); guest binaries must target armv7",
            elf.header.e_machine
        ));
        return None;
    }
    let e_flags = elf.header.e_flags;
    if (e_flags & EF_ARM_EABIMASK) != EF_ARM_EABI_VER5 {
        report.violations.push(format!(
            "ELF e_flags 0x{e_flags:08x} is not ARM EABI5 (expected 0x05000000)"
        ));
    }
    if (e_flags & EF_ARM_ABI_FLOAT_HARD) == 0 {
        report.violations.push(format!(
            "ELF e_flags 0x{e_flags:08x} missing EF_ARM_ABI_FLOAT_HARD (must use hard-float armhf)"
        ));
    }
    Some(elf)
}

pub(super) fn audit_dynamic_and_verneed(
    bytes: &[u8],
    elf: &Elf<'_>,
    max_glibc: GlibcVersion,
    report: &mut ElfCheckReport,
) {
    if elf.dynamic.is_some() {
        for lib in &elf.libraries {
            record_needed_lib(lib, report);
        }
    } else {
        for sh in &elf.section_headers {
            if sh.sh_type != SHT_DYNAMIC {
                continue;
            }
            let Some(sec_bytes) = sh.file_range().and_then(|r| bytes.get(r)) else {
                continue;
            };
            let Some(strtab) = elf
                .section_headers
                .get(sh.sh_link as usize)
                .and_then(|s| s.file_range())
                .and_then(|r| bytes.get(r))
            else {
                continue;
            };
            let mut pos = 0usize;
            while pos + 8 <= sec_bytes.len() {
                let d_tag = read_u32(sec_bytes, pos).unwrap_or(0);
                let d_val = read_u32(sec_bytes, pos + 4).unwrap_or(0) as usize;
                pos += 8;
                if d_tag == 0 {
                    break;
                }
                if d_tag == DT_NEEDED
                    && let Some(lib) = read_cstr(strtab, d_val)
                {
                    record_needed_lib(lib, report);
                }
            }
        }
    }

    let mut scanned_verneed_sec = false;
    for sh in &elf.section_headers {
        if sh.sh_type != SHT_GNU_VERNEED {
            continue;
        }
        let Some(sec_bytes) = sh.file_range().and_then(|r| bytes.get(r)) else {
            continue;
        };
        let Some(strtab) = elf
            .section_headers
            .get(sh.sh_link as usize)
            .and_then(|s| s.file_range())
            .and_then(|r| bytes.get(r))
        else {
            continue;
        };
        scanned_verneed_sec = true;
        audit_verneed_section(sec_bytes, strtab, max_glibc, report);
    }
    if !scanned_verneed_sec && let Some(ref verneed) = elf.verneed {
        for file in verneed.iter() {
            for aux in file.iter() {
                if let Some(name) = elf.dynstrtab.get_at(aux.vna_name) {
                    record_glibc_name(name, max_glibc, report);
                }
            }
        }
    }
}

fn audit_verneed_section(
    sec_bytes: &[u8],
    strtab: &[u8],
    max_glibc: GlibcVersion,
    report: &mut ElfCheckReport,
) {
    let mut vn_pos = 0usize;
    while vn_pos + 16 <= sec_bytes.len() {
        let vn_cnt = read_u16(sec_bytes, vn_pos + 2).unwrap_or(0) as usize;
        let vn_aux = read_u32(sec_bytes, vn_pos + 8).unwrap_or(0) as usize;
        let vn_next = read_u32(sec_bytes, vn_pos + 12).unwrap_or(0) as usize;
        let mut aux_pos = vn_pos.saturating_add(vn_aux);
        for _ in 0..vn_cnt {
            if aux_pos + 16 > sec_bytes.len() {
                break;
            }
            let vna_name = read_u32(sec_bytes, aux_pos + 8).unwrap_or(0) as usize;
            let vna_next = read_u32(sec_bytes, aux_pos + 12).unwrap_or(0) as usize;
            if let Some(name) = read_cstr(strtab, vna_name) {
                record_glibc_name(name, max_glibc, report);
            }
            if vna_next == 0 {
                break;
            }
            aux_pos = aux_pos.saturating_add(vna_next);
        }
        if vn_next == 0 {
            break;
        }
        vn_pos = vn_pos.saturating_add(vn_next);
    }
}

fn audit_symtab(syms: &Symtab, strtab: &Strtab<'_>, report: &mut ElfCheckReport) {
    for sym in syms.iter() {
        if sym.st_shndx == SHN_UNDEF as usize
            && let Some(name) = strtab.get_at(sym.st_name)
            && name.starts_with("__atomic_")
            && name.ends_with("_8")
        {
            report.violations.push(format!(
                "forbidden 64-bit libatomic symbol `{name}` (avoid AtomicU64 on 32-bit ARMv7 or use 32-bit seqlock)"
            ));
        }
    }
}

pub(super) fn audit_symbols_and_arm_attrs(
    bytes: &[u8],
    elf: &Elf<'_>,
    report: &mut ElfCheckReport,
) {
    let ctx = Ctx::new(Container::Little, Endian::Little);
    let mut scanned_sym_sec = false;
    for sh in &elf.section_headers {
        if sh.sh_type == SHT_DYNSYM || sh.sh_type == SHT_SYMTAB {
            let Some(str_sh) = elf.section_headers.get(sh.sh_link as usize) else {
                continue;
            };
            let entsize = (sh.sh_entsize as usize).max(16);
            let count = (sh.sh_size as usize) / entsize;
            if let (Ok(syms), Ok(strtab)) = (
                Symtab::parse(bytes, sh.sh_offset as usize, count, ctx),
                Strtab::parse(bytes, str_sh.sh_offset as usize, str_sh.sh_size as usize, 0),
            ) {
                scanned_sym_sec = true;
                audit_symtab(&syms, &strtab, report);
            }
        }
        if sh.sh_type == SHT_ARM_ATTRIBUTES
            && let Some(sec_bytes) = sh.file_range().and_then(|r| bytes.get(r))
        {
            parse_arm_attributes(sec_bytes, report);
        }
    }
    if !scanned_sym_sec {
        audit_symtab(&elf.dynsyms, &elf.dynstrtab, report);
        audit_symtab(&elf.syms, &elf.strtab, report);
    }
    validate_arm_attributes(report);
}

pub(super) fn audit_static_elf_invariants(
    bytes: &[u8],
    elf: &Elf<'_>,
    freestanding_slot_init: bool,
    max_bytes: Option<usize>,
    report: &mut ElfCheckReport,
) {
    let e_type = elf.header.e_type;
    if freestanding_slot_init {
        if e_type != ET_EXEC {
            report.violations.push(format!(
                "freestanding slot-init ELF must be ET_EXEC (got e_type={e_type})"
            ));
        }
    } else if e_type != ET_EXEC && e_type != ET_DYN {
        report.violations.push(format!(
            "static ARMv7 ELF must be ET_EXEC or ET_DYN (got e_type={e_type})"
        ));
    }
    if elf.program_headers.iter().any(|ph| ph.p_type == PT_INTERP) {
        report
            .violations
            .push("static ARMv7 ELF must not contain PT_INTERP".to_string());
    }
    if elf.program_headers.iter().any(|ph| ph.p_type == PT_DYNAMIC) {
        report
            .violations
            .push("static ARMv7 ELF must not contain PT_DYNAMIC".to_string());
    }
    if !report.needed_libs.is_empty() {
        report.violations.push(format!(
            "static ARMv7 ELF must have zero DT_NEEDED entries (found {})",
            report.needed_libs.len()
        ));
    }
    if freestanding_slot_init {
        let gnu_stack = elf
            .program_headers
            .iter()
            .find(|ph| ph.p_type == PT_GNU_STACK);
        match gnu_stack {
            Some(ph) if (ph.p_flags & PF_X) == 0 && (ph.p_flags & (PF_R | PF_W)) == (PF_R | PF_W) => {}
            Some(ph) => report.violations.push(format!(
                "freestanding slot-init PT_GNU_STACK must be RW non-executable (got p_flags=0x{:x})",
                ph.p_flags
            )),
            None => report
                .violations
                .push("freestanding slot-init missing non-executable PT_GNU_STACK".to_string()),
        }
    }
    if let Some(limit) = max_bytes
        && bytes.len() > limit
    {
        report.violations.push(format!(
            "ELF size {} bytes exceeds --max-bytes limit {limit}",
            bytes.len()
        ));
    }
}

fn parse_arm_attributes(data: &[u8], report: &mut ElfCheckReport) {
    if data.first() != Some(&b'A') {
        return;
    }
    let mut pos = 1usize;
    while pos + 4 <= data.len() {
        let sec_len = match read_u32(data, pos) {
            Some(v) if v >= 5 => v as usize,
            _ => break,
        };
        if pos + sec_len > data.len() {
            break;
        }
        let sec = &data[pos + 4..pos + sec_len];
        pos += sec_len;
        let Some(vendor_end) = sec.iter().position(|&b| b == 0) else {
            continue;
        };
        if &sec[..vendor_end] != b"aeabi" {
            continue;
        }
        let mut sub = vendor_end + 1;
        while sub + 5 <= sec.len() {
            let tag = sec[sub];
            let sub_len = match read_u32(sec, sub + 1) {
                Some(v) if v >= 5 => v as usize,
                _ => break,
            };
            if sub + sub_len > sec.len() {
                break;
            }
            if tag == 1 {
                parse_arm_file_attributes(&sec[sub + 5..sub + sub_len], report);
            }
            sub += sub_len;
        }
    }
}

fn parse_arm_file_attributes(body: &[u8], report: &mut ElfCheckReport) {
    let mut cur = 0usize;
    while cur < body.len() {
        let Some(attr_tag) = read_uleb128(body, &mut cur) else {
            break;
        };
        let is_ntbs = matches!(attr_tag, 4 | 5 | 65 | 67);
        if attr_tag == 32 {
            let _ = read_uleb128(body, &mut cur);
            if let Some(z) = body[cur..].iter().position(|&b| b == 0) {
                cur += z + 1;
            } else {
                break;
            }
        } else if is_ntbs {
            if let Some(z) = body[cur..].iter().position(|&b| b == 0) {
                if attr_tag == 5
                    && let Ok(s) = std::str::from_utf8(&body[cur..cur + z])
                {
                    report.cpu_name = Some(s.to_string());
                }
                cur += z + 1;
            } else {
                break;
            }
        } else {
            let Some(val) = read_uleb128(body, &mut cur) else {
                break;
            };
            match attr_tag {
                6 => report.cpu_arch = Some(val),
                10 => report.fp_arch = Some(val),
                28 => report.abi_vfp_args = Some(val),
                _ => {}
            }
        }
    }
}

fn validate_arm_attributes(report: &mut ElfCheckReport) {
    if let Some(arch) = report.cpu_arch
        && arch < 10
    {
        report.violations.push(format!(
            "Tag_CPU_arch={arch} is older than ARMv7 (expected >= 10)"
        ));
    }
    if let Some(ref cpu) = report.cpu_name {
        let up = cpu.to_ascii_uppercase();
        if !(up.contains("7-A") || up.contains("CORTEX-A9") || up.contains("CORTEX-A")) {
            report.violations.push(format!(
                "Tag_CPU_name `{cpu}` does not target ARMv7-A / Cortex-A9"
            ));
        }
    }
    if let Some(fp) = report.fp_arch
        && !(3..=8).contains(&fp)
    {
        report.violations.push(format!(
            "Tag_FP_arch={fp} is incompatible with i.MX6Q VFPv3/VFPv3-D16 (expected 3..=8)"
        ));
    }
    if let Some(vfp_args) = report.abi_vfp_args
        && vfp_args != 1
    {
        report.violations.push(format!(
            "Tag_ABI_VFP_args={vfp_args} (expected 1 = VFP registers / hard-float)"
        ));
    }
}

fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn banned_device_needles(layer1_daemon: bool) -> Vec<(String, Vec<u8>)> {
    let dev = b"/dev/";
    let guest_specs: &[(&str, &[u8])] = &[
        ("raw SPI device", b"spidev"),
        ("raw MTD flash device", b"mtd"),
        ("raw eMMC block device", b"mmcblk"),
        ("raw FlashFX partition", b"ffx00"),
        ("raw physical memory", b"mem\0"),
        ("hardcoded DRM card index", b"dri/card0"),
    ];
    let layer1_specs: &[(&str, &[u8])] = &[
        ("forbidden SPI-NOR bus spidev0", b"spidev0"),
        ("hardcoded DRM card index", b"dri/card0"),
    ];
    let specs = if layer1_daemon {
        layer1_specs
    } else {
        guest_specs
    };
    specs
        .iter()
        .map(|(label, suffix)| {
            let mut v = Vec::with_capacity(dev.len() + suffix.len());
            v.extend_from_slice(dev);
            v.extend_from_slice(suffix);
            ((*label).to_string(), v)
        })
        .collect()
}

pub(super) fn audit_banned_hardware_paths(
    bytes: &[u8],
    layer1_daemon: bool,
    report: &mut ElfCheckReport,
) {
    for (label, needle) in banned_device_needles(layer1_daemon) {
        if contains_subslice(bytes, &needle) {
            let scope = if layer1_daemon {
                "Layer-1 daemon binary"
            } else {
                "Layer-2 guest binary"
            };
            report.violations.push(format!(
                "banned raw hardware path ({label}) embedded in {scope}"
            ));
        }
    }
}
