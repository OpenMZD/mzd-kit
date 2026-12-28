#!/usr/bin/env python3
# SPDX-License-Identifier: GPL-3.0-or-later
"""Structural LOC and Clippy suppression monotonic ratchet checker for mzd-kit.

Enforces (fail-closed):
  1. New production `.rs` files: <= 600 production LOC and <= 200 inline
     `#[cfg(test)]` LOC (with documented data-table exemptions in
     `scripts/structure-ratchet.json`).
  2. New shell scripts (`.sh` and `bsp/mazda-gen1/init/init`): <= 600 LOC.
  3. Grandfathered monoliths listed in `scripts/structure-ratchet.json`:
     strict monotonic +0 growth ceiling on prod LOC, inline test LOC, and sh LOC.
  4. Structural Clippy lint suppressions (`#[allow(...)]` / `#[expect(...)]` /
     `#[cfg_attr(..., allow|expect(...))]`):
       - Zero crate-wide inner `#![allow|expect(...)]` or blanket
         `clippy::all` / `clippy::pedantic` / `clippy::complexity` / `warnings`.
       - Monotonic +0 growth per lint globally and per file (0 allowed in any
         new/unlisted file).
"""

from __future__ import annotations

import argparse
import collections
import json
import os
import re
import sys
from dataclasses import dataclass

HARD_MAX_RS_PROD_LOC = 600
HARD_MAX_RS_INLINE_TEST_LOC = 200
HARD_MAX_SH_LOC = 600

SCAN_ROOTS = ("boot", "bsp", "mzdd", "sdk", "scripts", "xtask")
PRUNE_DIRS = frozenset({".git", "target", "dist", "build", "work", "__pycache__"})
EXCLUDED_PREFIXES = ("boot/stage1/",)

STRUCTURAL_LINTS = (
    "clippy::too_many_lines",
    "clippy::too_many_arguments",
    "clippy::cognitive_complexity",
    "clippy::struct_excessive_bools",
    "clippy::fn_params_excessive_bools",
    "clippy::large_enum_variant",
)
STRUCTURAL_LINT_SET = frozenset(STRUCTURAL_LINTS)
BLANKET_LINTS = frozenset(
    {
        "clippy::all",
        "clippy::pedantic",
        "clippy::complexity",
        "clippy::perf",
        "clippy::nursery",
        "clippy::restriction",
        "warnings",
    }
)


@dataclass(frozen=True)
class RsMetrics:
    total_loc: int
    prod_loc: int
    inline_test_loc: int


def is_external_test_rs(rel_path: str) -> bool:
    parts = rel_path.split("/")
    if "tests" in parts[:-1]:
        return True
    base = parts[-1]
    return base == "tests.rs" or base.startswith("test_")


def iter_repo_files(repo_root: str) -> tuple[list[str], list[str]]:
    rs_files: list[str] = []
    sh_files: list[str] = []

    for top in SCAN_ROOTS:
        top_dir = os.path.join(repo_root, top)
        if not os.path.isdir(top_dir) or os.path.islink(top_dir):
            continue
        for dirpath, dirnames, filenames in os.walk(top_dir):
            dirnames[:] = sorted(
                d
                for d in dirnames
                if d not in PRUNE_DIRS
                and not os.path.islink(os.path.join(dirpath, d))
            )
            rel_dir = os.path.relpath(dirpath, repo_root).replace(os.sep, "/")
            if any(f"{rel_dir}/".startswith(pfx) for pfx in EXCLUDED_PREFIXES):
                dirnames[:] = []
                continue
            for fname in sorted(filenames):
                full = os.path.join(dirpath, fname)
                if os.path.islink(full) or not os.path.isfile(full):
                    continue
                rel = f"{rel_dir}/{fname}"
                if any(rel.startswith(pfx) for pfx in EXCLUDED_PREFIXES):
                    continue
                if fname.endswith(".rs"):
                    rs_files.append(rel)
                elif fname.endswith(".sh") or rel in (
                    "bsp/mazda-gen1/init/init",
                    "bsp/mazda-gen1/init/slot-init",
                ):
                    sh_files.append(rel)

    return sorted(rs_files), sorted(sh_files)


def strip_rust_comments_and_strings(src: str) -> str:
    """Replace comments and string/char literals with spaces while preserving newlines."""
    out: list[str] = []
    n = len(src)
    i = 0
    while i < n:
        ch = src[i]
        nxt = src[i + 1] if i + 1 < n else ""

        # Line comment
        if ch == "/" and nxt == "/":
            while i < n and src[i] != "\n":
                out.append(" ")
                i += 1
            continue

        # Nested block comment
        if ch == "/" and nxt == "*":
            depth = 1
            out.append("  ")
            i += 2
            while i < n and depth > 0:
                if src[i] == "/" and i + 1 < n and src[i + 1] == "*":
                    depth += 1
                    out.append("  ")
                    i += 2
                elif src[i] == "*" and i + 1 < n and src[i + 1] == "/":
                    depth -= 1
                    out.append("  ")
                    i += 2
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue

        prev_is_ident = i > 0 and (src[i - 1].isalnum() or src[i - 1] == "_")

        # Raw string literal: r"...", r#"..."#, br#"..."#, cr#"..."#
        if ch in ("r", "b", "c") and not prev_is_ident:
            j = i
            if ch in ("b", "c") and j + 1 < n and src[j + 1] == "r":
                j += 1
            if src[j] == "r":
                k = j + 1
                hashes = 0
                while k < n and src[k] == "#":
                    hashes += 1
                    k += 1
                if k < n and src[k] == '"':
                    out.append(" " * (k - i + 1))
                    i = k + 1
                    closing = '"' + ("#" * hashes)
                    while i < n:
                        if src.startswith(closing, i):
                            out.append(" " * len(closing))
                            i += len(closing)
                            break
                        out.append("\n" if src[i] == "\n" else " ")
                        i += 1
                    continue

        # Normal string or byte/c-string literal ("...", b"...", c"...")
        if ch == '"' or (ch in ("b", "c") and not prev_is_ident and nxt == '"'):
            if ch != '"':
                out.append(" ")
                i += 1
            out.append(" ")
            i += 1
            while i < n:
                if src[i] == "\\" and i + 1 < n:
                    out.append(" ")
                    out.append("\n" if src[i + 1] == "\n" else " ")
                    i += 2
                elif src[i] == '"':
                    out.append(" ")
                    i += 1
                    break
                else:
                    out.append("\n" if src[i] == "\n" else " ")
                    i += 1
            continue

        # Char/byte-char literal ('a', '"', b'"', '\'', '\\', '\x7f', '\u{1234}') vs lifetime ('a)
        if ch == "'" or (ch == "b" and not prev_is_ident and nxt == "'"):
            start = i
            if ch == "b":
                i += 1
            if i + 3 < n and src[i + 1] == "\\":
                j = i + 3
                while j < n and src[j] not in ("'", "\n") and j - i < 16:
                    j += 1
                if j < n and src[j] == "'":
                    out.append(" " * (j - start + 1))
                    i = j + 1
                    continue
            elif i + 2 < n and src[i + 1] != "'" and src[i + 1] != "\n" and src[i + 2] == "'":
                out.append(" " * (i + 3 - start))
                i += 3
                continue
            i = start

        out.append(ch)
        i += 1

    return "".join(out)


CFG_TEST_RE = re.compile(r"#\s*\[\s*cfg\s*\(\s*(?:test|all\s*\(\s*test\b)")


def measure_rs_file(src: str) -> RsMetrics:
    total_loc = len(src.splitlines())
    if total_loc == 0:
        return RsMetrics(0, 0, 0)

    clean = strip_rust_comments_and_strings(src)
    lines = clean.splitlines()
    test_line_mask = [False] * len(lines)

    # Track character offsets -> 0-based line indices for brace matching.
    line_starts: list[int] = []
    pos = 0
    for ln in clean.splitlines(keepends=True):
        line_starts.append(pos)
        pos += len(ln)

    def offset_to_line(off: int) -> int:
        lo, hi = 0, len(line_starts) - 1
        while lo <= hi:
            mid = (lo + hi) // 2
            if line_starts[mid] <= off:
                lo = mid + 1
            else:
                hi = mid - 1
        return max(0, hi)

    n = len(clean)
    for m in CFG_TEST_RE.finditer(clean):
        attr_line = offset_to_line(m.start())
        if test_line_mask[attr_line]:
            continue

        # Advance past this attribute's closing `]` and any immediately stacked attributes `#[...]`.
        p = m.start()
        while p < n:
            while p < n and clean[p].isspace():
                p += 1
            if p < n and clean[p] == "#":
                j = p + 1
                while j < n and clean[j].isspace():
                    j += 1
                if j < n and clean[j] == "[":
                    bracket_depth = 0
                    p = j
                    while p < n:
                        if clean[p] == "[":
                            bracket_depth += 1
                        elif clean[p] == "]":
                            bracket_depth -= 1
                            if bracket_depth == 0:
                                p += 1
                                break
                        p += 1
                    continue
            break

        # Determine whether the attributed construct is a top-level/block item keyword
        # (`mod`, `fn`, `struct`, `enum`, `trait`, `impl`) which may have `where` commas
        # before `{ ... }` / `;`, versus a field/variant/expr that terminates on `,` or `}`.
        head_slice = clean[p : min(n, p + 128)]
        head_m = re.match(
            r"^(?:pub(?:\s*\([^)]*\))?\s+)?"
            r"(?:default\s+|async\s+|unsafe\s+|const\s+|extern\s+(?:\"[^\"]*\"\s+)?)?"
            r"(mod|fn|struct|enum|trait|impl)\b",
            head_slice,
        )
        is_block_item = head_m is not None

        # Find `{` (inline block item), `;` (`mod tests;`), or (for non-block-items such as
        # struct fields / enum variants) `,` / `}` at depth 0.
        brace_open = -1
        term_end_pos = -1
        paren_depth = 0
        bracket_depth = 0
        angle_depth = 0
        q = p
        while q < n:
            c = clean[q]
            prev_c = clean[q - 1] if q > p else ""
            if c == "(":
                paren_depth += 1
            elif c == ")":
                paren_depth = max(0, paren_depth - 1)
            elif c == "[":
                bracket_depth += 1
            elif c == "]":
                bracket_depth = max(0, bracket_depth - 1)
            elif c == "<" and paren_depth == 0 and bracket_depth == 0:
                angle_depth += 1
            elif c == ">" and prev_c not in ("-", "=") and paren_depth == 0 and bracket_depth == 0:
                angle_depth = max(0, angle_depth - 1)
            elif paren_depth == 0 and bracket_depth == 0 and angle_depth == 0:
                if c == "{":
                    brace_open = q
                    break
                if c == ";":
                    term_end_pos = q
                    break
                if not is_block_item:
                    if c == ",":
                        term_end_pos = q
                        break
                    if c == "}":
                        term_end_pos = max(m.start(), q - 1)
                        break
            q += 1

        if term_end_pos != -1:
            end_line = offset_to_line(term_end_pos)
            for idx in range(attr_line, min(len(test_line_mask), end_line + 1)):
                test_line_mask[idx] = True
            continue

        if brace_open == -1:
            continue

        depth = 0
        r = brace_open
        end_pos = brace_open
        while r < n:
            if clean[r] == "{":
                depth += 1
            elif clean[r] == "}":
                depth -= 1
                if depth == 0:
                    end_pos = r
                    break
            r += 1

        end_line = offset_to_line(end_pos)
        for idx in range(attr_line, min(len(test_line_mask), end_line + 1)):
            test_line_mask[idx] = True

    inline_test_loc = sum(1 for flag in test_line_mask if flag)
    prod_loc = total_loc - inline_test_loc
    return RsMetrics(total_loc=total_loc, prod_loc=prod_loc, inline_test_loc=inline_test_loc)


LINT_TOKEN_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_]*(?:::[A-Za-z_][A-Za-z0-9_]*)*")


def parse_attr_lint_args(attr_body: str) -> list[tuple[str, list[str]]]:
    """Extract (kind, [lint_names]) from allow(...)/expect(...), including inside cfg_attr."""
    results: list[tuple[str, list[str]]] = []
    for m in re.finditer(r"\b(allow|expect)\s*\(", attr_body):
        kind = m.group(1)
        start = m.end()
        depth = 1
        p = start
        while p < len(attr_body) and depth > 0:
            if attr_body[p] == "(":
                depth += 1
            elif attr_body[p] == ")":
                depth -= 1
                if depth == 0:
                    break
            p += 1
        inner = attr_body[start:p]
        # Strip `reason = ...` if present (string already masked to spaces).
        lints: list[str] = []
        for part in inner.split(","):
            seg = re.sub(r"\s*::\s*", "::", part.strip())
            if not seg or "=" in seg:
                continue
            tm = LINT_TOKEN_RE.search(seg)
            if tm:
                lints.append(tm.group(0))
        results.append((kind, lints))
    return results


def scan_lint_suppressions(src: str) -> tuple[list[tuple[int, str]], dict[str, int]]:
    """Return (blanket_violations[(line, desc)], per_lint_counts) for a Rust file."""
    clean = strip_rust_comments_and_strings(src)
    n = len(clean)
    blankets: list[tuple[int, str]] = []
    counts: dict[str, int] = collections.Counter()

    line_starts: list[int] = []
    pos = 0
    for ln in clean.splitlines(keepends=True):
        line_starts.append(pos)
        pos += len(ln)

    def offset_to_line(off: int) -> int:
        lo, hi = 0, len(line_starts) - 1
        while lo <= hi:
            mid = (lo + hi) // 2
            if line_starts[mid] <= off:
                lo = mid + 1
            else:
                hi = mid - 1
        return max(0, hi) + 1

    i = 0
    while i < n:
        if clean[i] == "#":
            j = i + 1
            while j < n and clean[j].isspace():
                j += 1
            is_inner = False
            if j < n and clean[j] == "!":
                is_inner = True
                j += 1
                while j < n and clean[j].isspace():
                    j += 1
            if j < n and clean[j] == "[":
                depth = 1
                k = j + 1
                while k < n and depth > 0:
                    if clean[k] == "[":
                        depth += 1
                    elif clean[k] == "]":
                        depth -= 1
                        if depth == 0:
                            break
                    k += 1
                body = clean[j + 1 : k]
                line_no = offset_to_line(i)
                for kind, lints in parse_attr_lint_args(body):
                    for lint in lints:
                        if lint in BLANKET_LINTS:
                            attr_prefix = "#!" if is_inner else "#"
                            blankets.append(
                                (line_no, f"forbidden blanket {attr_prefix}[{kind}({lint})]")
                            )
                        elif lint in STRUCTURAL_LINT_SET:
                            if is_inner:
                                blankets.append(
                                    (
                                        line_no,
                                        f"forbidden crate/module-wide #![{kind}({lint})] (use item-level #[allow(...)])",
                                    )
                                )
                            else:
                                counts[lint] += 1
                i = k + 1
                continue
        i += 1

    return blankets, dict(counts)


def collect_repo_snapshot(repo_root: str, exemptions: dict[str, str]) -> dict:
    rs_files, sh_files = iter_repo_files(repo_root)

    rs_monoliths: dict[str, dict[str, int]] = {}
    sh_monoliths: dict[str, dict[str, int]] = {}
    file_lint_counts: dict[str, dict[str, int]] = {}
    global_lint_counts: dict[str, int] = {lint: 0 for lint in STRUCTURAL_LINTS}
    blanket_violations: list[str] = []

    for rel in rs_files:
        text = open(os.path.join(repo_root, rel), "r", encoding="utf-8").read()
        blankets, lint_map = scan_lint_suppressions(text)
        for line_no, desc in blankets:
            blanket_violations.append(f"{rel}:{line_no}: {desc}")
        if lint_map:
            sorted_map = {k: lint_map[k] for k in sorted(lint_map)}
            file_lint_counts[rel] = sorted_map
            for k, v in sorted_map.items():
                global_lint_counts[k] = global_lint_counts.get(k, 0) + v

        if is_external_test_rs(rel):
            continue
        metrics = measure_rs_file(text)
        prod_exempt = rel in exemptions
        over_prod = (not prod_exempt) and metrics.prod_loc > HARD_MAX_RS_PROD_LOC
        over_test = metrics.inline_test_loc > HARD_MAX_RS_INLINE_TEST_LOC
        if over_prod or over_test:
            rs_monoliths[rel] = {
                "max_prod_loc": max(metrics.prod_loc, HARD_MAX_RS_PROD_LOC),
                "max_inline_test_loc": max(metrics.inline_test_loc, HARD_MAX_RS_INLINE_TEST_LOC),
            }

    for rel in sh_files:
        text = open(os.path.join(repo_root, rel), "r", encoding="utf-8").read()
        loc = len(text.splitlines())
        if loc > HARD_MAX_SH_LOC:
            sh_monoliths[rel] = {"max_loc": loc}

    return {
        "schema_version": 1,
        "ceilings": {
            "rs_prod_loc": HARD_MAX_RS_PROD_LOC,
            "rs_inline_test_loc": HARD_MAX_RS_INLINE_TEST_LOC,
            "sh_loc": HARD_MAX_SH_LOC,
        },
        "data_table_exemptions": dict(sorted(exemptions.items())),
        "rs_files": dict(sorted(rs_monoliths.items())),
        "sh_files": dict(sorted(sh_monoliths.items())),
        "max_lint_suppressions": {k: global_lint_counts[k] for k in STRUCTURAL_LINTS},
        "max_file_lint_suppressions": dict(sorted(file_lint_counts.items())),
        "_blanket_violations": blanket_violations,
        "_counts": {"rs_scanned": len(rs_files), "sh_scanned": len(sh_files)},
    }


def check_against_ratchet(repo_root: str, ratchet_path: str) -> int:
    if not os.path.isfile(ratchet_path) or os.path.islink(ratchet_path):
        print(f"FAIL: missing structural ratchet manifest: {ratchet_path}", file=sys.stderr)
        return 1

    ratchet = json.loads(open(ratchet_path, "r", encoding="utf-8").read())
    if ratchet.get("schema_version") != 1:
        print("FAIL: unsupported structure-ratchet.json schema_version", file=sys.stderr)
        return 1

    ceilings = ratchet.get("ceilings", {})
    if (
        ceilings.get("rs_prod_loc") != HARD_MAX_RS_PROD_LOC
        or ceilings.get("rs_inline_test_loc") != HARD_MAX_RS_INLINE_TEST_LOC
        or ceilings.get("sh_loc") != HARD_MAX_SH_LOC
    ):
        print(
            "FAIL: structure-ratchet.json ceilings drifted from hard policy "
            f"({HARD_MAX_RS_PROD_LOC}/{HARD_MAX_RS_INLINE_TEST_LOC}/{HARD_MAX_SH_LOC})",
            file=sys.stderr,
        )
        return 1

    exemptions = ratchet.get("data_table_exemptions")
    rs_ratchet = ratchet.get("rs_files")
    sh_ratchet = ratchet.get("sh_files")
    max_global_lints = ratchet.get("max_lint_suppressions")
    max_file_lints = ratchet.get("max_file_lint_suppressions")

    if not all(
        isinstance(x, dict)
        for x in (exemptions, rs_ratchet, sh_ratchet, max_global_lints, max_file_lints)
    ):
        print("FAIL: structure-ratchet.json missing required top-level object sections", file=sys.stderr)
        return 1

    meta_errors: list[str] = []
    for rel, entry in sorted(rs_ratchet.items()):
        if not isinstance(entry, dict):
            meta_errors.append(f"rs_files[{rel!r}] must be an object")
            continue
        mp = entry.get("max_prod_loc")
        mt = entry.get("max_inline_test_loc")
        if isinstance(mp, bool) or not isinstance(mp, int) or mp < HARD_MAX_RS_PROD_LOC:
            meta_errors.append(f"rs_files[{rel!r}].max_prod_loc invalid ({mp!r})")
        if isinstance(mt, bool) or not isinstance(mt, int) or mt < HARD_MAX_RS_INLINE_TEST_LOC:
            meta_errors.append(f"rs_files[{rel!r}].max_inline_test_loc invalid ({mt!r})")
    for rel, entry in sorted(sh_ratchet.items()):
        if not isinstance(entry, dict):
            meta_errors.append(f"sh_files[{rel!r}] must be an object")
            continue
        ml = entry.get("max_loc")
        if isinstance(ml, bool) or not isinstance(ml, int) or ml < HARD_MAX_SH_LOC:
            meta_errors.append(f"sh_files[{rel!r}].max_loc invalid ({ml!r})")
    for lint, val in sorted(max_global_lints.items()):
        if lint not in STRUCTURAL_LINT_SET:
            meta_errors.append(f"max_lint_suppressions contains unknown lint {lint!r}")
        elif isinstance(val, bool) or not isinstance(val, int) or val < 0:
            meta_errors.append(f"max_lint_suppressions[{lint!r}] invalid ({val!r})")
    per_file_sums: dict[str, int] = {lint: 0 for lint in STRUCTURAL_LINTS}
    for rel, lmap in sorted(max_file_lints.items()):
        if not isinstance(lmap, dict):
            meta_errors.append(f"max_file_lint_suppressions[{rel!r}] must be an object")
            continue
        for lint, val in sorted(lmap.items()):
            if lint not in STRUCTURAL_LINT_SET:
                meta_errors.append(f"max_file_lint_suppressions[{rel!r}] unknown lint {lint!r}")
            elif isinstance(val, bool) or not isinstance(val, int) or val < 0:
                meta_errors.append(f"max_file_lint_suppressions[{rel!r}][{lint!r}] invalid ({val!r})")
            else:
                per_file_sums[lint] += val
    for lint in STRUCTURAL_LINTS:
        if lint in max_global_lints and isinstance(max_global_lints[lint], int) and not isinstance(max_global_lints[lint], bool):
            if per_file_sums[lint] != max_global_lints[lint]:
                meta_errors.append(
                    f"max_lint_suppressions[{lint!r}]={max_global_lints[lint]} != sum(max_file_lint_suppressions)={per_file_sums[lint]}"
                )
    if meta_errors:
        print("STRUCTURE_RATCHET_FAIL: invalid structure-ratchet.json metadata:", file=sys.stderr)
        for e in meta_errors:
            print(f"  [FAIL] {e}", file=sys.stderr)
        return 1

    rs_files, sh_files = iter_repo_files(repo_root)
    if not rs_files or not sh_files:
        print("FAIL: fail-closed: scanned 0 .rs or .sh files", file=sys.stderr)
        return 1

    failures: list[str] = []
    tips: list[str] = []
    global_lint_counts: dict[str, int] = {lint: 0 for lint in STRUCTURAL_LINTS}

    # Verify documented data-table exemptions exist and stay scoped.
    for ex_rel, reason in sorted(exemptions.items()):
        if not reason or not isinstance(reason, str):
            failures.append(f"data_table_exemptions[{ex_rel!r}] missing non-empty reason")
        if not os.path.isfile(os.path.join(repo_root, ex_rel)):
            tips.append(f"data-table exemption {ex_rel} no longer exists (can be removed)")

    for rel in rs_files:
        text = open(os.path.join(repo_root, rel), "r", encoding="utf-8").read()
        blankets, lint_map = scan_lint_suppressions(text)
        for line_no, desc in blankets:
            failures.append(f"{rel}:{line_no}: {desc}")

        allowed_file_map = max_file_lints.get(rel, {})
        for lint, count in sorted(lint_map.items()):
            global_lint_counts[lint] = global_lint_counts.get(lint, 0) + count
            cap = int(allowed_file_map.get(lint, 0))
            if count > cap:
                failures.append(
                    f"{rel}: structural lint suppression `{lint}` grew ({count} > ratcheted max {cap}; "
                    f"refactor instead of adding #[allow({lint})])"
                )
        for lint, cap in sorted(allowed_file_map.items()):
            actual = lint_map.get(lint, 0)
            if actual < int(cap):
                tips.append(
                    f"{rel}: `{lint}` suppressions dropped {cap} -> {actual} (ratchet can be tightened)"
                )

        if is_external_test_rs(rel):
            continue

        metrics = measure_rs_file(text)
        prod_exempt = rel in exemptions
        if rel in rs_ratchet:
            cap_prod = int(rs_ratchet[rel]["max_prod_loc"])
            cap_test = int(rs_ratchet[rel]["max_inline_test_loc"])
            if (not prod_exempt) and metrics.prod_loc > cap_prod:
                failures.append(
                    f"{rel}: prod LOC grew ({metrics.prod_loc} > ratcheted max {cap_prod}; +0 growth allowed)"
                )
            if metrics.inline_test_loc > cap_test:
                failures.append(
                    f"{rel}: inline #[cfg(test)] LOC grew ({metrics.inline_test_loc} > ratcheted max {cap_test}; move tests to external tests/)"
                )
            if (prod_exempt or metrics.prod_loc <= HARD_MAX_RS_PROD_LOC) and metrics.inline_test_loc <= HARD_MAX_RS_INLINE_TEST_LOC:
                tips.append(
                    f"{rel}: now within hard ceilings ({metrics.prod_loc} prod / {metrics.inline_test_loc} test) — graduate out of ratchet"
                )
        else:
            if (not prod_exempt) and metrics.prod_loc > HARD_MAX_RS_PROD_LOC:
                failures.append(
                    f"{rel}: new/unratcheted Rust file exceeds {HARD_MAX_RS_PROD_LOC} prod LOC ({metrics.prod_loc} prod LOC)"
                )
            if metrics.inline_test_loc > HARD_MAX_RS_INLINE_TEST_LOC:
                failures.append(
                    f"{rel}: new/unratcheted Rust file exceeds {HARD_MAX_RS_INLINE_TEST_LOC} inline #[cfg(test)] LOC ({metrics.inline_test_loc} test LOC; put large test suites in tests/)"
                )

    for rel in sh_files:
        text = open(os.path.join(repo_root, rel), "r", encoding="utf-8").read()
        loc = len(text.splitlines())
        if rel in sh_ratchet:
            cap = int(sh_ratchet[rel]["max_loc"])
            if loc > cap:
                failures.append(
                    f"{rel}: shell script LOC grew ({loc} > ratcheted max {cap}; +0 growth allowed)"
                )
            if loc <= HARD_MAX_SH_LOC:
                tips.append(
                    f"{rel}: shell script now <= {HARD_MAX_SH_LOC} LOC ({loc}) — graduate out of ratchet"
                )
        else:
            if loc > HARD_MAX_SH_LOC:
                failures.append(
                    f"{rel}: new/unratcheted shell script exceeds {HARD_MAX_SH_LOC} LOC ({loc} LOC; extract helpers to scripts/lib/)"
                )

    for lint in STRUCTURAL_LINTS:
        if lint not in max_global_lints:
            failures.append(f"structure-ratchet.json missing max_lint_suppressions[{lint!r}]")
            continue
        cap = int(max_global_lints[lint])
        actual = global_lint_counts.get(lint, 0)
        if actual > cap:
            failures.append(
                f"global `{lint}` suppressions grew ({actual} > ratcheted max {cap})"
            )

    if failures:
        print("STRUCTURE_RATCHET_FAIL:", file=sys.stderr)
        for item in failures:
            print(f"  [FAIL] {item}", file=sys.stderr)
        print(
            f"Summary: {len(failures)} structural violation(s) across {len(rs_files)} .rs and {len(sh_files)} shell files.",
            file=sys.stderr,
        )
        return 1

    total_sup = sum(global_lint_counts.values())
    print(
        f"STRUCTURE_RATCHET_OK: {len(rs_files)} .rs + {len(sh_files)} shell files verified "
        f"(rs_ratchet={len(rs_ratchet)}, sh_ratchet={len(sh_ratchet)}, "
        f"exemptions={len(exemptions)}, structural_allows={total_sup})"
    )
    for tip in tips[:10]:
        print(f"  [TIP] {tip}")
    return 0


def main() -> int:
    parser = argparse.ArgumentParser(description="mzd-kit structural LOC & lint suppression ratchet")
    parser.add_argument("--repo-root", required=True, help="Repository root directory")
    parser.add_argument(
        "--ratchet",
        default=None,
        help="Path to structure-ratchet.json (default: <repo-root>/scripts/structure-ratchet.json)",
    )
    parser.add_argument(
        "--dump-baseline",
        action="store_true",
        help="Print freshly computed baseline JSON to stdout (maintainer utility)",
    )
    args = parser.parse_args()

    repo_root = os.path.abspath(args.repo_root)
    ratchet_path = args.ratchet or os.path.join(repo_root, "scripts", "structure-ratchet.json")

    if args.dump_baseline:
        existing_exemptions: dict[str, str] = {}
        if os.path.isfile(ratchet_path):
            existing = json.loads(open(ratchet_path, "r", encoding="utf-8").read())
            existing_exemptions = existing.get("data_table_exemptions", {})
        snap = collect_repo_snapshot(repo_root, existing_exemptions)
        if snap["_blanket_violations"]:
            for v in snap["_blanket_violations"]:
                print(f"ERROR: {v}", file=sys.stderr)
            return 1
        snap.pop("_blanket_violations")
        snap.pop("_counts")
        print(json.dumps(snap, indent=2, sort_keys=True))
        return 0

    return check_against_ratchet(repo_root, ratchet_path)


if __name__ == "__main__":
    sys.exit(main())
