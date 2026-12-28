#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Drive-Diag Poll Timing, Marker/Mount Lifecycle, Signals, Hotplug Scan & Locked Actions.

TICKS_OUT=1
_ms_to_poll_ticks() {
    _mtp_ms="$1"
    _mtp_ticks=$(( (_mtp_ms * 1000 + POLL_INTERVAL_US - 1) / POLL_INTERVAL_US ))
    [ "$_mtp_ticks" -lt 1 ] && _mtp_ticks=1
    TICKS_OUT="$_mtp_ticks"
}

_resolve_poll_ticks() {
    _rpt_override="$1"
    _rpt_ms="$2"
    case "$_rpt_override" in
        ''|*[!0-9]*)
            _ms_to_poll_ticks "$_rpt_ms"
            ;;
        *)
            if [ "$_rpt_override" -lt 1 ]; then
                TICKS_OUT=1
            else
                TICKS_OUT="$_rpt_override"
            fi
            ;;
    esac
}

has_diag_marker() {
    dm_dir="$1"
    [ -f "$dm_dir/MZD_DRIVE_DIAG" ] && [ ! -L "$dm_dir/MZD_DRIVE_DIAG" ]
}

cleanup_stage_dir() {
    case "$STAGE_DIR" in
        ''|'/') ;;
        *) rm -rf "$STAGE_DIR" 2>/dev/null || true ;;
    esac
}

is_mountpoint_active() {
    _ima_mp="$1"
    [ -n "$_ima_mp" ] && [ -r "$PROC_MOUNTS_FILE" ] || return 1
    while read -r _ima_src _ima_tgt _ima_rest; do
        if [ "$_ima_tgt" = "$_ima_mp" ]; then
            return 0
        fi
    done < "$PROC_MOUNTS_FILE" 2>/dev/null
    return 1
}

# Zero-fork `/proc/mounts` check: returns 0 iff `$1` is already mounted `ro` elsewhere
# (e.g. `mzdd`'s `/run/mzd/usb-bundle/sdXN` RO bundle mount). Allows `--locked-flush`
# to skip the doomed initial `mount -o rw` (eliminating Linux 7 VFS
# `Can't mount, would change RO state` dmesg spam on every flush) and cleanly
# mount `ro` -> `remount,rw` -> flush -> `sync` -> `remount,ro` -> `umount`.
is_dev_mounted_ro() {
    _imr_dev="$1"
    [ -n "$_imr_dev" ] && [ -r "$PROC_MOUNTS_FILE" ] || return 1
    while read -r _imr_src _imr_tgt _imr_fs _imr_opts _imr_rest; do
        if [ "$_imr_src" = "$_imr_dev" ]; then
            case ",${_imr_opts}," in
                *,ro,*) return 0 ;;
            esac
        fi
    done < "$PROC_MOUNTS_FILE" 2>/dev/null
    return 1
}

mount_diag_dev_rw() {
    _mdd_dev="$1"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    if is_dev_mounted_ro "$_mdd_dev"; then
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$_mdd_dev" "$MNT_DIR" 2>/dev/null; then
            MOUNTED_BY_US=1
            if mount -o remount,rw,noatime,sync,nosuid,nodev,noexec "$MNT_DIR" 2>/dev/null; then
                MOUNTED_RW=1
                return 0
            fi
        fi
        return 1
    fi
    if mount -t vfat -o rw,noatime,sync,nosuid,nodev,noexec "$_mdd_dev" "$MNT_DIR" 2>/dev/null; then
        MOUNTED_BY_US=1
        MOUNTED_RW=1
        return 0
    elif mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$_mdd_dev" "$MNT_DIR" 2>/dev/null; then
        # Fallback for races where another consumer mounted `$_mdd_dev` RO between our
        # `/proc/mounts` check and `mount -o rw` (e.g. concurrent `mzdd` bundle attach).
        MOUNTED_BY_US=1
        if mount -o remount,rw,noatime,sync,nosuid,nodev,noexec "$MNT_DIR" 2>/dev/null; then
            MOUNTED_RW=1
            return 0
        fi
    fi
    return 1
}

cleanup_mount() {
    if [ "$MOUNTED_BY_US" -eq 1 ]; then
        if [ "$MOUNTED_RW" -eq 1 ]; then
            # VFAT is mounted with `-o sync` and `mount -o remount,ro` atomically flushes that
            # superblock via kernel `sync_filesystem(sb)` without stalling `mmcblk0p4`. Reserve
            # global `sync` strictly as fallback on `remount,ro` failure or `FAST_SHUTDOWN=1`!
            remount_ro_ok=0
            for _r in 1 2 3; do
                if mount -o remount,ro,noatime,nosuid,nodev,noexec "$MNT_DIR" 2>/dev/null \
                    || mount -o remount,ro "$MNT_DIR" 2>/dev/null; then
                    remount_ro_ok=1
                    break
                fi
                usleep 50000 2>/dev/null || sleep 1
            done
            if [ "$remount_ro_ok" -ne 1 ]; then
                echo "DRIVE_DIAG_WARN: remount,ro failed for $MNT_DIR after 3 retries" >&2
                sync
            elif [ "${FAST_SHUTDOWN:-0}" = "1" ]; then
                sync
            fi
        fi
        umount_ok=0
        for _u in 1 2 3; do
            if umount "$MNT_DIR" 2>/dev/null; then
                umount_ok=1
                break
            fi
            usleep 50000 2>/dev/null || sleep 1
        done
        if [ "$umount_ok" -ne 1 ]; then
            echo "DRIVE_DIAG_WARN: umount failed for $MNT_DIR after 3 retries" >&2
        fi
        MOUNTED_BY_US=0
        MOUNTED_RW=0
    fi
    if [ "$LOCK_HELD" -eq 1 ]; then
        release_cmuboot_rw_lock "$LOCK_DIR"
        LOCK_HELD=0
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_SESSION_FILE" -eq 1 ] && [ -n "$SESSION_FILE" ]; then
        rm -f "$SESSION_FILE" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_OFFSETS_DIR" -eq 1 ] && [ -n "$OFFSETS_DIR" ]; then
        case "$OFFSETS_DIR" in ''|'/') ;; *) rm -rf "$OFFSETS_DIR" 2>/dev/null || true ;; esac
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_WIFI_1HZ_LOG" -eq 1 ] && [ -n "$WIFI_1HZ_LOG" ]; then
        rm -f "$WIFI_1HZ_LOG" "${WIFI_1HZ_LOG}.trim" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$EPHEMERAL_WLCORE_POST90" -eq 1 ] && [ -n "$WLCORE_POST90_CACHE" ]; then
        rm -f "$WLCORE_POST90_CACHE" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ -n "$PROBE_SEEN_FILE" ]; then
        rm -f "$PROBE_SEEN_FILE" 2>/dev/null || true
    fi
    if [ -z "$LOCKED_ACTION" ] && [ "$PID_FILE_OWNED" -eq 1 ] && [ -n "$PID_FILE" ] && [ ! -L "$PID_FILE" ]; then
        _pf_cur=""
        if [ -r "$PID_FILE" ]; then
            IFS= read -r _pf_cur < "$PID_FILE" 2>/dev/null || _pf_cur=""
            _pf_cur="${_pf_cur%"$CR"}"
        fi
        if [ "$_pf_cur" = "$$" ] || [ -z "$_pf_cur" ]; then
            rm -f "$PID_FILE" 2>/dev/null || true
        fi
        PID_FILE_OWNED=0
    fi
    if [ -z "$LOCKED_ACTION" ]; then
        cleanup_stage_dir
    fi
}

write_pid_file_atomic() {
    [ -z "$LOCKED_ACTION" ] && [ "$RUN_ONCE" != "1" ] || return 0
    [ -n "$PID_FILE" ] && [ ! -L "$PID_FILE" ] || return 0
    if [ -n "$FLUSHED_MARKER" ] && [ ! -L "$FLUSHED_MARKER" ]; then
        rm -f "$FLUSHED_MARKER" 2>/dev/null || true
    fi
    _wp_dir=$(dirname "$PID_FILE")
    mkdir -p "$_wp_dir" 2>/dev/null || return 0
    _wp_tmp="${PID_FILE}.tmp.$$"
    rm -f "$_wp_tmp" 2>/dev/null || true
    if printf '%s\n' "$$" > "$_wp_tmp" 2>/dev/null; then
        if mv -f "$_wp_tmp" "$PID_FILE" 2>/dev/null; then
            PID_FILE_OWNED=1
        else
            rm -f "$_wp_tmp" 2>/dev/null || true
        fi
    else
        rm -f "$_wp_tmp" 2>/dev/null || true
    fi
}

_count_cprxd_audio_events() {
    CUR_CPRXD_AUDIO_CNT=0
    _ca_log="${LOG_SRC_DIR}/cprxd.log"
    [ -f "$_ca_log" ] && [ ! -L "$_ca_log" ] && [ -r "$_ca_log" ] || return 0
    CUR_CPRXD_AUDIO_CNT=$(awk '/CARPLAY_OPEN_AUDIO|SETUP_AUDIO_FAILED|AUDIO_RX_ERR/ { c++ } END { print c + 0 }' "$_ca_log" 2>/dev/null || echo 0)
    case "$CUR_CPRXD_AUDIO_CNT" in
        ''|*[!0-9]*) CUR_CPRXD_AUDIO_CNT=0 ;;
    esac
}

stamp_flushed_marker() {
    if [ -n "$FLUSHED_MARKER" ] && [ ! -L "$FLUSHED_MARKER" ]; then
        _fm_dir=$(dirname "$FLUSHED_MARKER")
        mkdir -p "$_fm_dir" 2>/dev/null || true
        _fm_tmp="${FLUSHED_MARKER}.tmp.$$"
        rm -f "$_fm_tmp" 2>/dev/null || true
        if printf '1\n' > "$_fm_tmp" 2>/dev/null; then
            mv -f "$_fm_tmp" "$FLUSHED_MARKER" 2>/dev/null || rm -f "$_fm_tmp" 2>/dev/null || true
        else
            rm -f "$_fm_tmp" 2>/dev/null || true
        fi
    fi
}

handle_usr1_flush() {
    while [ "$FLUSH_REQ" -eq 1 ] && [ "$STOP_REQ" -eq 0 ]; do
        FLUSH_REQ=0
        if [ "$DIAG_ATTACHED" -eq 1 ]; then
            FAST_SHUTDOWN=1
            append_telemetry_sample
            flush_if_attached || true
            FAST_SHUTDOWN=0
        fi
    done
    # Only stamp `drive-diag-flushed` here if `SIGTERM` hasn't superseded us (if `STOP_REQ=1`,
    # the final shutdown exit path stamps the marker strictly after its last flush completes!).
    if [ "$STOP_REQ" -eq 0 ]; then
        stamp_flushed_marker
    fi
}

on_term() {
    STOP_REQ=1
    [ -n "$SLEEP_PID" ] && kill "$SLEEP_PID" 2>/dev/null || true
}
on_usr1() {
    FLUSH_REQ=1
    [ -n "$SLEEP_PID" ] && kill "$SLEEP_PID" 2>/dev/null || true
}

active_sleep() {
    [ "$STOP_REQ" -eq 0 ] && [ "$FLUSH_REQ" -eq 0 ] || return 0
    if command -v usleep >/dev/null 2>&1; then
        usleep "$POLL_INTERVAL_US" &
    elif [ "$POLL_INTERVAL_US" -le 100000 ] 2>/dev/null; then
        sleep 0.05 2>/dev/null &
    else
        sleep 0.5 2>/dev/null &
    fi
    SLEEP_PID=$!
    if [ "$STOP_REQ" -ne 0 ] || [ "$FLUSH_REQ" -ne 0 ]; then
        kill "$SLEEP_PID" 2>/dev/null || true
    fi
    wait "$SLEEP_PID" 2>/dev/null || true
    SLEEP_PID=""
}

dormant_sleep() {
    [ "$STOP_REQ" -eq 0 ] && [ "$FLUSH_REQ" -eq 0 ] || return 0
    if [ -n "$DORMANT_POLL_US" ] && [ "$DORMANT_POLL_US" -gt 0 ] 2>/dev/null; then
        usleep "$DORMANT_POLL_US" 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    else
        sleep "$DORMANT_SLEEP_S" &
        SLEEP_PID=$!
        if [ "$STOP_REQ" -ne 0 ] || [ "$FLUSH_REQ" -ne 0 ]; then
            kill "$SLEEP_PID" 2>/dev/null || true
        fi
        wait "$SLEEP_PID" 2>/dev/null || true
        SLEEP_PID=""
    fi
}

_is_scan_dev_node() {
    if [ "${MZD_DIAG_TEST_ALLOW_REGULAR_DEV:-0}" = "1" ]; then
        { [ -b "$1" ] || [ -f "$1" ]; } && [ ! -L "$1" ]
    else
        [ -b "$1" ] && [ ! -L "$1" ]
    fi
}

_seen_file_has_exact() {
    _sf_file="$1"
    _sf_key="$2"
    [ -f "$_sf_file" ] && [ ! -L "$_sf_file" ] || return 1
    while IFS= read -r _sf_ln; do
        [ "$_sf_ln" = "$_sf_key" ] && return 0
    done < "$_sf_file"
    return 1
}

is_diag_target_present() {
    if [ "$DIR_MODE" -eq 1 ]; then
        has_diag_marker "$USB_DIR"
        return $?
    fi
    [ -n "$BOOT_DEV" ] && _is_scan_dev_node "$BOOT_DEV" || return 1
    if _sd_disk_name_into "$BOOT_DEV"; then
        _dev_sysfs_size "$BOOT_DEV" "$_DISK_NAME_OUT" "${BOOT_DEV##*/}" "$SYS_BLOCK_DIR"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && return 1
    fi
    return 0
}

detach_diag_target() {
    dt_reason="${1:-unplugged}"
    echo "DRIVE_DIAG_DETACHED: target=${USB_DIR:-${BOOT_DEV:-none}} reason=${dt_reason}"
    DIAG_ATTACHED=0
    BOOT_SESSION_DIR=""
    if [ "$DIR_MODE" -eq 0 ]; then
        BOOT_DEV=""
    fi
    if [ -n "$SESSION_FILE" ] && [ ! -L "$SESSION_FILE" ]; then
        rm -f "$SESSION_FILE" 2>/dev/null || true
    fi
    reset_flush_offsets
    if [ -n "$PROBE_SEEN_FILE" ]; then
        rm -f "$PROBE_SEEN_FILE" 2>/dev/null || true
    fi
}

# Scan removable, writable `/dev/sd*` FAT16/FAT32 partitions strictly read-only for a regular
# non-symlink `MZD_DRIVE_DIAG` marker at root (NEVER touches `mmcblk*`/`ffx*`/`mtd*`, skips
# `size == 0` empty readers and read-only OEM Mazda Nav SD cards, and pure-shell negative-caches
# non-FAT / unformatted / non-diag sticks by `(dev, size, model)` until unplugged or swapped).
scan_removable_diag_dev() {
    _probe_cache_prune "$PROBE_SEEN_FILE" "$SYS_BLOCK_DIR"

    for cand in "$DEV_DIR"/sd[a-z][0-9]* "$DEV_DIR"/sd[a-z]; do
        _is_scan_dev_node "$cand" || continue
        c_base="${cand##*/}"
        case "$c_base" in
            sd[a-z])
                [ -e "${cand}1" ] && continue
                c_disk="$c_base"
                ;;
            sd[a-z][0-9]*)
                _sd_disk_name_into "$cand" || continue
                c_disk="$_DISK_NAME_OUT"
                ;;
            *)
                continue
                ;;
        esac
        is_removable_writable_sd_disk "$c_disk" "$c_base" "$SYS_BLOCK_DIR" || continue

        _dev_sysfs_size "$cand" "$c_disk" "$c_base" "$SYS_BLOCK_DIR"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        c_sz="${_DEV_SYSFS_SIZE:-unknown}"

        c_mod=""
        if [ -r "${SYS_BLOCK_DIR}/${c_disk}/device/model" ]; then
            IFS= read -r c_mod < "${SYS_BLOCK_DIR}/${c_disk}/device/model" 2>/dev/null || c_mod=""
            c_mod="${c_mod%"$CR"}"
            while :; do
                case "$c_mod" in
                    *'|'*) c_mod="${c_mod%%|*}_${c_mod#*|}" ;;
                    *) break ;;
                esac
            done
        fi
        [ -n "$c_mod" ] || c_mod="nomodel"
        c_key="${cand}|${c_sz}|${c_mod}"
        if _seen_file_has_exact "$PROBE_SEEN_FILE" "$c_key"; then
            continue
        fi
        if ! read_fat_label "$cand" >/dev/null 2>&1; then
            printf '%s\n' "$c_key" >> "$PROBE_SEEN_FILE" 2>/dev/null || true
            continue
        fi
        probe_rc=0
        if [ -n "${MZD_DIAG_TEST_PROBE_CMD:-}" ]; then
            "$MZD_DIAG_TEST_PROBE_CMD" "$cand" || probe_rc=$?
        else
            run_with_usb_fat32_lock "$USB_FAT32_LOCK" "$LOCK_TIMEOUT_S" sh "$0" --locked-probe "$cand" || probe_rc=$?
        fi
        if [ "$probe_rc" -eq 0 ]; then
            BOOT_DEV="$cand"
            return 0
        fi
        # Keep transient lock contention (rc=75) retryable; negative-cache absent-marker sticks.
        if [ "$probe_rc" -ne 75 ]; then
            printf '%s\n' "$c_key" >> "$PROBE_SEEN_FILE" 2>/dev/null || true
        fi
    done
    return 1
}

try_attach_diag_target() {
    if [ "$DIR_MODE" -eq 1 ]; then
        has_diag_marker "$USB_DIR"
        return $?
    fi
    scan_removable_diag_dev
}

flush_if_attached() {
    [ "$DIAG_ATTACHED" -eq 1 ] || return 0
    if ! flush_snapshot; then
        if [ "$AUTO_SCAN" -eq 1 ] && ! is_diag_target_present; then
            detach_diag_target "io_error"
        fi
        return 1
    fi
    return 0
}

# Internal child dispatch executed strictly while parent holds shared `/run/mzd-init/usb-fat32.lock` flock!
run_locked_diag_action() {
    if [ "$LOCKED_ACTION" = "probe" ]; then
        [ -n "$BOOT_DEV" ] && [ -b "$BOOT_DEV" ] || exit 1
        mkdir -p "$MNT_DIR" 2>/dev/null || true
        if is_mountpoint_active "$MNT_DIR"; then
            mount -o remount,ro "$MNT_DIR" 2>/dev/null || true
            umount "$MNT_DIR" 2>/dev/null || exit 1
        fi
        marker_ok=0
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$BOOT_DEV" "$MNT_DIR" 2>/dev/null; then
            MOUNTED_BY_US=1
            MOUNTED_RW=0
            if has_diag_marker "$MNT_DIR"; then
                marker_ok=1
            fi
            cleanup_mount
        else
            cleanup_mount
        fi
        [ "$marker_ok" -eq 1 ] && exit 0
        exit 1
    elif [ "$LOCKED_ACTION" = "flush" ]; then
        [ -n "$BOOT_DEV" ] && [ -b "$BOOT_DEV" ] || exit 1
        load_boot_session_id || true
        mkdir -p "$MNT_DIR" 2>/dev/null || true
        if is_mountpoint_active "$MNT_DIR"; then
            mount -o remount,ro "$MNT_DIR" 2>/dev/null || true
            umount "$MNT_DIR" 2>/dev/null || exit 1
        fi
        flush_rc=1
        if mount_diag_dev_rw "$BOOT_DEV"; then
            # Re-verify regular marker before writing (fail-closed if drive swapped!)
            if has_diag_marker "$MNT_DIR"; then
                if flush_snapshot_to_dir "$MNT_DIR"; then
                    save_boot_session_id || true
                    flush_rc=0
                fi
            fi
            cleanup_mount
            exit "$flush_rc"
        fi
        cleanup_mount
        exit 1
    elif [ "$LOCKED_ACTION" = "dir-flush" ]; then
        [ -n "$USB_DIR" ] && [ -d "$USB_DIR" ] || exit 1
        load_boot_session_id || true
        if ! has_diag_marker "$USB_DIR"; then
            exit 1
        fi
        if flush_snapshot_to_dir "$USB_DIR"; then
            save_boot_session_id || true
            sync
            exit 0
        fi
        exit 1
    fi
}
