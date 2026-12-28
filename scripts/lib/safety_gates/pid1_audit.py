# SPDX-License-Identifier: GPL-3.0-or-later
"""Gate [2/20] helper: verify PID-1 flash-helper references zero SPI-NOR/MTD paths."""

from __future__ import annotations

import os
import re
import sys

FORBIDDEN_PID1_RE = re.compile(
    r"(spidev0(\.[0-9]+)?|ecspi1|/dev/mtd|/sys/class/mtd|(^|[^a-z0-9_])mtd([0-9]+|block)?([^a-z0-9_]|$))",
    re.I,
)
STRING_LITERAL_RE = re.compile(
    r'"(?:\\.|[^"\\])*"|' + r"'(?:\\(?:x[0-9a-fA-F]{2}|u\{[0-9a-fA-F_]+\}|.)|[^'\\])'"
)


def audit_pid1_helper(root: str) -> tuple[int, list[str]]:
    files = sorted(
        os.path.join(dp, fname)
        for dp, _, fnames in os.walk(root)
        for fname in fnames
        if fname.endswith(".rs")
    )
    if not files:
        return 1, ["MISSING_FILES"]

    hits: list[str] = []
    for path in files:
        with open(path, "r", encoding="utf-8") as fh:
            src = fh.read()
        src = re.sub(r"/\*.*?\*/", lambda m: "\n" * m.group(0).count("\n"), src, flags=re.S)
        src = re.sub(r"//[^\n]*", "", src)
        in_test, pending, depth = False, False, 0
        for lineno, line in enumerate(src.splitlines(), 1):
            if not in_test and re.match(r"^\s*#\[cfg\(test\)\]", line):
                pending = True
            if pending or in_test:
                code_only = STRING_LITERAL_RE.sub("", line)
                for ch in code_only:
                    if pending and ch == "{":
                        pending, in_test, depth = False, True, 1
                    elif pending and ch == ";":
                        pending = False
                    elif in_test and ch == "{":
                        depth += 1
                    elif in_test and ch == "}":
                        depth -= 1
                        if depth <= 0:
                            in_test, depth = False, 0
                continue
            if FORBIDDEN_PID1_RE.search(line):
                hits.append(f"{os.path.relpath(path, root)}:{lineno}:{line.strip()}")

    if hits:
        return 1, hits
    return 0, [f"OK:{len(files)}"]


def main(argv: list[str]) -> int:
    if len(argv) != 1 or not argv[0]:
        print("ERR:usage_pid1_audit_requires_root_dir")
        return 2
    rc, lines = audit_pid1_helper(argv[0])
    print("\n".join(lines))
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
