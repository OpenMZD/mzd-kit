#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Universal Zero-Serial OS-Agnostic FAT32 USB Bootstrapper Builder
#
# Packages a clean, self-contained FAT32 USB root supporting BOTH Mazda Connect Gen-1 eras
# with ZERO serial wires and ZERO Open Connect dependency (while remaining 100% side-by-side
# compatible with Open Connect):
#
#   1. Bone-Stock `74.00.324A+` (Zero-Serial `jci-autoupdate` + 0-byte `.up` trigger,
#      MIT-licensed mechanism adapted from Kenatia / `mazda-cmu150-wcp-mod` by Loc Le Van;
#      see `LICENSES/MIT-Kenatia.txt` & `NOTICE`):
#      - `jci-autoupdate` (0-byte marker)
#      - `$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up`
#      - `mzd-bootstrap/run.sh` (strict N=1 USB match, atomic lock, per-boot double-run
#        guard, TOCTOU-free RAM staging + fail-closed SHA256SUMS via sha256sum or openssl!)
#   2. Pre-`59.00.502` (`v55` – `59.00.449`, native USB `tweaks.sh` autorun):
#      - `tweaks.sh`
#
# Also supports clean plug-and-play UNINSTALL by passing `--uninstall-mode` (or dropping a
# 0-byte `UNINSTALL_MZD_BOOTSTRAP` file on the USB root), and optional `--zip <FILE.zip>`
# output so Windows/macOS/Linux users can extract straight onto a FAT32 USB flash drive.
#
# Usage:
#   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir /Volumes/USB_BOOT [--uninstall-mode]
#   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --zip ./dist/mzd-usb-bootstrapper.zip [--uninstall-mode]
#   ./boot/usb-bootstrapper/build-usb-bootstrapper.sh --out-dir ./usb-stage --zip ./usb.zip [--uninstall-mode]

set -eu

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_DIR="$(cd "${SCRIPT_DIR}/../.." && pwd)"
RUN_SH_SRC="${SCRIPT_DIR}/run.sh"
TWEAKS_SH_SRC="${SCRIPT_DIR}/tweaks.sh"
KENATIA_LICENSE="${REPO_DIR}/LICENSES/MIT-Kenatia.txt"

BOOTSTRAP_SH_FILES="mzd-bootstrap.sh mzd-bootstrap-lib.sh mzd-bootstrap-hook.sh mzd-bootstrap-hook-lib.sh mzd-oem-prompt.sh mzd-oem-prompt-http.sh mzd-oem-prompt-bundle.sh mzd-oem-prompt-opera.sh mzd-oem-prompt-actions.sh"
BOOTSTRAP_DATA_FILES="mzd-oem-prompt.js"
BOOTSTRAP_ALL_FILES="${BOOTSTRAP_SH_FILES} ${BOOTSTRAP_DATA_FILES}"

# Kenatia MIT-licensed zero-serial 74.00.324A+ jci-autoupdate trigger filename (178 chars;
# 100% valid on FAT32, NTFS, APFS, ext4 — zero /\:*?"<>| characters; strict N=1 USB match).
V74_UP_TRIGGER='$(S=${HOME%root}; N=0; for D in sda1 sdb1 sdc1 sdd1; do P=${S}tmp${S}mnt${S}$D; I=$P${S}mzd-bootstrap${S}run.sh; [ -f $I ] && { N=$((N+1)); F=$I; }; done; [ $N = 1 ] && sh $F).up'

OUT_DIR=""
ZIP_OUT=""
UNINSTALL_MODE=0

usage() {
    cat << 'EOF'
Usage:
  build-usb-bootstrapper.sh --out-dir <DIR> [--zip <FILE.zip>] [--uninstall-mode]
  build-usb-bootstrapper.sh --zip <FILE.zip> [--uninstall-mode]

Builds a ready-to-copy FAT32 USB folder (and/or extract-to-USB-root .zip) for BOTH
bone-stock 74.00.324A+ (zero-serial jci-autoupdate) and pre-59.00.502 (tweaks.sh) CMUs:
  <DIR>/jci-autoupdate
  <DIR>/$(S=...mzd-bootstrap/run.sh...[ $N = 1 ] && sh $F).up
  <DIR>/tweaks.sh
  <DIR>/mzd-bootstrap/run.sh
  <DIR>/mzd-bootstrap/mzd-bootstrap{,-lib}.sh
  <DIR>/mzd-bootstrap/mzd-bootstrap-hook{,-lib}.sh
  <DIR>/mzd-bootstrap/mzd-oem-prompt{,-http,-bundle,-opera,-actions}.sh
  <DIR>/mzd-bootstrap/mzd-oem-prompt.js
  <DIR>/mzd-bootstrap/SHA256SUMS
  <DIR>/LICENSE-MIT-Kenatia.txt
  <DIR>/README.txt

Options:
  --out-dir <DIR>    Destination directory (or mounted FAT32 USB volume); refuses symlinks
                     and host system directories (/etc, /System, /jci, etc.)
  --zip <FILE.zip>   Also (or only) create a deterministic extract-to-USB-root .zip archive
                     (atomically written; refuses symlinks and protected host paths)
  --uninstall-mode   Also create 0-byte UNINSTALL_MZD_BOOTSTRAP marker so inserting
                     the USB drive cleanly uninstalls mzd-bootstrap (leaving Open Connect
                     and Stock Mazda 100% intact)
  -h, --help         Show this help text
EOF
}

while [ $# -gt 0 ]; do
    case "$1" in
        --out-dir)
            [ $# -ge 2 ] || { echo "ERROR: --out-dir requires a path" >&2; exit 2; }
            OUT_DIR="$2"
            shift 2
            ;;
        --zip)
            [ $# -ge 2 ] || { echo "ERROR: --zip requires a file path" >&2; exit 2; }
            ZIP_OUT="$2"
            shift 2
            ;;
        --uninstall-mode)
            UNINSTALL_MODE=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "ERROR: Unknown option '$1'" >&2
            exit 2
            ;;
    esac
done

if [ -z "$OUT_DIR" ] && [ -z "$ZIP_OUT" ]; then
    echo "ERROR: specify --out-dir <DIR> and/or --zip <FILE.zip>" >&2
    usage >&2
    exit 2
fi

for f in $BOOTSTRAP_ALL_FILES; do
    if [ ! -f "${SCRIPT_DIR}/${f}" ] || [ -L "${SCRIPT_DIR}/${f}" ]; then
        echo "ERROR: Missing or symlinked bootstrap source file: ${SCRIPT_DIR}/${f}" >&2
        exit 1
    fi
done
if [ ! -f "$RUN_SH_SRC" ] || [ -L "$RUN_SH_SRC" ] \
    || [ ! -f "$TWEAKS_SH_SRC" ] || [ -L "$TWEAKS_SH_SRC" ]; then
    echo "ERROR: Missing or symlinked run.sh or tweaks.sh in $SCRIPT_DIR" >&2
    exit 1
fi
if [ ! -f "$KENATIA_LICENSE" ] || [ -L "$KENATIA_LICENSE" ]; then
    echo "ERROR: Missing MIT license file: $KENATIA_LICENSE" >&2
    exit 1
fi

# Zero-Brick host path guard (P1-3):
# - Strips trailing '/' so POSIX doesn't resolve a leaf symlink via trailing slash.
# - Walks ALL path components up to '/' checking `[ -L ]` (allowing macOS's OS-root `/tmp` and
#   `/var` symlinks while rejecting any user/leaf/intermediate symlink).
# - Canonicalizes deepest existing ancestor with `cd --` and forbids all host/CMU system dirs.
check_safe_target_path() {
    cand="$1"
    flag="$2"
    while [ "$cand" != "/" ] && [ "${cand%/}" != "$cand" ]; do
        cand="${cand%/}"
    done
    if [ -L "$cand" ]; then
        echo "ERROR: Refusing symlink $flag: $cand" >&2
        exit 1
    fi
    walk="$cand"
    while [ -n "$walk" ] && [ "$walk" != "/" ] && [ "$walk" != "." ]; do
        if [ "$walk" != "/tmp" ] && [ "$walk" != "/var" ] && [ -L "$walk" ]; then
            echo "ERROR: Refusing symlink path component ($walk) for $flag: $cand" >&2
            exit 1
        fi
        parent="$(dirname "$walk")"
        [ "$parent" = "$walk" ] && break
        walk="$parent"
    done
    probe="$cand"
    while [ ! -e "$probe" ]; do
        parent="$(dirname "$probe")"
        [ "$parent" = "$probe" ] && break
        probe="$parent"
    done
    canon="$(cd -- "$probe" 2>/dev/null && pwd -P || echo "$probe")"
    for check in "$cand" "$canon"; do
        case "$check" in
            /|/bin|/bin/*|/sbin|/sbin/*|/usr|/usr/*|/etc|/etc/*|/private/etc|/private/etc/*|/System|/System/*|/Library|/Library/*|/jci|/jci/*|/dev|/dev/*|/proc|/proc/*|/sys|/sys/*|/tmp/mnt/data_persist|/tmp/mnt/data_persist/*|/private/tmp/mnt/data_persist|/private/tmp/mnt/data_persist/*)
                echo "ERROR: Refusing protected system path $flag: $cand (resolved: $canon)" >&2
                exit 1
                ;;
        esac
    done
}

TMP_STAGE=""
cleanup_builder() {
    [ -n "$TMP_STAGE" ] && rm -rf "$TMP_STAGE" 2>/dev/null || true
}
trap cleanup_builder EXIT TERM INT HUP

if [ -n "$OUT_DIR" ]; then
    while [ "$OUT_DIR" != "/" ] && [ "${OUT_DIR%/}" != "$OUT_DIR" ]; do
        OUT_DIR="${OUT_DIR%/}"
    done
    check_safe_target_path "$OUT_DIR" "--out-dir"
    STAGE_DIR="$OUT_DIR"
else
    TMP_STAGE="$(mktemp -d "${TMPDIR:-/tmp}/mzd-usb-zip-stage.XXXXXX")"
    STAGE_DIR="$TMP_STAGE"
fi

if [ -n "$ZIP_OUT" ]; then
    case "$ZIP_OUT" in
        */)
            echo "ERROR: --zip must be a file path, not a directory: $ZIP_OUT" >&2
            exit 1
            ;;
    esac
    check_safe_target_path "$ZIP_OUT" "--zip"
    if [ -d "$ZIP_OUT" ] || [ -L "$ZIP_OUT" ]; then
        echo "ERROR: Refusing directory or symlink at --zip target: $ZIP_OUT" >&2
        exit 1
    fi
    if ! command -v python3 >/dev/null 2>&1; then
        echo "ERROR: python3 is required for deterministic --zip archive creation" >&2
        exit 1
    fi
fi

# Refuse any pre-existing symlink at destination subdir or output files (P1-3)
refuse_symlink_target() {
    if [ -L "$1" ]; then
        echo "ERROR: Refusing to follow pre-existing symlink at output path: $1" >&2
        exit 1
    fi
}
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap"
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/run.sh"
for f in $BOOTSTRAP_ALL_FILES; do
    refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/$f"
    if [ -d "$STAGE_DIR/mzd-bootstrap/$f" ]; then
        echo "ERROR: Unexpected directory colliding with $STAGE_DIR/mzd-bootstrap/$f" >&2
        exit 1
    fi
done
refuse_symlink_target "$STAGE_DIR/mzd-bootstrap/SHA256SUMS"
refuse_symlink_target "$STAGE_DIR/jci-autoupdate"
refuse_symlink_target "$STAGE_DIR/$V74_UP_TRIGGER"
refuse_symlink_target "$STAGE_DIR/tweaks.sh"
refuse_symlink_target "$STAGE_DIR/LICENSE-MIT-Kenatia.txt"
refuse_symlink_target "$STAGE_DIR/README.txt"
refuse_symlink_target "$STAGE_DIR/UNINSTALL_MZD_BOOTSTRAP"

if [ -d "$STAGE_DIR/jci-autoupdate" ] || [ -d "$STAGE_DIR/$V74_UP_TRIGGER" ] \
    || [ -d "$STAGE_DIR/tweaks.sh" ] || [ -d "$STAGE_DIR/mzd-bootstrap/run.sh" ] \
    || [ -d "$STAGE_DIR/LICENSE-MIT-Kenatia.txt" ] || [ -d "$STAGE_DIR/README.txt" ] \
    || [ -d "$STAGE_DIR/UNINSTALL_MZD_BOOTSTRAP" ]; then
    echo "ERROR: Unexpected directory colliding with USB bootstrapper output file in $STAGE_DIR" >&2
    exit 1
fi
if [ -e "$STAGE_DIR/mzd-bootstrap" ] && [ ! -d "$STAGE_DIR/mzd-bootstrap" ]; then
    echo "ERROR: Existing non-directory collides with $STAGE_DIR/mzd-bootstrap" >&2
    exit 1
fi

mkdir -p "$STAGE_DIR/mzd-bootstrap"

sha256_file() {
    f="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$f" | awk '{print $1}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$f" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$f" | awk '{print $NF}'
    elif command -v python3 >/dev/null 2>&1; then
        python3 -B - "$f" << 'PYEOF'
import hashlib, sys
print(hashlib.sha256(open(sys.argv[1], "rb").read()).hexdigest())
PYEOF
    else
        echo "ERROR: No SHA-256 tool found (need sha256sum, shasum, openssl, or python3)" >&2
        exit 1
    fi
}

: > "$STAGE_DIR/mzd-bootstrap/SHA256SUMS"
for f in $BOOTSTRAP_SH_FILES; do
    cp -f "${SCRIPT_DIR}/${f}" "$STAGE_DIR/mzd-bootstrap/${f}"
    chmod 755 "$STAGE_DIR/mzd-bootstrap/${f}"
    sh -n "$STAGE_DIR/mzd-bootstrap/${f}"
    h=$(sha256_file "$STAGE_DIR/mzd-bootstrap/${f}")
    printf '%s  %s\n' "$h" "$f" >> "$STAGE_DIR/mzd-bootstrap/SHA256SUMS"
done
for f in $BOOTSTRAP_DATA_FILES; do
    cp -f "${SCRIPT_DIR}/${f}" "$STAGE_DIR/mzd-bootstrap/${f}"
    chmod 644 "$STAGE_DIR/mzd-bootstrap/${f}"
    h=$(sha256_file "$STAGE_DIR/mzd-bootstrap/${f}")
    printf '%s  %s\n' "$h" "$f" >> "$STAGE_DIR/mzd-bootstrap/SHA256SUMS"
done
cp -f "$KENATIA_LICENSE" "$STAGE_DIR/LICENSE-MIT-Kenatia.txt"
chmod 644 "$STAGE_DIR/LICENSE-MIT-Kenatia.txt"

HASH_CLI=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap.sh")
HASH_HOOK=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-bootstrap-hook.sh")
HASH_OEM_SH=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.sh")
HASH_OEM_JS=$(sha256_file "$STAGE_DIR/mzd-bootstrap/mzd-oem-prompt.js")

# 1. Zero-serial 74.00.324A+ jci-autoupdate trigger files (MIT-licensed Kenatia mechanism)
: > "$STAGE_DIR/jci-autoupdate"
: > "$STAGE_DIR/$V74_UP_TRIGGER"
chmod 644 "$STAGE_DIR/jci-autoupdate" "$STAGE_DIR/$V74_UP_TRIGGER"

# 2. Hardened zero-serial 74.00.324A+ USB entry point (`mzd-bootstrap/run.sh`)
cp -f "$RUN_SH_SRC" "$STAGE_DIR/mzd-bootstrap/run.sh"
chmod 755 "$STAGE_DIR/mzd-bootstrap/run.sh"
sh -n "$STAGE_DIR/mzd-bootstrap/run.sh"

# 3. Pre-59.00.502 native USB autorun entry point (`tweaks.sh`)
cp -f "$TWEAKS_SH_SRC" "$STAGE_DIR/tweaks.sh"
chmod 755 "$STAGE_DIR/tweaks.sh"
sh -n "$STAGE_DIR/tweaks.sh"

if [ "$UNINSTALL_MODE" -eq 1 ]; then
    : > "$STAGE_DIR/UNINSTALL_MZD_BOOTSTRAP"
fi

cat > "$STAGE_DIR/README.txt" << 'README_EOF'
mzd-boot — Universal Zero-Serial FAT32 USB Bootstrapper
=======================================================

Supports BOTH bone-stock 74.00.324A+ (via MIT-licensed Kenatia `jci-autoupdate`
trigger) AND pre-59.00.502 (via `tweaks.sh`) Mazda Connect Gen-1 CMUs with ZERO
serial wires, ZERO Open Connect dependency, and 100% Open Connect co-residency.

One-Time Setup (~30 seconds):
1. Format a standard USB flash drive as FAT32 and copy ALL files in this folder
   to the root of the USB drive (including the 0-byte `jci-autoupdate` file and
   the 0-byte `$(S=...).up` trigger file — do NOT rename them!).
2. Unplug any other mzd-boot USB bootstrapper sticks from the car.
3. Turn ignition to ACC ON and wait for the Mazda Connect home screen to finish
   loading.
4. Plug this USB drive into a center-console USB port and wait ~15 seconds
   (an on-screen notification appears and `mzd-bootstrap-install.log` is
   written to the USB root). If this USB also contains Live-CD payloads
   (`cmu-boot.toml` + `mzd-carrier`), the CMU automatically reboots straight
   into your OS on fresh install.
5. For bootstrap-only USB drives: unplug the USB drive, turn ignition OFF for
   >60 seconds (or hold Back+Nav+Mute for 10s), insert your bootable SD/USB
   drive, and restart.

Pull-USB/SD-to-Stock Guarantee:
- Ejecting your bootable SD/USB drive always boots 100% stock Mazda Connect
  (or Open Connect if installed side-by-side).

One-Step Plug-and-Play Uninstall:
- Create an empty file named UNINSTALL_MZD_BOOTSTRAP on the root of this
  USB drive (or use `--uninstall-mode`) and plug it in with ACC ON. It strips
  ONLY the mzd-boot hook block (and any legacy greenlight bootstrap/carrier
  hooks) and restores byte-identical factory /jci/scripts/stage_1.sh.

Attribution:
- The `jci-autoupdate` + `.up` zero-serial 74.00.324A+ USB trigger mechanism is
  adapted from Kenatia / `mazda-cmu150-wcp-mod` (Copyright (c) 2026 Loc Le Van,
  MIT License — full text in LICENSE-MIT-Kenatia.txt).
README_EOF

if [ -n "$ZIP_OUT" ]; then
    python3 -B - "$STAGE_DIR" "$ZIP_OUT" << 'PYEOF'
import os, pathlib, stat, sys, tempfile, zipfile

stage = pathlib.Path(sys.argv[1])
zip_out = pathlib.Path(sys.argv[2])
zip_out.parent.mkdir(parents=True, exist_ok=True)

entries = []
for root, dirs, files in os.walk(stage, followlinks=False):
    dirs.sort()
    files.sort()
    rp = pathlib.Path(root)
    for d in dirs:
        p = rp / d
        st = os.lstat(p)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
            raise SystemExit(f"ERROR: refusing symlink/non-dir in zip stage: {p}")
        entries.append((p.relative_to(stage).as_posix(), p, True))
    for f in files:
        p = rp / f
        st = os.lstat(p)
        if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
            raise SystemExit(f"ERROR: refusing symlink/non-file in zip stage: {p}")
        entries.append((p.relative_to(stage).as_posix(), p, False))
entries.sort(key=lambda item: item[0])

fixed_date = (2026, 1, 1, 0, 0, 0)
fd, tmp_name = tempfile.mkstemp(prefix=f".{zip_out.name}.", suffix=".tmp", dir=str(zip_out.parent))
tmp_path = pathlib.Path(tmp_name)
try:
    os.fchmod(fd, 0o644)
    with os.fdopen(fd, "wb") as raw_f:
        fd = -1
        with zipfile.ZipFile(raw_f, "w", compression=zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
            for rel, full, is_dir in entries:
                if is_dir:
                    zi = zipfile.ZipInfo(filename=f"{rel}/", date_time=fixed_date)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFDIR | 0o755) << 16
                    zf.writestr(zi, b"")
                else:
                    perm = 0o755 if (os.lstat(full).st_mode & 0o100) else 0o644
                    zi = zipfile.ZipInfo(filename=rel, date_time=fixed_date)
                    zi.create_system = 3
                    zi.external_attr = (stat.S_IFREG | perm) << 16
                    zf.writestr(zi, full.read_bytes())
        raw_f.flush()
        os.fsync(raw_f.fileno())
    os.replace(tmp_path, zip_out)
    dfd = os.open(zip_out.parent, os.O_RDONLY)
    try:
        os.fsync(dfd)
    finally:
        os.close(dfd)
except Exception:
    if fd >= 0:
        os.close(fd)
    try:
        os.unlink(tmp_path)
    except OSError:
        pass
    raise
PYEOF
fi

echo "USB_BOOTSTRAPPER_BUILT: dir=${OUT_DIR:-<zip-only>}${ZIP_OUT:+ zip=$ZIP_OUT} mode=$( [ "$UNINSTALL_MODE" -eq 1 ] && echo uninstall || echo install )"
echo "  jci-autoupdate + $(printf '%s' "$V74_UP_TRIGGER") (0-byte v74 zero-serial trigger, MIT Kenatia)"
echo "  tweaks.sh (pre-59.00.502 autorun)"
echo "  mzd-bootstrap/run.sh (v74 entry point)"
echo "  mzd-bootstrap/mzd-bootstrap.sh      (sha256=$HASH_CLI)"
echo "  mzd-bootstrap/mzd-bootstrap-hook.sh (sha256=$HASH_HOOK)"
echo "  mzd-bootstrap/mzd-oem-prompt.sh     (sha256=$HASH_OEM_SH)"
echo "  mzd-bootstrap/mzd-oem-prompt.js     (sha256=$HASH_OEM_JS)"
echo "  mzd-bootstrap/SHA256SUMS (10 files) + LICENSE-MIT-Kenatia.txt + README.txt"
