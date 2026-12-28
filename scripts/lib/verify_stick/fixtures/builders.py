# SPDX-License-Identifier: GPL-3.0-or-later
"""Pure-Python builders for synthetic ARMv7 ELFs, FDT v17 DTBs, TAR/CPIO/Zstd/LZ4, and MZD1 images."""

import gzip
import hashlib
import io
import os
import shutil
import struct
import subprocess
import tarfile
import zlib

V74_UP_TRIGGER = (
    "$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do "
    "P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; "
    "[ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up"
)

EIR_UUID = b"ec884348-cd41-40a2-9727-575d50bf1fd3"
STAGE_MARKER = b"bluez_profiles_ready"


def sha256_bytes(b):
    return hashlib.sha256(b).hexdigest()


def align4(n):
    return (n + 3) & ~3


def snapshot_tree_sha256(root):
    h = hashlib.sha256()
    for dp, dns, fns in os.walk(root):
        dns.sort()
        fns.sort()
        for fn in fns:
            p = os.path.join(dp, fn)
            rel = os.path.relpath(p, root)
            h.update(rel.encode() + b"\0")
            with open(p, "rb") as f:
                h.update(f.read())
    return h.hexdigest()


def build_fdt(bootargs):
    """Synthesize a valid FDT v17 DTB with /chosen/bootargs."""
    strings = b"bootargs\x00"
    struct_buf = bytearray()
    # FDT_BEGIN_NODE ""
    struct_buf += struct.pack(">I", 1) + b"\x00\x00\x00\x00"
    # FDT_BEGIN_NODE "chosen"
    struct_buf += struct.pack(">I", 1) + b"chosen\x00\x00"
    # FDT_PROP "bootargs"
    if bootargs is not None:
        val = bootargs.encode("utf-8") + b"\x00"
        struct_buf += struct.pack(">III", 3, len(val), 0) + val
        if len(val) % 4:
            struct_buf += b"\x00" * (4 - (len(val) % 4))
    # FDT_END_NODE chosen
    struct_buf += struct.pack(">I", 2)
    # FDT_END_NODE root
    struct_buf += struct.pack(">I", 2)
    # FDT_END
    struct_buf += struct.pack(">I", 9)

    rsvmap = struct.pack(">QQ", 0, 0)  # 16 B terminator
    off_mem_rsvmap = 40
    off_dt_struct = off_mem_rsvmap + len(rsvmap)
    off_dt_strings = off_dt_struct + len(struct_buf)
    totalsize = off_dt_strings + len(strings)
    hdr = struct.pack(
        ">10I",
        0xD00DFEED,
        totalsize,
        off_dt_struct,
        off_dt_strings,
        off_mem_rsvmap,
        17,
        16,
        0,
        len(strings),
        len(struct_buf),
    )
    return hdr + rsvmap + bytes(struct_buf) + strings


def build_arm32_elf(
    *,
    pt_interp=False,
    dt_needed=(),
    extra_sections=(),
    trailing_payload=b"",
    e_machine=40,
):
    """Build a valid minimal 32-bit little-endian ARM ELF with exact headers."""
    base_vaddr = 0x00010000
    phdrs = []
    img = bytearray(0x1000)

    dynstr_off = 0x0240
    dyn_off = 0x0400
    dynstr = bytearray(b"\x00")
    needed_offs = []
    for lib in dt_needed:
        needed_offs.append(len(dynstr))
        dynstr += lib.encode("utf-8") + b"\x00"

    dyn_entries = bytearray()
    if dt_needed:
        for noff in needed_offs:
            dyn_entries += struct.pack("<II", 1, noff)  # DT_NEEDED
        dyn_entries += struct.pack("<II", 5, base_vaddr + dynstr_off)  # DT_STRTAB
        dyn_entries += struct.pack("<II", 10, len(dynstr))  # DT_STRSZ
        dyn_entries += struct.pack("<II", 0, 0)  # DT_NULL
        img[dynstr_off : dynstr_off + len(dynstr)] = dynstr
        img[dyn_off : dyn_off + len(dyn_entries)] = dyn_entries

    if pt_interp:
        interp = b"/lib/ld-linux-armhf.so.3\x00"
        img[0x0200 : 0x0200 + len(interp)] = interp

    payload_off = 0x0600
    if payload_off + len(trailing_payload) > len(img):
        img.extend(b"\x00" * (payload_off + len(trailing_payload) - len(img)))
    img[payload_off : payload_off + len(trailing_payload)] = trailing_payload

    load_size = len(img)
    phdrs.append(struct.pack("<8I", 1, 0, base_vaddr, base_vaddr, load_size, load_size, 5, 0x1000))
    if pt_interp:
        phdrs.append(
            struct.pack("<8I", 3, 0x0200, base_vaddr + 0x0200, base_vaddr + 0x0200, 25, 25, 4, 1)
        )
    if dt_needed:
        phdrs.append(
            struct.pack(
                "<8I",
                2,
                dyn_off,
                base_vaddr + dyn_off,
                base_vaddr + dyn_off,
                len(dyn_entries),
                len(dyn_entries),
                6,
                4,
            )
        )

    phoff = 0x0040
    for i, ph in enumerate(phdrs):
        img[phoff + i * 32 : phoff + (i + 1) * 32] = ph

    shoff = 0
    shnum = 0
    shstrndx = 0
    if extra_sections:
        shstr = bytearray(b"\x00")
        sec_defs = []
        for sname, stype, scontent in extra_sections:
            name_off = len(shstr)
            shstr += sname.encode("utf-8") + b"\x00"
            data_off = len(img)
            img += scontent
            sec_defs.append((name_off, stype, data_off, len(scontent)))
        shstr_name_off = len(shstr)
        shstr += b".shstrtab\x00"
        shstr_off = len(img)
        img += shstr
        while len(img) % 4:
            img += b"\x00"
        shoff = len(img)
        img += struct.pack("<10I", 0, 0, 0, 0, 0, 0, 0, 0, 0, 0)
        for name_off, stype, data_off, dlen in sec_defs:
            img += struct.pack("<10I", name_off, stype, 0, 0, data_off, dlen, 0, 0, 1, 0)
        img += struct.pack("<10I", shstr_name_off, 3, 0, 0, shstr_off, len(shstr), 0, 0, 1, 0)
        shnum = 2 + len(sec_defs)
        shstrndx = shnum - 1

    ehdr = struct.pack(
        "<16sHHIIIIIHHHHHH",
        b"\x7fELF\x01\x01\x01" + b"\x00" * 9,
        2,  # ET_EXEC
        e_machine,
        1,
        base_vaddr + 0x0600,
        phoff,
        shoff,
        0x05000400,
        52,
        32,
        len(phdrs),
        40,
        shnum,
        shstrndx,
    )
    img[0:52] = ehdr
    return bytes(img)


def build_newc_cpio(entries):
    """Build a Linux newc (070701) CPIO archive from [(path, mode, bytes), ...]."""
    out = bytearray()
    ino = 1
    for path, mode, data in entries:
        name_b = path.encode("utf-8") + b"\x00"
        hdr = (
            f"070701"
            f"{ino:08x}{mode:08x}{0:08x}{0:08x}{1:08x}{0:08x}"
            f"{len(data):08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(name_b):08x}{0:08x}"
        ).encode("ascii")
        out += hdr + name_b
        while len(out) % 4:
            out += b"\x00"
        out += data
        while len(out) % 4:
            out += b"\x00"
        ino += 1
    tname = b"TRAILER!!!\x00"
    thdr = (
        f"070701"
        f"{0:08x}{0:08x}{0:08x}{0:08x}{1:08x}{0:08x}"
        f"{0:08x}{0:08x}{0:08x}{0:08x}{0:08x}{len(tname):08x}{0:08x}"
    ).encode("ascii")
    out += thdr + tname
    while len(out) % 4:
        out += b"\x00"
    return bytes(out)


def build_tar_bytes(entries, symlinks=None):
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:") as tf:
        for path, data in entries:
            ti = tarfile.TarInfo(name=path)
            ti.size = len(data)
            ti.mode = 0o755
            tf.addfile(ti, io.BytesIO(data))
        for path, target in (symlinks or []):
            ti = tarfile.TarInfo(name=path)
            ti.type = tarfile.SYMTYPE
            ti.linkname = target
            ti.mode = 0o777
            tf.addfile(ti)
    return buf.getvalue()


def build_zimage(size=8192):
    b = bytearray(size)
    b[0x24:0x28] = struct.pack("<I", 0x016F2818)
    return bytes(b)


def build_raw_zstd_frame(payload):
    """Build a valid RFC 8878 single-segment Raw_Block Zstd frame (payload <= 65535 B)."""
    assert len(payload) <= 65535
    hdr = b"\x28\xb5\x2f\xfd" + bytes([0xA0]) + struct.pack("<I", len(payload))
    bh = (len(payload) << 3) | (0 << 1) | 1  # Raw_Block (0), Last_Block (1)
    bh_bytes = bytes([bh & 0xFF, (bh >> 8) & 0xFF, (bh >> 16) & 0xFF])
    return hdr + bh_bytes + payload


def encode_lz4_legacy_literal_block(payload):
    """Minimal spec-valid Linux LZ4 legacy frame (`02 21 4c 18`) with pure literal block(s)."""
    out = bytearray(b"\x02\x21\x4c\x18")
    off = 0
    while off < len(payload):
        chunk = payload[off : off + 65536]
        off += len(chunk)
        blk = bytearray()
        n = len(chunk)
        if n < 15:
            blk.append(n << 4)
        else:
            blk.append(15 << 4)
            rem = n - 15
            while rem >= 255:
                blk.append(255)
                rem -= 255
            blk.append(rem)
        blk.extend(chunk)
        out.extend(struct.pack("<I", len(blk)))
        out.extend(blk)
    return bytes(out)


def build_synthetic_mzd1(ver_maj=2, ver_min=0, ver_pat=0, abi_ver=2, payload=b"STAGE1_TEST_PAYLOAD"):
    total = ((0x200 + max(64, len(payload)) + 3) // 4) * 4
    img = bytearray(total)
    struct.pack_into("<III", img, 0x24, 0x016F2818, 0, total)
    img[0x200 : 0x200 + len(payload)] = payload
    payload_crc = zlib.crc32(bytes(img[0x80:])) & 0xFFFFFFFF
    hdr = bytearray(64)
    hdr[0:4] = b"MZD1"
    struct.pack_into("<HHHHHHIII", hdr, 4, abi_ver, 64, ver_maj, ver_min, ver_pat, 1, 0x3F, total, payload_crc)
    hdr_crc = zlib.crc32(bytes(hdr[:60])) & 0xFFFFFFFF
    struct.pack_into("<I", hdr, 60, hdr_crc)
    img[0x40:0x80] = hdr
    return bytes(img)


GOOD_STATIC_ELF = build_arm32_elf(trailing_payload=b"mzd-static-ok\x00")
GOOD_CPRXD_ELF = build_arm32_elf(
    pt_interp=True,
    dt_needed=("libdbus-1.so.3", "libc.so.6"),
    trailing_payload=b"\x00" + EIR_UUID + b"\x00" + STAGE_MARKER + b"\x00",
)


def write_stick(
    dst,
    *,
    dtb_bootargs="console=ttymxc1,115200 rootwait",
    toml_cmdline="greenlight.direct_ibc=1",
    cprxd_tar=GOOD_CPRXD_ELF,
    cprxd_ir=GOOD_CPRXD_ELF,
    cprxd_hook_tar=None,
    cprxd_hook_ir=None,
    carrier_elf=GOOD_STATIC_ELF,
    option_a2_elf=GOOD_STATIC_ELF,
    include_bootstrap=True,
    zimage_size=8192,
    ir_use_zstd_concat=False,
    omit_rootfs_tar=False,
    omit_cprxd=False,
    extra_tar_entries=None,
    extra_tar_symlinks=None,
    extra_ir_entries=None,
):
    os.makedirs(os.path.join(dst, "boot"), exist_ok=True)
    zimg = build_zimage(zimage_size)
    dtb = build_fdt(dtb_bootargs)

    base_cpio = build_newc_cpio([("init", 0o100755, b"#!/bin/sh\nexec /bin/mzdd\n")])
    overlay_entries = []
    if omit_cprxd:
        overlay_entries.append(("usr/bin/demo", 0o100755, b"#!/bin/sh\n"))
    else:
        overlay_entries.append(("usr/bin/cprxd", 0o100755, cprxd_ir))
    if cprxd_hook_ir is not None:
        overlay_entries.append(("etc/mzd/services.d/cprxd.sh", 0o100755, cprxd_hook_ir))
    if extra_ir_entries:
        overlay_entries.extend(extra_ir_entries)
    overlay_cpio = build_newc_cpio(overlay_entries)

    if ir_use_zstd_concat:
        zbin = shutil.which("zstd")
        assert zbin is not None
        zbase = subprocess.run([zbin, "-q", "-c"], input=base_cpio, capture_output=True, check=True).stdout
        pad = (4 - (len(zbase) % 4)) % 4
        guest_ir = zbase + (b"\x00" * pad) + overlay_cpio
        guest_ir_rel = "boot/guest-initramfs.cpio.zst"
    else:
        guest_ir = gzip.compress(base_cpio) + overlay_cpio
        guest_ir_rel = "boot/guest-initramfs.cpio.gz"

    files = {
        "boot/zImage": zimg,
        "boot/imx6q-mazda-cmu.dtb": dtb,
        guest_ir_rel: guest_ir,
    }
    if not omit_rootfs_tar:
        tar_entries = [("etc/os-release", b"NAME=Greenlight\n")]
        if not omit_cprxd:
            tar_entries.append(("usr/bin/cprxd", cprxd_tar))
        if cprxd_hook_tar is not None:
            tar_entries.append(("etc/mzd/services.d/cprxd.sh", cprxd_hook_tar))
        if extra_tar_entries:
            tar_entries.extend(extra_tar_entries)
        files["rootfs.tar"] = build_tar_bytes(tar_entries, symlinks=extra_tar_symlinks)

    if carrier_elf is not None:
        files["mzd-carrier"] = carrier_elf
    if option_a2_elf is not None:
        files["option-a2-ffx00"] = option_a2_elf

    for rel, blob in files.items():
        full = os.path.join(dst, rel)
        os.makedirs(os.path.dirname(full), exist_ok=True)
        with open(full, "wb") as fh:
            fh.write(blob)

    toml_lines = [
        "schema = 1",
        'name = "Greenlight"',
        'version = "0.5.0"',
        'mzd_boot_version = "0.5.0"',
        'board = "mazda-gen1-imx6q"',
        'kernel = "boot/zImage"',
        'dtb = "boot/imx6q-mazda-cmu.dtb"',
        f'initramfs = "{guest_ir_rel}"',
    ]
    if toml_cmdline is not None:
        toml_lines.append(f'cmdline = "{toml_cmdline}"')
    toml_lines += [
        "",
        "[sha256]",
        f'kernel = "{sha256_bytes(zimg)}"',
        f'dtb = "{sha256_bytes(dtb)}"',
        f'initramfs = "{sha256_bytes(guest_ir)}"',
        "",
        "[safety]",
        "max_unsettled_boots = 2",
        "defer_on_reverse = true",
        'escape_hatch = "hold-back"',
        "",
    ]
    toml_bytes = "\n".join(toml_lines).encode("utf-8")
    with open(os.path.join(dst, "cmu-boot.toml"), "wb") as fh:
        fh.write(toml_bytes)

    sum_items = [
        ("cmu-boot.toml", sha256_bytes(toml_bytes)),
        ("boot/zImage", sha256_bytes(zimg)),
        ("boot/imx6q-mazda-cmu.dtb", sha256_bytes(dtb)),
        (guest_ir_rel, sha256_bytes(guest_ir)),
    ]
    if not omit_rootfs_tar:
        sum_items.append(("rootfs.tar", sha256_bytes(files["rootfs.tar"])))
    if carrier_elf is not None:
        sum_items.append(("mzd-carrier", sha256_bytes(carrier_elf)))
    if option_a2_elf is not None:
        sum_items.append(("option-a2-ffx00", sha256_bytes(option_a2_elf)))
    sum_items.sort()
    with open(os.path.join(dst, "SHA256SUMS"), "wb") as fh:
        for rel, hex_d in sum_items:
            fh.write(f"{hex_d}  {rel}\n".encode("utf-8"))

    if include_bootstrap:
        bdir = os.path.join(dst, "mzd-bootstrap")
        os.makedirs(bdir, exist_ok=True)
        with open(os.path.join(bdir, "run.sh"), "wb") as fh:
            fh.write(b"#!/bin/sh\necho bootstrap\n")
        bscripts = {
            "mzd-bootstrap.sh": b"#!/bin/sh\necho cli\n",
            "mzd-bootstrap-lib.sh": b"#!/bin/sh\necho cli-lib\n",
            "mzd-bootstrap-hook.sh": b"#!/bin/sh\necho hook\n",
            "mzd-bootstrap-hook-lib.sh": b"#!/bin/sh\necho hook-lib\n",
            "mzd-oem-prompt.sh": b"#!/bin/sh\necho prompt\n",
            "mzd-oem-prompt-http.sh": b"#!/bin/sh\necho prompt-http\n",
            "mzd-oem-prompt-bundle.sh": b"#!/bin/sh\necho prompt-bundle\n",
            "mzd-oem-prompt-opera.sh": b"#!/bin/sh\necho prompt-opera\n",
            "mzd-oem-prompt-actions.sh": b"#!/bin/sh\necho prompt-actions\n",
            "mzd-oem-prompt.js": b"// oem prompt js\n",
        }
        bsum_lines = []
        for name, data in sorted(bscripts.items()):
            with open(os.path.join(bdir, name), "wb") as fh:
                fh.write(data)
            bsum_lines.append(f"{sha256_bytes(data)}  {name}\n")
        with open(os.path.join(bdir, "SHA256SUMS"), "wb") as fh:
            fh.write("".join(bsum_lines).encode("utf-8"))
        with open(os.path.join(dst, "jci-autoupdate"), "wb"):
            pass
        with open(os.path.join(dst, V74_UP_TRIGGER), "wb"):
            pass


def rewrite_toml_and_sums(stick_dir, mutate_fn):
    toml_p = os.path.join(stick_dir, "cmu-boot.toml")
    with open(toml_p, "r", encoding="utf-8") as fh:
        new_toml = mutate_fn(fh.read())
    with open(toml_p, "w", encoding="utf-8") as fh:
        fh.write(new_toml)
    new_toml_sha = sha256_bytes(new_toml.encode("utf-8"))
    sums_p = os.path.join(stick_dir, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        sum_lines = fh.read().splitlines()
    out_lines = []
    for ln in sum_lines:
        if ln.endswith("  cmu-boot.toml"):
            out_lines.append(f"{new_toml_sha}  cmu-boot.toml")
        else:
            out_lines.append(ln)
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(out_lines) + "\n")


def attach_two_stage_files(
    stick_dir,
    stage1_bytes,
    stage2_ov_bytes,
    slot_ir_bytes=None,
    omit_stage2_in_toml=False,
    omit_sums_entry=False,
):
    s1_rel = "boot/mzd-stage1.bin"
    ov_rel = "boot/stage2-overlay.cpio.gz"
    si_rel = "boot/slot-initramfs.cpio.gz"
    os.makedirs(os.path.join(stick_dir, "boot"), exist_ok=True)
    with open(os.path.join(stick_dir, s1_rel), "wb") as fh:
        fh.write(stage1_bytes)
    with open(os.path.join(stick_dir, ov_rel), "wb") as fh:
        fh.write(stage2_ov_bytes)
    s1_sha = sha256_bytes(stage1_bytes)
    ov_sha = sha256_bytes(stage2_ov_bytes)
    si_sha = None
    if slot_ir_bytes is not None:
        with open(os.path.join(stick_dir, si_rel), "wb") as fh:
            fh.write(slot_ir_bytes)
        si_sha = sha256_bytes(slot_ir_bytes)

    extra_root = f'stage1_bin = "{s1_rel}"\n'
    extra_sha = f'stage1_bin = "{s1_sha}"\n'
    if not omit_stage2_in_toml:
        extra_root += f'stage2_overlay = "{ov_rel}"\n'
        extra_sha += f'stage2_overlay = "{ov_sha}"\n'
    if si_sha is not None:
        extra_root += f'slot_initramfs = "{si_rel}"\n'
        extra_sha += f'slot_initramfs = "{si_sha}"\n'
    rf_p = os.path.join(stick_dir, "rootfs.tar")
    if os.path.isfile(rf_p):
        with open(rf_p, "rb") as fh:
            extra_sha += f'rootfs_tar = "{sha256_bytes(fh.read())}"\n'

    toml_p = os.path.join(stick_dir, "cmu-boot.toml")
    with open(toml_p, "r", encoding="utf-8") as fh:
        txt = fh.read()
    txt = txt.replace("\n[sha256]\n", f"\n{extra_root}\n[sha256]\n", 1)
    txt = txt.replace("\n[safety]\n", f"\n{extra_sha}\n[safety]\n", 1)
    new_toml = txt.encode("utf-8")
    with open(toml_p, "wb") as fh:
        fh.write(new_toml)

    sums_p = os.path.join(stick_dir, "SHA256SUMS")
    with open(sums_p, "r", encoding="utf-8") as fh:
        lines = [ln for ln in fh.read().splitlines() if not ln.endswith("  cmu-boot.toml")]
    lines.append(f"{sha256_bytes(new_toml)}  cmu-boot.toml")
    if not omit_sums_entry:
        lines.append(f"{s1_sha}  {s1_rel}")
    if not omit_stage2_in_toml:
        lines.append(f"{ov_sha}  {ov_rel}")
    if si_sha is not None:
        lines.append(f"{si_sha}  {si_rel}")
    with open(sums_p, "w", encoding="utf-8") as fh:
        fh.write("\n".join(sorted(lines)) + "\n")
