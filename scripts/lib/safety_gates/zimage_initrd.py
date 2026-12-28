# SPDX-License-Identifier: GPL-3.0-or-later
"""Gate [16/20] helper: zImage single-stage compression & Split-TOOB initrd validator."""

from __future__ import annotations

import lzma
import os
import struct
import subprocess
import sys
import zlib

LZ4_LEGACY_MAGIC = b"\x02\x21\x4c\x18"
GZIP_MAGIC = b"\x1f\x8b\x08"
XZ_MAGIC = b"\xfd7zXZ\x00"
ZSTD_MAGIC = b"\x28\xb5\x2f\xfd"
MAX_LZ4_LEGACY_BLOCK = 9 * 1024 * 1024
HEX_BYTES = frozenset(b"0123456789abcdefABCDEF")
SPLIT_TOOB_SAFE_IBC_CAP = 36472 * 512


def lz4_decompress_block(src: bytes, max_out: int | None = None) -> bytes:
    out = bytearray()
    i = 0
    n = len(src)
    while i < n:
        token = src[i]
        i += 1
        lit_len = token >> 4
        if lit_len == 15:
            while True:
                if i >= n:
                    raise ValueError("truncated")
                b = src[i]
                i += 1
                lit_len += b
                if b != 255:
                    break
        if i + lit_len > n:
            raise ValueError("truncated")
        out.extend(src[i : i + lit_len])
        i += lit_len
        if max_out is not None and len(out) >= max_out:
            return bytes(out[:max_out])
        if i == n:
            break
        if i + 2 > n:
            raise ValueError("truncated")
        offset = src[i] | (src[i + 1] << 8)
        i += 2
        if offset == 0 or offset > len(out):
            raise ValueError("offset")
        match_len = (token & 0x0F) + 4
        if (token & 0x0F) == 15:
            while True:
                if i >= n:
                    raise ValueError("truncated")
                b = src[i]
                i += 1
                match_len += b
                if b != 255:
                    break
        start = len(out) - offset
        if offset >= match_len:
            out.extend(out[start : start + match_len])
        else:
            pat = bytes(out[start:])
            reps, rem = divmod(match_len, len(pat))
            out.extend(pat * reps)
            if rem:
                out.extend(pat[:rem])
        if max_out is not None and len(out) >= max_out:
            return bytes(out[:max_out])
    return bytes(out)


def decompress_lz4_legacy(blob: bytes, pos: int, max_out: int | None = None) -> tuple[bytes, int] | None:
    if blob[pos : pos + 4] != LZ4_LEGACY_MAGIC:
        return None
    cur = pos + 4
    n = len(blob)
    out = bytearray()
    blocks = 0
    while cur + 4 <= n:
        if blocks > 0 and blob[cur : cur + 4] == LZ4_LEGACY_MAGIC:
            cur += 4
            continue
        blk_len = struct.unpack_from("<I", blob, cur)[0]
        if blk_len == 0 or blk_len > MAX_LZ4_LEGACY_BLOCK or cur + 4 + blk_len > n:
            break
        try:
            rem = None if max_out is None else max(0, max_out - len(out))
            dec = lz4_decompress_block(blob[cur + 4 : cur + 4 + blk_len], max_out=rem)
        except ValueError:
            break
        out.extend(dec)
        cur += 4 + blk_len
        blocks += 1
        if max_out is not None and len(out) >= max_out:
            return (bytes(out[:max_out]), cur)
    return None if blocks == 0 else (bytes(out), cur)


def audit_zimage(zimage_path: str) -> tuple[int, str]:
    with open(zimage_path, "rb") as fh:
        data = fh.read()
    cands: list[tuple[str, int, int, bytes]] = []

    def consider(kind: str, pos: int, end_pos: int, out: bytes | None) -> None:
        if out is not None and len(out) >= 64 and end_pos > pos:
            cands.append((kind, pos, end_pos, out))

    for magic, kind in (
        (LZ4_LEGACY_MAGIC, "lz4"),
        (GZIP_MAGIC, "gzip"),
        (XZ_MAGIC, "xz"),
        (ZSTD_MAGIC, "zstd"),
    ):
        idx = 0
        while True:
            pos = data.find(magic, idx)
            if pos < 0:
                break
            try:
                if kind == "lz4":
                    res = decompress_lz4_legacy(data, pos)
                    if res:
                        consider(kind, pos, res[1], res[0])
                elif kind == "gzip":
                    dec = zlib.decompressobj(16 + zlib.MAX_WBITS)
                    out = dec.decompress(data[pos:])
                    consider(kind, pos, len(data) - len(dec.unused_data), out)
                elif kind == "xz":
                    dec = lzma.LZMADecompressor()
                    out = dec.decompress(data[pos:])
                    consider(kind, pos, len(data) - len(dec.unused_data), out)
                elif kind == "zstd":
                    proc = subprocess.run(["zstd", "-dc"], input=data[pos:], capture_output=True, timeout=5)
                    consider(kind, pos, len(data), proc.stdout)
            except Exception:
                pass
            idx = pos + 1

    top = [c for c in cands if not any(o[1] < c[1] < o[2] for o in cands)]
    if not top:
        return 1, "ERR:no_recognized_compressed_piggy_payload"
    kind, off, _end, image = max(top, key=lambda c: len(c[3]))

    for magic, nkind in (
        (LZ4_LEGACY_MAGIC, "lz4"),
        (GZIP_MAGIC, "gzip"),
        (XZ_MAGIC, "xz"),
        (ZSTD_MAGIC, "zstd"),
    ):
        idx = 0
        while True:
            pos = image.find(magic, idx)
            if pos < 0:
                break
            head = b""
            try:
                if nkind == "lz4":
                    res = decompress_lz4_legacy(image, pos, max_out=64)
                    head = res[0] if res else b""
                elif nkind == "gzip":
                    head = zlib.decompressobj(16 + zlib.MAX_WBITS).decompress(image[pos : pos + 262144], 64)
                elif nkind == "xz":
                    head = lzma.LZMADecompressor().decompress(image[pos : pos + 262144], max_length=64)
                elif nkind == "zstd":
                    head = subprocess.run(
                        ["zstd", "-dc"], input=image[pos : pos + 262144], capture_output=True, timeout=2
                    ).stdout
            except Exception:
                pass
            if head.startswith(b"070701") or head.startswith(b"070702"):
                return 2, f"DOUBLE_COMPRESSED:piggy={kind}@{off},nested_initramfs={nkind}@{pos}"
            idx = pos + 1

    has_raw_cpio = (b"070701" in image) or (b"070702" in image)
    return 0, f"OK:piggy={kind}@{off},image_bytes={len(image)},raw_cpio={has_raw_cpio}"


def is_cpio(buf: bytes, off: int = 0) -> bool:
    return (
        off + 110 <= len(buf)
        and buf[off : off + 6] in (b"070701", b"070702")
        and all(b in HEX_BYTES for b in buf[off + 6 : off + 110])
    )


def zstd_end(blob: bytes, start: int = 0) -> int | None:
    pos = start
    n = len(blob)
    if pos + 5 > n or blob[pos : pos + 4] != ZSTD_MAGIC:
        return None
    pos += 4
    fhd = blob[pos]
    pos += 1
    fcs = (fhd >> 6) & 3
    ss = (fhd >> 5) & 1
    ck = (fhd >> 2) & 1
    df = fhd & 3
    if not ss:
        pos += 1
    pos += (0, 1, 2, 4)[df] + ((1 if ss else 0) if fcs == 0 else (0, 2, 4, 8)[fcs])
    if pos > n:
        return None
    while True:
        if pos + 3 > n:
            return None
        bh = blob[pos] | (blob[pos + 1] << 8) | (blob[pos + 2] << 16)
        pos += 3
        btype = (bh >> 1) & 3
        if btype == 3:
            return None
        pos += 1 if btype == 1 else (bh >> 3)
        if pos > n:
            return None
        if bh & 1:
            break
    if ck:
        pos += 4
        if pos > n:
            return None
    return pos


def audit_initrd(initrd_path: str, zimg_path: str = "") -> tuple[int, str]:
    with open(initrd_path, "rb") as fh:
        data = fh.read()
    trailer = 0
    if data.startswith(ZSTD_MAGIC):
        kind = "zstd"
        ze = 0
        while ze < len(data) and data[ze : ze + 4] == ZSTD_MAGIC:
            nxt = zstd_end(data, ze)
            if nxt is None:
                return 1, f"ERR:malformed_zstd_frame_at_{ze}"
            ze = nxt
        proc = subprocess.run(["zstd", "-dc"], input=data[:ze], capture_output=True, timeout=30)
        if proc.returncode != 0 or not proc.stdout:
            return 1, "ERR:zstd_decompress_failed"
        raw = proc.stdout
        if ze < len(data):
            t = ze
            while t < len(data) and data[t] == 0:
                t += 1
            if t < len(data):
                if (t & 3) != 0 or not is_cpio(data, t):
                    return 2, f"ERR:invalid_trailer_at_{t}"
                trailer = len(data) - t
                kind = "zstd+raw_cpio"
    elif data.startswith(GZIP_MAGIC):
        kind = "gzip"
        dec = zlib.decompressobj(16 + zlib.MAX_WBITS)
        raw = dec.decompress(data)
    elif is_cpio(data, 0):
        kind = "raw"
        raw = data
    else:
        return 1, "ERR:unrecognized_initrd_magic"

    if not is_cpio(raw, 0):
        return 2, "ERR:initrd_payload_not_newc_cpio"
    extra = f",trailer_cpio_bytes={trailer}" if trailer else ""
    if zimg_path and os.path.isfile(zimg_path):
        tot = os.path.getsize(zimg_path) + len(data)
        cap = SPLIT_TOOB_SAFE_IBC_CAP
        extra += f",split_total={tot}/{cap}"
        if tot > cap:
            return 3, f"ERR:split_toob_exceeds_safe_ibc_cap({tot}>{cap})"
    return 0, f"OK:initrd={kind},comp_bytes={len(data)},raw_cpio_bytes={len(raw)}{extra}"


def main(argv: list[str]) -> int:
    if len(argv) < 2 or argv[0] not in ("zimage", "initrd") or not argv[1]:
        print("ERR:usage_zimage_initrd_requires_mode_and_path")
        return 2
    if argv[0] == "zimage":
        rc, msg = audit_zimage(argv[1])
    else:
        zimg_path = argv[2] if len(argv) > 2 else ""
        rc, msg = audit_initrd(argv[1], zimg_path)
    print(msg)
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
