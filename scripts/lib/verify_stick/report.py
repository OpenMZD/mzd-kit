# SPDX-License-Identifier: GPL-3.0-or-later
"""Shared constants, audit report accumulator, and symlink-safe path helpers."""

import hashlib
import os
import re
import stat
import sys

# Exact payload & Two-Stage /dev/ffx00 constants (boot/crates/mzd-carrier + mzd-option-a2-ffx00).
SECTOR_SIZE = 512
MAX_LIVE_KERNEL_BYTES = 16 * 1024 * 1024
MAX_LIVE_INITRAMFS_BYTES = 64 * 1024 * 1024
MAX_MANIFEST_BYTES = 64 * 1024
MAX_SUMS_BYTES = 1024 * 1024
MAX_ARCHIVE_MEMBER_BYTES = 64 * 1024 * 1024
MAX_DECOMPRESSED_BYTES = 512 * 1024 * 1024
MAX_INITRAMFS_DEPTH = 4
MZD1_MIN_BYTES = 0x200 + 64
MZD1_MAX_BYTES = 256 * 1024
MZD1_HDR_OFF = 0x40
MZD1_HDR_LEN = 64
MZD1_STUB_OFF = 0x80
MZD1_ZIMAGE_MAGIC = 0x016F2818
MZD1_MIN_ABI_VER = 2
MAX_STAGE2_OVERLAY_BYTES = 12 * 1024 * 1024
MAX_SLOT_INITRAMFS_BYTES = 64 * 1024 * 1024

# Exact 178-char Kenatia zero-serial 74.00.324A+ jci-autoupdate trigger filename.
V74_UP_TRIGGER = (
    "$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do "
    "P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; "
    "[ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up"
)

REQUIRED_BOOTSTRAP_FILES = (
    "mzd-bootstrap.sh",
    "mzd-bootstrap-lib.sh",
    "mzd-bootstrap-hook.sh",
    "mzd-bootstrap-hook-lib.sh",
    "mzd-oem-prompt.sh",
    "mzd-oem-prompt-http.sh",
    "mzd-oem-prompt-bundle.sh",
    "mzd-oem-prompt-opera.sh",
    "mzd-oem-prompt-actions.sh",
    "mzd-oem-prompt.js",
)

FORBIDDEN_BENCH_EXACT = frozenset((
    "mzd.bench=1",
    "mzd.telnet=1",
    "greenlight.bench=1",
    "greenlight.bench_overlay=1",
    "greenlight.telnet=1",
    "greenlight.bench_gps=1",
))
FORBIDDEN_BENCH_PREFIXES = (
    "mzd.bench_ip=",
    "mzd.bench_gw=",
    "greenlight.bench_ip=",
    "greenlight.bench_gw=",
)
FORBIDDEN_BENCH_RAW_RE = re.compile(
    rb"(?<![A-Za-z0-9_.-])("
    rb"(?:mzd\.bench=1|mzd\.telnet=1|greenlight\.bench=1|greenlight\.bench_overlay=1|"
    rb"greenlight\.telnet=1|greenlight\.bench_gps=1)(?![A-Za-z0-9_.-])"
    rb"|(?:mzd\.bench_ip=|mzd\.bench_gw=|greenlight\.bench_ip=|greenlight\.bench_gw=)"
    rb")"
)

CPRXD_REQUIRED_UUID = b"ec884348-cd41-40a2-9727-575d50bf1fd3"
CPRXD_REQUIRED_STAGE = b"bluez_profiles_ready"
CPRXD_REQUIRED_NEEDED = "libdbus-1.so.3"
CPRXD_HOOK_PATH = "etc/mzd/services.d/cprxd.sh"
DEFAULT_CANONICAL_CARPLAY_VAULT = "/var/lib/greenlight/carplay"
DEFAULT_RETIRED_CARPLAY_VAULT = "/var/lib/mzd/cprxd"

MESA_PROFILE_PATHS = (
    "usr/share/mzd/mesa-profile.txt",
    "usr/share/greenlight/mesa-profile.txt",
)
MESA_PROFILE_PATH_SET = frozenset(MESA_PROFILE_PATHS)
MAX_MESA_PROFILE_BYTES = 64 * 1024
CPRXD_CANONICAL_PATHS = frozenset((
    "usr/bin/cprxd",
    "bin/cprxd",
    "usr/local/bin/cprxd",
    "usr/sbin/cprxd",
    "sbin/cprxd",
))

WL128X_NVS = "lib/firmware/ti-connectivity/wl128x-nvs.bin"
WL128X_FW = "lib/firmware/ti-connectivity/wl128x-fw-5-sr.bin"


SLOT_INITRAMFS_REQUIRED_FIRMWARE = (
    WL128X_NVS,
    "lib/firmware/ti-connectivity/TIInit_10.6.15.bts",
    "lib/firmware/v4l-coda960-imx6q.bin",
    "lib/firmware/regulatory.db",
)

PAYLOAD_KEYS = (
    "kernel",
    "dtb",
    "kexec_module",
    "initramfs",
    "stage1_bin",
    "stage2_overlay",
    "slot_initramfs",
)

ATOMIC8_RE = re.compile(rb"__atomic_[A-Za-z0-9_]+_8(?![A-Za-z0-9_])")
HEX64_RE = re.compile(r"^[0-9a-fA-F]{64}$")
LZ4_LEGACY_MAGIC = b"\x02\x21\x4c\x18"
MAX_LZ4_BLOCK_BYTES = 8 * 1024 * 1024


class AuditReport:
    """Collects pass/warn/fail messages for a single verifier run."""

    def __init__(self):
        self.failures = []
        self.warnings = []
        self.passes = []

    def ok(self, msg):
        self.passes.append(msg)
        print(f"  [PASS] {msg}")

    def warn(self, msg):
        self.warnings.append(msg)
        print(f"  [WARN] {msg}")

    def fail(self, msg):
        self.failures.append(msg)
        print(f"  [FAIL] {msg}", file=sys.stderr)


def validate_rel_path(rel):
    """Exact parity with boot/crates/mzd-carrier/src/manifest.rs::SafeRelPath::parse."""
    if not rel:
        return "empty relative path"
    if rel.startswith("/") or rel.startswith("\\"):
        return f"absolute path forbidden: {rel!r}"
    if rel.endswith("/") or rel.endswith("\\"):
        return f"trailing slash forbidden: {rel!r}"
    if "\\" in rel:
        return f"backslash forbidden: {rel!r}"
    if ":" in rel:
        return f"colon / drive prefix forbidden: {rel!r}"
    if any(ord(ch) < 0x20 or ord(ch) == 0x7F for ch in rel):
        return f"control character forbidden in path: {rel!r}"
    segs = rel.split("/")
    for seg in segs:
        if not seg:
            return f"empty path segment ('//') forbidden: {rel!r}"
        if seg in (".", ".."):
            return f"path traversal segment ({seg!r}) forbidden: {rel!r}"
    return None


def resolve_no_symlink(root_dir, rel, expect_dir=False):
    """Walk rel under root_dir component-by-component with lstat; refuse any symlink."""
    err = validate_rel_path(rel)
    if err is not None:
        return None, None, err
    cur = root_dir
    segs = rel.split("/")
    for idx, seg in enumerate(segs):
        cur = os.path.join(cur, seg)
        try:
            st = os.lstat(cur)
        except FileNotFoundError:
            return None, None, f"missing path: {rel}"
        except OSError as exc:
            return None, None, f"cannot stat {rel}: {exc}"
        if stat.S_ISLNK(st.st_mode):
            return None, None, f"symlink forbidden: {'/'.join(segs[: idx + 1])}"
        is_last = idx == len(segs) - 1
        if not is_last:
            if not stat.S_ISDIR(st.st_mode):
                return None, None, f"non-directory parent component: {'/'.join(segs[: idx + 1])}"
        else:
            if expect_dir:
                if not stat.S_ISDIR(st.st_mode):
                    return None, None, f"expected directory, got non-directory: {rel}"
            else:
                if not stat.S_ISREG(st.st_mode):
                    return None, None, f"expected regular file, got non-regular file: {rel}"
            return cur, st, None
    return None, None, f"empty path: {rel}"


def sha256_file(path):
    h = hashlib.sha256()
    total = 0
    with open(path, "rb") as fh:
        while True:
            chunk = fh.read(65536)
            if not chunk:
                break
            total += len(chunk)
            h.update(chunk)
    return total, h.hexdigest()
