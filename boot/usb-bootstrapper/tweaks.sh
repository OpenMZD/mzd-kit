#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Pre-59.00.502 Plug-and-Play USB Bootstrapper
#
# Automatically invoked by stock Mazda Connect Gen-1 firmware < 59.00.502 when placed on
# the root of a FAT32 USB flash drive. Supports `--root <DIR>` for host offline testing.
#
# Safety guarantees:
# - Refuses to execute on non-CMU systems (requires `/jci/scripts/stage_1.sh` and `/jci/version.ini`).
# - Stages payloads into 0700 RAM `/tmp` and verifies SHA256SUMS fail-closed (`sha256sum`, `openssl`,
#   or `shasum`) before running installer.
# - 100% side-by-side compatible with Open Connect (defers cleanly if Open Connect already
#   dispatches `mzd-carrier`; never clobbers Open Connect or Mazda AIO).
# - Zero writes to bootloader, NOR, NAND, eMMC partitions, or OCOTP eFuses.

set -eu

USB_DIR="$(cd "$(dirname "$0")" && pwd)"
ROOT_DIR="/"
USE_ROOT=0
NO_REMOUNT=0

while [ $# -gt 0 ]; do
    case "$1" in
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a path" >&2; exit 2; }
            ROOT_DIR="$2"
            USE_ROOT=1
            shift 2
            ;;
        --no-remount)
            NO_REMOUNT=1
            shift
            ;;
        *)
            shift
            ;;
    esac
done

ROOT_PREFIX="${ROOT_DIR%/}"
LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
BOOTSTRAP_DIR="${USB_DIR}/mzd-bootstrap"
SUMS_FILE="${BOOTSTRAP_DIR}/SHA256SUMS"
CORE_FILES="mzd-bootstrap.sh mzd-bootstrap-lib.sh mzd-bootstrap-hook.sh mzd-bootstrap-hook-lib.sh"
OEM_ALL_FILES="mzd-oem-prompt.sh mzd-oem-prompt-http.sh mzd-oem-prompt-bundle.sh mzd-oem-prompt-opera.sh mzd-oem-prompt-actions.sh mzd-oem-prompt.js"

log_msg() {
    if [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ]; then
        printf '%s\n' "$1" >> "$LOG_FILE" 2>/dev/null || true
    fi
    printf '%s\n' "$1" || true
}

notify_cmu() {
    msg="$1"
    if [ "$ROOT_DIR" = "/" ] && [ -x /jci/tools/jci-dialog ] && [ ! -L /jci/tools/jci-dialog ]; then
        killall jci-dialog >/dev/null 2>&1 || true
        if [ ! -L /tmp/mzd-jci-dialog.log ] && [ ! -d /tmp/mzd-jci-dialog.log ]; then
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                /jci/tools/jci-dialog --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >/tmp/mzd-jci-dialog.log 2>&1 &
        else
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                /jci/tools/jci-dialog --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >&2 &
        fi
    fi
}

log_msg "=== mzd-boot Pre-59.00.502 USB Bootstrapper ==="

# 1. Refuse execution outside a verified Mazda Connect CMU rootfs
if [ ! -f "${ROOT_PREFIX}/jci/scripts/stage_1.sh" ] || [ -L "${ROOT_PREFIX}/jci/scripts/stage_1.sh" ]; then
    log_msg "ABORT: Not a Mazda Connect CMU rootfs (missing ${ROOT_PREFIX}/jci/scripts/stage_1.sh)"
    exit 1
fi
if [ ! -f "${ROOT_PREFIX}/jci/version.ini" ] || [ -L "${ROOT_PREFIX}/jci/version.ini" ]; then
    log_msg "ABORT: Missing ${ROOT_PREFIX}/jci/version.ini (refusing to run on unknown host)"
    exit 1
fi

FW_VER=$(awk -F= '
    /^[[:space:]]*(JCI_SW_VER|JCI_SWI_VERSION)[[:space:]]*=/ {
        v = $2
        gsub(/[[:space:]"\r]/, "", v)
        if (v != "") { print v; exit }
    }
' "${ROOT_PREFIX}/jci/version.ini" 2>/dev/null || true)
[ -n "$FW_VER" ] || FW_VER="unknown"
log_msg "DETECTED_FIRMWARE: $FW_VER"

for req_f in $CORE_FILES; do
    if [ ! -f "${BOOTSTRAP_DIR}/${req_f}" ] || [ -L "${BOOTSTRAP_DIR}/${req_f}" ]; then
        log_msg "ABORT: Missing or symlinked mzd-bootstrap script ($req_f) in $BOOTSTRAP_DIR"
        exit 1
    fi
done
if [ ! -f "$SUMS_FILE" ] || [ -L "$SUMS_FILE" ]; then
    log_msg "ABORT: Missing or symlinked SHA256SUMS in $BOOTSTRAP_DIR"
    exit 1
fi

# 2. Copy scripts into a 0700 tmpdir (FAT32 USB is often mounted noexec; closes TOCTOU!)
RUN_TMP="${TMPDIR:-/tmp}/mzd-usb-bootstrap.$$"
cleanup_usb() {
    rm -rf "$RUN_TMP" 2>/dev/null || true
}
trap cleanup_usb EXIT TERM INT HUP
umask 077
mkdir -p "$RUN_TMP"
cp -f "$SUMS_FILE" "$RUN_TMP/SHA256SUMS"
for f in $CORE_FILES; do
    cp -f "${BOOTSTRAP_DIR}/${f}" "$RUN_TMP/${f}"
done
for f in $OEM_ALL_FILES; do
    if [ -f "${BOOTSTRAP_DIR}/${f}" ] && [ ! -L "${BOOTSTRAP_DIR}/${f}" ]; then
        cp -f "${BOOTSTRAP_DIR}/${f}" "$RUN_TMP/${f}"
    fi
done

# 3. Verify payload SHA-256 checksums fail-closed on RAM copies
compute_sha256() {
    target="$1"
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$target" | awk '{print $1}'
    elif command -v openssl >/dev/null 2>&1; then
        openssl dgst -sha256 "$target" | awk '{print $NF}'
    elif command -v shasum >/dev/null 2>&1; then
        shasum -a 256 "$target" | awk '{print $1}'
    else
        return 1
    fi
}

SEEN_NAMES=" "
SEEN_CORE=0
SEEN_OEM=0
while IFS= read -r line || [ -n "$line" ]; do
    [ -n "$line" ] || continue
    exp_hash=$(printf '%s\n' "$line" | awk '{print $1}')
    fname=$(printf '%s\n' "$line" | awk '{print $2}')
    extra=$(printf '%s\n' "$line" | awk '{print $3}')
    if [ -n "$extra" ] || [ "${#exp_hash}" -ne 64 ]; then
        log_msg "ABORT: Malformed SHA256SUMS entry"
        exit 1
    fi
    case "$exp_hash" in
        *[!0-9a-f]*) log_msg "ABORT: Invalid hex digest in SHA256SUMS"; exit 1 ;;
    esac
    case "$SEEN_NAMES" in
        *" $fname "*) log_msg "ABORT: Duplicate filename in SHA256SUMS: $fname"; exit 1 ;;
    esac
    SEEN_NAMES="${SEEN_NAMES}${fname} "
    case "$fname" in
        mzd-bootstrap.sh|mzd-bootstrap-lib.sh|mzd-bootstrap-hook.sh|mzd-bootstrap-hook-lib.sh)
            SEEN_CORE=$((SEEN_CORE + 1))
            ;;
        mzd-oem-prompt.sh|mzd-oem-prompt-http.sh|mzd-oem-prompt-bundle.sh|mzd-oem-prompt-opera.sh|mzd-oem-prompt-actions.sh|mzd-oem-prompt.js)
            SEEN_OEM=$((SEEN_OEM + 1))
            ;;
        *)
            log_msg "ABORT: Unexpected filename in SHA256SUMS: $fname"
            exit 1
            ;;
    esac
    if [ ! -f "$RUN_TMP/$fname" ] || [ -L "$RUN_TMP/$fname" ]; then
        log_msg "ABORT: Missing staged payload for SHA256SUMS entry: $fname"
        exit 1
    fi
    if ! got_hash=$(compute_sha256 "$RUN_TMP/$fname"); then
        log_msg "ABORT: No SHA-256 verifier (sha256sum/openssl/shasum) available; failing closed"
        exit 1
    fi
    if [ "$got_hash" != "$exp_hash" ]; then
        log_msg "ABORT: SHA-256 mismatch for $fname"
        exit 1
    fi
done < "$RUN_TMP/SHA256SUMS"
if [ "$SEEN_CORE" -ne 4 ]; then
    log_msg "ABORT: SHA256SUMS missing required scripts"
    exit 1
fi
if [ "$SEEN_OEM" -ne 0 ] && [ "$SEEN_OEM" -ne 6 ]; then
    log_msg "ABORT: SHA256SUMS inconsistent OEM prompt entries ($SEEN_OEM/6)"
    exit 1
fi
log_msg "SHA256_VERIFY: PASS"

for f in $CORE_FILES; do
    chmod 700 "$RUN_TMP/${f}"
done

# 4. Run install or uninstall cleanly (zero word-splitting on paths with spaces)
ACTION="install"
if { [ -f "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ]; } \
    || { [ -f "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; }; then
    ACTION="uninstall"
fi
log_msg "ACTION: $ACTION"

run_bootstrap() {
    subcmd="$1"
    set -- "$RUN_TMP/mzd-bootstrap.sh" "$subcmd"
    [ "$subcmd" = "install" ] && set -- "$@" --upgrade-legacy
    [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
    [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
    sh "$@" 2>&1
}

if OUT=$(run_bootstrap "$ACTION"); then
    log_msg "$OUT"
    if [ "$ACTION" = "install" ]; then
        if VERIFY_OUT=$(run_bootstrap verify); then
            log_msg "$VERIFY_OUT"
            notify_cmu "mzd-boot installed. Remove USB, insert your mzd-boot SD/USB drive, and restart."
        else
            VRC=$?
            log_msg "$VERIFY_OUT"
            log_msg "USB_BOOTSTRAP_DONE: action=install status=verify_failed rc=$VRC"
            sync
            exit "$VRC"
        fi
    else
        notify_cmu "mzd-boot uninstalled. Stock Mazda Connect restored."
    fi
    sync
    log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=ok"
    exit 0
else
    RC=$?
    log_msg "$OUT"
    log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=error rc=$RC"
    sync
    exit "$RC"
fi
