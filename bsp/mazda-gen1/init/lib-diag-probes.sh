#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Drive-Diag Uptime/State Probes & Heavy Hardware/wlcore/BT/ADV7180 Snapshots.

read_uptime() {
    if [ -r "$PROC_UPTIME_FILE" ] && [ ! -L "$PROC_UPTIME_FILE" ]; then
        _up_sec=""
        if read -r _up_sec _ < "$PROC_UPTIME_FILE" 2>/dev/null && [ -n "$_up_sec" ]; then
            _up_sec="${_up_sec%"$CR"}"
            printf '%s\n' "$_up_sec"
            return 0
        fi
    fi
    echo "0"
}

# Pure-shell integer uptime reader (octal-safe, zero forks). Sets UPTIME_INT_OUT.
UPTIME_INT_OUT=0
read_uptime_int() {
    UPTIME_INT_OUT=0
    [ -r "$PROC_UPTIME_FILE" ] && [ ! -L "$PROC_UPTIME_FILE" ] || return 1
    _ui_raw=""
    read -r _ui_raw _ < "$PROC_UPTIME_FILE" 2>/dev/null || return 1
    _ui_raw="${_ui_raw%"$CR"}"
    _ui_int="${_ui_raw%%.*}"
    # Strip leading zeros safely (avoid octal interpretation in POSIX sh arithmetic).
    while [ "${#_ui_int}" -gt 1 ]; do
        case "$_ui_int" in
            0*) _ui_int="${_ui_int#0}" ;;
            *) break ;;
        esac
    done
    case "$_ui_int" in
        ''|*[!0-9]*) return 1 ;;
    esac
    UPTIME_INT_OUT="$_ui_int"
    return 0
}

# Defer startup/early-attach heavy hardware probes (`bluetoothctl`, `i2cdump`, `media-ctl`,
# `amixer`, `clk_summary`) until kernel uptime >= STARTUP_HEAVY_MIN_UPTIME_S (default 15 s)
# so `drive-diag.sh` never contends with cold Home reveal or initial CarPlay connect!
# Immediate in `--once` mode, when min_uptime == 0, or on non-Linux dev hosts lacking `/proc/uptime`.
startup_heavy_ready() {
    [ "$RUN_ONCE" = "1" ] && return 0
    [ "$STARTUP_HEAVY_MIN_UPTIME_S" -le 0 ] && return 0
    read_uptime_int || return 0
    [ "$UPTIME_INT_OUT" -ge "$STARTUP_HEAVY_MIN_UPTIME_S" ]
}

# Post-settle 1-shot WL1273 radio snapshot gate (default uptime >= 90 s; returns 1 when
# `/proc/uptime` is unavailable so non-Linux host tests without mock uptime stay quiet).
wlcore_post90_ready() {
    [ "$WLCORE_POST_UPTIME_S" -gt 0 ] || return 1
    read_uptime_int || return 1
    [ "$UPTIME_INT_OUT" -ge "$WLCORE_POST_UPTIME_S" ]
}

# Returns 0 iff `${LOG_SRC_DIR}/cprxd.log` (checked after optional rotated `.prev`) shows a
# live CarPlay session (`SESSION_CONNECTED` after the last `SESSION_DISCONNECTED` /
# `SESSION_ENDED` / `SESSION_STOP` / `DAEMON_START` / `DAEMON_SHUTDOWN`). Uses one `awk`
# pass over validated non-symlink files (~10 ms even on 4 MiB road-trip logs).
is_carplay_session_live() {
    _cp_prev="${LOG_SRC_DIR}/cprxd.log.prev"
    _cp_cur="${LOG_SRC_DIR}/cprxd.log"
    set --
    if [ -f "$_cp_prev" ] && [ ! -L "$_cp_prev" ] && [ -r "$_cp_prev" ]; then
        set -- "$@" "$_cp_prev"
    fi
    if [ -f "$_cp_cur" ] && [ ! -L "$_cp_cur" ] && [ -r "$_cp_cur" ]; then
        set -- "$@" "$_cp_cur"
    fi
    [ "$#" -gt 0 ] || return 1
    awk '
        /SESSION_DISCONNECTED|SESSION_ENDED|SESSION_STOP|DAEMON_START|DAEMON_SHUTDOWN/ { live = 0; next }
        /SESSION_CONNECTED/ { live = 1 }
        END { exit(live == 1 ? 0 : 1) }
    ' "$@" 2>/dev/null
}

# Pure-shell zero-fork Reverse check (flag file + GPIO43 only; NEVER runs `dd|od|awk`)
# used in both dormant mode and the steady-state active loop so polling NEVER creates fork storms.
CUR_REV=0
is_reverse_fast_active() {
    CUR_REV=0
    if [ -f "$REV_FILE" ] && [ ! -L "$REV_FILE" ] && [ -r "$REV_FILE" ]; then
        _rf_v=""
        read -r _rf_v < "$REV_FILE" 2>/dev/null || _rf_v=""
        _rf_v="${_rf_v%"$CR"}"
        case "$_rf_v" in
            1|true|TRUE|on|ON) CUR_REV=1; return 0 ;;
            *) CUR_REV=0; return 1 ;;
        esac
    fi
    if [ -f "$GPIO43_FILE" ] && [ ! -L "$GPIO43_FILE" ] && [ -r "$GPIO43_FILE" ]; then
        _rf_v=""
        read -r _rf_v < "$GPIO43_FILE" 2>/dev/null || _rf_v=""
        _rf_v="${_rf_v%"$CR"}"
        if [ "$_rf_v" = "1" ]; then
            CUR_REV=1
            return 0
        fi
    fi
    return 1
}

read_shm_demand() {
    if [ -f "$SHM_CAM" ] && [ ! -L "$SHM_CAM" ] && [ -r "$SHM_CAM" ]; then
        w=$(dd if="$SHM_CAM" bs=4 skip=7 count=1 2>/dev/null | od -tx4 2>/dev/null | awk 'NR==1 { print $2 }')
        case "$w" in
            ""|00000000) echo "0"; return 0 ;;
            *) echo "1"; return 0 ;;
        esac
    fi
    echo "absent"
}

is_pcm_audio_running() {
    if [ -f "$PCM_STATUS_FILE" ] && [ ! -L "$PCM_STATUS_FILE" ] && [ -r "$PCM_STATUS_FILE" ]; then
        while IFS= read -r _pcm_line; do
            case "$_pcm_line" in
                *RUNNING*) return 0 ;;
            esac
        done < "$PCM_STATUS_FILE" 2>/dev/null || true
    fi
    return 1
}

_count_crash_files() {
    CUR_CRASH_CNT=0
    for cf in "$LOG_SRC_DIR"/crash-*.txt; do
        [ -f "$cf" ] && [ ! -L "$cf" ] || continue
        CUR_CRASH_CNT=$((CUR_CRASH_CNT + 1))
    done
}

count_crash_files() {
    _count_crash_files
    echo "$CUR_CRASH_CNT"
}

# Read SSI1 SCR(0x02028010), STCR(0x0202801c), SRCR(0x02028020) safely without bus-aborting
# when SSI1 ipg clock is gated off in CCM_CCGR5[19:18]. Prints 3 tokens: "<scr> <stcr> <srcr>"
# where each token is "0x..." or "null".
read_ssi1_regs_triple() {
    r_scr="null"
    r_stcr="null"
    r_srcr="null"
    if [ -n "${MZD_DIAG_SSI1_REGS_CMD:-}" ]; then
        raw_s=$("$MZD_DIAG_SSI1_REGS_CMD" 2>/dev/null || true)
        eval "$(printf '%s\n' "$raw_s" | awk '
            {
                for (i = 1; i <= NF; i++) {
                    if ($i ~ /SCR\(0x02028010\)=0[xX][0-9A-Fa-f]+/) {
                        v = $i; sub(/^.*=/, "", v); scr = v
                    } else if ($i ~ /STCR\(0x0202801c\)=0[xX][0-9A-Fa-f]+/) {
                        v = $i; sub(/^.*=/, "", v); stcr = v
                    } else if ($i ~ /SRCR\(0x02028020\)=0[xX][0-9A-Fa-f]+/) {
                        v = $i; sub(/^.*=/, "", v); srcr = v
                    }
                }
            }
            END {
                if (scr != "") printf "r_scr=%s\n", scr
                if (stcr != "") printf "r_stcr=%s\n", stcr
                if (srcr != "") printf "r_srcr=%s\n", srcr
            }
        ')"
    elif command -v devmem >/dev/null 2>&1 && [ -c /dev/mem ]; then
        ccgr5=$(devmem 0x020c407c 2>/dev/null | head -n 1 | tr -d '\r\n ')
        case "$ccgr5" in
            0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*)
                if [ "$(( ccgr5 & 0x000c0000 ))" -ne 0 ] 2>/dev/null; then
                    v_scr=$(devmem 0x02028010 2>/dev/null | head -n 1 | tr -d '\r\n ')
                    v_stcr=$(devmem 0x0202801c 2>/dev/null | head -n 1 | tr -d '\r\n ')
                    v_srcr=$(devmem 0x02028020 2>/dev/null | head -n 1 | tr -d '\r\n ')
                    case "$v_scr" in 0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*) r_scr="$v_scr" ;; esac
                    case "$v_stcr" in 0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*) r_stcr="$v_stcr" ;; esac
                    case "$v_srcr" in 0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*) r_srcr="$v_srcr" ;; esac
                fi
                ;;
        esac
    fi
    if [ "$r_scr" = "null" ] && [ -f "$SSI1_REGMAP_FILE" ] && [ ! -L "$SSI1_REGMAP_FILE" ] && [ -r "$SSI1_REGMAP_FILE" ]; then
        eval "$(awk '
            /^010:[[:space:]]*[0-9A-Fa-f]+/ { printf "r_scr=0x%s\n", $2 }
            /^01c:[[:space:]]*[0-9A-Fa-f]+/ { printf "r_stcr=0x%s\n", $2 }
            /^020:[[:space:]]*[0-9A-Fa-f]+/ { printf "r_srcr=0x%s\n", $2 }
        ' "$SSI1_REGMAP_FILE" 2>/dev/null)"
    fi
    printf '%s %s %s\n' "$r_scr" "$r_stcr" "$r_srcr"
}

capture_adv7180() {
    tag="$1"
    up=$(read_uptime)
    rev_v="absent"
    if [ -f "$REV_FILE" ] && [ ! -L "$REV_FILE" ] && [ -r "$REV_FILE" ]; then
        read -r rev_v < "$REV_FILE" 2>/dev/null || rev_v="absent"
        rev_v="${rev_v%"$CR"}"
    fi
    shm_v=$(read_shm_demand)
    g43_v="absent"
    if [ -f "$GPIO43_FILE" ] && [ ! -L "$GPIO43_FILE" ] && [ -r "$GPIO43_FILE" ]; then
        read -r g43_v < "$GPIO43_FILE" 2>/dev/null || g43_v="absent"
        g43_v="${g43_v%"$CR"}"
    fi

    # Bound ADV7180 register log so tmpfs never grows unbounded over long drives
    if [ -f "$ADV_LOG" ]; then
        adv_sz=$(wc -c < "$ADV_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
        case "$adv_sz" in
            ''|*[!0-9]*) adv_sz=0 ;;
        esac
        if [ "$adv_sz" -ge "$ADV_LOG_MAX_BYTES" ]; then
            tail -c 65536 "$ADV_LOG" > "${ADV_LOG}.trim" 2>/dev/null && mv -f "${ADV_LOG}.trim" "$ADV_LOG" 2>/dev/null || true
        fi
    fi

    {
        echo "=== ADV7180 [${tag}] uptime=${up}s reverse_active=${rev_v:-absent} shm_demand=${shm_v:-absent} gpio43=${g43_v:-absent} ==="
        if [ -n "${MZD_DIAG_I2CDUMP_CMD:-}" ]; then
            "$MZD_DIAG_I2CDUMP_CMD" 2>&1 || true
        elif command -v i2cdump >/dev/null 2>&1 && [ -c /dev/i2c-1 ]; then
            i2cdump -y -f 1 0x20 b 2>&1 || true
        else
            echo "(i2cdump or /dev/i2c-1 unavailable)"
        fi
        echo ""
    } >> "$ADV_LOG" 2>/dev/null
}

# Copy bounded tail of a regular non-symlink log file into destination
copy_bounded_log() {
    src="$1"
    dst="$2"
    max_b="${3:-$LOG_COPY_MAX_BYTES}"
    [ -f "$src" ] && [ ! -L "$src" ] && [ -r "$src" ] || return 0
    sz=$(wc -c < "$src" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    case "$sz" in
        ''|*[!0-9]*) sz=0 ;;
    esac
    if [ "$sz" -gt "$max_b" ]; then
        tail -c "$max_b" "$src" > "$dst" 2>/dev/null || true
    else
        cp -f "$src" "$dst" 2>/dev/null || true
    fi
}

run_btctl() {
    if command -v timeout >/dev/null 2>&1; then
        timeout 3 "$BTCTL_CMD" 2>&1 || true
    else
        "$BTCTL_CMD" 2>&1 || true
    fi
}

# Dump TI WL12xx/WL18xx firmware statistics text counters (zero forks for debugfs dir layout;
# supports single-file `$wl_dir/fw_stats`, directory `$wl_dir/fw_stats/*`, AND real Linux 7.3.7
# `$wl_dir/wl12xx/fw_stats/*` / `$wl_dir/wl18xx/fw_stats/*`; never reads binary `fw_stats_raw`
# and never follows symlinks!).
_dump_wlcore_fw_stats() {
    _dw_dir="$1"
    _dw_found=0
    if [ -f "$_dw_dir/fw_stats" ] && [ ! -L "$_dw_dir/fw_stats" ] && [ -r "$_dw_dir/fw_stats" ]; then
        _dw_found=1
        echo "--- $_dw_dir/fw_stats ---"
        cat "$_dw_dir/fw_stats" 2>&1 || true
    fi
    for _dw_sd in "$_dw_dir/fw_stats" "$_dw_dir/wl12xx/fw_stats" "$_dw_dir/wl18xx/fw_stats"; do
        [ -d "$_dw_sd" ] && [ ! -L "$_dw_sd" ] || continue
        _dw_found=1
        echo "--- $_dw_sd ---"
        for _dw_f in "$_dw_sd"/*; do
            [ -f "$_dw_f" ] && [ ! -L "$_dw_f" ] && [ -r "$_dw_f" ] || continue
            _dw_bn="${_dw_f##*/}"
            case "$_dw_bn" in
                clear_fw_stats) continue ;;
            esac
            _dw_v=""
            if IFS= read -r _dw_v < "$_dw_f" 2>/dev/null; then
                _dw_v="${_dw_v%"$CR"}"
                printf '%s = %s\n' "$_dw_bn" "$_dw_v"
            fi
        done
    done
    if [ "$_dw_found" -eq 0 ]; then
        echo "($_dw_dir/fw_stats unavailable)"
    fi
}

# Shared radio-only dump (`iw station dump`, `iw survey dump`, `wlcore` state + `fw_stats`).
_dump_wlcore_radio_section() {
    echo "=== iw dev wlan0 station dump ==="
    if [ -x "$IW_CMD" ]; then
        "$IW_CMD" dev wlan0 station dump 2>&1 || true
    else
        echo "(iw not present)"
    fi
    echo "=== iw dev wlan0 survey dump ==="
    if [ -x "$IW_CMD" ]; then
        "$IW_CMD" dev wlan0 survey dump 2>&1 || true
    else
        echo "(iw not present)"
    fi
    echo "=== wlcore/driver_state & retry_count ==="
    wlcore_found=0
    for wl_dir in "$WLCORE_DEBUG_ROOT"/phy*/wlcore; do
        [ -d "$wl_dir" ] || continue
        wlcore_found=1
        echo "--- $wl_dir ---"
        if [ -f "$wl_dir/sleep_auth" ] && [ ! -L "$wl_dir/sleep_auth" ] && [ -r "$wl_dir/sleep_auth" ]; then
            printf 'sleep_auth = %s\n' "$(head -n 1 "$wl_dir/sleep_auth" 2>/dev/null | tr -d '\r\n ')"
        fi
        if [ -f "$wl_dir/retry_count" ] && [ ! -L "$wl_dir/retry_count" ] && [ -r "$wl_dir/retry_count" ]; then
            printf 'retry_count = %s\n' "$(head -n 1 "$wl_dir/retry_count" 2>/dev/null | tr -d '\r\n ')"
        fi
        if [ -f "$wl_dir/excessive_retries" ] && [ ! -L "$wl_dir/excessive_retries" ] && [ -r "$wl_dir/excessive_retries" ]; then
            printf 'excessive_retries = %s\n' "$(head -n 1 "$wl_dir/excessive_retries" 2>/dev/null | tr -d '\r\n ')"
        fi
        if [ -f "$wl_dir/vifs_state" ] && [ ! -L "$wl_dir/vifs_state" ] && [ -r "$wl_dir/vifs_state" ]; then
            echo "--- $wl_dir/vifs_state ---"
            cat "$wl_dir/vifs_state" 2>&1 || true
        fi
        if [ -f "$wl_dir/driver_state" ] && [ ! -L "$wl_dir/driver_state" ] && [ -r "$wl_dir/driver_state" ]; then
            echo "--- $wl_dir/driver_state ---"
            cat "$wl_dir/driver_state" 2>&1 || true
        fi
        _dump_wlcore_fw_stats "$wl_dir"
    done
    if [ "$wlcore_found" -eq 0 ]; then
        echo "($WLCORE_DEBUG_ROOT/phy*/wlcore unavailable)"
    fi
}

# Calm 1-shot post-settle (uptime >= 90 s) radio-only WL1273 snapshot (`wlcore-post90.txt`).
# Strictly ZERO bluetoothctl, ZERO i2cdump, ZERO amixer, ZERO media-ctl, ZERO devmem!
capture_wlcore_post90_snapshot() {
    _wp90_up=$(read_uptime)
    _wp90_tmp="${WLCORE_POST90_CACHE}.tmp.$$"
    rm -f "$_wp90_tmp" 2>/dev/null || true
    {
        echo "=== wlcore_post90 uptime=${_wp90_up}s ==="
        _dump_wlcore_radio_section
    } > "$_wp90_tmp" 2>/dev/null && mv -f "$_wp90_tmp" "$WLCORE_POST90_CACHE" 2>/dev/null || rm -f "$_wp90_tmp" 2>/dev/null || true
}

# Heavy hardware probe (bluetoothctl [skipped during live CarPlay], TLV320 i2cdump, media-ctl,
# amixer, aplay, clk_summary, iw survey, wlcore fw_stats).
# Runs ONLY at startup (deduplicated with audio probe), once on first CarPlay audio active, and
# at most once on Reverse exit so we NEVER hammer I2C-0 or BlueZ during a 3-hour drive!
capture_heavy_snapshot() {
    reason="${1:-startup}"
    up=$(read_uptime)
    cam_tmp="${HEAVY_CAM_CACHE}.tmp.$$"
    hw_tmp="${HEAVY_HW_CACHE}.tmp.$$"
    bt_devs_tmp="${HEAVY_HW_CACHE}.bt.$$"
    rm -f "$cam_tmp" "$hw_tmp" "$bt_devs_tmp" 2>/dev/null || true

    {
        echo "=== heavy_probe reason=${reason} uptime=${up}s ==="
        echo "=== media-ctl -p ==="
        if [ -x /usr/bin/media-ctl ]; then
            /usr/bin/media-ctl -p 2>&1 || true
        else
            echo "(media-ctl not present)"
        fi
        echo "=== camera pipeline mode ==="
        if [ -f "${RUN_DIR}/camera-pipeline-mode" ] && [ ! -L "${RUN_DIR}/camera-pipeline-mode" ] && [ -r "${RUN_DIR}/camera-pipeline-mode" ]; then
            cat "${RUN_DIR}/camera-pipeline-mode" 2>&1 || true
        else
            echo "(camera-pipeline-mode absent)"
        fi
        echo "=== active camera node (/dev/video6: ipu2_csi1 -> [ipu2_vdic ->] ipu2_ic_prp -> ipu2_ic_prpvf) ==="
        ls -la /dev/video6 2>&1 || true
        echo "=== /dev/video* & /dev/shm ==="
        ls -la /dev/video* /dev/shm 2>&1 || true
        echo "=== GLPR 64B header ($SHM_CAM) ==="
        if [ -f "$SHM_CAM" ] && [ ! -L "$SHM_CAM" ]; then
            od -tx4 -N 64 "$SHM_CAM" 2>&1 || true
        else
            echo "(camera SHM absent)"
        fi
    } > "$cam_tmp" 2>/dev/null && mv -f "$cam_tmp" "$HEAVY_CAM_CACHE" 2>/dev/null || rm -f "$cam_tmp" 2>/dev/null || true

    {
        echo "=== heavy_probe reason=${reason} uptime=${up}s ==="
        echo "=== bluetoothctl show ==="
        if is_carplay_session_live; then
            echo "(bluetoothctl skipped: live CarPlay session active — zero HCI/D-Bus probe)"
        elif [ -x "$BTCTL_CMD" ]; then
            printf 'show\ndevices\nquit\n' | run_btctl > "$bt_devs_tmp"
            cat "$bt_devs_tmp"
            echo "=== bluetoothctl devices Paired ==="
            printf 'devices Paired\nquit\n' | run_btctl > "${bt_devs_tmp}.p"
            cat "${bt_devs_tmp}.p"
            cat "${bt_devs_tmp}.p" >> "$bt_devs_tmp"
            rm -f "${bt_devs_tmp}.p" 2>/dev/null || true
            # Dump bluetoothctl info <MAC> for each discovered/paired device (strictly zero LinkKeys!)
            bt_macs=$(awk '
                {
                    for (i = 1; i <= NF; i++) {
                        if ($i ~ /^[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]$/) {
                            m = toupper($i)
                            if (i > 1 && $(i-1) == "Device" && !seen[m]) {
                                seen[m] = 1
                                count++
                                if (count <= 16) print m
                            }
                        }
                    }
                }
            ' "$bt_devs_tmp" 2>/dev/null || true)
            for mac in $bt_macs; do
                validate_bt_mac "$mac" || continue
                echo "=== bluetoothctl info ${mac} ==="
                printf 'info %s\nquit\n' "$mac" | run_btctl
            done
        else
            echo "(bluetoothctl not present)"
        fi
        echo "=== /var/lib/bluetooth listing (names/perms only; ZERO LinkKeys) ==="
        if [ -d "$BLUEZ_DIR" ]; then
            ls -la "$BLUEZ_DIR" "$BLUEZ_DIR"/* "$BLUEZ_DIR"/*/* 2>&1 || true
        else
            echo "($BLUEZ_DIR absent)"
        fi
        echo "=== WIFI_AUTO_CHANNEL ==="
        if [ -f "$WIFI_AUTO_CH_LOG" ] && [ ! -L "$WIFI_AUTO_CH_LOG" ] && [ -r "$WIFI_AUTO_CH_LOG" ]; then
            cat "$WIFI_AUTO_CH_LOG" 2>&1 || true
        else
            echo "($WIFI_AUTO_CH_LOG unavailable)"
        fi
        echo "=== iw dev wlan0 info ==="
        if [ -x "$IW_CMD" ]; then
            "$IW_CMD" dev wlan0 info 2>&1 || true
        else
            echo "(iw not present)"
        fi
        echo "=== iw dev wlan0 get power_save ==="
        if [ -x "$IW_CMD" ]; then
            "$IW_CMD" dev wlan0 get power_save 2>&1 || true
        else
            echo "(iw not present)"
        fi
        echo "=== iw reg get ==="
        if [ -x "$IW_CMD" ]; then
            "$IW_CMD" reg get 2>&1 || true
        else
            echo "(iw not present)"
        fi
        _dump_wlcore_radio_section
        echo "=== ip addr ==="
        ip addr 2>&1 || true
        echo "=== amixer -c 0 contents ==="
        if [ -x /usr/bin/amixer ]; then
            /usr/bin/amixer -c 0 contents 2>&1 || true
        else
            echo "(amixer not present)"
        fi
        echo "=== aplay -l ==="
        if [ -x /usr/bin/aplay ]; then
            /usr/bin/aplay -l 2>&1 || true
        else
            echo "(aplay not present)"
        fi
        echo "=== TLV320AIC310x I2C dump (i2cdump -y -f 0 0x18 b) ==="
        if [ -n "${MZD_DIAG_CODEC_I2CDUMP_CMD:-}" ]; then
            "$MZD_DIAG_CODEC_I2CDUMP_CMD" 2>&1 || true
        elif command -v i2cdump >/dev/null 2>&1 && [ -c /dev/i2c-0 ]; then
            i2cdump -y -f 0 0x18 b 2>&1 || true
        else
            echo "(i2cdump or /dev/i2c-0 unavailable)"
        fi
        echo "=== CCM_CCOSR (devmem 0x020c4060) ==="
        if [ -n "${MZD_DIAG_CCOSR_CMD:-}" ]; then
            "$MZD_DIAG_CCOSR_CMD" 2>&1 || true
        elif command -v devmem >/dev/null 2>&1 && [ -c /dev/mem ]; then
            devmem 0x020c4060 2>&1 || true
        else
            echo "(devmem or /dev/mem unavailable)"
        fi
        echo "=== SSI1 registers (SCR=0x02028010 STCR=0x0202801c SRCR=0x02028020) ==="
        if [ -n "${MZD_DIAG_SSI1_REGS_CMD:-}" ]; then
            "$MZD_DIAG_SSI1_REGS_CMD" 2>&1 || true
        elif command -v devmem >/dev/null 2>&1 && [ -c /dev/mem ]; then
            ccgr5=$(devmem 0x020c407c 2>/dev/null | head -n 1 | tr -d '\r\n ')
            ssi1_clk_on=0
            case "$ccgr5" in
                0x[0-9A-Fa-f]*|0X[0-9A-Fa-f]*)
                    if [ "$(( ccgr5 & 0x000c0000 ))" -ne 0 ] 2>/dev/null; then
                        ssi1_clk_on=1
                    fi
                    ;;
            esac
            if [ "$ssi1_clk_on" -eq 1 ]; then
                printf 'SCR(0x02028010)=%s STCR(0x0202801c)=%s SRCR(0x02028020)=%s CCM_CCGR5=%s\n' \
                    "$(devmem 0x02028010 2>/dev/null | head -n 1 | tr -d '\r\n ')" \
                    "$(devmem 0x0202801c 2>/dev/null | head -n 1 | tr -d '\r\n ')" \
                    "$(devmem 0x02028020 2>/dev/null | head -n 1 | tr -d '\r\n ')" \
                    "$ccgr5"
            else
                echo "SSI1_CLK_GATED (CCM_CCGR5=${ccgr5:-unknown}; skipping raw devmem to avoid bus abort)"
            fi
        else
            echo "(devmem or /dev/mem unavailable)"
        fi
        if [ -f "$SSI1_REGMAP_FILE" ] && [ ! -L "$SSI1_REGMAP_FILE" ] && [ -r "$SSI1_REGMAP_FILE" ]; then
            echo "--- regmap 2028000.ssi (010=SCR, 01c=STCR, 020=SRCR) ---"
            grep -E '^(010|01c|020):' "$SSI1_REGMAP_FILE" 2>&1 || true
        fi
        echo "=== clk_summary (cko|ssi1|pll4) ==="
        if [ -f "$CLK_SUMMARY_FILE" ] && [ ! -L "$CLK_SUMMARY_FILE" ] && [ -r "$CLK_SUMMARY_FILE" ]; then
            grep -iE 'cko|ssi1|pll4' "$CLK_SUMMARY_FILE" 2>&1 || true
        else
            echo "($CLK_SUMMARY_FILE unavailable)"
        fi
        echo "=== ps ==="
        ps 2>&1 || true
        echo "=== /proc/mounts ==="
        cat /proc/mounts 2>&1 || true
        echo "=== /proc/cmdline ==="
        cat /proc/cmdline 2>&1 || true
    } > "$hw_tmp" 2>/dev/null && mv -f "$hw_tmp" "$HEAVY_HW_CACHE" 2>/dev/null || rm -f "$hw_tmp" 2>/dev/null || true
    rm -f "$bt_devs_tmp" 2>/dev/null || true
}
