# SPDX-License-Identifier: GPL-3.0-or-later
"""Gates [12/20] & [20/20] helper: Cargo.lock transitive dependency closure audits."""

from __future__ import annotations

import re
import sys

BOOT_CRATES = (
    "mzd-boot-layout",
    "mzd-boot-kexec",
    "mzd-boot-menu",
    "mzd-boot-cli",
    "mzd-carrier",
    "mzd-option-a2-ffx00",
)
ZERO_EXT_BOOT_CRATES = (
    "mzd-boot-layout",
    "mzd-boot-kexec",
    "mzd-boot-menu",
    "mzd-boot-cli",
)
BOOT_BANNED = frozenset(
    {
        "mzdd",
        "mzdd-core",
        "mzd-hal-mazda-gen1",
        "mzd-protocol",
        "mzd-display",
        "mzd-dmabuf-egl",
        "mzd-pack",
        "mzd-check",
        "mzd-vm",
        "mzdctl",
        "mzd-persist",
        "libmzd",
        "serde",
        "serde_json",
        "serde_core",
        "serde_derive",
    }
)

L1_CRATES = (
    "mzd-protocol",
    "mzdd-core",
    "mzd-hal-mazda-gen1",
    "mzdd",
    "mzdctl",
)
SERDE_BANNED = frozenset({"serde", "serde_json", "serde_core", "serde_derive"})


def parse_cargo_lock(lock_path: str) -> dict[str, set[str]]:
    with open(lock_path, "r", encoding="utf-8") as fh:
        text = fh.read()
    pkgs: dict[str, set[str]] = {}
    for block in text.split("[[package]]")[1:]:
        m_name = re.search(r'^name = "([^"]+)"', block, re.M)
        if not m_name:
            continue
        name = m_name.group(1)
        deps: list[str] = []
        m_deps = re.search(r"^dependencies = \[(.*?)\]", block, re.M | re.S)
        if m_deps:
            for dep in re.findall(r'"([^"]+)"', m_deps.group(1)):
                deps.append(dep.split()[0])
        pkgs.setdefault(name, set()).update(deps)
    return pkgs


def transitive_closure(pkgs: dict[str, set[str]], root: str) -> set[str]:
    seen: set[str] = set()
    stack = [root]
    while stack:
        cur = stack.pop()
        if cur in seen:
            continue
        seen.add(cur)
        for nxt in pkgs.get(cur, ()):
            stack.append(nxt)
    return seen


def audit_boot_closure(lock_path: str) -> tuple[int, str]:
    pkgs = parse_cargo_lock(lock_path)
    bad_hits: list[str] = []
    zero_ext_set = set(ZERO_EXT_BOOT_CRATES)
    for root in BOOT_CRATES:
        if root not in pkgs:
            bad_hits.append(f"{root}:missing_from_cargo_lock")
            continue
        seen = transitive_closure(pkgs, root)
        found = sorted(c for c in seen if c in BOOT_BANNED or c.startswith("mzd-hal-"))
        if found:
            bad_hits.append(f"{root}:banned({','.join(found)})")
        if root in zero_ext_set:
            ext = sorted(c for c in seen if c not in zero_ext_set)
            if ext:
                bad_hits.append(f"{root}:external_deps({','.join(ext)})")
    if bad_hits:
        return 1, "BAD:" + " ".join(bad_hits)
    return 0, f"OK:{len(BOOT_CRATES)}"


def audit_layer1_zero_serde(lock_path: str) -> tuple[int, str]:
    pkgs = parse_cargo_lock(lock_path)
    bad_hits: list[str] = []
    for root in L1_CRATES:
        if root not in pkgs:
            bad_hits.append(f"{root}:missing_from_cargo_lock")
            continue
        seen = transitive_closure(pkgs, root)
        found = sorted(seen & SERDE_BANNED)
        if found:
            bad_hits.append(f"{root}:{','.join(found)}")
    if bad_hits:
        return 1, "BAD:" + " ".join(bad_hits)
    return 0, f"OK:{len(L1_CRATES)}"


def main(argv: list[str]) -> int:
    if len(argv) != 2 or argv[0] not in ("boot", "layer1") or not argv[1]:
        print("BAD:usage_cargo_lock_requires_mode_and_lockfile")
        return 2
    mode, lock_path = argv[0], argv[1]
    rc, msg = audit_boot_closure(lock_path) if mode == "boot" else audit_layer1_zero_serde(lock_path)
    print(msg)
    return rc


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
