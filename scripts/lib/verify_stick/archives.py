# SPDX-License-Identifier: GPL-3.0-or-later
"""Archive path normalization and multi-member CPIO/gzip/xz/lz4/zstd initramfs stream parser."""

import lzma
import posixpath
import shutil
import struct
import subprocess
import zlib

from verify_stick.report import (
    CPRXD_CANONICAL_PATHS,
    WL128X_FW,
    WL128X_NVS,
    CPRXD_HOOK_PATH,
    LZ4_LEGACY_MAGIC,
    MAX_ARCHIVE_MEMBER_BYTES,
    MAX_DECOMPRESSED_BYTES,
    MAX_INITRAMFS_DEPTH,
    MAX_LZ4_BLOCK_BYTES,
    MAX_MESA_PROFILE_BYTES,
    MESA_PROFILE_PATH_SET,
)


def normalize_archive_path(raw_name):
    p = raw_name.replace("\\", "/")
    while p.startswith("/"):
        p = p[1:]
    while p.startswith("./"):
        p = p[2:]
    if not p or p == ".":
        return ""
    norm = posixpath.normpath(p)
    if norm in (".", "..") or norm.startswith("../"):
        return ""
    return norm


def resolve_link_target(src_path, raw_target):
    if raw_target.startswith("/"):
        return normalize_archive_path(raw_target)
    return normalize_archive_path(posixpath.join(posixpath.dirname(src_path), raw_target))


def is_mesa_driver_path(norm):
    base = posixpath.basename(norm)
    return base == "etnaviv_dri.so" or (base.startswith("libgallium-") and base.endswith(".so"))


def find_zstd_cli():
    z = shutil.which("zstd")
    if z:
        return [z, "-dc"]
    u = shutil.which("unzstd")
    if u:
        return [u, "-c"]
    return None


def find_zstd_frame_end(data, start):
    """Return exact end offset of one RFC 8878 Zstandard frame starting at `start`."""
    n = len(data)
    if start + 5 > n:
        raise ValueError(f"truncated zstd frame header at offset {start}")
    if data[start : start + 4] != b"\x28\xb5\x2f\xfd":
        raise ValueError(f"invalid zstd magic at offset {start}")
    pos = start + 4
    fhd = data[pos]
    pos += 1
    fcs_flag = (fhd >> 6) & 0x3
    single_seg = (fhd >> 5) & 0x1
    reserved = (fhd >> 3) & 0x1
    checksum_flag = (fhd >> 2) & 0x1
    dict_id_flag = fhd & 0x3
    if reserved != 0:
        raise ValueError(f"zstd frame at offset {start} has non-zero reserved bit")
    if not single_seg:
        pos += 1  # Window_Descriptor
    pos += (0, 1, 2, 4)[dict_id_flag]  # Dictionary_ID
    if fcs_flag == 0:
        pos += 1 if single_seg else 0
    elif fcs_flag == 1:
        pos += 2
    elif fcs_flag == 2:
        pos += 4
    else:
        pos += 8
    if pos > n:
        raise ValueError(f"truncated zstd frame descriptor at offset {start}")

    while True:
        if pos + 3 > n:
            raise ValueError(f"truncated zstd block header at offset {pos}")
        bh = data[pos] | (data[pos + 1] << 8) | (data[pos + 2] << 16)
        pos += 3
        last_block = bh & 0x1
        block_type = (bh >> 1) & 0x3
        block_size = bh >> 3
        if block_type == 3:
            raise ValueError(f"invalid reserved zstd block_type=3 at offset {pos - 3}")
        elif block_type == 1:  # RLE_Block: 1-byte payload in stream
            pos += 1
        else:  # Raw_Block (0) or Compressed_Block (2)
            pos += block_size
        if pos > n:
            raise ValueError(f"truncated zstd block payload at offset {pos}")
        if last_block:
            break

    if checksum_flag:
        pos += 4
        if pos > n:
            raise ValueError(f"truncated zstd content checksum at offset {start}")
    return pos


def parse_newc_cpio_member(
    data,
    start,
    files_map,
    symlinks_map,
    label,
    extra_targets=None,
    extra_prefixes=None,
    mesa_drivers=None,
):
    """Parse one newc/crc CPIO archive starting at `start` until TRAILER!!!."""
    n = len(data)
    pos = start
    saw_trailer = False
    while pos + 110 <= n:
        magic = data[pos : pos + 6]
        if magic not in (b"070701", b"070702"):
            raise ValueError(f"{label}: expected CPIO newc magic at offset {pos}, got {magic!r}")
        hdr = data[pos : pos + 110]
        try:
            mode = int(hdr[14:22], 16)
            filesize = int(hdr[54:62], 16)
            namesize = int(hdr[94:102], 16)
        except ValueError as exc:
            raise ValueError(f"{label}: malformed CPIO hex header at offset {pos}: {exc}")
        if namesize == 0 or namesize > 4096:
            raise ValueError(f"{label}: invalid CPIO namesize {namesize} at offset {pos}")
        name_start = pos + 110
        name_end = name_start + namesize
        if name_end > n:
            raise ValueError(f"{label}: truncated CPIO filename at offset {pos}")
        raw_name = data[name_start:name_end].rstrip(b"\x00").decode("utf-8", errors="replace")
        data_start = start + (((name_end - start) + 3) & ~3)
        data_end = data_start + filesize
        if data_end > n:
            raise ValueError(f"{label}: truncated CPIO entry `{raw_name}` payload at offset {pos}")
        next_pos = start + (((data_end - start) + 3) & ~3)
        pos = next_pos

        if raw_name == "TRAILER!!!":
            saw_trailer = True
            break

        norm = normalize_archive_path(raw_name)
        if not norm:
            continue
        ftype = mode & 0o170000
        if mesa_drivers is not None and ftype in (0o100000, 0o120000) and is_mesa_driver_path(norm):
            mesa_drivers.add(norm)
        if extra_targets is not None or extra_prefixes is not None:
            wanted = (extra_targets is not None and norm in extra_targets) or (
                extra_prefixes is not None and any(norm.startswith(p) for p in extra_prefixes)
            )
        else:
            wanted = (
                norm in CPRXD_CANONICAL_PATHS
                or norm in (WL128X_NVS, WL128X_FW)
                or norm == CPRXD_HOOK_PATH
                or norm in MESA_PROFILE_PATH_SET
                or posixpath.basename(norm) == "cprxd"
            )
        if ftype == 0o100000:  # regular file
            if wanted:
                cap = MAX_MESA_PROFILE_BYTES if norm in MESA_PROFILE_PATH_SET else MAX_ARCHIVE_MEMBER_BYTES
                if filesize > cap:
                    raise ValueError(f"{label}: archive entry `{norm}` exceeds max size")
                files_map[norm] = data[data_start:data_end]
                symlinks_map.pop(norm, None)
        elif ftype == 0o120000:  # symlink
            if wanted and filesize <= 4096:
                target = data[data_start:data_end].decode("utf-8", errors="replace")
                symlinks_map[norm] = target
                files_map.pop(norm, None)

    if not saw_trailer:
        raise ValueError(f"{label}: CPIO member starting at offset {start} missing TRAILER!!!")
    return pos


def decompress_lz4_legacy(data, start, label):
    """Pure-Python Linux CONFIG_RD_LZ4 legacy frame decompressor (magic 02 21 4c 18)."""
    n = len(data)
    if start + 4 > n or data[start : start + 4] != LZ4_LEGACY_MAGIC:
        raise ValueError(f"{label}: invalid LZ4 legacy magic at offset {start}")
    pos = start + 4
    out = bytearray()
    blocks = 0
    while pos + 4 <= n:
        chunk_sz = struct.unpack_from("<I", data, pos)[0]
        if chunk_sz == 0:
            pos += 4
            break
        if chunk_sz == 0x184C2102:
            # Next concatenated LZ4 legacy member
            break
        if chunk_sz > MAX_LZ4_BLOCK_BYTES or pos + 4 + chunk_sz > n:
            raise ValueError(
                f"{label}: truncated/oversized LZ4 legacy block ({chunk_sz} B) at offset {pos}"
            )
        pos += 4
        block = data[pos : pos + chunk_sz]
        pos += chunk_sz
        blocks += 1
        bp = 0
        blen = len(block)
        block_out = bytearray()
        while bp < blen:
            tok = block[bp]
            bp += 1
            lit_len = tok >> 4
            if lit_len == 15:
                while True:
                    if bp >= blen:
                        raise ValueError(f"{label}: truncated LZ4 literal length")
                    extra = block[bp]
                    bp += 1
                    lit_len += extra
                    if extra != 255:
                        break
            if bp + lit_len > blen:
                raise ValueError(f"{label}: truncated LZ4 literal payload")
            if len(out) + len(block_out) + lit_len > MAX_DECOMPRESSED_BYTES:
                raise ValueError(f"{label}: LZ4 member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
            block_out.extend(block[bp : bp + lit_len])
            bp += lit_len
            if bp == blen:
                break
            if bp + 2 > blen:
                raise ValueError(f"{label}: truncated LZ4 match offset")
            off = block[bp] | (block[bp + 1] << 8)
            bp += 2
            if off == 0 or off > len(block_out):
                raise ValueError(f"{label}: invalid LZ4 match offset {off}")
            match_len = (tok & 0x0F) + 4
            if (tok & 0x0F) == 15:
                while True:
                    if bp >= blen:
                        raise ValueError(f"{label}: truncated LZ4 match length")
                    extra = block[bp]
                    bp += 1
                    match_len += extra
                    if extra != 255:
                        break
            if len(out) + len(block_out) + match_len > MAX_DECOMPRESSED_BYTES:
                raise ValueError(f"{label}: LZ4 member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
            # Copy byte-by-byte when overlapping (RLE), slice-copy otherwise
            if off >= match_len:
                src_pos = len(block_out) - off
                block_out.extend(block_out[src_pos : src_pos + match_len])
            else:
                for _ in range(match_len):
                    block_out.append(block_out[-off])
        out.extend(block_out)
    if blocks == 0:
        raise ValueError(f"{label}: empty LZ4 legacy stream at offset {start}")
    return bytes(out), pos


def walk_initramfs_stream(
    data,
    files_map,
    symlinks_map,
    label,
    zstd_cmd,
    state,
    depth=0,
    extra_targets=None,
    extra_prefixes=None,
    forbid_xz=False,
    mesa_drivers=None,
):
    if depth > MAX_INITRAMFS_DEPTH:
        raise ValueError(f"{label}: initramfs nesting exceeded depth {MAX_INITRAMFS_DEPTH}")
    n = len(data)
    pos = 0
    while pos < n:
        while pos < n and data[pos] == 0:
            pos += 1
        if pos >= n:
            break
        if data[pos : pos + 6] in (b"070701", b"070702"):
            pos = parse_newc_cpio_member(
                data,
                pos,
                files_map,
                symlinks_map,
                label,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 2] == b"\x1f\x8b":
            decomp = zlib.decompressobj(16 + zlib.MAX_WBITS)
            try:
                out = decomp.decompress(data[pos:], MAX_DECOMPRESSED_BYTES + 1)
                if len(out) > MAX_DECOMPRESSED_BYTES:
                    raise ValueError(f"{label}: gzip member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
                out += decomp.flush()
            except zlib.error as exc:
                raise ValueError(f"{label}: corrupt gzip member at offset {pos}: {exc}")
            if not decomp.eof:
                raise ValueError(
                    f"{label}: truncated gzip member at offset {pos} (missing EOF/trailer)"
                )
            consumed = (n - pos) - len(decomp.unused_data)
            if consumed <= 0:
                raise ValueError(f"{label}: gzip member at offset {pos} made zero progress")
            pos += consumed
            walk_initramfs_stream(
                out,
                files_map,
                symlinks_map,
                f"{label}[gzip]",
                zstd_cmd,
                state,
                depth + 1,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                forbid_xz=forbid_xz,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 6] == b"\xfd7zXZ\x00":
            if forbid_xz:
                raise ValueError(
                    f"{label}: xz segment at offset {pos} is unsupported by Stage 1"
                )
            decomp = lzma.LZMADecompressor(format=lzma.FORMAT_XZ)
            try:
                out = decomp.decompress(data[pos:], max_length=MAX_DECOMPRESSED_BYTES + 1)
                if len(out) > MAX_DECOMPRESSED_BYTES:
                    raise ValueError(f"{label}: xz member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
            except lzma.LZMAError as exc:
                raise ValueError(f"{label}: corrupt xz member at offset {pos}: {exc}")
            if not decomp.eof:
                raise ValueError(
                    f"{label}: truncated xz member at offset {pos} (missing EOF/trailer)"
                )
            consumed = (n - pos) - len(decomp.unused_data)
            if consumed <= 0:
                raise ValueError(f"{label}: xz member at offset {pos} made zero progress")
            pos += consumed
            walk_initramfs_stream(
                out,
                files_map,
                symlinks_map,
                f"{label}[xz]",
                zstd_cmd,
                state,
                depth + 1,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                forbid_xz=forbid_xz,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 4] == LZ4_LEGACY_MAGIC:
            out, pos = decompress_lz4_legacy(data, pos, label)
            walk_initramfs_stream(
                out,
                files_map,
                symlinks_map,
                f"{label}[lz4]",
                zstd_cmd,
                state,
                depth + 1,
                extra_targets=extra_targets,
                extra_prefixes=extra_prefixes,
                forbid_xz=forbid_xz,
                mesa_drivers=mesa_drivers,
            )
        elif data[pos : pos + 4] == b"\x28\xb5\x2f\xfd":
            frame_end = find_zstd_frame_end(data, pos)
            frame = data[pos:frame_end]
            pos = frame_end
            if zstd_cmd is not None:
                proc = subprocess.run(zstd_cmd, input=frame, capture_output=True)
                if proc.returncode != 0:
                    err_txt = proc.stderr.decode("utf-8", errors="replace").strip()
                    raise ValueError(f"{label}: zstd decompression failed: {err_txt}")
                if len(proc.stdout) > MAX_DECOMPRESSED_BYTES:
                    raise ValueError(f"{label}: zstd member exceeds {MAX_DECOMPRESSED_BYTES} B cap")
                walk_initramfs_stream(
                    proc.stdout,
                    files_map,
                    symlinks_map,
                    f"{label}[zstd]",
                    zstd_cmd,
                    state,
                    depth + 1,
                    extra_targets=extra_targets,
                    extra_prefixes=extra_prefixes,
                    forbid_xz=forbid_xz,
                    mesa_drivers=mesa_drivers,
                )
            else:
                state["skipped_zstd_frames"] += 1
        elif pos + 8 <= n and (struct.unpack_from("<I", data, pos)[0] & 0xFFFFFFF0) == 0x184D2A50:
            skip_len = struct.unpack_from("<I", data, pos + 4)[0]
            if pos + 8 + skip_len > n:
                raise ValueError(f"{label}: truncated zstd skippable frame at offset {pos}")
            pos += 8 + skip_len
        else:
            raise ValueError(
                f"{label}: unrecognized initramfs segment header at offset {pos}: {data[pos : pos + 8]!r}"
            )


def verify_radio_nvs(report, files_map, symlinks_map, label):
    # Minimal guests without Wi-Fi are valid. Check layout, not calibration.
    if any(p in files_map or p in symlinks_map for p in (WL128X_NVS, WL128X_FW)):
        for error in firmware_errors(files_map, symlinks_map, (WL128X_NVS,)):
            report.fail(f"{label}: {error}")


def firmware_errors(files_map, symlinks_map, required):
    missing_or_bad = []
    for req in required:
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
        elif req == WL128X_NVS and len(files_map[cur]) != 1113:
            missing_or_bad.append(
                f"/{req} resolves to /{cur} ({len(files_map[cur])} bytes, expected 1113)"
            )
    return missing_or_bad
