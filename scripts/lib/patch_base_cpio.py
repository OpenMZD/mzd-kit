#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Byte-preserving SVR4 070701 newc CPIO surgical patcher for mzd-kit-base bundles.

Patches selected ARMv7 binaries and/or Mazda Gen-1 init scripts inside a
`mzd-kit-base-*.tar.{zst,gz,tar}` archive without rebuilding Linux or the
Debian rootfs:
  - Preserves all untouched CPIO entries byte-for-byte (`/dev/*` device nodes,
    modes, symlinks, ownership, and entry ordering).
  - Enforces mandatory anti-skew guardrail: refuses patching `bin/mzdd` unless
    a matched `usr/bin/mzdctl` is also provided in `--bins-dir`.
  - Validates ARMv7 LE ELF headers on all supplied binaries and rejects symlinks.
  - Verifies 0 duplicate CPIO entry paths before emitting output.
  - Updates `manifest.json` (`bytes` + `sha256`), regenerates deterministic
    `SHA256SUMS`, and recompresses with exact CI `zstd -19 -T1` (or `gzip -n -9`).
"""

from __future__ import annotations

import argparse
import gzip
import hashlib
import io
import json
import os
import posixpath
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import tempfile
from dataclasses import dataclass

CPIO_MAGIC_NEWC = b"070701"
CPIO_HEADER_LEN = 110
CPIO_TRAILER = "TRAILER!!!"

# Exact staging paths matching `bsp/scripts/build-base-image.sh`.
INITRAMFS_BIN_MAP: dict[str, tuple[str, int]] = {
    "mzdd": ("bin/mzdd", 0o100755),
    "mzdctl": ("usr/bin/mzdctl", 0o100755),
    "mzd-check": ("usr/bin/mzd-check", 0o100755),
    "mzd-persist": ("usr/bin/mzd-persist", 0o100755),
    "mzd-vpu": ("usr/bin/mzd-vpu", 0o100755),
    "mzd-cam": ("usr/bin/mzd-cam", 0o100755),
    "mzd-boot": ("bin/mzd-boot", 0o100755),
    "mzd-carrier": ("bin/mzd-carrier", 0o100755),
    "option-a2-ffx00": ("bin/option-a2-ffx00", 0o100755),
}

# Stage 2 overlay (`/mzd-boot` PID-1 under Stock Linux 3.0.35) carries static ARMv7 musl
# `option-a2-ffx00` at `/mzd-boot` and `mzd-carrier` at `/bin/mzd-carrier`
# (matching `bsp/scripts/build-base-image.sh::build_stage2_overlay_cpio_gz`).
STAGE2_OVERLAY_BIN_MAP: dict[str, tuple[str, int]] = {
    "option-a2-ffx00": ("mzd-boot", 0o100755),
    "mzd-carrier": ("bin/mzd-carrier", 0o100755),
}

# Matches `bsp/scripts/lib/base-image-container-pack.sh`: `/init` plus every
# `*.sh` helper script under `bsp/mazda-gen1/init/` staged into `/etc/mzd/init/`.
INIT_SH_NAME_RE = re.compile(r"^[A-Za-z0-9._-]+\.sh$")
INIT_SCRIPT_MODE = 0o100755

STATIC_MUSL_BINS = frozenset({"mzd-boot", "mzd-carrier", "option-a2-ffx00"})


@dataclass
class CpioEntry:
    ino: int
    mode: int
    uid: int
    gid: int
    nlink: int
    mtime: int
    devmajor: int
    devminor: int
    rdevmajor: int
    rdevminor: int
    check: int
    raw_name: str
    data: bytes


def sha256_bytes(data: bytes) -> str:
    return hashlib.sha256(data).hexdigest()


def align4(n: int) -> int:
    return (n + 3) & ~3


def normalize_cpio_path(name: str) -> str:
    s = name
    while s.startswith("./"):
        s = s[2:]
    s = s.lstrip("/")
    if s in ("", "."):
        return "."
    return posixpath.normpath(s)


def parse_newc_cpio(blob: bytes) -> list[CpioEntry]:
    entries: list[CpioEntry] = []
    pos = 0
    total = len(blob)
    found_trailer = False

    while pos < total:
        if pos + CPIO_HEADER_LEN > total:
            raise ValueError(f"truncated CPIO header at offset {pos}")
        magic = blob[pos : pos + 6]
        if magic != CPIO_MAGIC_NEWC:
            raise ValueError(f"unsupported CPIO magic {magic!r} at offset {pos} (expected 070701)")

        fields = [
            int(blob[pos + 6 + i * 8 : pos + 14 + i * 8].decode("ascii"), 16)
            for i in range(13)
        ]
        (
            ino,
            mode,
            uid,
            gid,
            nlink,
            mtime,
            filesize,
            devmajor,
            devminor,
            rdevmajor,
            rdevminor,
            namesize,
            check,
        ) = fields

        if namesize == 0:
            raise ValueError(f"invalid zero namesize at offset {pos}")
        name_start = pos + CPIO_HEADER_LEN
        name_end = name_start + namesize
        if name_end > total:
            raise ValueError(f"truncated CPIO name at offset {pos}")
        name_bytes = blob[name_start:name_end]
        if not name_bytes.endswith(b"\x00"):
            raise ValueError(f"non-NUL-terminated CPIO name at offset {pos}")
        raw_name = name_bytes[:-1].decode("utf-8", errors="surrogateescape")

        data_start = pos + align4(CPIO_HEADER_LEN + namesize)
        data_end = data_start + filesize
        if data_end > total:
            raise ValueError(f"truncated CPIO payload for {raw_name!r} at offset {pos}")
        data = blob[data_start:data_end]
        pos = data_start + align4(filesize)

        if raw_name == CPIO_TRAILER:
            found_trailer = True
            # Skip trailing NUL padding (e.g. 512-byte block alignment); fail if another archive starts.
            rest = blob[pos:]
            if any(b != 0 for b in rest):
                raise ValueError(
                    "multi-member concatenated CPIO archive is not supported by surgical patcher"
                )
            break

        entries.append(
            CpioEntry(
                ino=ino,
                mode=mode,
                uid=uid,
                gid=gid,
                nlink=nlink,
                mtime=mtime,
                devmajor=devmajor,
                devminor=devminor,
                rdevmajor=rdevmajor,
                rdevminor=rdevminor,
                check=check,
                raw_name=raw_name,
                data=data,
            )
        )

    if not found_trailer:
        raise ValueError("CPIO stream missing TRAILER!!! record")
    return entries


def serialize_newc_entry(entry: CpioEntry) -> bytes:
    name_bytes = entry.raw_name.encode("utf-8", errors="surrogateescape") + b"\x00"
    hdr = (
        f"070701"
        f"{entry.ino:08X}{entry.mode:08X}{entry.uid:08X}{entry.gid:08X}"
        f"{entry.nlink:08X}{entry.mtime:08X}{len(entry.data):08X}"
        f"{entry.devmajor:08X}{entry.devminor:08X}"
        f"{entry.rdevmajor:08X}{entry.rdevminor:08X}"
        f"{len(name_bytes):08X}{entry.check:08X}"
    ).encode("ascii")
    out = bytearray(hdr)
    out.extend(name_bytes)
    pad_name = align4(len(out)) - len(out)
    if pad_name:
        out.extend(b"\x00" * pad_name)
    out.extend(entry.data)
    pad_data = align4(len(entry.data)) - len(entry.data)
    if pad_data:
        out.extend(b"\x00" * pad_data)
    return bytes(out)


def build_newc_cpio(entries: list[CpioEntry]) -> bytes:
    seen: set[str] = set()
    out = bytearray()
    for e in entries:
        norm = normalize_cpio_path(e.raw_name)
        if norm in seen:
            raise ValueError(f"duplicate CPIO entry detected: {norm!r}")
        seen.add(norm)
        out.extend(serialize_newc_entry(e))

    trailer = CpioEntry(
        ino=0,
        mode=0,
        uid=0,
        gid=0,
        nlink=1,
        mtime=0,
        devmajor=0,
        devminor=0,
        rdevmajor=0,
        rdevminor=0,
        check=0,
        raw_name=CPIO_TRAILER,
        data=b"",
    )
    out.extend(serialize_newc_entry(trailer))
    rem = len(out) % 512
    if rem:
        out.extend(b"\x00" * (512 - rem))
    return bytes(out)


def patch_cpio_entries(
    entries: list[CpioEntry],
    replacements: dict[str, tuple[bytes, int]],
) -> tuple[list[CpioEntry], list[str]]:
    """Patch existing entries in-place or append missing files before TRAILER!!!"""
    by_norm: dict[str, int] = {}
    max_ino = 1
    uses_dot_slash = any(e.raw_name.startswith("./") for e in entries)

    out_entries = list(entries)
    for idx, e in enumerate(out_entries):
        norm = normalize_cpio_path(e.raw_name)
        if norm in by_norm:
            raise ValueError(f"input CPIO already contains duplicate entry {norm!r}")
        by_norm[norm] = idx
        if e.ino > max_ino:
            max_ino = e.ino

    patched: list[str] = []

    def ensure_parent_dirs(rel_path: str) -> None:
        nonlocal max_ino
        parts = rel_path.split("/")[:-1]
        cur = ""
        for part in parts:
            cur = f"{cur}/{part}" if cur else part
            if cur not in by_norm:
                max_ino += 1
                raw = f"./{cur}" if uses_dot_slash else cur
                by_norm[cur] = len(out_entries)
                out_entries.append(
                    CpioEntry(
                        ino=max_ino,
                        mode=0o040755,
                        uid=0,
                        gid=0,
                        nlink=2,
                        mtime=0,
                        devmajor=0,
                        devminor=0,
                        rdevmajor=0,
                        rdevminor=0,
                        check=0,
                        raw_name=raw,
                        data=b"",
                    )
                )

    for rel_path in sorted(replacements.keys()):
        new_data, default_mode = replacements[rel_path]
        norm = normalize_cpio_path(rel_path)
        if norm in by_norm:
            idx = by_norm[norm]
            existing = out_entries[idx]
            if not stat.S_ISREG(existing.mode):
                raise ValueError(
                    f"refusing to overwrite non-regular CPIO entry {norm!r} (mode={oct(existing.mode)})"
                )
            if existing.nlink > 1:
                raise ValueError(
                    f"refusing to overwrite multi-link CPIO entry {norm!r} (nlink={existing.nlink})"
                )
            out_entries[idx] = CpioEntry(
                ino=existing.ino,
                mode=existing.mode,
                uid=existing.uid,
                gid=existing.gid,
                nlink=existing.nlink,
                mtime=0,
                devmajor=existing.devmajor,
                devminor=existing.devminor,
                rdevmajor=existing.rdevmajor,
                rdevminor=existing.rdevminor,
                check=existing.check,
                raw_name=existing.raw_name,
                data=new_data,
            )
            patched.append(f"replaced:{norm}")
        else:
            ensure_parent_dirs(norm)
            max_ino += 1
            raw = f"./{norm}" if uses_dot_slash else norm
            by_norm[norm] = len(out_entries)
            out_entries.append(
                CpioEntry(
                    ino=max_ino,
                    mode=default_mode,
                    uid=0,
                    gid=0,
                    nlink=1,
                    mtime=0,
                    devmajor=0,
                    devminor=0,
                    rdevmajor=0,
                    rdevminor=0,
                    check=0,
                    raw_name=raw,
                    data=new_data,
                )
            )
            patched.append(f"added:{norm}")

    return out_entries, patched


def verify_arm32_elf(path: str, data: bytes, require_static: bool) -> None:
    if len(data) < 52 or data[:4] != b"\x7fELF" or data[4] != 1 or data[5] != 1:
        raise ValueError(f"{path} is not a 32-bit little-endian ELF")
    e_type, e_machine, _, _, e_phoff, _, _, _, e_phentsize, e_phnum = struct.unpack_from(
        "<HHIIIIIHHH", data, 16
    )
    if e_machine != 40 or e_type not in (2, 3):
        raise ValueError(
            f"{path} is not an ARMv7 executable/PIE ELF (e_machine={e_machine}, e_type={e_type})"
        )
    if require_static:
        for i in range(e_phnum):
            off = e_phoff + i * e_phentsize
            if off + 4 > len(data):
                raise ValueError(f"{path}: truncated program header {i}")
            p_type = struct.unpack_from("<I", data, off)[0]
            if p_type == 3:
                raise ValueError(f"{path}: static binary must not contain PT_INTERP")
            if p_type == 2 and off + 20 <= len(data):
                _, p_off, _, _, p_fsz = struct.unpack_from("<5I", data, off)
                pos = p_off
                end = min(len(data), p_off + p_fsz)
                while pos + 8 <= end:
                    d_tag, _ = struct.unpack_from("<II", data, pos)
                    pos += 8
                    if d_tag == 0:
                        break
                    if d_tag == 1:
                        raise ValueError(f"{path}: static binary must not contain DT_NEEDED")


def read_regular_no_symlink(path: str) -> bytes:
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
        raise ValueError(f"expected regular non-symlink file: {path}")
    with open(path, "rb") as fh:
        return fh.read()


def collect_replacements(
    bins_dir: str | None,
    init_dir: str | None,
) -> tuple[dict[str, tuple[bytes, int]], dict[str, tuple[bytes, int]]]:
    initramfs_repl: dict[str, tuple[bytes, int]] = {}
    stage2_repl: dict[str, tuple[bytes, int]] = {}

    if bins_dir:
        st = os.lstat(bins_dir)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise ValueError(f"--bins-dir must be a real non-symlink directory: {bins_dir}")

        found_bins: dict[str, bytes] = {}
        for name in sorted(os.listdir(bins_dir)):
            if name == "SHA256SUMS":
                continue
            full = os.path.join(bins_dir, name)
            if name not in INITRAMFS_BIN_MAP:
                raise ValueError(
                    f"unrecognized file in --bins-dir: {name!r} "
                    f"(allowed: {', '.join(sorted(INITRAMFS_BIN_MAP))})"
                )
            data = read_regular_no_symlink(full)
            verify_arm32_elf(full, data, require_static=(name in STATIC_MUSL_BINS))
            found_bins[name] = data

        # Mandatory anti-skew guardrail: never patch bin/mzdd without matched usr/bin/mzdctl.
        if "mzdd" in found_bins and "mzdctl" not in found_bins:
            raise ValueError(
                "ANTI-SKEW GUARDRAIL: refusing to patch bin/mzdd without matched usr/bin/mzdctl "
                "in --bins-dir (rebuild both via `./scripts/build-armhf-bins.sh --targets mzdd,mzdctl`)"
            )

        for name, data in found_bins.items():
            dst_path, mode = INITRAMFS_BIN_MAP[name]
            initramfs_repl[dst_path] = (data, mode)
            if name in STAGE2_OVERLAY_BIN_MAP:
                s2_path, s2_mode = STAGE2_OVERLAY_BIN_MAP[name]
                stage2_repl[s2_path] = (data, s2_mode)

    if init_dir:
        st = os.lstat(init_dir)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise ValueError(f"--init-dir must be a real non-symlink directory: {init_dir}")
        init_entry = os.path.join(init_dir, "init")
        if os.path.lexists(init_entry):
            initramfs_repl["init"] = (read_regular_no_symlink(init_entry), INIT_SCRIPT_MODE)
        for name in sorted(os.listdir(init_dir)):
            if not name.endswith(".sh"):
                continue
            if not INIT_SH_NAME_RE.fullmatch(name):
                raise ValueError(f"unsafe init script filename in --init-dir: {name!r}")
            full = os.path.join(init_dir, name)
            initramfs_repl[f"etc/mzd/init/{name}"] = (
                read_regular_no_symlink(full),
                INIT_SCRIPT_MODE,
            )

    if not initramfs_repl:
        raise ValueError("nothing to patch: supply at least one binary in --bins-dir or script in --init-dir")

    return initramfs_repl, stage2_repl


def decompress_blob(data: bytes, filename: str) -> tuple[bytes, str]:
    if filename.endswith(".zst"):
        proc = subprocess.run(["zstd", "-dc"], input=data, capture_output=True, check=False)
        if proc.returncode != 0:
            raise RuntimeError(f"zstd -dc failed for {filename}: {proc.stderr.decode(errors='replace')}")
        return proc.stdout, "zst"
    if filename.endswith(".gz"):
        return gzip.decompress(data), "gz"
    return data, "raw"


def compress_blob(data: bytes, fmt: str) -> bytes:
    if fmt == "zst":
        proc = subprocess.run(
            ["zstd", "-19", "-T1", "-q", "-c"],
            input=data,
            capture_output=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"zstd -19 -T1 failed: {proc.stderr.decode(errors='replace')}")
        return proc.stdout
    if fmt == "gz":
        buf = io.BytesIO()
        with gzip.GzipFile(filename="", mode="wb", fileobj=buf, compresslevel=9, mtime=0) as gz:
            gz.write(data)
        return buf.getvalue()
    return data


def validate_base_tar_path(name: str, is_dir: bool) -> tuple[str, str]:
    if not name or "\x00" in name or "\\" in name:
        raise ValueError(f"unsafe tar member path in base bundle: {name!r}")
    if name.startswith("/"):
        raise ValueError(f"absolute tar member path forbidden in base bundle: {name!r}")
    raw = name
    while raw.startswith("./"):
        raw = raw[2:]
    if is_dir:
        raw = raw.rstrip("/")
        if not raw or raw == ".":
            return "", ""
        segs = raw.split("/")
        if any(s in ("", ".", "..") for s in segs):
            raise ValueError(f"unsafe directory path in base bundle: {name!r}")
        return segs[0], "/".join(segs[1:])
    if raw.endswith("/"):
        raise ValueError(f"regular tar member path ends with '/': {name!r}")
    segs = raw.split("/")
    if len(segs) < 2 or any(s in ("", ".", "..") for s in segs):
        raise ValueError(f"unsafe or malformed tar member path: {name!r}")
    return segs[0], "/".join(segs[1:])


def read_base_tar(base_path: str) -> tuple[str, dict[str, bytes]]:
    raw = read_regular_no_symlink(base_path)
    tar_bytes, _ = decompress_blob(raw, base_path)

    prefix: str | None = None
    members: dict[str, bytes] = {}
    with tarfile.open(fileobj=io.BytesIO(tar_bytes), mode="r:*") as tf:
        for ti in tf.getmembers():
            if ti.isdir():
                top, _ = validate_base_tar_path(ti.name, is_dir=True)
                if top:
                    if prefix is None:
                        prefix = top
                    elif top != prefix:
                        raise ValueError(
                            f"mixed top-level directories in base bundle: {prefix!r} vs {top!r}"
                        )
                continue
            if not ti.isfile():
                raise ValueError(f"unexpected non-regular tar member in base bundle: {ti.name!r}")
            top, rel = validate_base_tar_path(ti.name, is_dir=False)
            if prefix is None:
                prefix = top
            elif top != prefix:
                raise ValueError(f"mixed top-level directories in base bundle: {prefix!r} vs {top!r}")
            if rel in members:
                raise ValueError(f"duplicate tar member in base bundle: {rel!r}")
            fh = tf.extractfile(ti)
            if fh is None:
                raise ValueError(f"unable to read tar member: {ti.name!r}")
            members[rel] = fh.read()

    if not prefix or "manifest.json" not in members:
        raise ValueError("base bundle missing manifest.json")
    if "SHA256SUMS" in members:
        for line in members["SHA256SUMS"].decode("utf-8").splitlines():
            trimmed = line.strip()
            if not trimmed or trimmed.startswith("#"):
                continue
            parts = trimmed.split(None, 1)
            if len(parts) != 2:
                raise ValueError(f"malformed SHA256SUMS line in base bundle: {line!r}")
            expected_hex = parts[0]
            rel = parts[1].lstrip("*")
            while rel.startswith("./"):
                rel = rel[2:]
            if rel not in members:
                raise ValueError(f"base bundle SHA256SUMS references missing member {rel!r}")
            actual_hex = sha256_bytes(members[rel])
            if actual_hex != expected_hex:
                raise ValueError(
                    f"input base bundle SHA256SUMS mismatch for {rel!r}: expected {expected_hex}, got {actual_hex}"
                )
    return prefix, members


def write_base_tar(out_path: str, prefix: str, members: dict[str, bytes]) -> None:
    if out_path.endswith(".tar.zst"):
        out_fmt = "zst"
    elif out_path.endswith(".tar.gz"):
        out_fmt = "gz"
    elif out_path.endswith(".tar"):
        out_fmt = "raw"
    else:
        raise ValueError(f"--out must end with .tar.zst, .tar.gz, or .tar: {out_path}")

    sums_lines = [
        f"{sha256_bytes(members[rel])}  {rel}\n"
        for rel in sorted(members.keys())
        if rel != "SHA256SUMS"
    ]
    members["SHA256SUMS"] = "".join(sums_lines).encode("utf-8")

    tar_buf = io.BytesIO()
    with tarfile.open(fileobj=tar_buf, mode="w", format=tarfile.PAX_FORMAT) as tf:
        for rel in sorted(members.keys()):
            data = members[rel]
            ti = tarfile.TarInfo(name=f"{prefix}/{rel}")
            ti.size = len(data)
            ti.mode = 0o644
            ti.mtime = 0
            ti.uid = 0
            ti.gid = 0
            ti.uname = "root"
            ti.gname = "root"
            tf.addfile(ti, io.BytesIO(data))

    final_bytes = compress_blob(tar_buf.getvalue(), out_fmt)
    parent = os.path.dirname(os.path.abspath(out_path))
    os.makedirs(parent, exist_ok=True)
    fd, tmp_path = tempfile.mkstemp(prefix=".patch-base.", dir=parent)
    try:
        with os.fdopen(fd, "wb") as fh:
            fh.write(final_bytes)
        os.chmod(tmp_path, 0o644)
        shutil.move(tmp_path, out_path)
    finally:
        if os.path.exists(tmp_path):
            os.unlink(tmp_path)


def patch_base_bundle(
    base_path: str,
    bins_dir: str | None,
    init_dir: str | None,
    out_path: str,
) -> int:
    initramfs_repl, stage2_repl = collect_replacements(bins_dir, init_dir)
    prefix, members = read_base_tar(base_path)

    manifest = json.loads(members["manifest.json"].decode("utf-8"))
    components = manifest.get("components")
    if not isinstance(components, dict) or "initramfs" not in components:
        raise ValueError("manifest.json missing components.initramfs")

    ir_meta = components["initramfs"]
    ir_rel = ir_meta["path"]
    if ir_rel not in members:
        raise ValueError(f"base bundle missing initramfs member {ir_rel!r}")

    raw_cpio, ir_fmt = decompress_blob(members[ir_rel], ir_rel)
    entries = parse_newc_cpio(raw_cpio)
    patched_entries, actions = patch_cpio_entries(entries, initramfs_repl)
    new_cpio = build_newc_cpio(patched_entries)
    new_ir_bytes = compress_blob(new_cpio, ir_fmt)

    members[ir_rel] = new_ir_bytes
    ir_meta["bytes"] = len(new_ir_bytes)
    ir_meta["sha256"] = sha256_bytes(new_ir_bytes)

    s2_actions: list[str] = []
    if stage2_repl and "stage2_overlay" in components:
        s2_meta = components["stage2_overlay"]
        s2_rel = s2_meta["path"]
        if s2_rel in members:
            s2_raw, s2_fmt = decompress_blob(members[s2_rel], s2_rel)
            s2_entries = parse_newc_cpio(s2_raw)
            existing_s2_norms = {normalize_cpio_path(e.raw_name) for e in s2_entries}
            scoped_s2 = {k: v for k, v in stage2_repl.items() if k in existing_s2_norms}
            if scoped_s2:
                patched_s2, s2_actions = patch_cpio_entries(s2_entries, scoped_s2)
                new_s2_bytes = compress_blob(build_newc_cpio(patched_s2), s2_fmt)
                members[s2_rel] = new_s2_bytes
                s2_meta["bytes"] = len(new_s2_bytes)
                s2_meta["sha256"] = sha256_bytes(new_s2_bytes)

    members["manifest.json"] = (json.dumps(manifest, indent=2, sort_keys=True) + "\n").encode(
        "utf-8"
    )
    write_base_tar(out_path, prefix, members)

    out_sha = sha256_bytes(read_regular_no_symlink(out_path))
    print(
        f"MZD_PATCH_BASE_OK: out={out_path} sha256={out_sha} "
        f"initramfs={ir_rel}({len(new_ir_bytes)}B) "
        f"entries={len(patched_entries)} patched={','.join(actions)}"
        + (f" stage2_patched={','.join(s2_actions)}" if s2_actions else "")
    )
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Surgically patch mzd-kit-base CPIO initramfs with matched ARMv7 binaries/init scripts."
    )
    parser.add_argument("--base", required=True, help="Input mzd-kit-base-*.tar.{zst,gz,tar}")
    parser.add_argument("--bins-dir", default=None, help="Directory of ARMv7 binaries to patch")
    parser.add_argument("--init-dir", default=None, help="Directory of bsp/mazda-gen1/init scripts")
    parser.add_argument("--out", required=True, help="Output mzd-kit-base-*.tar.{zst,gz,tar}")
    args = parser.parse_args()
    try:
        return patch_base_bundle(args.base, args.bins_dir, args.init_dir, args.out)
    except Exception as exc:
        print(f"ERROR: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
