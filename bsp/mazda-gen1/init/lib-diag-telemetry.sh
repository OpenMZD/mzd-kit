#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Drive-Diag 1 Hz Wi-Fi Sampler, JSONL Telemetry, Flight Recorder & Guest Logs.

# W_WL_RET, W_WL_EXC, W_AP_PS, W_AP_PS_RAW, W_SG, W_WL_REC, W_TX_BLK, W_TXQ.
_sample_wifi_sta_and_wlcore() {
    W_RSSI="null"
    W_RXBR="null"
    W_TXBR="null"
    W_TX_PKTS="null"
    W_TX_RET="null"
    W_TX_FAIL="null"
    W_RX_PKTS="null"
    W_RX_DROP="null"
    W_INACT="null"
    W_WL_RET="null"
    W_WL_EXC="null"
    W_AP_PS="null"
    W_AP_PS_RAW=""
    W_SG="null"
    W_WL_REC="null"
    W_TX_BLK="null"
    _w_q0="null"
    _w_q1="null"
    _w_q2="null"
    _w_q3="null"

    if [ -x "$IW_CMD" ]; then
        iw_sta=$("$IW_CMD" dev wlan0 station dump 2>/dev/null || true)
        eval "$(printf '%s\n' "$iw_sta" | awk '
            /^[[:space:]]*inactive time:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_INACT=%s\n", v }
            /^[[:space:]]*rx packets:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_RX_PKTS=%s\n", v }
            /^[[:space:]]*tx packets:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_TX_PKTS=%s\n", v }
            /^[[:space:]]*tx retries:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_TX_RET=%s\n", v }
            /^[[:space:]]*tx failed:/ { v=$3; gsub(/[^0-9]/, "", v); if (v != "") printf "W_TX_FAIL=%s\n", v }
            /^[[:space:]]*rx drop misc:/ { v=$4; gsub(/[^0-9]/, "", v); if (v != "") printf "W_RX_DROP=%s\n", v }
            /^[[:space:]]*signal avg:/ { v=$3; gsub(/[^0-9-]/, "", v); if (v != "") printf "W_RSSI=%s\n", v }
            /^[[:space:]]*rx bitrate:/ {
                s = $0
                sub(/^[[:space:]]*rx bitrate:[[:space:]]*/, "", s)
                gsub(/[^A-Za-z0-9.\/ -]/, "", s)
                if (s != "") printf "W_RXBR=\"\\\"%s\\\"\"\n", s
            }
            /^[[:space:]]*tx bitrate:/ {
                s = $0
                sub(/^[[:space:]]*tx bitrate:[[:space:]]*/, "", s)
                gsub(/[^A-Za-z0-9.\/ -]/, "", s)
                if (s != "") printf "W_TXBR=\"\\\"%s\\\"\"\n", s
            }
        ')"
    fi

    for wl_dir in "$WLCORE_DEBUG_ROOT"/phy*/wlcore; do
        [ -d "$wl_dir" ] || continue
        if [ -f "$wl_dir/retry_count" ] && [ ! -L "$wl_dir/retry_count" ] && [ -r "$wl_dir/retry_count" ]; then
            _v=""
            IFS= read -r _v < "$wl_dir/retry_count" 2>/dev/null || _v=""
            _v="${_v%"$CR"}"
            _v="${_v#"${_v%%[! 	]*}"}"
            _v="${_v%"${_v##*[! 	]}"}"
            case "$_v" in ''|*[!0-9]*) ;; *) W_WL_RET="$_v" ;; esac
        fi
        if [ -f "$wl_dir/excessive_retries" ] && [ ! -L "$wl_dir/excessive_retries" ] && [ -r "$wl_dir/excessive_retries" ]; then
            _v=""
            IFS= read -r _v < "$wl_dir/excessive_retries" 2>/dev/null || _v=""
            _v="${_v%"$CR"}"
            _v="${_v#"${_v%%[! 	]*}"}"
            _v="${_v%"${_v##*[! 	]}"}"
            case "$_v" in ''|*[!0-9]*) ;; *) W_WL_EXC="$_v" ;; esac
        fi
        if [ -f "$wl_dir/driver_state" ] && [ ! -L "$wl_dir/driver_state" ] && [ -r "$wl_dir/driver_state" ]; then
            # Snapshot debugfs driver_state in a single atomic buffered `cat` read (avoids
            # byte-at-a-time shell `read` tearing tokens mid-update into `00x` or `None`)
            # and validate every token strictly before eval/JSON emission.
            _ds_buf=$(cat "$wl_dir/driver_state" 2>/dev/null || true)
            if [ -n "$_ds_buf" ]; then
                eval "$(printf '%s\n' "$_ds_buf" | awk '
                    function norm_uint(s) {
                        while (length(s) > 1 && substr(s, 1, 1) == "0") s = substr(s, 2)
                        return s
                    }
                    function norm_int(s, neg) {
                        neg = ""
                        if (substr(s, 1, 1) == "-") { neg = "-"; s = substr(s, 2) }
                        s = norm_uint(s)
                        return (s == "0") ? "0" : (neg s)
                    }
                    {
                        sub(/\r$/, "", $0)
                        eq = index($0, "=")
                        if (eq <= 1) next
                        k = substr($0, 1, eq - 1)
                        v = substr($0, eq + 1)
                        gsub(/^[ \t]+|[ \t]+$/, "", k)
                        gsub(/^[ \t]+|[ \t]+$/, "", v)
                        if (k == "ap_fw_ps_map") {
                            if (v ~ /^0[xX][0-9A-Fa-f]+$/) {
                                printf "W_AP_PS_RAW=%s\nW_AP_PS=\"\\\"%s\\\"\"\n", v, v
                            }
                        } else if (k == "sg_enabled") {
                            if (v ~ /^-?[0-9]+$/) printf "W_SG=%s\n", norm_int(v)
                        } else if (k == "recovery_count") {
                            if (v ~ /^[0-9]+$/) printf "W_WL_REC=%s\n", norm_uint(v)
                        } else if (k == "tx_blocks_available") {
                            if (v ~ /^[0-9]+$/) printf "W_TX_BLK=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[0]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q0=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[1]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q1=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[2]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q2=%s\n", norm_uint(v)
                        } else if (k == "tx_queue_count[3]") {
                            if (v ~ /^[0-9]+$/) printf "_w_q3=%s\n", norm_uint(v)
                        }
                    }
                ')"
            fi
        fi
        break
    done
    W_TXQ="[${_w_q0},${_w_q1},${_w_q2},${_w_q3}]"
}

# 1 Hz Wi-Fi spike telemetry state (strictly armed-only, paused during Reverse).
W1HZ_PREV_TX=""
W1HZ_PREV_RET=""
W1HZ_PREV_FAIL=""
W1HZ_PREV_RX=""
W1HZ_PREV_WL_RET=""
W1HZ_PREV_WL_EXC=""
W1HZ_IN_SPIKE=0
W1HZ_LAST_EMIT_UP=-1

_reset_wifi_1hz_prev() {
    W1HZ_PREV_TX=""
    W1HZ_PREV_RET=""
    W1HZ_PREV_FAIL=""
    W1HZ_PREV_RX=""
    W1HZ_PREV_WL_RET=""
    W1HZ_PREV_WL_EXC=""
}

_reset_wifi_1hz_state() {
    _reset_wifi_1hz_prev
    W1HZ_IN_SPIKE=0
    W1HZ_LAST_EMIT_UP=-1
}

DELTA_OUT=0
_calc_counter_delta() {
    _cd_cur="$1"
    _cd_prev="$2"
    DELTA_OUT=0
    case "$_cd_cur" in ''|*[!0-9]*) return 0 ;; esac
    case "$_cd_prev" in ''|*[!0-9]*) return 0 ;; esac
    if [ "$_cd_cur" -ge "$_cd_prev" ]; then
        DELTA_OUT=$((_cd_cur - _cd_prev))
    fi
}

# High-res 1 Hz Wi-Fi spike telemetry (`/tmp/wifi-1hz.jsonl`):
# - Always emits during uptime <= WIFI_1HZ_WINDOW_S (default 120 s).
# - After WIFI_1HZ_WINDOW_S, emits strictly on anomaly/spike rows (`dret >= 15`, `dfail > 0`,
#   `dwl_exc > 0`, `ap_fw_ps != 0x0`, `inactive_ms >= 250`, `sg_coex != 0`), on spike -> clean
#   exit boundary, or once every WIFI_1HZ_HB_S (30 s) quiet heartbeat.
# - Always updates previous counters on every 1 Hz tick so deltas remain true 1-second deltas!
append_wifi_1hz_sample() {
    _w1_up=$(read_uptime)
    case "$_w1_up" in ''|*[!0-9.]*) _w1_up="0" ;; esac
    read_uptime_int || UPTIME_INT_OUT=0
    _w1_up_int="$UPTIME_INT_OUT"

    _sample_wifi_sta_and_wlcore

    _calc_counter_delta "$W_TX_PKTS" "$W1HZ_PREV_TX"; _dtx="$DELTA_OUT"
    _calc_counter_delta "$W_TX_RET" "$W1HZ_PREV_RET"; _dret="$DELTA_OUT"
    _calc_counter_delta "$W_TX_FAIL" "$W1HZ_PREV_FAIL"; _dfail="$DELTA_OUT"
    _calc_counter_delta "$W_RX_PKTS" "$W1HZ_PREV_RX"; _drx="$DELTA_OUT"
    _calc_counter_delta "$W_WL_RET" "$W1HZ_PREV_WL_RET"; _dwl_ret="$DELTA_OUT"
    _calc_counter_delta "$W_WL_EXC" "$W1HZ_PREV_WL_EXC"; _dwl_exc="$DELTA_OUT"

    case "$W_TX_PKTS" in ''|*[!0-9]*) W1HZ_PREV_TX="" ;; *) W1HZ_PREV_TX="$W_TX_PKTS" ;; esac
    case "$W_TX_RET" in ''|*[!0-9]*) W1HZ_PREV_RET="" ;; *) W1HZ_PREV_RET="$W_TX_RET" ;; esac
    case "$W_TX_FAIL" in ''|*[!0-9]*) W1HZ_PREV_FAIL="" ;; *) W1HZ_PREV_FAIL="$W_TX_FAIL" ;; esac
    case "$W_RX_PKTS" in ''|*[!0-9]*) W1HZ_PREV_RX="" ;; *) W1HZ_PREV_RX="$W_RX_PKTS" ;; esac
    case "$W_WL_RET" in ''|*[!0-9]*) W1HZ_PREV_WL_RET="" ;; *) W1HZ_PREV_WL_RET="$W_WL_RET" ;; esac
    case "$W_WL_EXC" in ''|*[!0-9]*) W1HZ_PREV_WL_EXC="" ;; *) W1HZ_PREV_WL_EXC="$W_WL_EXC" ;; esac

    _w1_spike=0
    if [ "$_dret" -ge 15 ] || [ "$_dfail" -gt 0 ] || [ "$_dwl_exc" -gt 0 ]; then
        _w1_spike=1
    fi
    case "$W_AP_PS_RAW" in
        *[123456789ABCDEFabcdef]*) _w1_spike=1 ;;
    esac
    case "$W_INACT" in
        ''|*[!0-9]*) ;;
        *) [ "$W_INACT" -ge 250 ] && _w1_spike=1 ;;
    esac
    case "$W_SG" in
        ''|*[!0-9-]*) ;;
        *) [ "$W_SG" -ne 0 ] && _w1_spike=1 ;;
    esac

    _w1_emit=0
    if [ "$_w1_up_int" -le "$WIFI_1HZ_WINDOW_S" ]; then
        _w1_emit=1
    elif [ "$_w1_spike" -eq 1 ] || [ "$W1HZ_IN_SPIKE" -eq 1 ]; then
        _w1_emit=1
    elif [ "$W1HZ_LAST_EMIT_UP" -lt 0 ] || [ "$_w1_up_int" -lt "$W1HZ_LAST_EMIT_UP" ] \
        || [ $((_w1_up_int - W1HZ_LAST_EMIT_UP)) -ge "$WIFI_1HZ_HB_S" ]; then
        _w1_emit=1
    fi

    W1HZ_IN_SPIKE="$_w1_spike"
    [ "$_w1_emit" -eq 1 ] || return 0
    W1HZ_LAST_EMIT_UP="$_w1_up_int"

    # Bound wifi-1hz.jsonl cleanly in RAM (4 MiB -> keep 3 MiB)
    if [ -f "$WIFI_1HZ_LOG" ] && [ ! -L "$WIFI_1HZ_LOG" ]; then
        _w1_sz=$(wc -c < "$WIFI_1HZ_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
        case "$_w1_sz" in ''|*[!0-9]*) _w1_sz=0 ;; esac
        if [ "$_w1_sz" -ge "$WIFI_1HZ_LOG_MAX_BYTES" ]; then
            tail -c "$WIFI_1HZ_LOG_TRIM_KEEP_BYTES" "$WIFI_1HZ_LOG" 2>/dev/null | tail -n +2 > "${WIFI_1HZ_LOG}.trim" 2>/dev/null \
                && mv -f "${WIFI_1HZ_LOG}.trim" "$WIFI_1HZ_LOG" 2>/dev/null || true
        fi
    fi

    [ ! -L "$WIFI_1HZ_LOG" ] || return 0
    printf '{"u":%s,"rssi":%s,"rx_br":%s,"tx_br":%s,"tx":%s,"ret":%s,"fail":%s,"rx":%s,"rdrop":%s,"inact":%s,"wl_ret":%s,"wl_exc":%s,"ps":%s,"sg":%s,"txblk":%s,"txq":%s,"dtx":%s,"dret":%s,"dfail":%s,"drx":%s,"dwl_ret":%s,"dwl_exc":%s}\n' \
        "$_w1_up" "$W_RSSI" "$W_RXBR" "$W_TXBR" "$W_TX_PKTS" "$W_TX_RET" "$W_TX_FAIL" \
        "$W_RX_PKTS" "$W_RX_DROP" "$W_INACT" "$W_WL_RET" "$W_WL_EXC" "$W_AP_PS" "$W_SG" \
        "$W_TX_BLK" "$W_TXQ" "$_dtx" "$_dret" "$_dfail" "$_drx" "$_dwl_ret" "$_dwl_exc" \
        >> "$WIFI_1HZ_LOG" 2>/dev/null || true
}

# Lightweight 10s flight-recorder JSONL sample (pure /proc, /sys, iw station dump,
# clock-gate-guarded SSI1 regs; ZERO bt-info, ZERO i2cdump, ZERO media-ctl, ZERO secrets!).
append_telemetry_sample() {
    t_up=$(read_uptime)
    case "$t_up" in ''|*[!0-9.]*) t_up="0" ;; esac

    t_ch="null"
    t_txpower="null"

    if [ -x "$IW_CMD" ]; then
        iw_info=$("$IW_CMD" dev wlan0 info 2>/dev/null || true)
        eval "$(printf '%s\n' "$iw_info" | awk '
            /^[[:space:]]*channel[[:space:]]+[0-9]+/ {
                c = $2; gsub(/[^0-9]/, "", c)
                if (c != "") printf "t_ch=%s\n", c
            }
            /^[[:space:]]*txpower[[:space:]]+-?[0-9]+/ {
                p = $2; gsub(/[^0-9.-]/, "", p)
                if (p != "") printf "t_txpower=%s\n", p
            }
        ')"
    fi
    if [ "$t_ch" = "null" ] && [ -f "$WIFI_CH_FILE" ] && [ ! -L "$WIFI_CH_FILE" ] && [ -r "$WIFI_CH_FILE" ]; then
        c_f=$(head -n 1 "$WIFI_CH_FILE" 2>/dev/null | tr -d '\r\n ')
        case "$c_f" in 1|6|11) t_ch="$c_f" ;; esac
    fi

    _sample_wifi_sta_and_wlcore
    t_rssi="$W_RSSI"
    t_rxbr="$W_RXBR"
    t_txbr="$W_TXBR"
    t_tx_pkts="$W_TX_PKTS"
    t_tx_ret="$W_TX_RET"
    t_tx_fail="$W_TX_FAIL"
    t_rx_pkts="$W_RX_PKTS"
    t_rx_drop="$W_RX_DROP"
    t_inact="$W_INACT"
    t_wl_ret="$W_WL_RET"
    t_wl_exc="$W_WL_EXC"
    t_ap_ps="$W_AP_PS"
    t_sg="$W_SG"
    t_wl_rec="$W_WL_REC"
    t_tx_blk="$W_TX_BLK"
    t_tx_q="$W_TXQ"

    t_load1="null"
    if [ -r /proc/loadavg ]; then
        v=$(awk '{ print $1 }' /proc/loadavg 2>/dev/null || true)
        case "$v" in ''|*[!0-9.]*) ;; *) t_load1="$v" ;; esac
    fi

    t_mem_mb="null"
    if [ -r /proc/meminfo ]; then
        v=$(awk '
            /^MemAvailable:/ { avail = $2 }
            /^MemFree:/ { free = $2 }
            END {
                kb = (avail > 0) ? avail : free
                if (kb > 0) printf "%d\n", int(kb / 1024)
            }
        ' /proc/meminfo 2>/dev/null || true)
        case "$v" in ''|*[!0-9]*) ;; *) t_mem_mb="$v" ;; esac
    fi

    t_temp_mc="null"
    if [ -f "$THERMAL_FILE" ] && [ ! -L "$THERMAL_FILE" ] && [ -r "$THERMAL_FILE" ]; then
        v=$(head -n 1 "$THERMAL_FILE" 2>/dev/null | tr -d '\r\n ')
        case "$v" in ''|*[!0-9-]*) ;; *) t_temp_mc="$v" ;; esac
    fi

    # shellcheck disable=SC2046
    set -- $(read_ssi1_regs_triple)
    s_scr="${1:-null}"
    s_stcr="${2:-null}"
    s_srcr="${3:-null}"
    [ "$s_scr" != "null" ] && s_scr="\"$s_scr\""
    [ "$s_stcr" != "null" ] && s_stcr="\"$s_stcr\""
    [ "$s_srcr" != "null" ] && s_srcr="\"$s_srcr\""

    # Lightweight service PID map from /run/mzd-init/*.pid (zero `ps` fork!)
    t_pids="{"
    p_first=1
    for pf in "$RUN_DIR"/*.pid; do
        [ -f "$pf" ] && [ ! -L "$pf" ] && [ -r "$pf" ] || continue
        p_base=$(basename "$pf" .pid)
        case "$p_base" in
            supervise-*|*[!A-Za-z0-9._-]*) continue ;;
        esac
        p_val=$(head -n 1 "$pf" 2>/dev/null | tr -d '\r\n ')
        case "$p_val" in ''|*[!0-9]*) continue ;; esac
        if [ "$p_first" -eq 0 ]; then
            t_pids="${t_pids},"
        fi
        t_pids="${t_pids}\"${p_base}\":${p_val}"
        p_first=0
    done
    t_pids="${t_pids}}"

    # Bound telemetry.jsonl cleanly in RAM (trim only at 16 MiB -> keep 12 MiB)
    if [ -f "$TELEM_LOG" ]; then
        t_sz=$(wc -c < "$TELEM_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
        case "$t_sz" in ''|*[!0-9]*) t_sz=0 ;; esac
        if [ "$t_sz" -ge "$TELEM_LOG_MAX_BYTES" ]; then
            tail -c "$TELEM_LOG_TRIM_KEEP_BYTES" "$TELEM_LOG" > "${TELEM_LOG}.trim" 2>/dev/null && mv -f "${TELEM_LOG}.trim" "$TELEM_LOG" 2>/dev/null || true
        fi
    fi

    printf '{"uptime_s":%s,"ch":%s,"txpower":%s,"rssi_avg":%s,"rx_bitrate":%s,"tx_bitrate":%s,"tx_pkts":%s,"tx_retries":%s,"tx_failed":%s,"rx_pkts":%s,"rx_drop":%s,"inactive_ms":%s,"wl_retries":%s,"wl_exc":%s,"ap_fw_ps":%s,"sg_coex":%s,"wl_recovery":%s,"tx_blocks":%s,"tx_q":%s,"load1":%s,"mem_free_mb":%s,"soc_temp_mc":%s,"ssi1_scr":%s,"ssi1_stcr":%s,"ssi1_srcr":%s,"service_pids":%s}\n' \
        "$t_up" "$t_ch" "$t_txpower" "$t_rssi" "$t_rxbr" "$t_txbr" "$t_tx_pkts" "$t_tx_ret" "$t_tx_fail" \
        "$t_rx_pkts" "$t_rx_drop" "$t_inact" "$t_wl_ret" "$t_wl_exc" "$t_ap_ps" "$t_sg" \
        "$t_wl_rec" "$t_tx_blk" "$t_tx_q" "$t_load1" "$t_mem_mb" "$t_temp_mc" "$s_scr" "$s_stcr" "$s_srcr" "$t_pids" \
        >> "$TELEM_LOG" 2>/dev/null || true
}

_read_bounded_err_line() {
    _rbe_file="$1"
    [ -f "$_rbe_file" ] && [ ! -L "$_rbe_file" ] && [ -s "$_rbe_file" ] || {
        printf '%s' "(empty)"
        return 0
    }
    _rbe_txt=$(LC_ALL=C head -c "$DIAG_WARN_STDERR_MAX_BYTES" "$_rbe_file" 2>/dev/null \
        | LC_ALL=C tr '\r\n\t' '   ' \
        | LC_ALL=C tr -cd '\040-\176' 2>/dev/null || true)
    # Collapse leading/trailing spaces cleanly in pure POSIX sh.
    while [ "${_rbe_txt# }" != "$_rbe_txt" ]; do _rbe_txt="${_rbe_txt# }"; done
    while [ "${_rbe_txt% }" != "$_rbe_txt" ]; do _rbe_txt="${_rbe_txt% }"; done
    if [ -n "$_rbe_txt" ]; then
        printf '%s' "$_rbe_txt"
    else
        printf '%s' "(non-printable)"
    fi
}

_copy_flight_recorder_fallback() {
    _fr_fb_dst="$1"
    _fr_fb_src="${LOG_SRC_DIR}/mzdd-flight-recorder.txt"
    if [ -f "$_fr_fb_src" ] && [ ! -L "$_fr_fb_src" ] && [ -r "$_fr_fb_src" ]; then
        copy_bounded_log "$_fr_fb_src" "$_fr_fb_dst" "$FLIGHT_REC_MAX_BYTES"
    fi
}

capture_mzdd_flight_recorder() {
    fr_dst="$1"
    if [ ! -x "$MZDCTL_CMD" ] || [ -L "$MZDCTL_CMD" ] || [ ! -S "$MZD_HAL_SOCK" ] || [ -L "$MZD_HAL_SOCK" ]; then
        _copy_flight_recorder_fallback "$fr_dst"
        return 0
    fi
    fr_run_dir=$(dirname "$MZD_HAL_SOCK")
    fr_tmp="${fr_dst}.tmp.$$"
    fr_err="${fr_dst}.err.$$"
    rm -f "$fr_tmp" "$fr_err" 2>/dev/null || true
    fr_rc=0
    if command -v timeout >/dev/null 2>&1; then
        MZD_RUN_DIR="$fr_run_dir" timeout 2 "$MZDCTL_CMD" diag > "$fr_tmp" 2> "$fr_err" || fr_rc=$?
    else
        MZD_RUN_DIR="$fr_run_dir" "$MZDCTL_CMD" diag > "$fr_tmp" 2> "$fr_err" || fr_rc=$?
    fi
    if [ "$fr_rc" -eq 0 ] && [ -s "$fr_tmp" ]; then
        copy_bounded_log "$fr_tmp" "$fr_dst" "$FLIGHT_REC_MAX_BYTES"
    else
        fr_err_line=$(_read_bounded_err_line "$fr_err")
        echo "DRIVE_DIAG_WARN: mzdctl diag failed rc=${fr_rc} err=${fr_err_line}" >&2
        _copy_flight_recorder_fallback "$fr_dst"
    fi
    rm -f "$fr_tmp" "$fr_err" 2>/dev/null || true
    return 0
}

capture_mzdctl_status() {
    st_dst="$1"
    [ -x "$MZDCTL_CMD" ] && [ ! -L "$MZDCTL_CMD" ] || return 0
    st_shm="${MZD_STATE_SHM:-$(dirname "$MZD_HAL_SOCK")/state.shm}"
    [ -f "$st_shm" ] && [ ! -L "$st_shm" ] || return 0
    st_run_dir=$(dirname "$st_shm")
    st_tmp="${st_dst}.tmp.$$"
    st_err="${st_dst}.err.$$"
    rm -f "$st_tmp" "$st_err" 2>/dev/null || true
    st_rc=0
    if command -v timeout >/dev/null 2>&1; then
        MZD_RUN_DIR="$st_run_dir" timeout 2 "$MZDCTL_CMD" status > "$st_tmp" 2> "$st_err" || st_rc=$?
    else
        MZD_RUN_DIR="$st_run_dir" "$MZDCTL_CMD" status > "$st_tmp" 2> "$st_err" || st_rc=$?
    fi
    if [ "$st_rc" -eq 0 ] && [ -s "$st_tmp" ]; then
        copy_bounded_log "$st_tmp" "$st_dst" "$MZDCTL_STATUS_MAX_BYTES"
    else
        st_err_line=$(_read_bounded_err_line "$st_err")
        echo "DRIVE_DIAG_WARN: mzdctl status failed rc=${st_rc} err=${st_err_line}" >&2
    fi
    rm -f "$st_tmp" "$st_err" 2>/dev/null || true
    return 0
}

# Capture sanitized Layer-1 `hw-prefs.cfg` strictly via regular-file, <= 16 KiB, and exact
# allowlist filtering matching `mzdd-core/src/prefs.rs` (zero PII/secrets possible even if
# future keys are added).
capture_hw_prefs_sanitized() {
    hp_dst="$1"
    [ -n "$HW_PREFS_FILE" ] || return 0
    if [ -L "$HW_PREFS_FILE" ]; then
        echo "DRIVE_DIAG_WARN: refusing symlink hw-prefs ($HW_PREFS_FILE)" >&2
        return 0
    fi
    [ -f "$HW_PREFS_FILE" ] && [ -r "$HW_PREFS_FILE" ] || return 0
    hp_sz=$(_file_size "$HW_PREFS_FILE")
    if [ "$hp_sz" -le 0 ]; then
        return 0
    fi
    if [ "$hp_sz" -gt "$HW_PREFS_MAX_BYTES" ]; then
        echo "DRIVE_DIAG_WARN: refusing oversized hw-prefs (${hp_sz}B > ${HW_PREFS_MAX_BYTES}B)" >&2
        return 0
    fi
    hp_tmp="${hp_dst}.tmp.$$"
    rm -f "$hp_tmp" 2>/dev/null || true
    : > "$hp_tmp" 2>/dev/null || return 0
    while IFS= read -r hp_line || [ -n "$hp_line" ]; do
        hp_line="${hp_line%"$CR"}"
        case "$hp_line" in
            *=*) ;;
            *) continue ;;
        esac
        hp_key="${hp_line%%=*}"
        hp_val="${hp_line#*=}"
        case "$hp_key" in
            version|night_mode|day_pct|night_pct|night_trim|screen_off_timeout|wake_for_nav|\
            media_vol|nav_vol|call_vol|music_muted|camera_ever_detected|camera_mode|hud_equipped|\
            ieloop_equipped|eq_bass|eq_treble|eq_fade|eq_balance|eq_speed_volume|\
            eq_centerpoint|eq_audiopilot)
                ;;
            *)
                continue
                ;;
        esac
        case "$hp_val" in
            ''|*[!abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-]*)
                continue
                ;;
        esac
        [ "${#hp_val}" -le 64 ] || continue
        printf '%s=%s\n' "$hp_key" "$hp_val" >> "$hp_tmp" 2>/dev/null || true
    done < "$HW_PREFS_FILE"
    if [ -s "$hp_tmp" ]; then
        mv -f "$hp_tmp" "$hp_dst" 2>/dev/null || rm -f "$hp_tmp" 2>/dev/null || true
    else
        rm -f "$hp_tmp" 2>/dev/null || true
    fi
    return 0
}

sweep_guest_logs() {
    gl_dst_dir="$1"
    [ -n "$GUEST_LOG_DIR" ] && [ -d "$GUEST_LOG_DIR" ] && [ ! -L "$GUEST_LOG_DIR" ] || return 0
    gl_count=0
    for gl_src in "$GUEST_LOG_DIR"/*.log "$GUEST_LOG_DIR"/*.jsonl "$GUEST_LOG_DIR"/*.txt; do
        [ -f "$gl_src" ] && [ ! -L "$gl_src" ] && [ -r "$gl_src" ] || continue
        gl_name=$(basename "$gl_src")
        case "$gl_name" in
            .*|''|*[!A-Za-z0-9._-]*) continue ;;
        esac
        if [ "$gl_count" -eq 0 ]; then
            mkdir -p "$gl_dst_dir" 2>/dev/null || return 0
        fi
        copy_bounded_log "$gl_src" "$gl_dst_dir/$gl_name" "$LOG_COPY_MAX_BYTES"
        gl_count=$((gl_count + 1))
        [ "$gl_count" -ge "$GUEST_LOG_MAX_FILES" ] && break
    done
    return 0
}
