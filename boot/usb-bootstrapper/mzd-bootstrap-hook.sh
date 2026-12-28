#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-boot — Standalone OS-Agnostic Reversible Bootstrap Hook
#
# Runs on stock Mazda Connect Gen-1 Linux 3.0.35 (e.g. from /jci/scripts/stage_1.sh) and
# hands off cleanly to `<CMUBOOT>/mzd-carrier boot --boot-dir <CMUBOOT>` (or legacy
# `<CMUBOOT>/greenlight-boot` on pre-migration media). Zero dependency on mzdd or libmzd.
#
# Mandatory safety & co-residency guarantees:
# - ZERO writes to internal CMU flash (NOR, NAND, eMMC /dev/mmcblk*, /dev/mtd*, OCOTP).
# - Shared single-invocation state file (`/tmp/.mzd-boot-state`) so neither early-boot
#   hooks nor Open Connect can ever double-invoke the carrier in one boot.
# - Probes already-mounted removable SD paths + removable USB-hub `/dev/sd[a-d]1` ONLY.
# - Handles read-only (`remount,rw` -> restore `ro` on fall-through) and `noexec`/non-`+x`
#   FAT32 mounts (validates regular non-symlink <= 8 MiB binary, stages to `0700` `/tmp`).
# - Clean Fall-Through Invariant: if SD/USB is absent or carrier exits non-zero
#   (10..15: missing manifest, SHA-256 mismatch, exhausted attempts, FMVSS 111 Reverse 13,
#   hold-back / skip-once 14, or error 15), cleans up temp files, unmounts any hook mount,
#   restores RO on pre-mounted CMUBOOT, AND ensures `/tmp/mnt/data_persist` is left RW so
#   Open Connect and Stock Mazda Connect boot normally with zero interference.
# - Self-Updating Hook & Post-Reverse Deferred Boot Watcher live in sibling
#   `mzd-bootstrap-hook-lib.sh` (installed alongside this hook and self-healed fail-closed
#   from verified USB `SHA256SUMS` after legacy single-file upgrades).

SELF_DIR=$(cd "$(dirname "$0")" 2>/dev/null && pwd)
SELF_SCRIPT="${SELF_DIR}/$(basename "$0")"
SELF_HOOK_LIB="${SELF_DIR}/mzd-bootstrap-hook-lib.sh"

DEFER_WATCH_MODE=0
WATCH_BOOT_DIR=""
WATCH_BOOT_DEV=""
if [ "${1:-}" = "--defer-reverse-watch" ]; then
    DEFER_WATCH_MODE=1
    WATCH_BOOT_DIR="${2:-}"
    WATCH_BOOT_DEV="${3:-}"
fi

MOUNT_DIR="${MZD_HOOK_MOUNT_DIR:-/tmp/mnt/cmuboot}"
MOUNT_CANDIDATES="${MZD_HOOK_MOUNT_CANDIDATES:-/tmp/mnt/sd_nav /tmp/mnt/cmuboot /tmp/mnt/sda1 /tmp/mnt/sda}"
TMP_EXEC_DIR="${MZD_HOOK_TMP_DIR:-/tmp}"
STATE_FILE="${MZD_BOOT_STATE_FILE:-/tmp/.mzd-boot-state}"
LOCK_DIR="${MZD_HOOK_LOCK_DIR:-/tmp/.mzd-boot-hook.lock}"
DEFER_LOCK_DIR="${MZD_HOOK_DEFER_LOCK_DIR:-/tmp/mzd-boot-defer.lock}"
DEFER_LOG_FILE="${MZD_HOOK_DEFER_LOG:-/tmp/mzd-boot-defer.log}"
BOOT_LOG_FILE="${MZD_HOOK_BOOT_LOG:-/tmp/mzd-boot.log}"
SELF_UPDATE_LOG_FILE="${MZD_HOOK_SELF_UPDATE_LOG:-/tmp/mzd-boot-selfupdate.log}"
SELF_UPDATE_NO_REMOUNT="${MZD_HOOK_SELF_UPDATE_NO_REMOUNT:-0}"
DISABLE_SELF_UPDATE="${MZD_HOOK_DISABLE_SELF_UPDATE:-0}"
MAX_HOOK_BYTES=65536
PROC_MOUNTS="${MZD_HOOK_PROC_MOUNTS:-/proc/mounts}"
DATA_PERSIST_MP="${MZD_HOOK_DATA_PERSIST:-/tmp/mnt/data_persist}"
REVERSE_GPIO_OVERRIDE="${MZD_HOOK_REVERSE_GPIO:-}"
ESCAPE_FLAG_PATHS="${MZD_HOOK_ESCAPE_FLAGS:-/tmp/mzd-escape-hatch /run/mzd-escape-hatch /tmp/greenlight-escape-hatch /run/greenlight-escape-hatch}"
# Stock Mazda 74.00.324A stage_1.sh runs ~10s before the 0424:4040 USB SD reader enumerates
# (`/dev/sda1` appears at T=17.9-23.4s in dmesg); launched detached via `setsid` so stock boot
# incurs 0 ms delay while this wait loop catches `/dev/sda1` immediately on enumeration.
WAIT_S="${MZD_HOOK_WAIT_S:-25}"
case "$WAIT_S" in
    ""|*[!0-9]*) WAIT_S=25 ;;
esac
if [ "$WAIT_S" -gt 60 ]; then
    WAIT_S=60
fi
DEFER_MAX_S="${MZD_HOOK_DEFER_MAX_S:-90}"
case "$DEFER_MAX_S" in
    ""|*[!0-9]*) DEFER_MAX_S=90 ;;
esac
if [ "$DEFER_MAX_S" -gt 300 ]; then
    DEFER_MAX_S=300
fi
DEFER_POLL_US="${MZD_HOOK_DEFER_POLL_US:-500000}"
case "$DEFER_POLL_US" in
    ""|*[!0-9]*) DEFER_POLL_US=500000 ;;
esac
if [ "$DEFER_POLL_US" -lt 10000 ]; then
    DEFER_POLL_US=10000
elif [ "$DEFER_POLL_US" -gt 5000000 ]; then
    DEFER_POLL_US=5000000
fi
DEFER_CLEAR_READS=2
DEFER_MAX_RETRIES=3
SKIP_DEV_SCAN="${MZD_HOOK_SKIP_DEV_SCAN:-0}"
MAX_BOOT_BIN_BYTES=8388608

LOCK_ACQUIRED=0
DEFER_LOCK_OWNED=0
MOUNTED_BY_HOOK=0
REMOUNTED_RO_RESTORE=0
ROOT_REMOUNTED=0
UPD_TMP=""
UPD_DST_TMP=""
LIB_BOOT_TMP=""
BOOT_DIR=""
BOOT_DEV=""
TMP_EXEC=""
EXEC_BIN=""
CARRIER_RC=0
HOOK_LIB_LOADED=0

mount_has_opt() {
    target="$1"
    opt="$2"
    [ -r "$PROC_MOUNTS" ] || return 1
    awk -v m="$target" -v o="$opt" '
        $2 == m {
            n = split($4, a, ",")
            for (i = 1; i <= n; i++) if (a[i] == o) { found = 1; exit }
        }
        END { exit(found ? 0 : 1) }
    ' "$PROC_MOUNTS" 2>/dev/null
}

ensure_data_persist_rw() {
    # Clean fall-through invariant: if carrier aborted after remounting stock
    # `/tmp/mnt/data_persist` read-only, restore RW so Open Connect / Stock Mazda boot cleanly.
    if [ -n "$DATA_PERSIST_MP" ] && mount_has_opt "$DATA_PERSIST_MP" "ro"; then
        mount -o remount,rw "$DATA_PERSIST_MP" 2>/dev/null || true
    fi
}

cleanup() {
    if [ -n "$UPD_DST_TMP" ]; then
        rm -f "$UPD_DST_TMP" 2>/dev/null || true
        UPD_DST_TMP=""
    fi
    if [ "$ROOT_REMOUNTED" -eq 1 ]; then
        sync
        mount -o remount,ro / 2>/dev/null || true
        ROOT_REMOUNTED=0
    fi
    if [ -n "$UPD_TMP" ]; then
        rm -rf "$UPD_TMP" 2>/dev/null || true
        UPD_TMP=""
    fi
    if [ -n "$LIB_BOOT_TMP" ]; then
        rm -rf "$LIB_BOOT_TMP" 2>/dev/null || true
        LIB_BOOT_TMP=""
    fi
    if [ -n "$TMP_EXEC" ]; then
        rm -f "$TMP_EXEC" 2>/dev/null || true
        TMP_EXEC=""
    fi
    if [ "$REMOUNTED_RO_RESTORE" -eq 1 ] && [ -n "$BOOT_DIR" ]; then
        sync
        mount -o remount,ro "$BOOT_DIR" 2>/dev/null || true
        REMOUNTED_RO_RESTORE=0
    fi
    if [ "$MOUNTED_BY_HOOK" -eq 1 ]; then
        sync
        umount "$MOUNT_DIR" 2>/dev/null || true
        MOUNTED_BY_HOOK=0
    fi
    ensure_data_persist_rw
    if [ "$LOCK_ACQUIRED" -eq 1 ]; then
        rmdir "$LOCK_DIR" 2>/dev/null || true
        LOCK_ACQUIRED=0
    fi
}
# Ignore SIGHUP so detached async execution from `stage_1.sh` or defer watcher survives parent exit.
trap '' HUP

defer_log() {
    if [ -n "$DEFER_LOG_FILE" ] && [ ! -L "$DEFER_LOG_FILE" ] && [ ! -d "$DEFER_LOG_FILE" ]; then
        ( umask 077 && printf '%s\n' "$1" >> "$DEFER_LOG_FILE" ) 2>/dev/null || true
    fi
}

self_update_log() {
    if [ -n "$SELF_UPDATE_LOG_FILE" ] && [ ! -L "$SELF_UPDATE_LOG_FILE" ] && [ ! -d "$SELF_UPDATE_LOG_FILE" ]; then
        ( umask 077 && printf '%s\n' "$1" >> "$SELF_UPDATE_LOG_FILE" ) 2>/dev/null || true
    fi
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

resolve_usb_carrier_bin() {
    d="$1"
    if [ -f "$d/mzd-carrier" ] && [ ! -L "$d/mzd-carrier" ]; then
        printf '%s\n' "$d/mzd-carrier" || true
        return 0
    fi
    if [ -f "$d/greenlight-boot" ] && [ ! -L "$d/greenlight-boot" ]; then
        printf '%s\n' "$d/greenlight-boot" || true
        return 0
    fi
    return 1
}

has_valid_cmuboot() {
    d="$1"
    # Regular non-symlink files only (-f, not -x: stock FAT32 mounts may use fmask/noexec)
    [ -d "$d" ] && [ ! -L "$d" ] \
        && [ -f "$d/cmu-boot.toml" ] && [ ! -L "$d/cmu-boot.toml" ] \
        && resolve_usb_carrier_bin "$d" >/dev/null 2>&1
}

has_escape_hatch_flag() {
    for ef in $ESCAPE_FLAG_PATHS; do
        [ -n "$ef" ] || continue
        if [ -e "$ef" ] || [ -L "$ef" ]; then
            return 0
        fi
    done
    return 1
}

# Returns 0 ONLY when Reverse GPIO is demonstrably CLEAR (Park/Drive).
# Returns 1 (fail-closed) when Reverse is engaged, unreadable, missing, or corrupt.
# Exact polarity parity with boot/crates/mzd-carrier/src/platform.rs::resolve_gpio_active_low:
#   - Stock 3.0.35 `/sys/class/gpio/Reverse` & `/sys/devices/virtual/gpio/Reverse`: active_low=1 (1=Clear, 0=Reverse)
#   - Raw hardware `/sys/class/gpio/gpio43`: active_low=0 (0=Clear, 1=Reverse)
is_reverse_clear() {
    if [ -n "$REVERSE_GPIO_OVERRIDE" ]; then
        gpio_cands="$REVERSE_GPIO_OVERRIDE"
    else
        gpio_cands="/sys/class/gpio/Reverse/value /sys/devices/virtual/gpio/Reverse/value /sys/class/gpio/gpio43/value"
    fi
    for gval in $gpio_cands; do
        [ -r "$gval" ] || continue
        raw_val=$(head -n 1 "$gval" 2>/dev/null | tr -d ' \t\r\n')
        case "$raw_val" in
            0|1) ;;
            *) return 1 ;;
        esac
        gdir=$(dirname "$gval")
        al_file="${gdir}/active_low"
        active_low=""
        if [ -r "$al_file" ]; then
            al_raw=$(head -n 1 "$al_file" 2>/dev/null | tr -d ' \t\r\n')
            case "$al_raw" in
                0|1) active_low="$al_raw" ;;
                *) return 1 ;;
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
            [ "$raw_val" = "1" ] && return 0
            return 1
        else
            [ "$raw_val" = "0" ] && return 0
            return 1
        fi
    done
    return 1
}

prepare_carrier_exec() {
    # If stock mounted CMUBOOT read-only (e.g. /tmp/mnt/sd_nav), briefly remount RW for state updates
    if [ "$MOUNTED_BY_HOOK" -eq 0 ] && mount_has_opt "$BOOT_DIR" "ro"; then
        if mount -o remount,rw "$BOOT_DIR" 2>/dev/null; then
            REMOUNTED_RO_RESTORE=1
        else
            return 1
        fi
    fi

    # Validate carrier binary (regular non-symlink <= 8 MiB) & stage into 0700 /tmp if noexec/non-+x
    boot_src=$(resolve_usb_carrier_bin "$BOOT_DIR") || return 1
    bin_sz=$(wc -c < "$boot_src" 2>/dev/null | tr -d ' \t\r\n')
    case "$bin_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    if [ "$bin_sz" -le 0 ] || [ "$bin_sz" -gt "$MAX_BOOT_BIN_BYTES" ]; then
        return 1
    fi

    EXEC_BIN="$boot_src"
    if [ ! -x "$boot_src" ] || mount_has_opt "$BOOT_DIR" "noexec"; then
        TMP_EXEC="${TMP_EXEC_DIR}/mzd-carrier.run.$$"
        rm -f "$TMP_EXEC" 2>/dev/null || true
        if ( umask 077 && cp -f "$boot_src" "$TMP_EXEC" && chmod 700 "$TMP_EXEC" ) \
            && [ -f "$TMP_EXEC" ] && [ ! -L "$TMP_EXEC" ]; then
            EXEC_BIN="$TMP_EXEC"
        else
            return 1
        fi
    fi
    return 0
}

run_carrier_bin() {
    append_mode="${1:-0}"
    CARRIER_RC=0
    if [ -n "$BOOT_LOG_FILE" ] && [ ! -L "$BOOT_LOG_FILE" ] && [ ! -d "$BOOT_LOG_FILE" ]; then
        if [ "$append_mode" -eq 1 ]; then
            "$EXEC_BIN" boot --boot-dir "$BOOT_DIR" --quiesce-mount "$BOOT_DIR" >>"$BOOT_LOG_FILE" 2>&1 || CARRIER_RC=$?
        else
            "$EXEC_BIN" boot --boot-dir "$BOOT_DIR" --quiesce-mount "$BOOT_DIR" >"$BOOT_LOG_FILE" 2>&1 || CARRIER_RC=$?
        fi
    else
        echo "MZD_HOOK_WARN: unsafe BOOT_LOG_FILE='${BOOT_LOG_FILE}'; carrier output redirected to stderr" >&2
        "$EXEC_BIN" boot --boot-dir "$BOOT_DIR" --quiesce-mount "$BOOT_DIR" >&2 || CARRIER_RC=$?
    fi
}

# Self-heal bridge for cars upgrading from pre-modular single-file `mzd-bootstrap-hook.sh`:
# verifies `$BOOT_DIR/mzd-bootstrap/mzd-bootstrap-hook-lib.sh` against `SHA256SUMS` + `sh -n`
# inside a `0700` RAM temp dir before sourcing it so `maybe_self_update_hook` can install it.
bootstrap_hook_lib_from_usb() {
    # Respect uninstall and escape-hatch markers (never source USB code when escaping/uninstalling).
    if [ -e "$BOOT_DIR/UNINSTALL_MZD_BOOTSTRAP" ] || [ -L "$BOOT_DIR/UNINSTALL_MZD_BOOTSTRAP" ] \
        || [ -e "$BOOT_DIR/UNINSTALL_GREENLIGHT_BOOTSTRAP" ] || [ -L "$BOOT_DIR/UNINSTALL_GREENLIGHT_BOOTSTRAP" ]; then
        return 1
    fi
    if has_escape_hatch_flag; then
        return 1
    fi

    b_dir="$BOOT_DIR/mzd-bootstrap"
    b_lib="$b_dir/mzd-bootstrap-hook-lib.sh"
    b_sums="$b_dir/SHA256SUMS"
    [ -d "$b_dir" ] && [ ! -L "$b_dir" ] || return 1
    [ -f "$b_lib" ] && [ ! -L "$b_lib" ] || return 1
    [ -f "$b_sums" ] && [ ! -L "$b_sums" ] || return 1

    b_sz=$(wc -c < "$b_lib" 2>/dev/null | tr -d ' \t\r\n')
    s_sz=$(wc -c < "$b_sums" 2>/dev/null | tr -d ' \t\r\n')
    case "$b_sz" in ""|*[!0-9]*) return 1 ;; esac
    case "$s_sz" in ""|*[!0-9]*) return 1 ;; esac
    if [ "$b_sz" -le 0 ] || [ "$b_sz" -gt "$MAX_HOOK_BYTES" ] \
        || [ "$s_sz" -le 0 ] || [ "$s_sz" -gt "$MAX_HOOK_BYTES" ]; then
        return 1
    fi

    LIB_BOOT_TMP="${TMP_EXEC_DIR}/mzd-hook-lib.$$"
    rm -rf "$LIB_BOOT_TMP" 2>/dev/null || true
    if ! ( umask 077 && mkdir -p "$LIB_BOOT_TMP" && chmod 700 "$LIB_BOOT_TMP" \
        && cp -f "$b_sums" "$LIB_BOOT_TMP/SHA256SUMS" \
        && cp -f "$b_lib" "$LIB_BOOT_TMP/mzd-bootstrap-hook-lib.sh" ); then
        rm -rf "$LIB_BOOT_TMP" 2>/dev/null || true
        LIB_BOOT_TMP=""
        return 1
    fi

    exp_l=""
    seen_l=0
    while IFS= read -r line || [ -n "$line" ]; do
        [ -n "$line" ] || continue
        h=$(printf '%s\n' "$line" | awk '{print $1}')
        f=$(printf '%s\n' "$line" | awk '{print $2}')
        extra=$(printf '%s\n' "$line" | awk '{print $3}')
        [ -z "$extra" ] && [ "${#h}" -eq 64 ] || { seen_l=99; break; }
        case "$h" in *[!0-9a-f]*) seen_l=99; break ;; esac
        if [ "$f" = "mzd-bootstrap-hook-lib.sh" ]; then
            exp_l="$h"
            seen_l=$((seen_l + 1))
        fi
    done < "$LIB_BOOT_TMP/SHA256SUMS"

    got_l=$(compute_sha256 "$LIB_BOOT_TMP/mzd-bootstrap-hook-lib.sh" 2>/dev/null || true)
    first_l=$(head -n 1 "$LIB_BOOT_TMP/mzd-bootstrap-hook-lib.sh" 2>/dev/null || true)
    if [ "$seen_l" -eq 1 ] && [ -n "$exp_l" ] && [ "$got_l" = "$exp_l" ] \
        && [ "$first_l" = "#!/bin/sh" ] \
        && sh -n "$LIB_BOOT_TMP/mzd-bootstrap-hook-lib.sh" >/dev/null 2>&1 \
        && awk 'index($0, "maybe_self_update_hook") > 0 { ok = 1; exit } END { exit(ok ? 0 : 1) }' "$LIB_BOOT_TMP/mzd-bootstrap-hook-lib.sh" 2>/dev/null; then
        # shellcheck source=boot/usb-bootstrapper/mzd-bootstrap-hook-lib.sh
        . "$LIB_BOOT_TMP/mzd-bootstrap-hook-lib.sh"
        HOOK_LIB_LOADED=1
        rm -rf "$LIB_BOOT_TMP" 2>/dev/null || true
        LIB_BOOT_TMP=""
        return 0
    fi
    rm -rf "$LIB_BOOT_TMP" 2>/dev/null || true
    LIB_BOOT_TMP=""
    return 1
}

if [ -f "$SELF_HOOK_LIB" ] && [ ! -L "$SELF_HOOK_LIB" ] \
    && sh -n "$SELF_HOOK_LIB" >/dev/null 2>&1 \
    && awk 'index($0, "maybe_self_update_hook") > 0 { ok = 1; exit } END { exit(ok ? 0 : 1) }' "$SELF_HOOK_LIB" 2>/dev/null; then
    # shellcheck source=boot/usb-bootstrapper/mzd-bootstrap-hook-lib.sh
    . "$SELF_HOOK_LIB"
    HOOK_LIB_LOADED=1
fi

if [ "$DEFER_WATCH_MODE" -eq 1 ]; then
    [ "$HOOK_LIB_LOADED" -eq 1 ] || exit 0
    run_defer_reverse_watch
    exit 0
fi

trap cleanup EXIT TERM INT

# Atomic single-instance guard (prevents concurrent async hook invocations from racing on mount).
if ! mkdir "$LOCK_DIR" 2>/dev/null; then
    exit 0
fi
LOCK_ACQUIRED=1

# Co-residency guard: never double-invoke carrier if an early-boot hook or
# Open Connect carrier already ran during this ignition cycle.
if [ -f "$STATE_FILE" ] && [ ! -L "$STATE_FILE" ]; then
    prev_state=$(head -n 1 "$STATE_FILE" 2>/dev/null || true)
    if [ "$prev_state" = "ran" ]; then
        exit 0
    fi
fi

# 1. Check already-mounted removable SD/USB paths first
for cand in $MOUNT_CANDIDATES; do
    if has_valid_cmuboot "$cand"; then
        BOOT_DIR="$cand"
        break
    fi
done

# 2. If not yet mounted, wait for removable USB-hub partitions (/dev/sd[a-d]1 — NEVER mmcblk/mtd!)
#    and re-check auto-mounted candidates on every tick (catches stock mdev/udev mounts too).
if [ -z "$BOOT_DIR" ] && [ "$SKIP_DEV_SCAN" != "1" ]; then
    mkdir -p "$MOUNT_DIR" 2>/dev/null || true
    ticks=0
    max_ticks=$((WAIT_S * 4))
    while [ "$ticks" -lt "$max_ticks" ] && [ -z "$BOOT_DIR" ]; do
        for cand in $MOUNT_CANDIDATES; do
            if has_valid_cmuboot "$cand"; then
                BOOT_DIR="$cand"
                break
            fi
        done
        [ -n "$BOOT_DIR" ] && break
        for dev in /dev/sda1 /dev/sdb1 /dev/sdc1 /dev/sdd1; do
            [ -b "$dev" ] || continue
            # Probe unknown removable USB/SD partitions READ-ONLY first so unrelated user
            # media drives are never mounted RW; remount RW ONLY after confirming CMUBOOT!
            if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$dev" "$MOUNT_DIR" 2>/dev/null; then
                if has_valid_cmuboot "$MOUNT_DIR"; then
                    if mount -o remount,rw,noatime,sync,nosuid,nodev "$MOUNT_DIR" 2>/dev/null; then
                        MOUNTED_BY_HOOK=1
                        BOOT_DIR="$MOUNT_DIR"
                        BOOT_DEV="$dev"
                        break
                    fi
                fi
                umount "$MOUNT_DIR" 2>/dev/null || true
            fi
        done
        [ -n "$BOOT_DIR" ] && break
        if command -v usleep >/dev/null 2>&1; then
            usleep 250000
            ticks=$((ticks + 1))
        else
            sleep 1
            ticks=$((ticks + 4))
        fi
    done
fi

# 3. Pull-SD/USB-to-Stock guarantee: no bootable CMUBOOT drive present -> exit 0 cleanly
if [ -z "$BOOT_DIR" ]; then
    exit 0
fi

# 3b. Mode A Bootstrap Upgrade: if the USB/SD ships a newer SHA-256-verified
#     `mzd-bootstrap/mzd-bootstrap-hook{,-lib}.sh`, atomically update installed hook
#     and re-exec once (`MZD_HOOK_SELF_UPDATED=1`) BEFORE writing `$STATE_FILE` or running carrier.
#     On Boot #1 right after a legacy single-file hook self-updated (`MZD_HOOK_SELF_UPDATED=1`
#     with `mzd-bootstrap-hook-lib.sh` still absent on flash), `MZD_HOOK_LIB_HEALED=1` permits
#     a single bounded lib-only self-heal so post-Reverse deferred retry works on Boot #1.
if [ "$HOOK_LIB_LOADED" -ne 1 ] && [ "${MZD_HOOK_LIB_HEALED:-0}" != "1" ] && [ "$DISABLE_SELF_UPDATE" != "1" ]; then
    bootstrap_hook_lib_from_usb || true
fi
if [ "$HOOK_LIB_LOADED" -eq 1 ] && maybe_self_update_hook; then
    cleanup
    MZD_HOOK_SELF_UPDATED=1
    MZD_HOOK_LIB_HEALED=1
    export MZD_HOOK_SELF_UPDATED MZD_HOOK_LIB_HEALED
    exec sh "$SELF_SCRIPT"
fi

# 4 & 5. Remount RO CMUBOOT briefly if needed, validate <= 8 MiB regular binary & stage to 0700 /tmp
if ! prepare_carrier_exec; then
    exit 0
fi

# 6. Mark single-invocation state and invoke verified static ARMv7 carrier chainloader.
#    Passing `--quiesce-mount "$BOOT_DIR"` locks CMUBOOT RO cleanly before kexec.
if [ ! -L "$STATE_FILE" ]; then
    ( umask 077 && printf 'ran\n' > "$STATE_FILE" ) 2>/dev/null || true
fi
run_carrier_bin 0

# Snapshot USB mount target BEFORE cleanup unmounts/restores RO!
watch_boot_dir=""
watch_boot_dev=""
if [ "$MOUNTED_BY_HOOK" -eq 0 ]; then
    watch_boot_dir="$BOOT_DIR"
else
    watch_boot_dev="$BOOT_DEV"
fi

# Fall-through (exit 10..15: Reverse 13, hold-back / skip-once 14, exhausted 12, SHA mismatch 11):
# restore mounts, clean tmp binary & ensure /tmp/mnt/data_persist RW immediately!
cleanup

# 7. Post-Reverse Deferred Boot Auto-Retry: ONLY on exact exit code 13 (defer_on_reverse)
#    spawn a single detached background watcher (redirected to $DEFER_LOG_FILE, never >/dev/null
#    2>&1 &) so Stock UI & FMVSS 111 backup camera incur 0 ms delay while preserving diagnostics.
if [ "$CARRIER_RC" -eq 13 ] && [ "$HOOK_LIB_LOADED" -eq 1 ]; then
    spawn_defer_reverse_watcher "$watch_boot_dir" "$watch_boot_dev"
fi
exit 0
