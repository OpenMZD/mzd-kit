#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Drive-Diag Incremental Byte-Offset Tracking & Zero-Secret RAM Staging.

_file_size() {
    [ -f "$1" ] && [ ! -L "$1" ] && [ -r "$1" ] || { echo 0; return 1; }
    _fs_b=$(wc -c < "$1" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    case "$_fs_b" in ''|*[!0-9]*) _fs_b=0 ;; esac
    printf '%s\n' "$_fs_b"
}

_file_sig() {
    _sg_p="$1"
    [ -f "$_sg_p" ] && [ ! -L "$_sg_p" ] && [ -r "$_sg_p" ] || return 1
    _sg_sz=$(_file_size "$_sg_p")
    if command -v sha256sum >/dev/null 2>&1; then
        _sg_h=$(sha256sum "$_sg_p" 2>/dev/null | awk '{ print $1 }')
    elif command -v shasum >/dev/null 2>&1; then
        _sg_h=$(shasum -a 256 "$_sg_p" 2>/dev/null | awk '{ print $1 }')
    else
        return 1
    fi
    [ -n "$_sg_h" ] || return 1
    printf '%s|%s\n' "$_sg_sz" "$_sg_h"
}

_offset_key() {
    _ok_in="$1"
    _ok_out=""
    while :; do
        case "$_ok_in" in
            */*)
                _ok_out="${_ok_out}${_ok_in%%/*}__"
                _ok_in="${_ok_in#*/}"
                ;;
            *)
                _ok_out="${_ok_out}${_ok_in}"
                break
                ;;
        esac
    done
    printf '%s\n' "$_ok_out"
}

reset_flush_offsets() {
    case "$OFFSETS_DIR" in
        ''|'/') return 0 ;;
    esac
    [ ! -L "$OFFSETS_DIR" ] || return 0
    rm -rf "$OFFSETS_DIR" 2>/dev/null || true
}

_read_cached_offset() {
    _ro_f="${OFFSETS_DIR}/off.$1"
    if [ -f "$_ro_f" ] && [ ! -L "$_ro_f" ] && [ -r "$_ro_f" ]; then
        IFS= read -r _ro_v < "$_ro_f" 2>/dev/null || _ro_v=""
        _ro_v="${_ro_v%"$CR"}"
        case "$_ro_v" in
            ''|*[!0-9]*) ;;
            *) printf '%s\n' "$_ro_v"; return 0 ;;
        esac
    fi
    printf '%s\n' "-1"
}

_write_cached_offset() {
    _wo_k="$1"
    _wo_v="$2"
    [ -n "$OFFSETS_DIR" ] && [ ! -L "$OFFSETS_DIR" ] || return 0
    mkdir -p "$OFFSETS_DIR" 2>/dev/null || return 0
    _wo_f="${OFFSETS_DIR}/off.${_wo_k}"
    [ ! -L "$_wo_f" ] || return 0
    if [ "$_wo_v" -lt 0 ] 2>/dev/null; then
        rm -f "$_wo_f" 2>/dev/null || true
        return 0
    fi
    _wo_tmp="${_wo_f}.tmp.$$"
    if printf '%s\n' "$_wo_v" > "$_wo_tmp" 2>/dev/null; then
        mv -f "$_wo_tmp" "$_wo_f" 2>/dev/null || rm -f "$_wo_tmp" 2>/dev/null || true
    else
        rm -f "$_wo_tmp" 2>/dev/null || true
    fi
}

_read_cached_sig() {
    _rs_f="${OFFSETS_DIR}/sig.$1"
    if [ -f "$_rs_f" ] && [ ! -L "$_rs_f" ] && [ -r "$_rs_f" ]; then
        IFS= read -r _rs_v < "$_rs_f" 2>/dev/null || _rs_v=""
        _rs_v="${_rs_v%"$CR"}"
        [ -n "$_rs_v" ] && { printf '%s\n' "$_rs_v"; return 0; }
    fi
    return 1
}

_write_cached_sig() {
    _ws_k="$1"
    _ws_v="$2"
    [ -n "$OFFSETS_DIR" ] && [ ! -L "$OFFSETS_DIR" ] || return 0
    mkdir -p "$OFFSETS_DIR" 2>/dev/null || return 0
    _ws_f="${OFFSETS_DIR}/sig.${_ws_k}"
    [ ! -L "$_ws_f" ] || return 0
    _ws_tmp="${_ws_f}.tmp.$$"
    if printf '%s\n' "$_ws_v" > "$_ws_tmp" 2>/dev/null; then
        mv -f "$_ws_tmp" "$_ws_f" 2>/dev/null || rm -f "$_ws_tmp" 2>/dev/null || true
    else
        rm -f "$_ws_tmp" 2>/dev/null || true
    fi
}

# Stage one append-only log file incrementally (skip / delta / full bounded fallback) into STAGE_DIR.
# Usage: stage_append_only_log <rel_path> <src_path> <max_bytes>
stage_append_only_log() {
    _sa_rel="$1"
    _sa_src="$2"
    _sa_max="$3"
    [ -f "$_sa_src" ] && [ ! -L "$_sa_src" ] && [ -r "$_sa_src" ] || return 0
    _sa_cur=$(_file_size "$_sa_src")
    _sa_key=$(_offset_key "$_sa_rel")
    _sa_prev=$(_read_cached_offset "$_sa_key")

    if [ "$_sa_prev" -ge 0 ] && [ "$_sa_cur" -eq "$_sa_prev" ] && [ "$_sa_cur" -le "$_sa_max" ]; then
        printf 'skip|%s|%s|%s|%s|%s|%s\n' "$_sa_rel" "$_sa_key" "$_sa_prev" "$_sa_cur" "$_sa_max" "$_sa_src" >> "$STAGE_DIR/.append-plan"
        return 0
    fi

    if [ "$_sa_prev" -gt 0 ] && [ "$_sa_cur" -gt "$_sa_prev" ] && [ "$_sa_cur" -le "$_sa_max" ]; then
        _sa_delta=$((_sa_cur - _sa_prev))
        _sa_start=$((_sa_prev + 1))
        _sa_dst="$STAGE_DIR/delta/$_sa_rel"
        mkdir -p "$(dirname "$_sa_dst")" 2>/dev/null || true
        tail -c "+${_sa_start}" "$_sa_src" 2>/dev/null | head -c "$_sa_delta" > "$_sa_dst" 2>/dev/null || true
        _sa_got=$(_file_size "$_sa_dst")
        if [ "$_sa_got" -eq "$_sa_delta" ]; then
            printf 'append|%s|%s|%s|%s|%s|%s\n' "$_sa_rel" "$_sa_key" "$_sa_prev" "$_sa_cur" "$_sa_max" "$_sa_src" >> "$STAGE_DIR/.append-plan"
            return 0
        fi
        rm -f "$_sa_dst" 2>/dev/null || true
    fi

    _sa_dst="$STAGE_DIR/full/$_sa_rel"
    mkdir -p "$(dirname "$_sa_dst")" 2>/dev/null || true
    copy_bounded_log "$_sa_src" "$_sa_dst" "$_sa_max"
    # Measure exact staged size AFTER copy_bounded_log so concurrent daemon appends between
    # initial _file_size and copy_bounded_log never leave cached offset < staged USB bytes!
    _sa_copied=$(_file_size "$_sa_dst")
    _sa_new_off="$_sa_copied"
    if [ "$_sa_cur" -gt "$_sa_max" ] || [ "$_sa_copied" -ge "$_sa_max" ]; then
        _sa_new_off="-1"
    fi
    printf 'full|%s|%s|%s|%s|%s|%s\n' "$_sa_rel" "$_sa_key" "$_sa_copied" "$_sa_new_off" "$_sa_max" "$_sa_src" >> "$STAGE_DIR/.append-plan"
    return 0
}

stage_ram_snapshot() {
    case "$STAGE_DIR" in
        ''|'/') return 1 ;;
    esac
    rm -rf "$STAGE_DIR" 2>/dev/null || true
    mkdir -p "$STAGE_DIR/logs" "$STAGE_DIR/full/logs" "$STAGE_DIR/delta/logs" 2>/dev/null || return 1
    : > "$STAGE_DIR/.append-plan" 2>/dev/null || return 1

    # 1. Full kernel dmesg (bounded to 32 MiB) + `/proc/cmdline` + `/proc/interrupts`
    if command -v dmesg >/dev/null 2>&1; then
        dmesg 2>&1 | tail -c "$LOG_COPY_MAX_BYTES" > "$STAGE_DIR/dmesg.txt" 2>/dev/null || true
    else
        echo "(dmesg unavailable)" > "$STAGE_DIR/dmesg.txt"
    fi
    if [ -r "$PROC_CMDLINE_FILE" ] && [ ! -L "$PROC_CMDLINE_FILE" ]; then
        cat "$PROC_CMDLINE_FILE" > "$STAGE_DIR/cmdline.txt" 2>/dev/null || echo "(cmdline unreadable)" > "$STAGE_DIR/cmdline.txt"
    else
        echo "(cmdline unavailable)" > "$STAGE_DIR/cmdline.txt"
    fi
    if [ -r "$PROC_INTERRUPTS_FILE" ] && [ ! -L "$PROC_INTERRUPTS_FILE" ]; then
        cat "$PROC_INTERRUPTS_FILE" > "$STAGE_DIR/interrupts.txt" 2>/dev/null || echo "(interrupts unreadable)" > "$STAGE_DIR/interrupts.txt"
    else
        echo "(interrupts unavailable)" > "$STAGE_DIR/interrupts.txt"
    fi

    # 2. All timestamped ADV7180 I2C register dumps (startup + pre/during/post-Reverse)
    if [ -f "$ADV_LOG" ] && [ ! -L "$ADV_LOG" ]; then
        cp -f "$ADV_LOG" "$STAGE_DIR/adv7180-regs.txt" 2>/dev/null || true
    else
        echo "(no ADV7180 dumps recorded yet)" > "$STAGE_DIR/adv7180-regs.txt"
    fi

    # 3. Cached heavy hardware probes (captured at boot, first audio active, Reverse exit)
    if [ -f "$HEAVY_CAM_CACHE" ] && [ ! -L "$HEAVY_CAM_CACHE" ]; then
        cp -f "$HEAVY_CAM_CACHE" "$STAGE_DIR/camera-pipe.txt" 2>/dev/null || true
    else
        echo "(camera-pipe probe not captured yet)" > "$STAGE_DIR/camera-pipe.txt"
    fi
    if [ -f "$HEAVY_HW_CACHE" ] && [ ! -L "$HEAVY_HW_CACHE" ]; then
        cp -f "$HEAVY_HW_CACHE" "$STAGE_DIR/bt-wifi-alsa.txt" 2>/dev/null || true
    else
        echo "(bt-wifi-alsa probe not captured yet)" > "$STAGE_DIR/bt-wifi-alsa.txt"
    fi
    if [ -f "$WLCORE_POST90_CACHE" ] && [ ! -L "$WLCORE_POST90_CACHE" ]; then
        cp -f "$WLCORE_POST90_CACHE" "$STAGE_DIR/wlcore-post90.txt" 2>/dev/null || true
    fi

    # 4. Continuous flight-recorder telemetry time-series (incremental byte-offset append, 16 MiB cap)
    stage_append_only_log "telemetry.jsonl" "$TELEM_LOG" "$TELEM_LOG_MAX_BYTES"
    # 4b. High-res 1 Hz Wi-Fi spike telemetry (incremental byte-offset append, 4 MiB cap)
    stage_append_only_log "wifi-1hz.jsonl" "$WIFI_1HZ_LOG" "$WIFI_1HZ_LOG_MAX_BYTES"

    # 5a. Strictly allowlisted append-only non-secret service logs (incremental byte-offset append,
    #     32 MiB cap; NEVER hostapd.conf, wifi-psk, homekit.bin, or BlueZ LinkKeys!)
    for lf in \
        init.log \
        boot-stages.log \
        mzdd.log \
        mzd-guest.log \
        cprxd.log \
        bluetoothd.log \
        hostapd.log \
        udhcpd.log \
        v4l2_cam.log \
        bt-addr.log \
        boot-settle.log \
        dbus.log \
        vpu-daemon.log \
        persist-init.log; do
        stage_append_only_log "logs/$lf" "$LOG_SRC_DIR/$lf" "$LOG_COPY_MAX_BYTES"
    done

    # 5b. Rotated `.prev` service archives (copied/skipped via SHA-256 signature)
    for lf in \
        mzdd.log.prev \
        mzd-guest.log.prev \
        cprxd.log.prev \
        v4l2_cam.log.prev \
        vpu-daemon.log.prev; do
        copy_bounded_log "$LOG_SRC_DIR/$lf" "$STAGE_DIR/logs/$lf" "$LOG_COPY_MAX_BYTES"
    done
    # 6. Layer-1 `mzdd` 64 KiB Flight Recorder trace, lock-free `mzdctl status` (`state.shm`),
    #    and strictly allowlisted sanitized `hw-prefs.cfg`:
    #    - On fast `SIGTERM` shutdown (`FAST_SHUTDOWN=1`), skip live `mzdctl diag` socket IPC
    #      so `mzdd` can never deadlock while waiting <= 800 ms for `drive-diag.sh` to flush!
    #      Instead copy `/tmp/mzdd-flight-recorder.txt` pre-dumped atomically by `mzdd` before SIGTERM.
    #    - On normal periodic/edge flushes, query `mzdctl diag` live (bounded <= 2 s), logging any
    #      error + falling back to `/tmp/mzdd-flight-recorder.txt` on failure.
    if [ "${FAST_SHUTDOWN:-0}" = "1" ]; then
        _copy_flight_recorder_fallback "$STAGE_DIR/logs/mzdd-flight-recorder.txt"
    else
        capture_mzdd_flight_recorder "$STAGE_DIR/logs/mzdd-flight-recorder.txt"
    fi
    capture_mzdctl_status "$STAGE_DIR/logs/mzdctl-status.txt"
    capture_hw_prefs_sanitized "$STAGE_DIR/logs/hw-prefs.cfg"
    # Stage `drive-diag.log` AFTER the captures above so any `DRIVE_DIAG_WARN` emitted in this
    # snapshot is immediately flushed to USB in the same cycle.
    stage_append_only_log "logs/drive-diag.log" "$LOG_SRC_DIR/drive-diag.log" "$LOG_COPY_MAX_BYTES"
    # 7. Compatible User UI / Guest structured logs from `$MZD_GUEST_LOG_DIR` (non-symlink regular files only)
    sweep_guest_logs "$STAGE_DIR/logs/guest"
    for cr_f in "$LOG_SRC_DIR"/crash-*.txt; do
        [ -f "$cr_f" ] && [ ! -L "$cr_f" ] || continue
        copy_bounded_log "$cr_f" "$STAGE_DIR/logs/$(basename "$cr_f")" "$LOG_COPY_MAX_BYTES"
    done
    return 0
}
