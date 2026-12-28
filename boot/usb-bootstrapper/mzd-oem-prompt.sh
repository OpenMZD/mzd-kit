#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot Phase 4 — Stock Mazda Connect Gen-1 Native OEM Opera 3-Button USB Prompt
#
# Runs detached (via `setsid`) on Stock Mazda Connect 74.00.324A+ so `jci-autoupdate`
# returns immediately without blocking `L_jciUpdateS`.
#
# Safety & co-residency guarantees:
# - Strictly BusyBox 1.20 POSIX `/bin/sh` (zero `local`, zero `[[`, zero GNU-only flags).
# - Verifies USB `cmu-boot.toml` + SHA-256 via staged `mzd-carrier verify` BEFORE showing
#   any UI (music/charging/corrupt USB sticks stay 100% silent).
# - Displays Mazda's real native OEM Opera `Dialog3Ctrl` (`<Name> on USB` -> `Cancel` ·
#   `Try` · `Install`), supporting BOTH Commander knob (ghost-touch immune!) AND touch.
# - Never interrupts safety contexts (`backupparking` / `phone` / `mobile911`) and cleanly
#   brings Opera forward when Stock CarPlay / Android Auto is in foreground.
# - `Cancel` = zero writes, zero reboot; `Try` = warm-kexec live from USB (zero flash
#   writes, FMVSS 111 Reverse guarded); `Install` = parked + Reverse + voltage checks ->
#   Direct Stage 2 handoff or reversible Mode-A bootstrap install.

set -eu

LC_ALL=C
export LC_ALL
umask 077

SELF_DIR="$(cd "$(dirname "$0")" && pwd -P)"
SELF_SCRIPT="${SELF_DIR}/$(basename "$0")"

require_prompt_module() {
    mod_path="${SELF_DIR}/${1}"
    if [ ! -f "$mod_path" ] || [ -L "$mod_path" ]; then
        echo "OEM_PROMPT_ABORT: missing_module=${1}" >&2
        exit 1
    fi
}

# ---------------------------------------------------------------------------
# Pure POSIX helpers (shared by both controller & per-connection HTTP handler)
# ---------------------------------------------------------------------------

trim_cr() {
    printf '%s' "$1" | tr -d '\r'
}

json_escape() {
    printf '%s' "$1" | awk '
        BEGIN { ORS = "" }
        {
            if (NR > 1) printf "\\n"
            gsub(/\\/, "\\\\")
            gsub(/"/, "\\\"")
            printf "%s", $0
        }
    '
}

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

file_size_bytes() {
    wc -c < "$1" 2>/dev/null | tr -d ' \t\r\n'
}

# Portable POSIX liveness check rejecting exited zombie ('Z') background children
# (since `kill -0` returns 0 on unwaited zombies on Linux and macOS!).
pid_alive() {
    p="$1"
    [ -n "$p" ] || return 1
    kill -0 "$p" 2>/dev/null || return 1
    if [ -r "/proc/${p}/stat" ]; then
        st=$(awk '{ sub(/.*\)[[:space:]]*/, ""); print $1; exit }' "/proc/${p}/stat" 2>/dev/null || true)
        [ "$st" != "Z" ] || return 1
    elif command -v ps >/dev/null 2>&1; then
        st=$(ps -o stat= -p "$p" 2>/dev/null | tr -d ' \t\r\n' || true)
        case "$st" in
            ""|Z*) return 1 ;;
        esac
    fi
    return 0
}

# FMVSS 111 Reverse check (returns 0 = Reverse engaged / fail-closed, 1 = NOT in Reverse).
# Exact polarity parity with mzd-bootstrap-hook.sh::is_reverse_clear & mzd-carrier:
#   - Stock `/sys/class/gpio/Reverse/value` & `/sys/devices/virtual/gpio/Reverse/value`: active_low=1
#   - Hardware `/sys/class/gpio/gpio43/value`: active_low=0 (honors sibling `active_low` if readable)
#   - Fails CLOSED (`return 0`) on corrupt values, and on live CMU (`fail_closed=1`) if missing!
is_reverse_engaged() {
    rev_override="${1:-}"
    rev_root="${2:-/}"
    rev_fail_closed="${3:-1}"
    rev_prefix="${rev_root%/}"
    if [ -n "$rev_override" ]; then
        gpio_cands="$rev_override"
    else
        gpio_cands="${rev_prefix}/sys/class/gpio/Reverse/value ${rev_prefix}/sys/devices/virtual/gpio/Reverse/value ${rev_prefix}/sys/class/gpio/gpio43/value"
    fi
    found_any=0
    for gval in $gpio_cands; do
        [ -r "$gval" ] || continue
        found_any=1
        raw_val=$(head -n 1 "$gval" 2>/dev/null | tr -d ' \t\r\n' || true)
        case "$raw_val" in
            0|1) ;;
            *) return 0 ;;
        esac
        gdir=$(dirname "$gval")
        al_file="${gdir}/active_low"
        active_low=""
        if [ -r "$al_file" ]; then
            al_raw=$(head -n 1 "$al_file" 2>/dev/null | tr -d ' \t\r\n' || true)
            case "$al_raw" in
                0|1) active_low="$al_raw" ;;
                *) return 0 ;;
            esac
        else
            gparent=$(basename "$gdir")
            case "$gparent" in
                gpio[0-9]*)
                    gnum=${gparent#gpio}
                    case "$gnum" in
                        ""|*[!0-9]*) active_low=1 ;;
                        *) active_low=0 ;;
                    esac
                    ;;
                *) active_low=1 ;;
            esac
        fi
        if [ "$active_low" = "1" ]; then
            [ "$raw_val" = "1" ] && return 1
            return 0
        else
            [ "$raw_val" = "0" ] && return 1
            return 0
        fi
    done
    if [ "$found_any" -eq 0 ] && [ "$rev_fail_closed" = "1" ]; then
        return 0
    fi
    return 1
}

# Battery voltage check (returns 0 = OK or unavailable, 1 = too low < 11.0 V).
check_battery_voltage() {
    v_override="${1:-}"
    v_root="${2:-/}"
    v_prefix="${v_root%/}"
    v_file=""
    if [ -n "$v_override" ]; then
        v_file="$v_override"
    else
        for cand in "${v_prefix}"/sys/class/power_supply/*/voltage_now; do
            if [ -r "$cand" ] && [ ! -L "$cand" ]; then
                v_file="$cand"
                break
            fi
        done
    fi
    [ -n "$v_file" ] || return 0
    [ -r "$v_file" ] || return 1
    uv=$(head -n 1 "$v_file" 2>/dev/null | tr -d ' \t\r\n' || true)
    case "$uv" in
        ""|*[!0-9]*) return 1 ;;
    esac
    # Minimum 11.00 V (11000000 uV) for safe internal flash writes.
    if [ "$uv" -lt 11000000 ]; then
        return 1
    fi
    return 0
}

if [ "${1:-}" = "--http-handler-only" ]; then
    [ $# -ge 2 ] || exit 2
    require_prompt_module "mzd-oem-prompt-http.sh"
    # shellcheck source=boot/usb-bootstrapper/mzd-oem-prompt-http.sh
    . "${SELF_DIR}/mzd-oem-prompt-http.sh"
    run_http_handler "$2"
    exit 0
fi

# ---------------------------------------------------------------------------
# Main controller mode
# ---------------------------------------------------------------------------
require_prompt_module "mzd-oem-prompt-bundle.sh"
# shellcheck source=boot/usb-bootstrapper/mzd-oem-prompt-bundle.sh
. "${SELF_DIR}/mzd-oem-prompt-bundle.sh"
require_prompt_module "mzd-oem-prompt-opera.sh"
# shellcheck source=boot/usb-bootstrapper/mzd-oem-prompt-opera.sh
. "${SELF_DIR}/mzd-oem-prompt-opera.sh"
require_prompt_module "mzd-oem-prompt-actions.sh"
# shellcheck source=boot/usb-bootstrapper/mzd-oem-prompt-actions.sh
. "${SELF_DIR}/mzd-oem-prompt-actions.sh"

USB_DIR=""
ROOT_DIR="/"
USE_ROOT=0
NO_REMOUNT=0
NO_REBOOT=0
WORK_DIR=""
LOCK_DIR=""
BOOTSTRAP_CLI=""
BOOTSTRAP_HOOK=""
PROMPT_JS="${SELF_DIR}/mzd-oem-prompt.js"
STAMP_FILE=""
PORT="15567"
WAIT_TIMEOUT_S="120"

while [ $# -gt 0 ]; do
    case "$1" in
        --usb-dir)
            [ $# -ge 2 ] || { echo "ERROR: --usb-dir requires a path" >&2; exit 2; }
            USB_DIR="$2"
            shift 2
            ;;
        --root)
            [ $# -ge 2 ] || { echo "ERROR: --root requires a path" >&2; exit 2; }
            ROOT_DIR="$2"
            USE_ROOT=1
            NO_REMOUNT=1
            shift 2
            ;;
        --work-dir)
            [ $# -ge 2 ] || { echo "ERROR: --work-dir requires a path" >&2; exit 2; }
            WORK_DIR="$2"
            shift 2
            ;;
        --lock-dir)
            [ $# -ge 2 ] || { echo "ERROR: --lock-dir requires a path" >&2; exit 2; }
            LOCK_DIR="$2"
            shift 2
            ;;
        --bootstrap-cli)
            [ $# -ge 2 ] || { echo "ERROR: --bootstrap-cli requires a path" >&2; exit 2; }
            BOOTSTRAP_CLI="$2"
            shift 2
            ;;
        --bootstrap-hook)
            [ $# -ge 2 ] || { echo "ERROR: --bootstrap-hook requires a path" >&2; exit 2; }
            # shellcheck disable=SC2034 # Accepted CLI flag for run.sh compatibility
            BOOTSTRAP_HOOK="$2"
            shift 2
            ;;
        --prompt-js)
            [ $# -ge 2 ] || { echo "ERROR: --prompt-js requires a path" >&2; exit 2; }
            PROMPT_JS="$2"
            shift 2
            ;;
        --stamp-file)
            [ $# -ge 2 ] || { echo "ERROR: --stamp-file requires a path" >&2; exit 2; }
            STAMP_FILE="$2"
            shift 2
            ;;
        --port)
            [ $# -ge 2 ] || { echo "ERROR: --port requires a port" >&2; exit 2; }
            PORT="$2"
            shift 2
            ;;
        --timeout-s)
            [ $# -ge 2 ] || { echo "ERROR: --timeout-s requires seconds" >&2; exit 2; }
            WAIT_TIMEOUT_S="$2"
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
        *)
            shift
            ;;
    esac
done

case "$PORT" in
    ""|*[!0-9]*) PORT="15567" ;;
esac
case "$WAIT_TIMEOUT_S" in
    ""|*[!0-9]*) WAIT_TIMEOUT_S="120" ;;
esac

ROOT_PREFIX="${ROOT_DIR%/}"

# Lock down binary & hardware paths on live CMU (`USE_ROOT=0`), allowing offline mock
# overrides STRICTLY when `--root` is used (zero env-injection surface on live CMU).
if [ "$USE_ROOT" -eq 0 ]; then
    PATH="/sbin:/bin:/usr/sbin:/usr/bin"
    export PATH
    DBUS_SEND_BIN="/usr/bin/dbus-send"
    DBUS_SOCKET="/tmp/dbus_hmi_socket"
    TCPSVD_BIN="/bin/busybox"
    TCPSVD_IS_BB=1
    REV_OVERRIDE=""
    VOLT_OVERRIDE=""
    FFX00_DEV="/dev/ffx00"
    BOOT1_DEV="/dev/mmcblk0boot1"
    MBR_DEV="/dev/mmcblk0"
    P1_DEV="/dev/mmcblk0p1"
    P1_DIR="/tmp/mnt/resources"
    P3_DEV="/dev/mmcblk0p3"
    P3_DIR="/tmp/mzd-p3"
    MIN_SCRATCH_BYTES="3221225472"
    MOCK_CHOICE=""
    MOCK_MOVING="0"
    REBOOT_CMD=""
    OPERA_WAIT_S=60
    OPERA_FETCH_WAIT_S=4
    ERROR_HOLD_S=3
    REV_FAIL_CLOSED="1"
    LAST_RAM_LOG="/tmp/mzd-oem-prompt-last.log"
else
    DBUS_SEND_BIN="${MZD_OEM_DBUS_SEND:-}"
    DBUS_SOCKET="${MZD_OEM_DBUS_SOCKET:-${ROOT_PREFIX}/tmp/dbus_hmi_socket}"
    TCPSVD_BIN="${MZD_OEM_TCPSVD:-}"
    TCPSVD_IS_BB=0
    REV_OVERRIDE="${MZD_OEM_REVERSE_GPIO:-}"
    VOLT_OVERRIDE="${MZD_OEM_VOLTAGE_FILE:-}"
    FFX00_DEV="${MZD_OEM_FFX00_TARGET:-}"
    BOOT1_DEV="${MZD_OEM_BOOT1_TARGET:-}"
    MBR_DEV="${MZD_OEM_MBR_TARGET:-}"
    P1_DEV="${MZD_OEM_P1_TARGET:-/dev/mmcblk0p1}"
    P1_DIR="${MZD_OEM_P1_DIR:-}"
    # shellcheck disable=SC2034 # Reserved for P3 partition parity
    P3_DEV="${MZD_OEM_P3_TARGET:-}"
    P3_DIR="${MZD_OEM_P3_DIR:-}"
    MIN_SCRATCH_BYTES="${MZD_OEM_MIN_SCRATCH_BYTES:-1048576}"
    MOCK_CHOICE="${MZD_OEM_MOCK_CHOICE:-}"
    MOCK_MOVING="${MZD_OEM_MOCK_MOVING:-0}"
    REBOOT_CMD="${MZD_USB_REBOOT_CMD:-}"
    OPERA_WAIT_S="${MZD_OEM_OPERA_WAIT_S:-0}"
    OPERA_FETCH_WAIT_S="${MZD_OEM_FETCH_WAIT_S:-0}"
    ERROR_HOLD_S="${MZD_OEM_ERROR_HOLD_S:-0}"
    REV_FAIL_CLOSED="${MZD_OEM_REV_FAIL_CLOSED:-0}"
    LAST_RAM_LOG="${MZD_OEM_LAST_LOG:-}"
fi
case "$OPERA_WAIT_S" in
    ""|*[!0-9]*) OPERA_WAIT_S=0 ;;
esac
case "$OPERA_FETCH_WAIT_S" in
    ""|*[!0-9]*) OPERA_FETCH_WAIT_S=0 ;;
esac
case "$ERROR_HOLD_S" in
    ""|*[!0-9]*) ERROR_HOLD_S=0 ;;
esac

LOG_FILE=""
RAM_LOG=""
TCPSVD_PID=""
USB_TRY_REMOUNTED=0
P3_MOUNTED_BY_PROMPT=0

mount_has_opt() {
    target="$1"
    opt="$2"
    [ -r /proc/mounts ] || return 1
    awk -v m="$target" -v o="$opt" '
        $2 == m {
            n = split($4, a, ",")
            for (i = 1; i <= n; i++) if (a[i] == o) { found = 1; exit }
        }
        END { exit(found ? 0 : 1) }
    ' /proc/mounts 2>/dev/null
}

# BusyBox 1.19.2 `/usr/bin/printf ... >/dev/null` on Stock 74.00.324A returns exit code 1!
# Always persist to `$RAM_LOG` (and `$LAST_RAM_LOG` on live CMU) FIRST and guard stdout
# with `|| true` so `set -e` never aborts.
log_msg() {
    if [ -n "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ] && [ ! -d "$RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$RAM_LOG" 2>/dev/null || true
    fi
    if [ -n "$LAST_RAM_LOG" ] && [ ! -L "$LAST_RAM_LOG" ] && [ ! -d "$LAST_RAM_LOG" ]; then
        printf '%s\n' "$1" >> "$LAST_RAM_LOG" 2>/dev/null || true
    fi
    printf '%s\n' "$1" || true
}

flush_usb_log() {
    [ -n "$RAM_LOG" ] && [ -s "$RAM_LOG" ] && [ ! -L "$RAM_LOG" ] || return 0
    if [ -n "$USB_DIR" ] && [ -d "$USB_DIR" ] && [ ! -L "$USB_DIR" ] \
        && [ -n "$LOG_FILE" ] && [ ! -L "$LOG_FILE" ] && [ ! -d "$LOG_FILE" ]; then
        usb_remounted=0
        usb_is_ro=0
        if [ "$USE_ROOT" -eq 0 ] && [ "$NO_REMOUNT" -eq 0 ] && [ -r /proc/mounts ]; then
            case "$USB_DIR" in
                /tmp/mnt/sd[a-d]1)
                    if mount_has_opt "$USB_DIR" "ro"; then
                        usb_is_ro=1
                    fi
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
    fi
    : > "$RAM_LOG" 2>/dev/null || true
}

cleanup_prompt() {
    trap '' EXIT TERM INT HUP
    if [ -n "$WORK_DIR" ] && [ -d "$WORK_DIR" ] && [ ! -L "$WORK_DIR" ]; then
        : > "$WORK_DIR/closed" 2>/dev/null || true
    fi
    if [ -n "$TCPSVD_PID" ]; then
        kill "$TCPSVD_PID" 2>/dev/null || true
        wait "$TCPSVD_PID" 2>/dev/null || true
        TCPSVD_PID=""
    fi
    if [ "$P3_MOUNTED_BY_PROMPT" -eq 1 ] && [ -n "$P3_DIR" ]; then
        sync 2>/dev/null || true
        umount "$P3_DIR" 2>/dev/null || true
        P3_MOUNTED_BY_PROMPT=0
    fi
    if [ "$USB_TRY_REMOUNTED" -eq 1 ] && [ -n "$USB_DIR" ]; then
        sync 2>/dev/null || true
        mount -o remount,ro "$USB_DIR" 2>/dev/null || true
        USB_TRY_REMOUNTED=0
    fi
    if [ "$USE_ROOT" -eq 0 ] && mount_has_opt "/tmp/mnt/data_persist" "ro"; then
        mount -o remount,rw /tmp/mnt/data_persist 2>/dev/null || true
    fi
    flush_usb_log
    if [ -n "$WORK_DIR" ] && [ ! -L "$WORK_DIR" ]; then
        rm -rf "$WORK_DIR" 2>/dev/null || true
    fi
    if [ -n "$LOCK_DIR" ] && [ ! -L "$LOCK_DIR" ]; then
        rm -f "$LOCK_DIR/run.log" 2>/dev/null || true
        rmdir "$LOCK_DIR" 2>/dev/null || true
    fi
}
trap cleanup_prompt EXIT TERM INT HUP

if [ -z "$USB_DIR" ] || [ ! -d "$USB_DIR" ] || [ -L "$USB_DIR" ]; then
    echo "OEM_PROMPT_ABORT: missing or symlinked --usb-dir" >&2
    exit 1
fi

if [ "$USE_ROOT" -eq 0 ]; then
    if [ "$(id -u)" != "0" ]; then
        echo "OEM_PROMPT_ABORT: requires UID 0 on live CMU" >&2
        exit 1
    fi
    case "$USB_DIR" in
        /tmp/mnt/sd[a-d]1) ;;
        *)
            echo "OEM_PROMPT_ABORT: refusing USB path outside /tmp/mnt/sd[a-d]1 ($USB_DIR)" >&2
            exit 1
            ;;
    esac
fi

if [ -z "$WORK_DIR" ]; then
    WORK_DIR="${TMPDIR:-/tmp}/mzd-oem-prompt.$$"
    rm -rf "$WORK_DIR" 2>/dev/null || true
    mkdir -p "$WORK_DIR"
    chmod 700 "$WORK_DIR"
else
    if [ ! -d "$WORK_DIR" ] || [ -L "$WORK_DIR" ]; then
        echo "OEM_PROMPT_ABORT: invalid --work-dir" >&2
        WORK_DIR=""
        exit 1
    fi
fi

LOG_FILE="${USB_DIR}/mzd-bootstrap-install.log"
RAM_LOG="${WORK_DIR}/oem-prompt.log"
( umask 077 && : > "$RAM_LOG" ) 2>/dev/null || true
if [ -n "$LAST_RAM_LOG" ] && [ ! -L "$LAST_RAM_LOG" ] && [ ! -d "$LAST_RAM_LOG" ]; then
    ( umask 077 && : > "$LAST_RAM_LOG" ) 2>/dev/null || true
fi

detect_recovery_and_verify_bundle
prepare_prompt_session_and_wait
execute_oem_choice
