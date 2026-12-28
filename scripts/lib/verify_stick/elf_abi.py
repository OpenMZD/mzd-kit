# SPDX-License-Identifier: GPL-3.0-or-later
"""Pure-Python ELF32 ARMv7 little-endian ABI parser and static musl verifier."""

import struct

from verify_stick.report import ATOMIC8_RE


def read_cstr(buf, offset, end_limit):
    if offset < 0 or offset >= end_limit:
        return None
    nul = buf.find(b"\x00", offset, end_limit)
    if nul == -1:
        return None
    return buf[offset:nul].decode("utf-8", errors="replace")


def parse_elf32_arm(data, label):
    """Pure-Python ELF32 ARMv7 parser (PT_INTERP, PT_DYNAMIC/DT_NEEDED, sections, symbols)."""
    n = len(data)
    if n < 52:
        raise ValueError(f"{label}: file too small for ELF32 header ({n} bytes)")
    if data[:4] != b"\x7fELF":
        raise ValueError(f"{label}: not an ELF binary (bad magic {data[:4]!r})")
    ei_class = data[4]
    ei_data = data[5]
    if ei_class != 1:
        raise ValueError(f"{label}: expected 32-bit ELF (EI_CLASS=1), got {ei_class}")
    if ei_data != 1:
        raise ValueError(f"{label}: expected little-endian ELF (EI_DATA=1), got {ei_data}")

    (
        e_type,
        e_machine,
        _e_version,
        _e_entry,
        e_phoff,
        e_shoff,
        _e_flags,
        _e_ehsize,
        e_phentsize,
        e_phnum,
        e_shentsize,
        e_shnum,
        e_shstrndx,
    ) = struct.unpack_from("<HHIIIIIHHHHHH", data, 16)

    if e_type not in (2, 3):  # ET_EXEC or ET_DYN (PIE / shared)
        raise ValueError(f"{label}: expected executable/PIE ELF (e_type=2 or 3), got {e_type}")
    if e_machine != 40:  # EM_ARM
        raise ValueError(f"{label}: expected ARMv7 ELF (e_machine=40), got {e_machine}")
    if e_phnum == 0xFFFF or e_shnum == 0xFFFF or e_shstrndx == 0xFFFF:
        raise ValueError(f"{label}: extended ELF numbering (0xFFFF) unsupported")

    pt_interp_count = 0
    pt_loads = []
    pt_dynamics = []

    if e_phnum > 0:
        if e_phentsize < 32:
            raise ValueError(f"{label}: invalid e_phentsize {e_phentsize}")
        if e_phoff + e_phnum * e_phentsize > n:
            raise ValueError(f"{label}: program header table out of bounds")
        for i in range(e_phnum):
            poff = e_phoff + i * e_phentsize
            p_type, p_offset, p_vaddr, _p_paddr, p_filesz, _p_memsz, _p_flags, _p_align = (
                struct.unpack_from("<8I", data, poff)
            )
            if p_type == 1:  # PT_LOAD
                pt_loads.append((p_vaddr, p_offset, p_filesz))
            elif p_type == 2:  # PT_DYNAMIC
                if p_offset + p_filesz > n:
                    raise ValueError(f"{label}: PT_DYNAMIC segment out of bounds")
                pt_dynamics.append((p_offset, p_filesz))
            elif p_type == 3:  # PT_INTERP
                pt_interp_count += 1

    sections = []
    if e_shnum > 0:
        if e_shentsize < 40:
            raise ValueError(f"{label}: invalid e_shentsize {e_shentsize}")
        if e_shoff + e_shnum * e_shentsize > n:
            raise ValueError(f"{label}: section header table out of bounds")
        for i in range(e_shnum):
            soff = e_shoff + i * e_shentsize
            sh = struct.unpack_from("<10I", data, soff)
            sections.append(sh)

    shstr_bounds = None
    if e_shnum > 0 and e_shstrndx < e_shnum:
        shstr = sections[e_shstrndx]
        if shstr[4] + shstr[5] <= n:
            shstr_bounds = (shstr[4], shstr[4] + shstr[5])

    has_symtab = False
    debug_sections = []
    sym_names = []
    sht_dynamics = []

    for sh in sections:
        sh_name, sh_type, _sh_flags, _sh_addr, sh_offset, sh_size, sh_link, _sh_info, _sh_align, sh_entsize = sh
        sname = ""
        if shstr_bounds is not None:
            resolved = read_cstr(data, shstr_bounds[0] + sh_name, shstr_bounds[1])
            if resolved is not None:
                sname = resolved
        if sh_type == 2 or sname == ".symtab":  # SHT_SYMTAB
            has_symtab = True
        if sname.startswith(".debug_") or sname.startswith(".zdebug_"):
            debug_sections.append(sname)
        if sh_type == 6:  # SHT_DYNAMIC
            if sh_offset + sh_size > n:
                raise ValueError(f"{label}: SHT_DYNAMIC section out of bounds")
            sht_dynamics.append((sh_offset, sh_size, sh_link))
        if sh_type in (2, 11) and sh_entsize >= 16 and sh_link < len(sections):  # SYMTAB / DYNSYM
            if sh_offset + sh_size <= n:
                str_sh = sections[sh_link]
                str_off, str_sz = str_sh[4], str_sh[5]
                if str_off + str_sz <= n:
                    cnt = sh_size // sh_entsize
                    for j in range(cnt):
                        st_name = struct.unpack_from("<I", data, sh_offset + j * sh_entsize)[0]
                        if st_name != 0:
                            nm = read_cstr(data, str_off + st_name, str_off + str_sz)
                            if nm:
                                sym_names.append(nm)

    def vaddr_to_offset(vaddr):
        for p_vaddr, p_offset, p_filesz in pt_loads:
            if p_vaddr <= vaddr < p_vaddr + p_filesz:
                return p_offset + (vaddr - p_vaddr)
        return None

    def extract_dt_needed(dyn_off, dyn_sz, fallback_sh_link=None):
        needed_offsets = []
        strtab_vaddr = None
        strtab_sz = None
        pos = dyn_off
        end = dyn_off + dyn_sz
        while pos + 8 <= end:
            d_tag, d_val = struct.unpack_from("<II", data, pos)
            pos += 8
            if d_tag == 0:  # DT_NULL
                break
            elif d_tag == 1:  # DT_NEEDED
                needed_offsets.append(d_val)
            elif d_tag == 5:  # DT_STRTAB
                strtab_vaddr = d_val
            elif d_tag == 10:  # DT_STRSZ
                strtab_sz = d_val
        if not needed_offsets:
            return []
        str_off = None
        str_end = None
        if strtab_vaddr is not None:
            mapped = vaddr_to_offset(strtab_vaddr)
            if mapped is not None and mapped < n:
                str_off = mapped
                if strtab_sz is not None and mapped + strtab_sz <= n:
                    str_end = mapped + strtab_sz
                else:
                    str_end = n
        if str_off is None and fallback_sh_link is not None and fallback_sh_link < len(sections):
            lsh = sections[fallback_sh_link]
            if lsh[4] + lsh[5] <= n:
                str_off = lsh[4]
                str_end = lsh[4] + lsh[5]
        if str_off is None and sht_dynamics:
            lidx = sht_dynamics[0][2]
            if lidx < len(sections):
                lsh = sections[lidx]
                if lsh[4] + lsh[5] <= n:
                    str_off = lsh[4]
                    str_end = lsh[4] + lsh[5]
        if str_off is None:
            raise ValueError(
                f"{label}: ELF has {len(needed_offsets)} DT_NEEDED entries but DT_STRTAB could not be resolved"
            )
        out = []
        for noff in needed_offsets:
            s = read_cstr(data, str_off + noff, str_end)
            if s is None:
                raise ValueError(f"{label}: invalid DT_NEEDED string offset {noff}")
            out.append(s)
        return out

    dt_needed = []
    if pt_dynamics:
        for doff, dsz in pt_dynamics:
            dt_needed.extend(extract_dt_needed(doff, dsz))
    elif sht_dynamics:
        for doff, dsz, slink in sht_dynamics:
            dt_needed.extend(extract_dt_needed(doff, dsz, slink))

    atomic8_hits = set()
    for sym in sym_names:
        if sym.startswith("__atomic_") and sym.endswith("_8"):
            atomic8_hits.add(sym)
    for m in ATOMIC8_RE.finditer(data):
        atomic8_hits.add(m.group(0).decode("ascii", errors="replace"))

    return {
        "e_type": e_type,
        "e_machine": e_machine,
        "pt_interp_count": pt_interp_count,
        "dt_needed": dt_needed,
        "has_symtab": has_symtab,
        "debug_sections": debug_sections,
        "atomic8_hits": sorted(atomic8_hits),
        "has_dynamic": bool(pt_dynamics or sht_dynamics),
    }


def verify_static_musl_arm_elf_bytes(report, data, label):
    try:
        info = parse_elf32_arm(data, label)
    except ValueError as exc:
        report.fail(str(exc))
        return False
    errs = []
    if info["pt_interp_count"] != 0:
        errs.append(f"PT_INTERP count={info['pt_interp_count']} (must be 0)")
    if info["dt_needed"]:
        errs.append(f"DT_NEEDED={info['dt_needed']} (must be empty)")
    if info["has_symtab"]:
        errs.append("unstripped (.symtab present)")
    if info["debug_sections"]:
        errs.append(f"unstripped debug sections present: {info['debug_sections']}")
    if info["atomic8_hits"]:
        errs.append(f"forbidden 64-bit software atomic symbols: {info['atomic8_hits']}")
    if errs:
        report.fail(f"{label} failed stripped static ARMv7 musl ELF check: {'; '.join(errs)}")
        return False
    report.ok(
        f"{label}: stripped static ARMv7 LE ELF verified "
        f"({len(data)} B, 0 PT_INTERP, 0 DT_NEEDED, 0 .symtab/.debug_*, 0 __atomic_*_8)"
    )
    return True


def verify_static_musl_arm_elf(report, path, label):
    with open(path, "rb") as fh:
        data = fh.read()
    return verify_static_musl_arm_elf_bytes(report, data, label)
