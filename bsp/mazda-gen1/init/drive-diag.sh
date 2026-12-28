#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Opt-In Single-USB Flight-Recorder & Auto-Diagnostic Collector
#
# Strictly opt-in & fail-closed:
#   - Fixed-target mode: armed ONLY when the boot FAT32 USB partition (MZD_BOOT_DEV) contains
#     a regular non-symlink marker file named `MZD_DRIVE_DIAG` at its root (probed ONCE RO;
#     exits 0 with ZERO writes on normal production drives!).
#   - Hotplug `--auto-scan` mode (Path A): stays 100% DORMANT in a pure-shell `sleep 5` watch
#     (caching probed `(dev, size, model)` tuples and skipping `size == 0` empty readers — ZERO
#     `dd|od|awk`, ZERO `iw`/`wlcore` debugfs, ZERO `bluetoothctl`/`i2cdump`, ZERO storage
#     writes!) until a removable FAT32 USB/SD carrying regular non-symlink `MZD_DRIVE_DIAG`
#     attaches at boot OR mid-drive. The instant it attaches, arms immediately, captures an
#     attach snapshot + flushes all `/tmp/*.log` + `dmesg` + `mzdctl diag`, and enters the
#     active flight-recorder loop (returning to dormant mode on unplug).
#   - Serializes ALL mounts of MZD_BOOT_DEV against settle-boot.sh and mzd-persist via
#     the shared kernel flock `${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}`.
#   - Stages the complete zero-secret snapshot into RAM first so the actual FAT32 RW
#     window is <100 ms (mount -o rw,sync -> copy -> remount,ro -> umount -> unlock),
#     avoiding global `sync` stalls on `mmcblk0p4` during periodic flushes while keeping
#     global `sync` as safety fallback on `remount,ro` failure or ACC-OFF `FAST_SHUTDOWN=1`!
#   - Allocates ONE monotonic per-boot folder `mzd-drive-logs/boot-<NNN>/` per CMU boot
#     (persisted outside STAGE_DIR in `${RUN_DIR}/diag-boot-id`, retaining last 50
#     boots with octal-safe decimal parsing + 64 MiB USB free-space pruning) plus updates `latest/`.
#   - Uses fast incremental byte-offset append (`$RUN_DIR/diag-offsets/`) for append-only logs
#     (32 MiB cap; 16 MiB telemetry.jsonl trimmed to 12 MiB; 4 MiB wifi-1hz.jsonl trimmed to 3 MiB)
#     and SHA-256 unchanged-file skip for snapshots so periodic flushes write only tiny deltas!
#   - Runs heavy hardware probes (bluetoothctl [skipped when live CarPlay is active to avoid
#     HCI/D-Bus interference], TLV320 i2cdump, media-ctl, amixer, aplay, clk_summary, iw survey,
#     wlcore fw_stats) ONLY at startup (deduplicated if audio probe already fired), once on first
#     CarPlay audio active, and at most ONCE on Reverse exit (deferred ~2 s), plus one calm
#     radio-only `wlcore-post90.txt` snapshot at uptime >= 90 s (ZERO bluetoothctl/i2cdump/amixer),
#     and keeps ADV7180 I2C2 dump strictly 1-shot at startup/attach!
#   - Appends one lightweight zero-secret JSONL flight-recorder row every 10 s (and before
#     every periodic flush) to `/tmp/telemetry.jsonl` plus high-res 1 Hz Wi-Fi spike telemetry
#     to `/tmp/wifi-1hz.jsonl` (all samples <= 120 s uptime; anomaly/spike + 30 s heartbeat after
#     120 s; paused during Reverse), flushed incrementally to USB every 30 s + on audio/crash/signal.
#   - Strictly excludes all secrets (NEVER copies hostapd.conf, wifi-psk, homekit.bin,
#     or BlueZ LinkKey files).
#
# Usage:
#   drive-diag.sh <BOOT_DEV>
#   drive-diag.sh --auto-scan                    # Path A hotplug USB/SD flight-recorder mode
#   drive-diag.sh --dir <MOCK_USB_DIR> [--once] [--auto-scan]  # offline unit-test mode (no mount)

set -u

SCRIPT_DIR=$(cd "$(dirname "$0")" && pwd)
_dd_require_helper() {
    [ -f "$1" ] && [ -r "$1" ] && [ ! -L "$1" ] && return 0
    echo "MZD_INIT_ERR: missing or symlinked helper: $1" >&2
    exit 1
}
_dd_require_helper "$SCRIPT_DIR/lib-runtime.sh"
# shellcheck source=bsp/mazda-gen1/init/lib-runtime.sh
. "$SCRIPT_DIR/lib-runtime.sh" || exit 1
_dd_require_helper "$SCRIPT_DIR/lib-diag-mount.sh"
# shellcheck source=bsp/mazda-gen1/init/lib-diag-mount.sh
. "$SCRIPT_DIR/lib-diag-mount.sh"
_dd_require_helper "$SCRIPT_DIR/lib-diag-probes.sh"
# shellcheck source=bsp/mazda-gen1/init/lib-diag-probes.sh
. "$SCRIPT_DIR/lib-diag-probes.sh"
_dd_require_helper "$SCRIPT_DIR/lib-diag-telemetry.sh"
# shellcheck source=bsp/mazda-gen1/init/lib-diag-telemetry.sh
. "$SCRIPT_DIR/lib-diag-telemetry.sh"
_dd_require_helper "$SCRIPT_DIR/lib-diag-stage.sh"
# shellcheck source=bsp/mazda-gen1/init/lib-diag-stage.sh
. "$SCRIPT_DIR/lib-diag-stage.sh"
_dd_require_helper "$SCRIPT_DIR/lib-diag-flush.sh"
# shellcheck source=bsp/mazda-gen1/init/lib-diag-flush.sh
. "$SCRIPT_DIR/lib-diag-flush.sh"

BOOT_DEV=""
DIR_MODE=0
AUTO_SCAN=0
LOCKED_ACTION=""
USB_DIR=""
RUN_ONCE="${MZD_DIAG_ONCE:-0}"

while [ "$#" -gt 0 ]; do
    case "$1" in
        --dir)
            DIR_MODE=1
            USB_DIR="$2"
            shift 2
            ;;
        --auto-scan)
            AUTO_SCAN=1
            shift
            ;;
        --once)
            RUN_ONCE=1
            shift
            ;;
        --locked-probe)
            LOCKED_ACTION="probe"
            BOOT_DEV="$2"
            shift 2
            ;;
        --locked-flush)
            LOCKED_ACTION="flush"
            BOOT_DEV="$2"
            shift 2
            ;;
        --locked-dir-flush)
            DIR_MODE=1
            LOCKED_ACTION="dir-flush"
            USB_DIR="$2"
            shift 2
            ;;
        *)
            BOOT_DEV="$1"
            shift
            ;;
    esac
done

MNT_DIR="${MZD_DIAG_MNT_DIR:-/tmp/cmuboot-diag}"
STAGE_DIR="${MZD_DIAG_STAGE_DIR:-/tmp/drive-diag-stage}"
DEV_DIR="${MZD_DIAG_DEV_DIR:-/dev}"
SYS_BLOCK_DIR="${MZD_DIAG_SYS_BLOCK_DIR:-/sys/block}"
PROBE_SEEN_FILE="${STAGE_DIR}.probe-seen.$$"
ADV_LOG="${MZD_DIAG_ADV_LOG:-/tmp/drive-diag-adv7180.log}"
HEAVY_CAM_CACHE="${MZD_DIAG_HEAVY_CAM:-/tmp/drive-diag-heavy-cam.txt}"
HEAVY_HW_CACHE="${MZD_DIAG_HEAVY_HW:-/tmp/drive-diag-heavy-hw.txt}"
TELEM_LOG="${MZD_DIAG_TELEM_LOG:-/tmp/telemetry.jsonl}"
REV_FILE="${MZD_DIAG_REVERSE_FILE:-/run/mzd-init/reverse-active}"
GPIO43_FILE="${MZD_DIAG_GPIO43_FILE:-/sys/class/gpio/gpio43/value}"
LOG_SRC_DIR="${MZD_DIAG_LOG_SRC_DIR:-/tmp}"
GUEST_LOG_DIR="${MZD_GUEST_LOG_DIR:-/tmp/mzd-guest-logs}"
MZDCTL_CMD="${MZD_DIAG_MZDCTL_CMD:-/usr/bin/mzdctl}"
MZD_HAL_SOCK="${MZD_DIAG_HAL_SOCK:-/run/mzd/hal.sock}"
MZD_STATE_SHM="${MZD_DIAG_STATE_SHM:-}"
HW_PREFS_FILE="${MZD_DIAG_HW_PREFS_FILE:-/var/lib/mzd/system/hw-prefs.cfg}"
RUN_DIR="${MZD_DIAG_RUN_DIR:-/run/mzd-init}"
SHM_CAM="${MZD_DIAG_SHM_CAM:-/run/mzd/camera.shm}"
BTCTL_CMD="${MZD_DIAG_BTCTL_CMD:-/usr/bin/bluetoothctl}"
BLUEZ_DIR="${MZD_DIAG_BLUEZ_DIR:-/var/lib/bluetooth}"
CLK_SUMMARY_FILE="${MZD_DIAG_CLK_SUMMARY:-/sys/kernel/debug/clk/clk_summary}"
IW_CMD="${MZD_DIAG_IW_CMD:-/usr/bin/iw}"
WLCORE_DEBUG_ROOT="${MZD_DIAG_WLCORE_ROOT:-/sys/kernel/debug/ieee80211}"
WIFI_AUTO_CH_LOG="${MZD_DIAG_WIFI_AUTO_CH_LOG:-/run/mzd-init/wifi-auto-channel}"
WIFI_CH_FILE="${MZD_DIAG_WIFI_CH_FILE:-/run/mzd-init/wifi-channel}"
SSI1_REGMAP_FILE="${MZD_DIAG_SSI1_REGMAP:-/sys/kernel/debug/regmap/2028000.ssi/registers}"
THERMAL_FILE="${MZD_DIAG_THERMAL_FILE:-/sys/class/thermal/thermal_zone0/temp}"
PCM_STATUS_FILE="${MZD_DIAG_PCM_STATUS_FILE:-/proc/asound/card0/pcm0p/sub0/status}"
PROC_UPTIME_FILE="${MZD_DIAG_PROC_UPTIME:-/proc/uptime}"
PROC_CMDLINE_FILE="${MZD_DIAG_PROC_CMDLINE:-/proc/cmdline}"
PROC_INTERRUPTS_FILE="${MZD_DIAG_PROC_INTERRUPTS:-/proc/interrupts}"
PROC_MOUNTS_FILE="${MZD_DIAG_PROC_MOUNTS:-/proc/mounts}"
PID_FILE="${MZD_DIAG_PID_FILE:-${RUN_DIR}/drive-diag.pid}"
FLUSHED_MARKER="${MZD_DIAG_FLUSHED_MARKER:-${RUN_DIR}/drive-diag-flushed}"
STARTUP_HEAVY_MIN_UPTIME_S="${MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S:-15}"
case "$STARTUP_HEAVY_MIN_UPTIME_S" in
    ''|*[!0-9]*) STARTUP_HEAVY_MIN_UPTIME_S=15 ;;
esac
WLCORE_POST_UPTIME_S="${MZD_DIAG_WLCORE_POST_UPTIME_S:-90}"
case "$WLCORE_POST_UPTIME_S" in
    ''|*[!0-9]*) WLCORE_POST_UPTIME_S=90 ;;
esac
WIFI_1HZ_WINDOW_S="${MZD_DIAG_WIFI_1HZ_WINDOW_S:-120}"
case "$WIFI_1HZ_WINDOW_S" in
    ''|*[!0-9]*) WIFI_1HZ_WINDOW_S=120 ;;
esac
WIFI_1HZ_HB_S="${MZD_DIAG_WIFI_1HZ_HB_S:-30}"
case "$WIFI_1HZ_HB_S" in
    ''|*[!0-9]*) WIFI_1HZ_HB_S=30 ;;
esac
[ "$WIFI_1HZ_HB_S" -lt 1 ] && WIFI_1HZ_HB_S=1
LOCK_DIR="${MZD_CMUBOOT_LOCK_DIR:-/run/mzd-init/cmuboot-rw.lock}"
USB_FAT32_LOCK="${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}"
LOCK_TIMEOUT_S="${MZD_DIAG_LOCK_TIMEOUT_S:-8}"
case "$LOCK_TIMEOUT_S" in
    ''|*[!0-9]*) LOCK_TIMEOUT_S=8 ;;
esac

# Persist chosen boot-NNN & incremental flush offsets strictly OUTSIDE STAGE_DIR
# (stage_ram_snapshot wipes STAGE_DIR!).
# Real CMU mode persists in tmpfs /run/mzd-init/{diag-boot-id,diag-offsets} and /tmp/* for the
# entire boot; offline --dir mode uses MZD_DIAG_* overrides when given or ephemeral per-process paths.
EPHEMERAL_SESSION_FILE=0
EPHEMERAL_OFFSETS_DIR=0
EPHEMERAL_WIFI_1HZ_LOG=0
EPHEMERAL_WLCORE_POST90=0
if [ "$DIR_MODE" -eq 1 ]; then
    if [ -n "${MZD_DIAG_SESSION_FILE:-}" ]; then
        SESSION_FILE="$MZD_DIAG_SESSION_FILE"
    else
        SESSION_FILE="${STAGE_DIR}.session.$$"
        EPHEMERAL_SESSION_FILE=1
    fi
    if [ -n "${MZD_DIAG_OFFSETS_DIR:-}" ]; then
        OFFSETS_DIR="$MZD_DIAG_OFFSETS_DIR"
    else
        OFFSETS_DIR="${STAGE_DIR}.offsets.$$"
        EPHEMERAL_OFFSETS_DIR=1
    fi
    if [ -n "${MZD_DIAG_WIFI_1HZ_LOG:-}" ]; then
        WIFI_1HZ_LOG="$MZD_DIAG_WIFI_1HZ_LOG"
    else
        WIFI_1HZ_LOG="${STAGE_DIR}.wifi-1hz.$$"
        EPHEMERAL_WIFI_1HZ_LOG=1
    fi
    if [ -n "${MZD_DIAG_WLCORE_POST90:-}" ]; then
        WLCORE_POST90_CACHE="$MZD_DIAG_WLCORE_POST90"
    else
        WLCORE_POST90_CACHE="${STAGE_DIR}.wlcore-post90.$$"
        EPHEMERAL_WLCORE_POST90=1
    fi
else
    SESSION_FILE="${MZD_DIAG_SESSION_FILE:-${RUN_DIR}/diag-boot-id}"
    OFFSETS_DIR="${MZD_DIAG_OFFSETS_DIR:-${RUN_DIR}/diag-offsets}"
    WIFI_1HZ_LOG="${MZD_DIAG_WIFI_1HZ_LOG:-/tmp/wifi-1hz.jsonl}"
    WLCORE_POST90_CACHE="${MZD_DIAG_WLCORE_POST90:-/tmp/drive-diag-wlcore-post90.txt}"
fi

POLL_INTERVAL_US="${MZD_DIAG_POLL_US:-500000}"
DORMANT_SLEEP_S="${MZD_DIAG_DORMANT_SLEEP_S:-5}"
DORMANT_POLL_US="${MZD_DIAG_DORMANT_POLL_US:-}"
case "$POLL_INTERVAL_US" in ''|*[!0-9]*) POLL_INTERVAL_US=500000 ;; esac
[ "$POLL_INTERVAL_US" -lt 1000 ] && POLL_INTERVAL_US=1000
[ "$POLL_INTERVAL_US" -gt 60000000 ] && POLL_INTERVAL_US=60000000
case "$DORMANT_SLEEP_S" in ''|*[!0-9]*) DORMANT_SLEEP_S=5 ;; esac
case "$DORMANT_POLL_US" in ''|*[!0-9]*) DORMANT_POLL_US="" ;; esac
[ "$DORMANT_SLEEP_S" -lt 1 ] && DORMANT_SLEEP_S=1

# Single wall-clock timebase (ms): derive all loop tick counts from POLL_INTERVAL_US
# so tuning poll cadence never silently drifts intervals (while preserving explicit
# MZD_DIAG_FLUSH_MS and MZD_DIAG_*_TICKS test overrides).
TELEM_INTERVAL_MS=10000          # 10 s telemetry JSONL sample
FLUSH_INTERVAL_MS="${MZD_DIAG_FLUSH_MS:-30000}"  # 30 s periodic USB flush (idle; avoids ~7.5 s FAT32 remount churn)
case "$FLUSH_INTERVAL_MS" in ''|*[!0-9]*) FLUSH_INTERVAL_MS=30000 ;; esac
[ "$FLUSH_INTERVAL_MS" -lt 1000 ] && FLUSH_INTERVAL_MS=1000
[ "$FLUSH_INTERVAL_MS" -gt 600000 ] && FLUSH_INTERVAL_MS=600000
ACTIVE_FLUSH_INTERVAL_MS="${MZD_DIAG_ACTIVE_FLUSH_MS:-$FLUSH_INTERVAL_MS}"  # 30 s periodic USB flush (active audio)
case "$ACTIVE_FLUSH_INTERVAL_MS" in ''|*[!0-9]*) ACTIVE_FLUSH_INTERVAL_MS="$FLUSH_INTERVAL_MS" ;; esac
[ "$ACTIVE_FLUSH_INTERVAL_MS" -lt 1000 ] && ACTIVE_FLUSH_INTERVAL_MS=1000
[ "$ACTIVE_FLUSH_INTERVAL_MS" -gt 600000 ] && ACTIVE_FLUSH_INTERVAL_MS=600000
CPRXD_CHECK_INTERVAL_MS=1000     # 1 s cprxd audio open/error check
REV_EXIT_DELAY_MS=2000           # 2 s post-Reverse calm before 1-shot heavy snapshot
WIFI_1HZ_INTERVAL_MS="${MZD_DIAG_WIFI_1HZ_MS:-1000}"  # 1 s high-res Wi-Fi spike telemetry
case "$WIFI_1HZ_INTERVAL_MS" in ''|*[!0-9]*) WIFI_1HZ_INTERVAL_MS=1000 ;; esac
[ "$WIFI_1HZ_INTERVAL_MS" -lt 200 ] && WIFI_1HZ_INTERVAL_MS=200
[ "$WIFI_1HZ_INTERVAL_MS" -gt 60000 ] && WIFI_1HZ_INTERVAL_MS=60000


_resolve_poll_ticks "${MZD_DIAG_TELEM_TICKS:-}" "$TELEM_INTERVAL_MS"
TELEM_TICKS="$TICKS_OUT"
_resolve_poll_ticks "${MZD_DIAG_FLUSH_TICKS:-}" "$FLUSH_INTERVAL_MS"
FLUSH_TICKS="$TICKS_OUT"
if [ -n "${MZD_DIAG_ACTIVE_FLUSH_TICKS:-}" ]; then
    _resolve_poll_ticks "$MZD_DIAG_ACTIVE_FLUSH_TICKS" "$ACTIVE_FLUSH_INTERVAL_MS"
    ACTIVE_FLUSH_TICKS="$TICKS_OUT"
elif [ -n "${MZD_DIAG_FLUSH_TICKS:-}" ]; then
    ACTIVE_FLUSH_TICKS="$FLUSH_TICKS"
else
    _ms_to_poll_ticks "$ACTIVE_FLUSH_INTERVAL_MS"
    ACTIVE_FLUSH_TICKS="$TICKS_OUT"
fi
_resolve_poll_ticks "${MZD_DIAG_CPRXD_CHECK_TICKS:-}" "$CPRXD_CHECK_INTERVAL_MS"
CPRXD_CHECK_TICKS="$TICKS_OUT"
_resolve_poll_ticks "${MZD_DIAG_REV_EXIT_DELAY_TICKS:-}" "$REV_EXIT_DELAY_MS"
REV_EXIT_HEAVY_DELAY_TICKS="$TICKS_OUT"
_resolve_poll_ticks "${MZD_DIAG_WIFI_1HZ_TICKS:-}" "$WIFI_1HZ_INTERVAL_MS"
WIFI_1HZ_TICKS="$TICKS_OUT"
CR=$(printf '\r')

MAX_BOOT_DIRS="${MZD_DIAG_MAX_BOOTS:-50}"
MIN_FREE_KB="${MZD_DIAG_MIN_FREE_KB:-65536}"  # 64 MiB free-space floor on USB
case "$MIN_FREE_KB" in ''|*[!0-9]*) MIN_FREE_KB=65536 ;; esac
ADV_LOG_MAX_BYTES=131072
LOG_COPY_MAX_BYTES=33554432     # 32 MiB (fits 3-4+ hour continuous road trip without losing start)
TELEM_LOG_MAX_BYTES=16777216    # 16 MiB (>30 hours @ 5s cadence)
TELEM_LOG_TRIM_KEEP_BYTES=12582912  # Keep 12 MiB when trimming at 16 MiB
WIFI_1HZ_LOG_MAX_BYTES=4194304  # 4 MiB RAM cap for 1 Hz Wi-Fi spike telemetry
WIFI_1HZ_LOG_TRIM_KEEP_BYTES=3145728  # Keep 3 MiB when trimming at 4 MiB
FLIGHT_REC_MAX_BYTES=262144     # 256 KiB rendered text cap for `mzdctl diag` 64 KiB ring
MZDCTL_STATUS_MAX_BYTES=65536   # 64 KiB rendered text cap for `mzdctl status`
HW_PREFS_MAX_BYTES=16384        # 16 KiB hard cap matching mzdd-core `MAX_PREFS_FILE_BYTES`
DIAG_WARN_STDERR_MAX_BYTES=256  # Bound logged command stderr lines to <= 256 bytes
GUEST_LOG_MAX_FILES=16

# USB log root directory (defaults strictly to `mzd-drive-logs`, optional safe MZD_DIAG_ROOT_DIR override).
if [ -n "${MZD_DIAG_ROOT_DIR:-}" ]; then
    case "$MZD_DIAG_ROOT_DIR" in
        ''|.|..|*/*|*[!A-Za-z0-9._-]*)
            DIAG_ROOT_NAME="mzd-drive-logs"
            ;;
        *)
            DIAG_ROOT_NAME="$MZD_DIAG_ROOT_DIR"
            ;;
    esac
else
    DIAG_ROOT_NAME="mzd-drive-logs"
fi


STOP_REQ=0
FLUSH_REQ=0
SLEEP_PID=""
LOCK_HELD=0
MOUNTED_BY_US=0
MOUNTED_RW=0
DIAG_ATTACHED=0
BOOT_SESSION_DIR=""
CUR_CRASH_CNT=0
CUR_CPRXD_AUDIO_CNT=0
PID_FILE_OWNED=0

trap on_term TERM INT HUP
trap on_usr1 USR1
trap cleanup_mount EXIT

if [ -n "$LOCKED_ACTION" ]; then
    run_locked_diag_action
fi

init_armed_diag_session() {
    _iad_reason="$1"
    is_reverse_fast_active || true
    prev_rev="$CUR_REV"
    audio_heavy_done=0
    rev_exit_heavy_done=0
    rev_exit_heavy_countdown=0
    wlcore_post90_done=0
    _reset_wifi_1hz_state
    _count_crash_files
    last_crash_cnt="$CUR_CRASH_CNT"
    _count_cprxd_audio_events
    last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
    if [ "$prev_rev" -eq 0 ]; then
        capture_adv7180 "$_iad_reason"
    fi
    if startup_heavy_ready; then
        capture_heavy_snapshot "$_iad_reason"
        startup_heavy_pending=0
    else
        startup_heavy_pending=1
        startup_heavy_reason="$_iad_reason"
    fi
    if [ "$prev_rev" -eq 0 ] && wlcore_post90_ready; then
        wlcore_post90_done=1
        capture_wlcore_post90_snapshot
    fi
    append_telemetry_sample
    if [ "$prev_rev" -eq 0 ]; then
        append_wifi_1hz_sample
    fi
    flush_if_attached || true
}

# 1. Fail-closed marker check:
#    - Fixed-target mode (AUTO_SCAN=0): strictly RO once; exits 0 with ZERO writes if absent!
#    - Hotplug mode (AUTO_SCAN=1, Path A): stays 100% DORMANT in a pure-shell `sleep 5` watch
#      (ZERO `dd|od|awk`, ZERO `iw`/`wlcore` debugfs, ZERO `bluetoothctl`/`i2cdump`, ZERO storage
#      writes!) until a removable FAT32 USB/SD carrying regular non-symlink `MZD_DRIVE_DIAG` is
#      plugged in at boot OR mid-drive!
prev_rev="0"
audio_heavy_done=0
rev_exit_heavy_done=0
rev_exit_heavy_countdown=0
wlcore_post90_done=0
last_crash_cnt=0
last_cprxd_audio_cnt=0

if [ "$AUTO_SCAN" -eq 0 ]; then
    if [ "$DIR_MODE" -eq 1 ]; then
        if ! has_diag_marker "$USB_DIR"; then
            echo "DRIVE_DIAG_SKIPPED: marker MZD_DRIVE_DIAG absent in $USB_DIR"
            exit 0
        fi
    else
        if [ -z "$BOOT_DEV" ] || [ ! -b "$BOOT_DEV" ]; then
            echo "DRIVE_DIAG_SKIPPED: no boot block device"
            exit 0
        fi
        if ! run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-probe "$BOOT_DEV"; then
            echo "DRIVE_DIAG_SKIPPED: marker MZD_DRIVE_DIAG absent or lock busy on $BOOT_DEV"
            exit 0
        fi
    fi
    DIAG_ATTACHED=1
    echo "DRIVE_DIAG_ARMED: target=${USB_DIR:-$BOOT_DEV} poll_us=$POLL_INTERVAL_US telem_ticks=$TELEM_TICKS flush_ticks=$FLUSH_TICKS active_flush_ticks=$ACTIVE_FLUSH_TICKS cprxd_check_ticks=$CPRXD_CHECK_TICKS rev_exit_delay_ticks=$REV_EXIT_HEAVY_DELAY_TICKS max_boots=$MAX_BOOT_DIRS wifi_1hz_ticks=$WIFI_1HZ_TICKS"
else
    echo "DRIVE_DIAG_AUTOSCAN_START: mode=dormant dormant_sleep_s=$DORMANT_SLEEP_S poll_us=$POLL_INTERVAL_US telem_ticks=$TELEM_TICKS flush_ticks=$FLUSH_TICKS active_flush_ticks=$ACTIVE_FLUSH_TICKS cprxd_check_ticks=$CPRXD_CHECK_TICKS rev_exit_delay_ticks=$REV_EXIT_HEAVY_DELAY_TICKS max_boots=$MAX_BOOT_DIRS wifi_1hz_ticks=$WIFI_1HZ_TICKS"
    if ! is_reverse_fast_active && try_attach_diag_target; then
        DIAG_ATTACHED=1
        echo "DRIVE_DIAG_ARMED: target=${USB_DIR:-$BOOT_DEV} mode=auto-scan"
    fi
fi

write_pid_file_atomic

# 2. Startup ADV7180 + heavy hardware snapshot + initial RAM telemetry row + flush
#    (STRICTLY ONLY when DIAG_ATTACHED=1 — zero probes & zero forks when dormant!
#    Heavy hardware probe is deferred until uptime >= STARTUP_HEAVY_MIN_UPTIME_S so
#    it never collides with cold Home boot or initial CarPlay connect!).
startup_heavy_pending=0
startup_heavy_reason="startup"
if [ "$DIAG_ATTACHED" -eq 1 ]; then
    init_armed_diag_session "startup"
fi
if [ "$RUN_ONCE" = "1" ]; then
    echo "DRIVE_DIAG_ONCE_DONE"
    exit 0
fi

# 3. Main loop:
#    - Dormant mode (AUTO_SCAN=1 & DIAG_ATTACHED=0): pure-shell `sleep 5` watch (0.2 Hz;
#      zero `dd|od|awk`, zero `iw`/`wlcore`, zero `bluetoothctl`/`i2cdump`) until `MZD_DRIVE_DIAG`
#      attaches mid-drive, then arms immediately with an `attach` snapshot & flush!
#    - Active armed mode (DIAG_ATTACHED=1): 500 ms interruptible zero-fork Reverse watcher
#      (flag file + GPIO43 only; zero `dd|od|awk` in steady state!), 1 Hz Wi-Fi spike telemetry
#      (paused during Reverse), 10 s RAM telemetry, 30 s targeted USB flush (deferred while
#      Reverse active, zero periodic global `sync`), 1-shot post-90 s calm `wlcore-post90.txt`,
#      1-shot deferred (~2 s) post-Reverse heavy snapshot (ZERO `i2cdump` on Reverse edges!),
#      non-exiting `SIGUSR1` fast flush, final `SIGTERM` flush, and clean detach on unplug!
telem_ticks=0
flush_ticks=0
cprxd_ticks=0
wifi_1hz_ticks=0
while [ "$STOP_REQ" -eq 0 ]; do
    if [ "$FLUSH_REQ" -eq 1 ]; then
        handle_usr1_flush
        telem_ticks=0
        flush_ticks=0
        [ "$STOP_REQ" -eq 0 ] || break
    fi
    if [ "$AUTO_SCAN" -eq 1 ] && [ "$DIAG_ATTACHED" -eq 0 ]; then
        dormant_sleep
        [ "$STOP_REQ" -eq 0 ] || break
        if [ "$FLUSH_REQ" -eq 1 ]; then
            handle_usr1_flush
            continue
        fi
        if ! is_reverse_fast_active && try_attach_diag_target; then
            DIAG_ATTACHED=1
            echo "DRIVE_DIAG_HOTPLUG_ARMED: target=${USB_DIR:-$BOOT_DEV}"
            init_armed_diag_session "attach"
            telem_ticks=0
            flush_ticks=0
            cprxd_ticks=0
            wifi_1hz_ticks=0
        fi
        continue
    fi

    active_sleep
    [ "$STOP_REQ" -eq 0 ] || break
    if [ "$FLUSH_REQ" -eq 1 ]; then
        handle_usr1_flush
        telem_ticks=0
        flush_ticks=0
        continue
    fi

    # Mid-drive unplug handling (AUTO_SCAN=1): detach & drop straight back to dormant mode!
    if [ "$AUTO_SCAN" -eq 1 ] && ! is_diag_target_present; then
        detach_diag_target "unplugged"
        startup_heavy_pending=0
        rev_exit_heavy_done=0
        rev_exit_heavy_countdown=0
        wlcore_post90_done=0
        _reset_wifi_1hz_state
        telem_ticks=0
        flush_ticks=0
        cprxd_ticks=0
        wifi_1hz_ticks=0
        continue
    fi

    force_flush=0

    is_reverse_fast_active || true
    cur_rev="$CUR_REV"
    if [ "$startup_heavy_pending" -eq 1 ] && [ "$cur_rev" -eq 0 ] && startup_heavy_ready; then
        startup_heavy_pending=0
        capture_heavy_snapshot "$startup_heavy_reason"
        force_flush=1
    fi
    if [ "$wlcore_post90_done" -eq 0 ] && [ "$cur_rev" -eq 0 ] && wlcore_post90_ready; then
        wlcore_post90_done=1
        capture_wlcore_post90_snapshot
        force_flush=1
    fi
    if [ "$cur_rev" != "$prev_rev" ]; then
        if [ "$cur_rev" = "1" ]; then
            # Never hammer I2C2 (`i2cdump`) or force a USB flush while Reverse is active!
            rev_exit_heavy_countdown=0
            wifi_1hz_ticks=0
            _reset_wifi_1hz_prev
        else
            # Defer 1-shot post-Reverse heavy snapshot by ~2 s so it never contends with
            # Reverse -> CarPlay exit animation, and cap strictly to ONCE per boot!
            if [ "$rev_exit_heavy_done" -eq 0 ]; then
                rev_exit_heavy_countdown="$REV_EXIT_HEAVY_DELAY_TICKS"
            fi
        fi
        prev_rev="$cur_rev"
    elif [ "$cur_rev" -eq 0 ] && [ "$rev_exit_heavy_countdown" -gt 0 ]; then
        rev_exit_heavy_countdown=$((rev_exit_heavy_countdown - 1))
        if [ "$rev_exit_heavy_countdown" -eq 0 ] && [ "$rev_exit_heavy_done" -eq 0 ]; then
            rev_exit_heavy_done=1
            capture_heavy_snapshot "reverse_exit"
            force_flush=1
        fi
    fi

    # Capture heavy hardware state ONCE when CarPlay/ALSA audio first transitions to RUNNING
    # (and clear startup_heavy_pending so heavy_probe never fires twice back-to-back!).
    audio_running=0
    if is_pcm_audio_running; then
        audio_running=1
        if [ "$audio_heavy_done" -eq 0 ]; then
            audio_heavy_done=1
            startup_heavy_pending=0
            capture_heavy_snapshot "first_audio_active"
            force_flush=1
        fi
    fi

    # Immediate early flush whenever `/tmp/cprxd.log` grows with audio open/setup-error markers
    # (captures `SETUP_AUDIO_FAILED` / `AUDIO_RX_ERR` even if ALSA never enters `RUNNING`;
    # deferred while Reverse is active).
    cprxd_ticks=$((cprxd_ticks + 1))
    if [ "$cur_rev" -eq 0 ] && [ "$cprxd_ticks" -ge "$CPRXD_CHECK_TICKS" ]; then
        cprxd_ticks=0
        _count_cprxd_audio_events
        if [ "$CUR_CPRXD_AUDIO_CNT" -gt "$last_cprxd_audio_cnt" ]; then
            last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
            if [ "$audio_heavy_done" -eq 0 ]; then
                audio_heavy_done=1
                startup_heavy_pending=0
                capture_heavy_snapshot "cprxd_audio_event"
            fi
            force_flush=1
        elif [ "$CUR_CPRXD_AUDIO_CNT" -lt "$last_cprxd_audio_cnt" ]; then
            last_cprxd_audio_cnt="$CUR_CPRXD_AUDIO_CNT"
        fi
    fi

    # High-res 1 Hz Wi-Fi spike telemetry (strictly armed-only & paused while Reverse is active;
    # runs before `force_flush` so forced flushes include the current 1 Hz row!).
    if [ "$cur_rev" -eq 0 ]; then
        wifi_1hz_ticks=$((wifi_1hz_ticks + 1))
        if [ "$wifi_1hz_ticks" -ge "$WIFI_1HZ_TICKS" ]; then
            wifi_1hz_ticks=0
            append_wifi_1hz_sample
        fi
    fi

    # Immediate USB flush if any new supervise.sh crash archive appeared in LOG_SRC_DIR
    _count_crash_files
    if [ "$CUR_CRASH_CNT" -gt "$last_crash_cnt" ]; then
        last_crash_cnt="$CUR_CRASH_CNT"
        force_flush=1
    fi

    if [ "$force_flush" -eq 1 ]; then
        append_telemetry_sample
        flush_if_attached || true
        telem_ticks=0
        flush_ticks=0
        continue
    fi

    telem_ticks=$((telem_ticks + 1))
    flush_ticks=$((flush_ticks + 1))
    if [ "$telem_ticks" -ge "$TELEM_TICKS" ]; then
        append_telemetry_sample
        telem_ticks=0
    fi

    eff_flush_ticks="$FLUSH_TICKS"
    if [ "$audio_running" -eq 1 ] && [ "$ACTIVE_FLUSH_TICKS" -gt "$eff_flush_ticks" ]; then
        eff_flush_ticks="$ACTIVE_FLUSH_TICKS"
    fi
    if [ "$DIAG_ATTACHED" -eq 1 ] && [ "$cur_rev" -eq 0 ] && [ "$flush_ticks" -ge "$eff_flush_ticks" ]; then
        append_telemetry_sample
        flush_if_attached || true
        telem_ticks=0
        flush_ticks=0
    fi
done

# Fast SIGTERM shutdown flush (ACC OFF or pre-reboot): skip slow i2cdump/bluetoothctl heavy
# probes and live mzdctl IPC (use pre-dumped `/tmp/mzdd-flight-recorder.txt` instead) so
# attached flush finishes in ~150-250 ms (< 10 ms when dormant) with zero mzdd wait deadlock,
# and stamp `${RUN_DIR}/drive-diag-flushed` before exiting cleanly!
if [ "$DIAG_ATTACHED" -eq 1 ]; then
    FAST_SHUTDOWN=1
    append_telemetry_sample
    flush_if_attached || true
fi
stamp_flushed_marker
exit 0
