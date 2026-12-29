#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Cold-Boot WDI/GPIO Safety, Strap-Aware GNSS Init & VDIC Camera Pipeline.

# Portable microsecond sleep helper (uses BusyBox usleep on target; no-op when 0 or absent on host tests).
_sleep_us() {
    s_us="$1"
    case "$s_us" in
        ""|0|*[!0-9]*) return 0 ;;
    esac
    if command -v usleep >/dev/null 2>&1; then
        usleep "$s_us" 2>/dev/null || true
    fi
}

# Pulse DO_WDI (gpio-84 = GPIO3_IO20) once: 1 -> 500 us -> 0 (matches SmWatchdog::touch).
pulse_hw_wdi() {
    w_gpio_root="${1:-/sys/class/gpio}"
    w_pulse_us="${2:-500}"
    w_val="${w_gpio_root}/gpio84/value"
    if [ -w "$w_val" ]; then
        printf '1\n' > "$w_val" 2>/dev/null || true
        _sleep_us "$w_pulse_us"
        printf '0\n' > "$w_val" 2>/dev/null || true
        return 0
    fi
    return 1
}

_gnss_init_log() {
    _gg_line="$1"
    printf '%s\n' "$_gg_line"
    if [ -n "${MZD_INIT_LOG:-}" ] && [ ! -L "$MZD_INIT_LOG" ]; then
        printf '%s\n' "$_gg_line" >> "$MZD_INIT_LOG" 2>/dev/null || true
    fi
}

_gnss_export_pin() {
    _ge_root="$1"
    _ge_pin="$2"
    if [ ! -d "${_ge_root}/gpio${_ge_pin}" ] \
        && [ -f "${_ge_root}/export" ] \
        && [ ! -L "${_ge_root}/export" ] \
        && [ -w "${_ge_root}/export" ]; then
        printf '%s\n' "$_ge_pin" > "${_ge_root}/export" 2>/dev/null || true
    fi
}

_gnss_write_attr() {
    _gw_path="$1"
    _gw_val="$2"
    if [ ! -f "$_gw_path" ] || [ -L "$_gw_path" ] || [ ! -w "$_gw_path" ]; then
        return 1
    fi
    printf '%s\n' "$_gw_val" > "$_gw_path" 2>/dev/null
}

# Runtime board-revision strap-aware GNSS GPIO initialization (Legacy ST Teseo II vs WCP u-blox NEO-M8L):
# - Reads hardware straps DI_TP1056 (gpio-115 = GPIO4_IO19, DI0_PIN3) and DI_TP1029
#   (gpio-135 = GPIO5_IO07, DISP0_DAT13), left muxed ALT5 GPIO inputs by IBC 1.68.21,
#   explicitly forcing both directions to `in` before reading.
# - Legacy ST Teseo II (tp1056=0 && tp1029=0): gpio-161 (reset) -> low, gpio-83 (power) -> high.
# - WCP u-blox NEO-M8L (tp1056=1 || tp1029=1): gpio-83 (reset) -> low, gpio-161 (power) -> high.
# - Fail-safe: if either strap is missing, unreadable, non-binary, or control pins cannot be
#   driven, logs clearly and returns 0 without touching gpio-83 or gpio-161.
# Usage: init_gnss_board_gpio [gpio_root]
init_gnss_board_gpio() {
    gg_root="${1:-/sys/class/gpio}"

    _gnss_export_pin "$gg_root" 115
    _gnss_export_pin "$gg_root" 135

    gg_d115="${gg_root}/gpio115/direction"
    gg_d135="${gg_root}/gpio135/direction"
    gg_v115="${gg_root}/gpio115/value"
    gg_v135="${gg_root}/gpio135/value"

    if [ ! -d "${gg_root}/gpio115" ] || [ ! -d "${gg_root}/gpio135" ] \
        || [ ! -f "$gg_v115" ] || [ -L "$gg_v115" ] || [ ! -r "$gg_v115" ] \
        || [ ! -f "$gg_v135" ] || [ -L "$gg_v135" ] || [ ! -r "$gg_v135" ]; then
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (missing or unreadable straps gpio115/gpio135 under ${gg_root})"
        return 0
    fi

    if ! _gnss_write_attr "$gg_d115" "in" || ! _gnss_write_attr "$gg_d135" "in"; then
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (unable to set direction=in on gpio115/gpio135 under ${gg_root})"
        return 0
    fi

    gg_tp1056=$(tr -d ' \t\r\n' < "$gg_v115" 2>/dev/null || true)
    gg_tp1029=$(tr -d ' \t\r\n' < "$gg_v135" 2>/dev/null || true)

    case "$gg_tp1056" in
        0|1) ;;
        *)
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (invalid non-binary strap value for tp1056/tp1029)"
            return 0
            ;;
    esac
    case "$gg_tp1029" in
        0|1) ;;
        *)
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (invalid non-binary strap value for tp1056/tp1029)"
            return 0
            ;;
    esac

    _gnss_export_pin "$gg_root" 83
    _gnss_export_pin "$gg_root" 161

    gg_d83="${gg_root}/gpio83/direction"
    gg_d161="${gg_root}/gpio161/direction"

    if [ ! -d "${gg_root}/gpio83" ] || [ ! -d "${gg_root}/gpio161" ] \
        || [ ! -f "$gg_d83" ] || [ -L "$gg_d83" ] || [ ! -w "$gg_d83" ] \
        || [ ! -f "$gg_d161" ] || [ -L "$gg_d161" ] || [ ! -w "$gg_d161" ]; then
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (missing or unwritable gpio83/gpio161 under ${gg_root})"
        return 0
    fi

    if [ "$gg_tp1056" = "0" ] && [ "$gg_tp1029" = "0" ]; then
        if ! _gnss_write_attr "$gg_d161" "low" || ! _gnss_write_attr "$gg_d83" "high"; then
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (failed driving gpio83/gpio161 for rev=legacy-teseo2)"
            return 0
        fi
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT rev=legacy-teseo2 tp1056=0 tp1029=0 gpio83=high gpio161=low"
    else
        if ! _gnss_write_attr "$gg_d83" "low" || ! _gnss_write_attr "$gg_d161" "high"; then
            _gnss_init_log "mzd-init: GNSS_GPIO_INIT skipped (failed driving gpio83/gpio161 for rev=wcp-ublox-m8l)"
            return 0
        fi
        _gnss_init_log "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=${gg_tp1056} tp1029=${gg_tp1029} gpio83=low gpio161=high"
    fi
    return 0
}

# Cold Direct-IBC GPIO safety initialization (Issue #46):
# - DI_ACC_SENSE (gpio-106 = GPIO4_IO10): IBC 1.68.21 leaves GDIR=1, DR=0 (OUTPUT-LOW!).
#   Export via sysfs and switch to direction=in BEFORE mzdd starts (NOT DTS gpio-hog,
#   which would claim the line exclusively and return -EBUSY to sysfs/prewake.rs).
# - MFi 2.0C Reset (gpio-16 = GPIO1_IO16): IBC 1.68.21 leaves GDIR=1, DR=0 (HELD IN RESET!)
#   for ~700 ms from power-on; release to output-high at T=0 so MFi wakes before CarPlay auth.
# - DO_WDI (gpio-84 = GPIO3_IO20): export as output-low and emit one immediate watchdog pulse
#   at T=0 so external hardware WDI never approaches its ~4.7 s reset ceiling.
# - Onboard GNSS (gpio-83 / gpio-161): detect board revision via straps gpio-115 (DI_TP1056)
#   and gpio-135 (DI_TP1029) and release reset / assert power for Legacy Teseo II or WCP NEO-M8L.
init_cold_gpio_safety() {
    g_root="${1:-/sys/class/gpio}"
    g_pulse_us="${2:-500}"

    if [ ! -d "${g_root}/gpio106" ] && [ -w "${g_root}/export" ]; then
        printf '106\n' > "${g_root}/export" 2>/dev/null || true
    fi
    if [ -w "${g_root}/gpio106/direction" ]; then
        printf 'in\n' > "${g_root}/gpio106/direction" 2>/dev/null || true
    fi

    if [ ! -d "${g_root}/gpio16" ] && [ -w "${g_root}/export" ]; then
        printf '16\n' > "${g_root}/export" 2>/dev/null || true
    fi
    if [ -w "${g_root}/gpio16/direction" ]; then
        printf 'high\n' > "${g_root}/gpio16/direction" 2>/dev/null || true
    fi

    if [ ! -d "${g_root}/gpio84" ] && [ -w "${g_root}/export" ]; then
        printf '84\n' > "${g_root}/export" 2>/dev/null || true
    fi
    if [ -w "${g_root}/gpio84/direction" ]; then
        printf 'low\n' > "${g_root}/gpio84/direction" 2>/dev/null || true
    fi
    pulse_hw_wdi "$g_root" "$g_pulse_us" || true
    init_gnss_board_gpio "$g_root" || true
}

# Early DO_WDI background safety kicker:
# Keeps pulsing gpio-84 every ~1.0 s until `mzdd` publishes a regular non-symlink
# healthy marker (/run/mzd/healthy), proving the daemon's own 400 ms WDI + VIP loop is live.
# Usage: run_early_wdi_kicker [gpio_root] [health_file] [interval_us] [max_ticks] [pulse_us]
run_early_wdi_kicker() {
    k_gpio_root="${1:-/sys/class/gpio}"
    k_health="${2:-/run/mzd/healthy}"
    k_interval_us="${3:-1000000}"
    k_max_ticks="${4:-0}"
    k_pulse_us="${5:-500}"
    k_tick=0

    while true; do
        if [ -f "$k_health" ] && [ ! -L "$k_health" ] && [ -s "$k_health" ]; then
            return 0
        fi
        pulse_hw_wdi "$k_gpio_root" "$k_pulse_us" || true
        k_tick=$((k_tick + 1))
        if [ "$k_max_ticks" -gt 0 ] && [ "$k_tick" -ge "$k_max_ticks" ]; then
            return 0
        fi
        _sleep_us "$k_interval_us"
    done
}

# Verify that `media-ctl -p` topology has the i.MX6Q/D IPU2 VDIC direct 60p deinterlacer graph
# cleanly enabled:
#   ipu2_csi1:1 -> ipu2_vdic:0 [ENABLED] (and /dev/video7 IDMAC + direct weave bypass disabled)
#   ipu2_vdic:0 (720x480 field:seq-bt) -> ipu2_vdic:2 (720x480 field:none) -> ipu2_ic_prp:0 [ENABLED]
#   ipu2_ic_prpvf:0 (720x480 field:none)
# Reads `media-ctl -p` output on stdin; returns 0 iff every invariant holds.
verify_vdic_camera_topology() {
    awk '
        /^- entity [0-9]+:/ {
            cur = ""
            pad = -1
            if ($0 ~ /: ipu2_csi1 \(/) cur = "csi1"
            else if ($0 ~ /: ipu2_vdic \(/) cur = "vdic"
            else if ($0 ~ /: ipu2_ic_prp \(/) cur = "prp"
            else if ($0 ~ /: ipu2_ic_prpvf \(/) cur = "prpvf"
            next
        }
        /^[[:space:]]*pad[0-9]+:/ {
            p = $1
            sub(/^pad/, "", p)
            sub(/:.*/, "", p)
            pad = p + 0
            next
        }
        cur == "csi1" && pad == 1 && /-> "ipu2_vdic":0 \[ENABLED\]/ { csi_to_vdic = 1 }
        cur == "csi1" && pad == 1 && /-> "ipu2_ic_prp":0 \[ENABLED\]/ { csi_to_prp = 1 }
        cur == "csi1" && pad == 2 && /-> "ipu2_csi1 capture":0 \[ENABLED\]/ { csi_to_idmac = 1 }
        cur == "vdic" && pad == 0 && /720x480/ && /field:seq-bt/ { vdic_in_ok = 1 }
        cur == "vdic" && pad == 2 && /720x480/ && /field:none/ { vdic_out_ok = 1 }
        cur == "vdic" && pad == 2 && /-> "ipu2_ic_prp":0 \[ENABLED\]/ { vdic_to_prp = 1 }
        cur == "prp" && pad == 1 && /-> "ipu2_ic_prpenc":0 \[ENABLED\]/ { prp_to_prpenc = 1 }
        cur == "prp" && pad == 2 && /-> "ipu2_ic_prpvf":0 \[ENABLED\]/ { prp_to_prpvf = 1 }
        cur == "prpvf" && pad == 0 && /720x480/ && /field:none/ { prpvf_in_ok = 1 }
        cur == "prpvf" && pad == 1 && /-> "ipu2_ic_prpvf capture":0 \[ENABLED\]/ { prpvf_to_cap = 1 }
        END {
            ok = (csi_to_vdic && !csi_to_prp && !csi_to_idmac \
                  && vdic_in_ok && vdic_out_ok && vdic_to_prp \
                  && !prp_to_prpenc && prp_to_prpvf \
                  && prpvf_in_ok && prpvf_to_cap)
            exit(ok ? 0 : 1)
        }
    '
}

# Atomically publish the active backup camera pipeline mode ("vdic_60p" or "weave_30i").
write_camera_pipeline_mode() {
    cm_file="${1:-/run/mzd-init/camera-pipeline-mode}"
    cm_val="$2"
    [ -n "$cm_file" ] || return 0
    [ ! -L "$cm_file" ] || return 0
    cm_dir=$(dirname "$cm_file")
    mkdir -p "$cm_dir" 2>/dev/null || return 0
    cm_tmp="${cm_file}.tmp.$$"
    rm -f "$cm_tmp" 2>/dev/null || true
    if ( umask 022 && printf '%s\n' "$cm_val" > "$cm_tmp" ) 2>/dev/null; then
        mv -f "$cm_tmp" "$cm_file" 2>/dev/null || rm -f "$cm_tmp" 2>/dev/null || true
    else
        rm -f "$cm_tmp" 2>/dev/null || true
    fi
    return 0
}

# Configure the ADV7182 -> IPU2 CSI1 -> /dev/video6 backup camera media-controller pipeline (#68).
# Safe default (MZD_CAM_VDIC=0): proven zero-roll CSI1 -> IC_PRP -> IC_PRPVF weave 30i
#   (Drive #9a zero-roll pipeline; paired with Reverse-gated mzd-cam DMA = 0 MB/s DMA in Drive):
#     adv7182/adv7180:0 -> ipu2_csi1_mux -> ipu2_csi1:1 -> ipu2_ic_prp:0 -> ipu2_ic_prpvf:0 -> /dev/video6
# Opt-in VDIC 60p path (mzd.cam_vdic=1 / MZD_CAM_VDIC=1): direct hardware VDIC 60p deinterlacer:
#     adv7182/adv7180:0 -> ipu2_csi1_mux -> ipu2_csi1:1 -> ipu2_vdic:0 -> ipu2_vdic:2
#       -> ipu2_ic_prp:0 -> ipu2_ic_prp:2 -> ipu2_ic_prpvf:0 -> ipu2_ic_prpvf:1 -> /dev/video6
# Always keeps /dev/video7 (`ipu2_csi1`:2 -> `ipu2_csi1 capture`:0) explicitly disabled!
# Usage: configure_camera_media_pipeline [auto|vdic|weave] [media_ctl_bin] [mode_out_file]
configure_camera_media_pipeline() {
    cmp_req="${1:-auto}"
    cmp_mctl="${2:-${MZD_MEDIA_CTL_BIN:-/usr/bin/media-ctl}}"
    cmp_mode_file="${3:-${MZD_CAM_MODE_FILE:-/run/mzd-init/camera-pipeline-mode}}"

    [ -x "$cmp_mctl" ] || return 1

    cmp_topo=$("$cmp_mctl" -p 2>/dev/null || true)
    cmp_ent="adv7182 1-0020"
    case "$cmp_topo" in
        *"adv7182 1-0020"*) cmp_ent="adv7182 1-0020" ;;
        *) cmp_ent="adv7180 1-0020" ;;
    esac

    cmp_has_vdic=0
    case "$cmp_topo" in
        *"ipu2_vdic"*) cmp_has_vdic=1 ;;
    esac

    cmp_try_vdic=1
    cmp_fallback_reason="vdic_setup_failed"
    if [ "$cmp_req" = "weave" ]; then
        cmp_try_vdic=0
        cmp_fallback_reason="requested_weave"
    elif [ "$cmp_req" = "auto" ] && [ "${MZD_CAM_VDIC:-0}" != "1" ]; then
        cmp_try_vdic=0
        if [ -n "${MZD_CAM_VDIC_REASON:-}" ]; then
            cmp_fallback_reason="$MZD_CAM_VDIC_REASON"
        elif [ "${MZD_CAM_VDIC_EXPLICIT:-0}" = "1" ]; then
            cmp_fallback_reason="disabled_cmdline"
        elif [ "${MZD_LIVE_USB_BOOT:-0}" = "1" ]; then
            cmp_fallback_reason="live_usb"
        elif [ "${MZD_CAM_ACCESS:-}" = "persistent" ] && [ "${MZD_CAM_BOOT_PREFERENCE:-}" = "auto" ]; then
            cmp_fallback_reason="auto_unseen"
        elif [ "${MZD_CAM_ACCESS:-}" = "persistent" ] && [ "${MZD_CAM_BOOT_PREFERENCE:-}" = "standard" ]; then
            cmp_fallback_reason="pref_standard"
        else
            cmp_fallback_reason="default_30i"
        fi
    elif [ "$cmp_has_vdic" -ne 1 ]; then
        cmp_try_vdic=0
        cmp_fallback_reason="no_vdic_entity"
    fi

    if [ "$cmp_try_vdic" -eq 1 ]; then
        if "$cmp_mctl" -r >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'${cmp_ent}':0->'ipu2_csi1_mux':1[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1_mux':2->'ipu2_csi1':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1':1->'ipu2_ic_prp':0[0]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_csi1':1->'ipu2_vdic':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_vdic':2->'ipu2_ic_prp':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -l "'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'${cmp_ent}':0[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_csi1_mux':2[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_vdic':0[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_vdic':2[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1 \
            && "$cmp_mctl" -V "'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" >/dev/null 2>&1; then
            cmp_verify=$("$cmp_mctl" -p 2>/dev/null || true)
            if printf '%s\n' "$cmp_verify" | verify_vdic_camera_topology; then
                write_camera_pipeline_mode "$cmp_mode_file" "vdic_60p"
                echo "CAMERA_PIPELINE_MODE: mode=vdic_60p field=none fps=59.94 sensor=${cmp_ent}"
                return 0
            fi
            cmp_fallback_reason="vdic_verify_failed"
        fi
    fi

    # Clean fail-safe fallback: reset links & wire proven zero-roll CSI1 -> IC_PRP -> IC_PRPVF (/dev/video6) weave 30i.
    "$cmp_mctl" -r >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'${cmp_ent}':0->'ipu2_csi1_mux':1[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'ipu2_csi1_mux':2->'ipu2_csi1':0[1]" >/dev/null 2>&1 || true
    # Explicitly disable direct IDMAC/SMFC (/dev/video7) which rolls whenever NTSC active lines != 480 + VSC.
    "$cmp_mctl" -l "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" >/dev/null 2>&1 || true
    # Route unconditionally zero-roll CSI1 -> IC_PRP -> IC_PRPVF -> /dev/video6 (CSI_DATA_DEST=IC).
    "$cmp_mctl" -l "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -l "'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'${cmp_ent}':0[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_csi1_mux':2[fmt:UYVY8_2X8/720x240 field:alternate]" >/dev/null 2>&1 || true
    # Propagate exact NTSC-M 1001/30000 (33,367 us) frame interval onto ipu2_csi1:0 -> :1 -> IC_PRP -> IC_PRPVF.
    "$cmp_mctl" -V "'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" >/dev/null 2>&1 || true
    "$cmp_mctl" -V "'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480 field:seq-bt]" >/dev/null 2>&1 || true
    write_camera_pipeline_mode "$cmp_mode_file" "weave_30i"
    echo "CAMERA_PIPELINE_MODE: mode=weave_30i field=seq-bt fps=29.97 reason=${cmp_fallback_reason} sensor=${cmp_ent}"
    return 0
}
