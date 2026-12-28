#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Zero-Serial 74.00.324A+ OS-Agnostic FAT32 USB Bootstrap Entry Point
#
# Invoked automatically by stock Mazda Connect 74.00.324A+ via the MIT-licensed Kenatia
# `jci-autoupdate` + 0-byte `.up` trigger (strict N=1 USB partition match).
# Also supports `--root <DIR>` (or `MZD_USB_ROOT_DIR`), `--no-remount`, and `--no-reboot`
# (or `MZD_USB_NO_REBOOT=1`) for offline testing.
#
# Safety & co-residency guarantees:
# - Refuses execution on non-CMU hosts (requires `/jci/scripts/stage_1.sh` & `/jci/version.ini`).
# - On real CMU (`/`), requires UID 0 and removable `/tmp/mnt/sd[a-d]1/mzd-bootstrap` path.
# - Atomic single-instance lock + per-boot double-trigger suppression (safe if USB stays plugged in).
# - TOCTOU-free staging into 0700 RAM `/tmp` followed by fail-closed SHA256SUMS verification
#   (supports both `sha256sum` and stock 74.00.324A `openssl dgst -sha256`).
# - 100% side-by-side compatible with Open Connect (defers cleanly without modifying Open Connect
#   when Open Connect already dispatches `mzd-carrier`; clean `UNINSTALL_MZD_BOOTSTRAP`).
# - Zero writes to bootloader, NOR, NAND, eMMC partitions, or OCOTP eFuses.

set -eu

LC_ALL=C
export LC_ALL
umask 077

BOOTSTRAP_DIR="$(cd "$(dirname "$0")" && pwd -P)"
USB_DIR="$(dirname "$BOOTSTRAP_DIR")"
ROOT_DIR="${MZD_USB_ROOT_DIR:-/}"
USE_ROOT=0
NO_REMOUNT=0
NO_REBOOT="${MZD_USB_NO_REBOOT:-0}"
NO_PROMPT=0
PROMPT_FOREGROUND=0

if [ "$ROOT_DIR" != "/" ]; then
    USE_ROOT=1
    NO_REMOUNT=1
fi

while [ $# -gt 0 ]; do
    case "$1" in
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a path" >&2; exit 2; }
            ROOT_DIR="$2"
            USE_ROOT=1
            NO_REMOUNT=1
            shift 2
            ;;
        --no-remount)
            NO_REMOUNT=1
            shift
            ;;
        --no-reboot)
            NO_REBOOT=1
            shift
            ;;
        --no-prompt|--non-interactive)
            NO_PROMPT=1
            shift
            ;;
        --foreground)
            PROMPT_FOREGROUND=1
            shift
            ;;
        *)
            shift
            ;;
    esac
done

# Lock down PATH & system binaries strictly on live CMU (`/`), while allowing isolated
# mock hooks ONLY in offline `--root` tests (zero env-injection surface on live CMU).
if [ "$USE_ROOT" -eq 0 ]; then
    PATH="/sbin:/bin:/usr/sbin:/usr/bin"
    export PATH
    JCI_DIALOG_BIN="/jci/tools/jci-dialog"
    BOOT_STATE_FILE="/tmp/.mzd-boot-state"
    REBOOT_SLEEP_S=2
    REBOOT_CMD=""
    PROMPT_MODE="auto"
else
    JCI_DIALOG_BIN="${MZD_USB_JCI_DIALOG:-}"
    BOOT_STATE_FILE="${MZD_USB_BOOT_STATE_FILE:-${ROOT_DIR%/}/tmp/.mzd-boot-state}"
    REBOOT_SLEEP_S="${MZD_USB_REBOOT_SLEEP_S:-0}"
    REBOOT_CMD="${MZD_USB_REBOOT_CMD:-}"
    PROMPT_MODE="${MZD_USB_PROMPT_MODE:-auto}"
    if [ "${MZD_USB_PROMPT_FOREGROUND:-0}" = "1" ]; then
        PROMPT_FOREGROUND=1
    fi
fi
case "$REBOOT_SLEEP_S" in
    ""|*[!0-9]*) REBOOT_SLEEP_S=0 ;;
esac

ROOT_PREFIX="${ROOT_DIR%/}"
LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
SUMS_FILE="${BOOTSTRAP_DIR}/SHA256SUMS"
CORE_FILES="mzd-bootstrap.sh mzd-bootstrap-lib.sh mzd-bootstrap-hook.sh mzd-bootstrap-hook-lib.sh"
OEM_SH_FILES="mzd-oem-prompt.sh mzd-oem-prompt-http.sh mzd-oem-prompt-bundle.sh mzd-oem-prompt-opera.sh mzd-oem-prompt-actions.sh"
OEM_ALL_FILES="${OEM_SH_FILES} mzd-oem-prompt.js"
LOCK_DIR="${MZD_USB_LOCK_DIR:-/tmp/.mzd-usb-bootstrap.lock}"
LOCK_ACQUIRED=0
RUN_TMP=""
RAM_LOG=""

# BusyBox 1.19.2 `/usr/bin/printf ... >/dev/null` on Stock 74.00.324A returns exit code 1!
# Always persist to `$RAM_LOG` FIRST and guard stdout with `|| true` so `set -e` never aborts.
log_msg() {
    if [ -n "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$RAM_LOG" 2>/dev/null || true
    fi
    printf '%s\n' "$1" || true
}

# Flush buffered RAM log to USB stick. On Stock 74.00.324A, FAT32 USB drives automount
# read-only (`/tmp/mnt/sd[a-d]1`, `ro,noatime`), so briefly remount rw -> flush -> sync -> ro
# strictly on verified `/tmp/mnt/sd[a-d]1` when USE_ROOT=0 && NO_REMOUNT=0.
flush_usb_log() {
    [ -n "$RAM_LOG" ] && [ -s "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ] || return 0
    [ -d "$USB_DIR" ] && [ ! -L "$USB_DIR" ] || return 0
    [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ] || return 0

    usb_remounted=0
    usb_is_ro=0
    if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && [ -r /proc/mounts ]; then
        case "$USB_DIR" in
            /tmp/mnt/sd[a-d]1)
                usb_opts=$(awk -v mp="$USB_DIR" '$2 == mp { opts = $4 } END { print opts }' /proc/mounts 2>/dev/null || true)
                case ",$usb_opts," in
                    *,ro,*) usb_is_ro=1 ;;
                esac
                ;;
        esac
    fi

    if [ "$usb_is_ro" -eq 1 ]; then
        if mount -o remount,rw "$USB_DIR" 2>/dev/null; then
            usb_remounted=1
        fi
    fi

    if [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ]; then
        { cat "$RAM_LOG" >> "$LOG_FILE"; } 2>/dev/null || true
    fi
    if [ "$USE_ROOT" -eq 0 ]; then
        sync 2>/dev/null || true
    fi
    if [ "$usb_remounted" -eq 1 ]; then
        mount -o remount,ro "$USB_DIR" 2>/dev/null || true
    fi
}

notify_cmu() {
    msg="$1"
    [ -n "$JCI_DIALOG_BIN" ] && [ -x "$JCI_DIALOG_BIN" ] && [ ! -L "$JCI_DIALOG_BIN" ] || return 0
    if [ "$USE_ROOT" -eq 0 ]; then
        killall jci-dialog >/dev/null 2>&1 || true
        if [ ! -L /tmp/mzd-jci-dialog.log ] && [ ! -d /tmp/mzd-jci-dialog.log ]; then
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                "$JCI_DIALOG_BIN" --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >/tmp/mzd-jci-dialog.log 2>&1 &
        else
            XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
                "$JCI_DIALOG_BIN" --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >&2 &
        fi
    else
        XDG_RUNTIME_DIR="${XDG_RUNTIME_DIR:-/tmp}" \
            "$JCI_DIALOG_BIN" --info --title="mzd-boot" --text="$msg" --no-cancel </dev/null >/dev/null 2>&1 || true
    fi
}

has_live_cd_payloads() {
    [ -f "${USB_DIR}/cmu-boot.toml" ] && [ ! -L "${USB_DIR}/cmu-boot.toml" ] \
        && { { [ -f "${USB_DIR}/mzd-carrier" ] && [ ! -L "${USB_DIR}/mzd-carrier" ]; } \
             || { [ -f "${USB_DIR}/greenlight-boot" ] && [ ! -L "${USB_DIR}/greenlight-boot" ]; }; }
}

has_unfinished_recovery_journal() {
    rj="${USB_DIR}/MZD_RECOVERY/journal.toml"
    [ -f "$rj" ] && [ ! -L "$rj" ] || return 1
    rj_sz=$(wc -c < "$rj" 2>/dev/null | tr -d ' \t\r\n')
    case "$rj_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    [ "$rj_sz" -gt 0 ] && [ "$rj_sz" -le 16384 ] || return 1
    awk '
        /^[[:space:]]*#/ { next }
        /^[[:space:]]*stage[[:space:]]*=[[:space:]]*"/ {
            s = $0
            sub(/^[[:space:]]*stage[[:space:]]*=[[:space:]]*"/, "", s)
            sub(/".*/, "", s)
            if (s ~ /^(install|uninstall)_[a-z0-9_]+$/) found = 1
            exit
        }
        END { exit(found ? 0 : 1) }
    ' "$rj" 2>/dev/null
}

is_fresh_install_output() {
    case "$1" in
        *MZD_BOOTSTRAP_INSTALLED*|*MZD_BOOTSTRAP_UPGRADED*|*MZD_BOOTSTRAP_REPAIRED*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

is_already_installed_output() {
    case "$1" in
        *ALREADY_INSTALLED*)
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

boot_state_absent() {
    [ ! -f "$BOOT_STATE_FILE" ] && [ ! -L "$BOOT_STATE_FILE" ]
}

do_cmu_reboot() {
    if [ "$USE_ROOT" -eq 0 ]; then
        sync 2>/dev/null || true
        reboot 2>/dev/null || resetboard 2>/dev/null || true
    elif [ -n "$REBOOT_CMD" ] && [ -x "$REBOOT_CMD" ] && [ ! -L "$REBOOT_CMD" ]; then
        "$REBOOT_CMD" >/dev/null 2>&1 || true
    fi
}

cleanup_run() {
    trap '' EXIT TERM INT HUP
    flush_usb_log
    if [ -n "$RAM_LOG" ]; then
        rm -f "$RAM_LOG" 2>/dev/null || true
        RAM_LOG=""
    fi
    [ -n "$RUN_TMP" ] && rm -rf "$RUN_TMP" 2>/dev/null || true
    RUN_TMP=""
    if [ "$LOCK_ACQUIRED" -eq 1 ]; then
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_ACQUIRED=0
    fi
}
trap cleanup_run EXIT TERM INT HUP

# Atomic single-instance guard (POSIX `mkdir` — works on every BusyBox without flock)
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    exit 0
fi
LOCK_ACQUIRED=1

# Determine install vs uninstall action (accepts neutral UNINSTALL_MZD_BOOTSTRAP and legacy marker)
ACTION="install"
if { [ -f "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_MZD_BOOTSTRAP" ]; } \
    || { [ -f "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] && [ ! -L "${USB_DIR}/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; }; then
    ACTION="uninstall"
fi

# Per-boot double-trigger suppression (prevents jci-autoupdate re-scans while USB remains plugged in)
STAMP_FILE="${MZD_USB_RUN_STAMP:-}"
if [ -z "$STAMP_FILE" ] && [ "$USE_ROOT" -eq 0 ]; then
    STAMP_FILE="/tmp/.mzd-usb-bootstrap.${ACTION}.done"
fi
if [ -n "$STAMP_FILE" ] && [ -f "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
    exit 0
fi

# Initialize private 0600 RAM log inside the atomic 0700 LOCK_DIR only after double-trigger check passes
RAM_LOG="${LOCK_DIR}/run.log"
: > "$RAM_LOG" 2>/dev/null || RAM_LOG=""

log_msg "=== mzd-boot Zero-Serial USB Bootstrapper (jci-autoupdate) ==="

# 1. On real CMU (`/`), enforce root UID 0 and removable `/tmp/mnt/sd[a-d]1/mzd-bootstrap` path
if [ "$USE_ROOT" -eq 0 ]; then
    if [ "$(id -u)" != "0" ]; then
        log_msg "ABORT: Requires root UID 0 on live CMU"
        exit 1
    fi
    case "$BOOTSTRAP_DIR" in
        /tmp/mnt/sd[a-d]1/mzd-bootstrap) ;;
        *)
            log_msg "ABORT: Refusing execution outside /tmp/mnt/sd[a-d]1/mzd-bootstrap ($BOOTSTRAP_DIR)"
            exit 1
            ;;
    esac
fi

# 2. Refuse execution outside a verified Mazda Connect CMU rootfs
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

SUMS_SZ=$(wc -c < "$SUMS_FILE" 2>/dev/null | tr -d ' \t\r\n')
case "$SUMS_SZ" in
    ""|*[!0-9]*) log_msg "ABORT: Unreadable SHA256SUMS size"; exit 1 ;;
esac
if [ "$SUMS_SZ" -le 0 ] || [ "$SUMS_SZ" -gt 65536 ]; then
    log_msg "ABORT: Invalid SHA256SUMS size ($SUMS_SZ bytes)"
    exit 1
fi

# 3. Copy payloads into 0700 RAM temp dir FIRST (FAT32 USB may be noexec; closes TOCTOU!)
RUN_TMP="${TMPDIR:-/tmp}/mzd-usb-run.$$"
rm -rf "$RUN_TMP" 2>/dev/null || true
mkdir -p "$RUN_TMP"
chmod 700 "$RUN_TMP"
cp -f "$SUMS_FILE" "$RUN_TMP/SHA256SUMS"
for f in $CORE_FILES; do
    cp -f "${BOOTSTRAP_DIR}/${f}" "$RUN_TMP/${f}"
done
for f in $OEM_ALL_FILES; do
    if [ -f "${BOOTSTRAP_DIR}/${f}" ] && [ ! -L "${BOOTSTRAP_DIR}/${f}" ]; then
        cp -f "${BOOTSTRAP_DIR}/${f}" "$RUN_TMP/${f}"
    fi
done

# 4. Fail-closed SHA-256 verification on the staged RAM copies (supports sha256sum, openssl, shasum)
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
        log_msg "ABORT: SHA-256 mismatch for $fname (expected=$exp_hash got=$got_hash)"
        exit 1
    fi
done < "$RUN_TMP/SHA256SUMS"

if [ "$SEEN_CORE" -ne 4 ]; then
    log_msg "ABORT: SHA256SUMS missing required mzd-bootstrap scripts"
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
if [ "$SEEN_OEM" -eq 6 ]; then
    for f in $OEM_SH_FILES; do
        chmod 700 "$RUN_TMP/${f}"
    done
    chmod 600 "$RUN_TMP/mzd-oem-prompt.js"
fi
log_msg "ACTION: $ACTION"

# 4b. Phase 4 Stock Mazda Native OEM Opera 3-Button Prompt (`Cancel` · `Try` · `Install`)
#     Activates on verified OS USB sticks (`cmu-boot.toml` + carrier) when Opera DBus is
#     available (always on Stock 74.00.324A live CMU, or in offline `--root` tests when
#     `MZD_USB_PROMPT_MODE=oem` or `${ROOT_PREFIX}/tmp/dbus_hmi_socket` is present).
#     Detaches cleanly via `/usr/bin/setsid` so `jci-autoupdate` (`L_jciUpdateS`) returns
#     immediately without blocking future USB events!
should_launch_oem_prompt() {
    [ "$ACTION" = "install" ] || return 1
    [ "$NO_PROMPT" -eq 0 ] || return 1
    [ "$SEEN_OEM" -eq 6 ] || return 1
    if ! has_live_cd_payloads && ! has_unfinished_recovery_journal; then
        return 1
    fi
    if [ "$PROMPT_MODE" = "none" ]; then
        return 1
    fi
    if [ "$USE_ROOT" -eq 0 ]; then
        [ -x /usr/bin/dbus-send ] && [ ! -L /usr/bin/dbus-send ] && return 0
        return 1
    fi
    if [ "$PROMPT_MODE" = "oem" ] || [ -e "${ROOT_PREFIX}/tmp/dbus_hmi_socket" ]; then
        return 0
    fi
    return 1
}

if should_launch_oem_prompt; then
    set -- "$RUN_TMP/mzd-oem-prompt.sh" \
        --usb-dir "$USB_DIR" \
        --work-dir "$RUN_TMP" \
        --lock-dir "$LOCK_DIR" \
        --bootstrap-cli "$RUN_TMP/mzd-bootstrap.sh" \
        --bootstrap-hook "$RUN_TMP/mzd-bootstrap-hook.sh" \
        --prompt-js "$RUN_TMP/mzd-oem-prompt.js"
    [ -n "$STAMP_FILE" ] && set -- "$@" --stamp-file "$STAMP_FILE"
    [ "$USE_ROOT" -eq 1 ] && set -- "$@" --root "$ROOT_DIR"
    [ "$NO_REMOUNT" -eq 1 ] && set -- "$@" --no-remount
    [ "$NO_REBOOT" -eq 1 ] && set -- "$@" --no-reboot

    if [ "$PROMPT_FOREGROUND" -eq 1 ]; then
        log_msg "OEM_PROMPT_LAUNCH: mode=foreground"
        flush_usb_log
        if [ -n "$RAM_LOG" ]; then
            rm -f "$RAM_LOG" 2>/dev/null || true
            RAM_LOG=""
        fi
        # Child owns RUN_TMP and LOCK_DIR cleanup cleanly.
        RUN_TMP=""
        LOCK_ACQUIRED=0
        sh "$@"
        exit $?
    fi

    log_msg "OEM_PROMPT_LAUNCH: mode=detached_setsid"
    flush_usb_log
    if [ -n "$RAM_LOG" ]; then
        rm -f "$RAM_LOG" 2>/dev/null || true
        RAM_LOG=""
    fi
    # Redirect detached child to a regular 0600 file inside $RUN_TMP (NOT >/dev/null, where
    # Stock BusyBox 1.19.2 `printf` returns rc=1!) and hand off RUN_TMP & LOCK_DIR ownership.
    DETACHED_OUT="${RUN_TMP}/detached.out"
    ( umask 077 && : > "$DETACHED_OUT" ) 2>/dev/null || true
    RUN_TMP=""
    LOCK_ACQUIRED=0
    trap - EXIT
    trap ':' HUP INT TERM
    if command -v setsid >/dev/null 2>&1; then
        setsid sh "$@" </dev/null >"$DETACHED_OUT" 2>&1 &
    else
        sh "$@" </dev/null >"$DETACHED_OUT" 2>&1 &
    fi
    exit 0
fi

# 5. Execute reversible installer / uninstaller + strict post-install verify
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
    SHOULD_REBOOT=0
    if [ "$ACTION" = "install" ]; then
        if VERIFY_OUT=$(run_bootstrap verify); then
            log_msg "$VERIFY_OUT"
            if has_live_cd_payloads; then
                if is_fresh_install_output "$OUT"; then
                    if boot_state_absent && [ "$NO_REBOOT" != "1" ]; then
                        SHOULD_REBOOT=1
                    else
                        if ! boot_state_absent; then
                            log_msg "AUTO_REBOOT_SKIPPED: boot_state_present"
                        else
                            log_msg "AUTO_REBOOT_SKIPPED: no_reboot_flag"
                        fi
                        notify_cmu "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot."
                    fi
                elif is_already_installed_output "$OUT"; then
                    if boot_state_absent; then
                        notify_cmu "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot."
                    else
                        log_msg "NOTIFY_SKIPPED: already_installed and boot_state_present"
                    fi
                else
                    if boot_state_absent; then
                        notify_cmu "mzd-boot is ready. Hold Back+Nav+Mute for 10s, or restart after 60s off, to boot."
                    fi
                fi
            else
                if boot_state_absent; then
                    notify_cmu "mzd-boot installed! Unplug USB, insert your mzd-boot SD/USB drive & restart after 60s off."
                fi
            fi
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
    if [ -n "$STAMP_FILE" ] && [ ! -L "$STAMP_FILE" ]; then
        printf '%s\n' "$ACTION" > "$STAMP_FILE" 2>/dev/null || true
    fi
    if [ "$SHOULD_REBOOT" -eq 1 ]; then
        log_msg "AUTO_REBOOT: fresh_install=1 live_cd=1 -> rebooting into mzd-boot OS"
        log_msg "USB_BOOTSTRAP_DONE: action=$ACTION status=ok"
        notify_cmu "mzd-boot installed! Rebooting..."
        flush_usb_log
        if [ -n "$RAM_LOG" ]; then
            rm -f "$RAM_LOG" 2>/dev/null || true
            RAM_LOG=""
        fi
        if [ "$REBOOT_SLEEP_S" -gt 0 ] && command -v sleep >/dev/null 2>&1; then
            sleep "$REBOOT_SLEEP_S"
        fi
        sync 2>/dev/null || true
        do_cmu_reboot
        exit 0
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
