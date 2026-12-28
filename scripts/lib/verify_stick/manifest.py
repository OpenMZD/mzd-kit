# SPDX-License-Identifier: GPL-3.0-or-later
"""Manifest (`cmu-boot.toml`), `SHA256SUMS`, bench-flag, and FDT `/chosen/bootargs` parsers."""

import os
import re
import struct

from verify_stick.report import (
    FORBIDDEN_BENCH_EXACT,
    FORBIDDEN_BENCH_PREFIXES,
    HEX64_RE,
    MAX_SUMS_BYTES,
    PAYLOAD_KEYS,
    validate_rel_path,
)


def strip_toml_comment(line):
    in_dq = False
    in_sq = False
    escaped = False
    for idx, ch in enumerate(line):
        if escaped:
            escaped = False
            continue
        if in_dq:
            if ch == "\\":
                escaped = True
            elif ch == '"':
                in_dq = False
        elif in_sq:
            if ch == "'":
                in_sq = False
        else:
            if ch == '"':
                in_dq = True
            elif ch == "'":
                in_sq = True
            elif ch == "#":
                return line[:idx]
    return line


def parse_toml_string(val, line_no, key):
    t = val.strip()
    if len(t) >= 2 and t[0] == "'" and t[-1] == "'":
        inner = t[1:-1]
        if "'" in inner:
            raise ValueError(f"line {line_no}: invalid literal string for `{key}`")
        return inner
    if len(t) < 2 or t[0] != '"' or t[-1] != '"':
        raise ValueError(f"line {line_no}: expected quoted string for `{key}`")
    inner = t[1:-1]
    out = []
    i = 0
    n = len(inner)
    while i < n:
        ch = inner[i]
        if ch == "\\":
            i += 1
            if i >= n:
                raise ValueError(f"line {line_no}: trailing escape in `{key}`")
            esc = inner[i]
            esc_map = {
                "n": "\n",
                "r": "\r",
                "t": "\t",
                '"': '"',
                "\\": "\\",
            }
            if esc not in esc_map:
                raise ValueError(f"line {line_no}: unsupported escape \\{esc} in `{key}`")
            out.append(esc_map[esc])
        elif ch == '"':
            raise ValueError(f"line {line_no}: unescaped quote in `{key}`")
        else:
            out.append(ch)
        i += 1
    return "".join(out)


def parse_cmu_boot_toml(text):
    section = "root"
    seen_sections = set()
    seen_keys = set()
    root_kv = {}
    sha_kv = {}
    safety_kv = {}

    allowed_root = frozenset((
        "schema",
        "id",
        "name",
        "version",
        "mzd_boot_version",
        "board",
        "kexec_mode",
        "kexec_module",
        "kernel",
        "dtb",
        "initramfs",
        "stage1_bin",
        "stage2_overlay",
        "slot_initramfs",
        "cmdline",
    ))
    allowed_sha = frozenset((
        "kexec_module",
        "kernel",
        "dtb",
        "initramfs",
        "stage1_bin",
        "stage2_overlay",
        "slot_initramfs",
        "rootfs_tar",
        "rootfs_tar_sha256",
    ))
    allowed_safety = frozenset((
        "max_unsettled_boots",
        "defer_on_reverse",
        "escape_hatch",
    ))

    for line_no, raw_line in enumerate(text.splitlines(), 1):
        line = strip_toml_comment(raw_line).strip()
        if not line:
            continue
        if line.startswith("[") and line.endswith("]"):
            sec = line[1:-1].strip()
            if sec not in ("sha256", "safety"):
                raise ValueError(f"line {line_no}: unknown section [{sec}]")
            if sec in seen_sections:
                raise ValueError(f"line {line_no}: duplicate section [{sec}]")
            seen_sections.add(sec)
            section = sec
            continue
        if "=" not in line:
            raise ValueError(f"line {line_no}: expected `key = value`")
        key_raw, val_raw = line.split("=", 1)
        key = key_raw.strip()
        val = val_raw.strip()
        if (section, key) in seen_keys:
            raise ValueError(f"line {line_no}: duplicate key `{key}` in [{section}]")
        seen_keys.add((section, key))

        if section == "root":
            if key not in allowed_root:
                raise ValueError(f"line {line_no}: unknown top-level key `{key}`")
            if key == "schema":
                try:
                    n = int(val, 10)
                except ValueError:
                    raise ValueError(f"line {line_no}: invalid integer for schema")
                if n != 1:
                    raise ValueError(f"line {line_no}: unsupported schema {n} (expected 1)")
                root_kv[key] = n
            else:
                s = parse_toml_string(val, line_no, key)
                if key == "id":
                    trimmed_id = s.strip()
                    if trimmed_id and not re.fullmatch(r"[a-z0-9][a-z0-9_-]{0,47}", trimmed_id):
                        raise ValueError(
                            f"line {line_no}: invalid id {s!r} (must match [a-z0-9][a-z0-9_-]{{0,47}})"
                        )
                    s = trimmed_id
                if key == "kexec_mode" and s not in ("staged", "direct"):
                    raise ValueError(f"line {line_no}: unsupported kexec_mode {s!r}")
                if key in PAYLOAD_KEYS:
                    perr = validate_rel_path(s)
                    if perr is not None:
                        raise ValueError(f"line {line_no}: invalid path for `{key}`: {perr}")
                if key == "cmdline" and len(s.encode("utf-8")) > 512:
                    raise ValueError(f"line {line_no}: cmdline exceeds 512 bytes")
                root_kv[key] = s
        elif section == "sha256":
            if key not in allowed_sha:
                raise ValueError(f"line {line_no}: unknown [sha256] key `{key}`")
            s = parse_toml_string(val, line_no, key)
            if not HEX64_RE.match(s):
                raise ValueError(f"line {line_no}: invalid SHA-256 hex for sha256.{key}")
            norm_key = "rootfs_tar" if key in ("rootfs_tar", "rootfs_tar_sha256") else key
            if norm_key in sha_kv:
                raise ValueError(
                    f"line {line_no}: duplicate [sha256] rootfs_tar / rootfs_tar_sha256 key"
                )
            sha_kv[norm_key] = s.lower()
        elif section == "safety":
            if key not in allowed_safety:
                raise ValueError(f"line {line_no}: unknown [safety] key `{key}`")
            if key == "max_unsettled_boots":
                try:
                    n = int(val, 10)
                except ValueError:
                    raise ValueError(f"line {line_no}: invalid integer for max_unsettled_boots")
                if n < 1 or n > 64:
                    raise ValueError(f"line {line_no}: max_unsettled_boots out of range 1..64")
                safety_kv[key] = n
            elif key == "defer_on_reverse":
                if val == "true":
                    safety_kv[key] = True
                elif val == "false":
                    safety_kv[key] = False
                else:
                    raise ValueError(f"line {line_no}: defer_on_reverse must be true/false")
            elif key == "escape_hatch":
                s = parse_toml_string(val, line_no, key)
                if s not in ("hold-back", "none"):
                    raise ValueError(f"line {line_no}: unsupported escape_hatch {s!r}")
                safety_kv[key] = s

    if root_kv.get("schema") != 1:
        raise ValueError("missing required `schema = 1`")
    for req in ("name", "board", "kernel", "dtb"):
        if not root_kv.get(req) or not str(root_kv.get(req)).strip():
            raise ValueError(f"missing required non-empty top-level key `{req}`")

    # Enforce 1:1 pairing between declared payload keys and [sha256] keys.
    for pk in PAYLOAD_KEYS:
        has_path = pk in root_kv
        has_sha = pk in sha_kv
        if has_path and not has_sha:
            raise ValueError(f"declared payload `{pk}` missing [sha256].{pk} digest")
        if has_sha and not has_path:
            raise ValueError(f"orphan [sha256].{pk} digest with no top-level `{pk}` path")
    if ("stage1_bin" in root_kv) != ("stage2_overlay" in root_kv):
        raise ValueError(
            "cmu-boot.toml must declare `stage1_bin` and `stage2_overlay` together"
        )

    return root_kv, sha_kv, safety_kv


def parse_sha256sums_file(path, label):
    st = os.lstat(path)
    if st.st_size == 0 or st.st_size > MAX_SUMS_BYTES:
        raise ValueError(f"{label} invalid size ({st.st_size} bytes)")
    with open(path, "rb") as fh:
        raw = fh.read()
    try:
        text = raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise ValueError(f"{label} is not valid UTF-8: {exc}")

    entries = {}
    for line_no, raw_line in enumerate(text.splitlines(), 1):
        line = raw_line.strip()
        if not line or line.startswith("#"):
            continue
        m = re.match(r"^([0-9a-fA-F]{64})[ \t]+(\*?)(.+)$", line)
        if not m:
            raise ValueError(f"{label}:{line_no}: malformed SHA256SUMS entry")
        digest = m.group(1).lower()
        rel = m.group(3)
        if rel.startswith("./"):
            rel = rel[2:]
        perr = validate_rel_path(rel)
        if perr is not None:
            raise ValueError(f"{label}:{line_no}: invalid path `{rel}` ({perr})")
        if rel in entries:
            raise ValueError(f"{label}:{line_no}: duplicate entry `{rel}`")
        entries[rel] = digest
    if not entries:
        raise ValueError(f"{label} contains zero entries")
    return entries


def find_forbidden_bench_tokens_in_text(cmdline):
    hits = []
    for tok in cmdline.split():
        if tok in FORBIDDEN_BENCH_EXACT or any(tok.startswith(p) for p in FORBIDDEN_BENCH_PREFIXES):
            if tok not in hits:
                hits.append(tok)
    return hits


def parse_fdt_chosen_bootargs(data):
    """Parse FDT v16/v17 blob and extract /chosen/bootargs (fail closed on malformed FDT)."""
    if len(data) < 40:
        raise ValueError(f"DTB truncated ({len(data)} bytes < 40)")
    (
        magic,
        totalsize,
        off_dt_struct,
        off_dt_strings,
        _off_mem_rsvmap,
        version,
        last_comp_version,
        _boot_cpuid_phys,
        size_dt_strings,
        size_dt_struct,
    ) = struct.unpack_from(">10I", data, 0)
    if magic != 0xD00DFEED:
        raise ValueError(f"invalid DTB magic 0x{magic:08x} (expected 0xd00dfeed)")
    if totalsize > len(data) or totalsize < 40:
        raise ValueError(f"invalid DTB totalsize {totalsize} (file len {len(data)})")
    if version < 16 or last_comp_version > 17:
        raise ValueError(f"unsupported FDT version {version} (last_comp {last_comp_version})")
    if off_dt_struct + size_dt_struct > totalsize or off_dt_strings + size_dt_strings > totalsize:
        raise ValueError("DTB struct/strings blocks exceed totalsize")

    struct_end = off_dt_struct + size_dt_struct
    strings_end = off_dt_strings + size_dt_strings
    off = off_dt_struct
    stack = []
    bootargs = None
    saw_end = False

    while off + 4 <= struct_end:
        token = struct.unpack_from(">I", data, off)[0]
        off += 4
        if token == 1:  # FDT_BEGIN_NODE
            nul = data.find(b"\x00", off, struct_end)
            if nul == -1:
                raise ValueError("unterminated FDT_BEGIN_NODE name")
            node_name = data[off:nul].decode("latin-1")
            off = ((nul + 1) + 3) & ~3
            stack.append(node_name)
        elif token == 2:  # FDT_END_NODE
            if not stack:
                raise ValueError("unbalanced FDT_END_NODE")
            stack.pop()
        elif token == 3:  # FDT_PROP
            if off + 8 > struct_end:
                raise ValueError("truncated FDT_PROP header")
            prop_len, nameoff = struct.unpack_from(">II", data, off)
            off += 8
            if off + prop_len > struct_end:
                raise ValueError("truncated FDT_PROP payload")
            prop_val = data[off : off + prop_len]
            off = ((off + prop_len) + 3) & ~3
            if off_dt_strings + nameoff >= strings_end:
                raise ValueError("FDT_PROP nameoff out of bounds")
            snul = data.find(b"\x00", off_dt_strings + nameoff, strings_end)
            if snul == -1:
                raise ValueError("unterminated FDT property name")
            prop_name = data[off_dt_strings + nameoff : snul].decode("latin-1")
            if stack == ["", "chosen"] and prop_name == "bootargs":
                raw_s = prop_val.split(b"\x00", 1)[0]
                bootargs = raw_s.decode("utf-8", errors="replace")
        elif token == 4:  # FDT_NOP
            continue
        elif token == 9:  # FDT_END
            saw_end = True
            break
        else:
            raise ValueError(f"unknown FDT token 0x{token:08x} at offset {off - 4}")

    if not saw_end:
        raise ValueError("missing FDT_END token")
    return bootargs
