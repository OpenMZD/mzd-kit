# SPDX-License-Identifier: GPL-3.0-or-later
"""Two-Stage Stage 1 (`MZD1`), Stage 2 overlay, and `slot_initramfs` contract verifiers."""

import struct
import zlib

from verify_stick.archives import (
    parse_newc_cpio_member,
    resolve_link_target,
    walk_initramfs_stream,
)
from verify_stick.elf_abi import verify_static_musl_arm_elf_bytes
from verify_stick.report import (
    LZ4_LEGACY_MAGIC,
    MAX_DECOMPRESSED_BYTES,
    MAX_SLOT_INITRAMFS_BYTES,
    MAX_STAGE2_OVERLAY_BYTES,
    MZD1_HDR_LEN,
    MZD1_HDR_OFF,
    MZD1_MAX_BYTES,
    MZD1_MIN_ABI_VER,
    MZD1_MIN_BYTES,
    MZD1_STUB_OFF,
    MZD1_ZIMAGE_MAGIC,
    SLOT_INITRAMFS_REQUIRED_FIRMWARE,
)


def verify_mzd1_stage1_file(report, path, label):
    """Exact 1:1 pure-Python verifier matching boot/crates/mzd-boot-layout/src/mzd1.rs."""
    try:
        with open(path, "rb") as fh:
            data = fh.read(MZD1_MAX_BYTES + 1)
    except OSError as exc:
        report.fail(f"{label}: unreadable MZD1 image: {exc}")
        return
    n = len(data)
    if n < MZD1_MIN_BYTES or n > MZD1_MAX_BYTES:
        report.fail(f"{label}: MZD1 size {n} B outside [{MZD1_MIN_BYTES}, {MZD1_MAX_BYTES}]")
        return
    if (n % 4) != 0:
        report.fail(f"{label}: MZD1 length {n} is not 4-byte aligned")
        return
    zmagic, zstart, zend = struct.unpack_from("<III", data, 0x24)
    if zmagic != MZD1_ZIMAGE_MAGIC:
        report.fail(f"{label}: bad ARM32 zImage magic 0x{zmagic:08x} at 0x24")
        return
    if zstart != 0 or zend != n:
        report.fail(f"{label}: ARM32 zImage bounds [{zstart}..{zend}) do not match file length {n}")
        return
    hdr = data[MZD1_HDR_OFF : MZD1_HDR_OFF + MZD1_HDR_LEN]
    if hdr[:4] != b"MZD1":
        report.fail(f"{label}: bad MZD1 magic at 0x40: {hdr[:4]!r}")
        return
    abi_ver, hdr_len, ver_maj, ver_min, ver_pat, _backend, _caps, payload_len, payload_crc = (
        struct.unpack_from("<HHHHHHIII", hdr, 4)
    )
    hdr_crc = struct.unpack_from("<I", hdr, 60)[0]
    if hdr_len != MZD1_HDR_LEN:
        report.fail(f"{label}: MZD1 bad hdr_len={hdr_len} (expected {MZD1_HDR_LEN})")
        return
    if abi_ver < MZD1_MIN_ABI_VER:
        report.fail(
            f"{label}: MZD1 abi_ver={abi_ver} < {MZD1_MIN_ABI_VER} "
            f"(Single-Slot MZB1 v2 Stage 1 required)"
        )
        return
    if payload_len != n:
        report.fail(f"{label}: MZD1 payload_len={payload_len} != image length {n}")
        return
    calc_hdr_crc = zlib.crc32(hdr[:60]) & 0xFFFFFFFF
    if calc_hdr_crc != hdr_crc:
        report.fail(f"{label}: MZD1 hdr_crc32 mismatch (expected 0x{calc_hdr_crc:08x}, got 0x{hdr_crc:08x})")
        return
    calc_payload_crc = zlib.crc32(data[MZD1_STUB_OFF:]) & 0xFFFFFFFF
    if calc_payload_crc != payload_crc:
        report.fail(
            f"{label}: MZD1 payload_crc32 mismatch "
            f"(expected 0x{calc_payload_crc:08x}, got 0x{payload_crc:08x})"
        )
        return
    report.ok(
        f"{label}: valid MZD1 Stage 1 v{ver_maj}.{ver_min}.{ver_pat} "
        f"(abi={abi_ver}, {n} B, header+payload CRC-32 verified)"
    )


def verify_stage2_overlay_file(report, path, label):
    try:
        with open(path, "rb") as fh:
            raw = fh.read(MAX_STAGE2_OVERLAY_BYTES + 1)
    except OSError as exc:
        report.fail(f"{label}: unreadable stage2_overlay: {exc}")
        return
    sz = len(raw)
    if sz < 16 or sz > MAX_STAGE2_OVERLAY_BYTES:
        report.fail(f"{label}: stage2_overlay size {sz} B outside [16, {MAX_STAGE2_OVERLAY_BYTES}]")
        return
    if raw[:2] == b"\x1f\x8b":
        try:
            decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            cpio_bytes = decomp.decompress(raw, MAX_DECOMPRESSED_BYTES + 1)
            cpio_bytes += decomp.flush()
            if not decomp.eof:
                raise ValueError("truncated gzip member")
            if len(cpio_bytes) > MAX_DECOMPRESSED_BYTES:
                raise ValueError("decompressed stage2_overlay exceeds cap")
        except (zlib.error, ValueError) as exc:
            report.fail(f"{label}: stage2_overlay gzip decompression failed: {exc}")
            return
    elif raw[:6] in (b"070701", b"070702"):
        cpio_bytes = raw
    else:
        report.fail(f"{label}: stage2_overlay must be gzip or SVR4 newc CPIO (bad magic {raw[:6]!r})")
        return

    files_map = {}
    symlinks_map = {}
    try:
        parse_newc_cpio_member(
            cpio_bytes,
            0,
            files_map,
            symlinks_map,
            label,
            extra_targets=frozenset(("mzd-boot", "bin/mzd-carrier")),
        )
    except ValueError as exc:
        report.fail(str(exc))
        return

    if "mzd-boot" in symlinks_map:
        report.fail(f"{label}:/mzd-boot must be a regular static ARMv7 musl ELF, not a symlink")
        return
    if "mzd-boot" not in files_map:
        report.fail(f"{label}: stage2_overlay missing required `/mzd-boot` PID-1 binary")
        return
    if not verify_static_musl_arm_elf_bytes(report, files_map["mzd-boot"], f"{label}:/mzd-boot"):
        return
    if "bin/mzd-carrier" in symlinks_map:
        report.fail(f"{label}:/bin/mzd-carrier must be a regular static ARMv7 musl ELF, not a symlink")
        return
    if "bin/mzd-carrier" in files_map:
        if not verify_static_musl_arm_elf_bytes(
            report, files_map["bin/mzd-carrier"], f"{label}:/bin/mzd-carrier"
        ):
            return
    report.ok(f"{label}: verified Stage 2 overlay ({sz} B <= 12 MiB, /mzd-boot static musl verified)")


def verify_slot_initramfs_file(report, path, label, zstd_cmd, allow_missing_zstd):
    try:
        with open(path, "rb") as fh:
            raw = fh.read(MAX_SLOT_INITRAMFS_BYTES + 1)
    except OSError as exc:
        report.fail(f"{label}: unreadable slot_initramfs: {exc}")
        return
    sz = len(raw)
    if sz < 16 or sz > MAX_SLOT_INITRAMFS_BYTES:
        report.fail(f"{label}: slot_initramfs size {sz} B outside [16, {MAX_SLOT_INITRAMFS_BYTES}]")
        return
    valid_magic = (
        raw[:4] == LZ4_LEGACY_MAGIC
        or raw[:4] == b"\x28\xb5\x2f\xfd"
        or raw[:2] == b"\x1f\x8b"
        or raw[:6] in (b"070701", b"070702")
    )
    if not valid_magic:
        report.fail(
            f"{label}: slot_initramfs bad archive magic {raw[:6]!r} "
            f"(expected lz4-legacy, zstd, gzip, or uncompressed newc CPIO; xz is unsupported by Stage 1)"
        )
        return

    files_map = {}
    symlinks_map = {}
    state = {"skipped_zstd_frames": 0}
    try:
        walk_initramfs_stream(
            raw,
            files_map,
            symlinks_map,
            label,
            zstd_cmd,
            state,
            0,
            extra_targets=frozenset(("init",)),
            extra_prefixes=("lib/firmware/",),
            forbid_xz=True,
        )
    except ValueError as exc:
        report.fail(str(exc))
        return

    if state["skipped_zstd_frames"] > 0:
        if allow_missing_zstd:
            report.warn(
                f"{label}: skipped {state['skipped_zstd_frames']} zstd frame(s) because `zstd` "
                f"is unavailable (--allow-missing-zstd); /lib/firmware/ blobs NOT verified"
            )
        else:
            report.fail(
                f"{label}: zstd decompressor not installed; cannot verify required early-probe "
                f"/lib/firmware/ blobs inside slot_initramfs (install `zstd` or pass --allow-missing-zstd)"
            )
        return

    if "init" in symlinks_map:
        report.fail(f"{label}:/init must not be a symlink")
        return
    if "init" not in files_map or len(files_map["init"]) == 0:
        report.fail(f"{label}: missing or empty /init inside slot_initramfs")
        return
    if files_map["init"].startswith(b"\x7fELF"):
        if not verify_static_musl_arm_elf_bytes(report, files_map["init"], f"{label}:/init"):
            return

    missing_or_bad = []
    for req in SLOT_INITRAMFS_REQUIRED_FIRMWARE:
        cur = req
        hops = 0
        seen = set()
        while cur in symlinks_map and hops < 8:
            if cur in seen:
                missing_or_bad.append(f"/{req} (symlink cycle)")
                cur = None
                break
            seen.add(cur)
            nxt = resolve_link_target(cur, symlinks_map[cur])
            if not nxt or not nxt.startswith("lib/firmware/"):
                missing_or_bad.append(
                    f"/{req} (symlink escapes /lib/firmware/: {symlinks_map[cur]!r})"
                )
                cur = None
                break
            cur = nxt
            hops += 1
        if cur is None:
            continue
        if cur in symlinks_map:
            missing_or_bad.append(f"/{req} (symlink chain > 8 hops)")
        elif cur not in files_map:
            if req in symlinks_map:
                missing_or_bad.append(f"/{req} (dangling symlink -> {symlinks_map[req]!r})")
            else:
                missing_or_bad.append(f"/{req} (missing)")
        elif len(files_map[cur]) == 0:
            missing_or_bad.append(f"/{req} (empty 0-byte firmware blob)")

    if missing_or_bad:
        report.fail(
            f"{label}: slot_initramfs missing/invalid required early-probe firmware "
            f"(wl12xx/hci-ti/coda960/cfg80211 fail -ENOENT before switch_root!): "
            + ", ".join(missing_or_bad)
        )
        return

    report.ok(
        f"{label}: verified Stage 1 slot_initramfs ({sz} B, valid archive + "
        f"{len(SLOT_INITRAMFS_REQUIRED_FIRMWARE)}/{len(SLOT_INITRAMFS_REQUIRED_FIRMWARE)} "
        f"required early-probe /lib/firmware/ blobs)"
    )
