#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Shared Zero-Fork POSIX Identity, MAC, PSK, BT Alias & Wi-Fi SSID Library.
#
# Single source of truth shared by `/init` (`lib-boot-fast.sh`) and optional sidecars
# (`/etc/mzd/services.d/cprxd.sh`) so both compute identical Mazda BD_ADDR, BT/AirPlay
# friendly names, Wi-Fi AP SSIDs, and paired peer MACs with 0 forks on steady-state ASCII.

if [ "${_MZD_LIB_IDENTITY_LOADED:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi
_MZD_LIB_IDENTITY_LOADED=1

# Pure-shell MAC syntax & non-zero/non-broadcast validation (0 forks).
validate_bt_mac() {
    case "$1" in
        [0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]:[0-9A-Fa-f][0-9A-Fa-f]) ;;
        *) return 1 ;;
    esac
    case "$1" in
        00:00:00:00:00:00|[Ff][Ff]:[Ff][Ff]:[Ff][Ff]:[Ff][Ff]:[Ff][Ff]:[Ff][Ff]) return 1 ;;
    esac
    return 0
}

# Pure-shell WPA2-PSK validation (8..63 printable ASCII chars; 0 forks on alphanumeric PSKs).
validate_wifi_psk() {
    _vp_len=${#1}
    [ "$_vp_len" -ge 8 ] && [ "$_vp_len" -le 63 ] || return 1
    case "$1" in
        *[!0-9A-Za-z_-]*)
            _vp_clean=$(printf '%s' "$1" | tr -cd '\040-\176')
            [ "$_vp_clean" = "$1" ] || return 1
            ;;
    esac
    return 0
}

# Strip trailing CR / control chars only when present (0 forks on clean LF Linux files).
_mzd_id_clean_line() {
    case "$1" in
        *[!0-9A-Za-z' ':._,@/+-]*) printf '%s' "$1" | tr -d '\r\n' ;;
        *) printf '%s' "$1" ;;
    esac
}

# Normalize a validated MAC address to uppercase (0 forks when already uppercase; locale-safe!).
_mzd_id_upper_mac() {
    case "$1" in
        *[abcdef]*) printf '%s\n' "$1" | tr 'a-f' 'A-F' ;;
        *) printf '%s\n' "$1" ;;
    esac
}

# Zero-fork read of first trimmed single-token line into `_MZD_ID_TOKEN` (handles files without trailing `\n`).
_mzd_id_read_token_into() {
    _MZD_ID_TOKEN=""
    _rt_f="$1"
    [ -f "$_rt_f" ] && [ ! -L "$_rt_f" ] && [ -r "$_rt_f" ] || return 1
    _rt_v=""
    IFS= read -r _rt_v < "$_rt_f" 2>/dev/null || [ -n "$_rt_v" ] || return 1
    case "$_rt_v" in *[!0-9A-Za-z:._-]*) _rt_v=$(_mzd_id_clean_line "$_rt_v") ;; esac
    _rt_v="${_rt_v#"${_rt_v%%[! ]*}"}"
    _rt_v="${_rt_v%"${_rt_v##*[! ]}"}"
    [ -n "$_rt_v" ] || return 1
    _MZD_ID_TOKEN="$_rt_v"
    return 0
}

# Read first trimmed single-token line from a regular non-symlink file (0 forks on clean ASCII).
_mzd_id_read_token_file() {
    _mzd_id_read_token_into "$1" || return 1
    printf '%s\n' "$_MZD_ID_TOKEN"
}

# Check whether a BlueZ peer `info` file is regular, non-symlink, readable, and bonded.
_mzd_id_info_is_bonded() {
    [ -f "$1" ] && [ ! -L "$1" ] && [ -r "$1" ] || return 1
    while IFS= read -r _ib_ln || [ -n "$_ib_ln" ]; do
        case "$_ib_ln" in
            "[LinkKey]"|"Paired=true") return 0 ;;
        esac
    done < "$1"
    return 1
}

# Sanitize a single printable ASCII line bounded to `<= $2` bytes (default 64; 0 forks on clean ASCII).
mzd_sanitize_single_line() {
    _sl="$1"
    _sl_max="${2:-64}"
    case "$_sl" in
        ""|*"  "*|" "*|*" "|*[!0-9A-Za-z' '_.,:+/@-]*)
            ;;
        *)
            if [ "${#_sl}" -le "$_sl_max" ]; then
                printf '%s\n' "$_sl"
                return 0
            fi
            ;;
    esac
    printf '%s\n' "$1" | LC_ALL=C tr -cd '\040-\176\011\012' | LC_ALL=C awk -v maxl="$_sl_max" '
        {
            s = $0
            gsub(/[ \t]+/, " ", s)
            sub(/^ /, "", s)
            sub(/ $/, "", s)
            if (s != "") {
                if (length(s) > maxl) {
                    s = substr(s, 1, maxl)
                    sub(/ +$/, "", s)
                }
                if (s != "") {
                    print s
                    exit
                }
            }
        }
    '
}

# Read a regular non-symlink file and return its sanitized first non-empty line (`<= $2` bytes).
mzd_read_regular_single_line() {
    _f="$1"
    _rmax="${2:-64}"
    [ -f "$_f" ] && [ ! -L "$_f" ] && [ -r "$_f" ] || return 1
    _n=0
    while [ "$_n" -lt 8 ] && { IFS= read -r _cand_ln || [ -n "$_cand_ln" ]; }; do
        _n=$((_n + 1))
        case "$_cand_ln" in
            *[!0-9A-Za-z' ':._,@/+-]*) _cand_ln=$(_mzd_id_clean_line "$_cand_ln") ;;
        esac
        _raw=$(mzd_sanitize_single_line "$_cand_ln" "$_rmax")
        if [ -n "$_raw" ]; then
            printf '%s\n' "$_raw"
            return 0
        fi
    done < "$_f" 2>/dev/null || true
    return 1
}

# Pure-shell semver token check matching `^[vV]?[0-9]+\.[0-9]` (0 forks).
_mzd_id_is_semver_tok() {
    _sv="$1"
    case "$_sv" in
        [vV]*) _sv="${_sv#?}" ;;
    esac
    case "$_sv" in
        *.*)
            _sv_maj="${_sv%%.*}"
            _sv_min="${_sv#*.}"
            case "$_sv_maj" in
                ""|*[!0-9]*) return 1 ;;
            esac
            case "$_sv_min" in
                [0-9]*) return 0 ;;
                *) return 1 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

# Pure-shell `[guest]` -> `name = "..."` reader for `/etc/mzd/guest.toml` (0 forks on LF Linux
# files; skips comments before inspecting characters; rejects symlinks fail-closed; matches
# `mzdd` `bt_worker.rs` 1:1).
mzd_read_guest_name() {
    _gn_file="$1"
    [ -f "$_gn_file" ] && [ ! -L "$_gn_file" ] && [ -r "$_gn_file" ] || return 1
    _gn_ing=0
    while IFS= read -r _gn_ln || [ -n "$_gn_ln" ]; do
        _gn_ln="${_gn_ln#"${_gn_ln%%[! 	]*}"}"
        case "$_gn_ln" in
            ""|"#"*) continue ;;
            "["*)
                case "$_gn_ln" in
                    *[!]0-9A-Za-z' 	'\#\[._:/+@,-]*)
                        _gn_ln=$(printf '%s' "$_gn_ln" | tr -d '\r')
                        ;;
                esac
                _gn_hdr="${_gn_ln%%#*}"
                _gn_hdr="${_gn_hdr%"${_gn_hdr##*[! 	]}"}"
                if [ "$_gn_hdr" = "[guest]" ]; then
                    _gn_ing=1
                else
                    _gn_ing=0
                fi
                continue
                ;;
        esac
        [ "$_gn_ing" -eq 1 ] || continue
        case "$_gn_ln" in
            *=*)
                _gn_key="${_gn_ln%%=*}"
                _gn_key="${_gn_key%"${_gn_key##*[! 	]}"}"
                [ "$_gn_key" = "name" ] || continue
                _gn_val="${_gn_ln#*=}"
                case "$_gn_val" in
                    *[!0-9A-Za-z' 	'\"\'\#=._:/+@,-]*)
                        _gn_val=$(printf '%s' "$_gn_val" | tr -d '\r')
                        ;;
                esac
                _gn_val="${_gn_val#"${_gn_val%%[! 	]*}"}"
                _gn_val="${_gn_val%"${_gn_val##*[! 	]}"}"
                case "$_gn_val" in
                    \"*)
                        _gn_val="${_gn_val#\"}"
                        _gn_val="${_gn_val%%\"*}"
                        ;;
                    \'*)
                        _gn_val="${_gn_val#\'}"
                        _gn_val="${_gn_val%%\'*}"
                        ;;
                    *)
                        _gn_val="${_gn_val%%#*}"
                        _gn_val="${_gn_val%"${_gn_val##*[! 	]}"}"
                        ;;
                esac
                if [ -n "$_gn_val" ]; then
                    printf '%s\n' "$_gn_val"
                    return 0
                fi
                ;;
        esac
    done < "$_gn_file" 2>/dev/null || true
    return 1
}

# Derive `"Mazda <BaseName>"` bounded to `<= $2` bytes (`32` for Wi-Fi SSID, `64` for BT alias),
# stripping trailing semver tokens and trailing `" OS"` (1:1 parity with `mzdd` `bt_worker.rs`).
mzd_derive_mazda_name() {
    _dm_in="$1"
    _dm_max="${2:-32}"
    case "$_dm_in" in
        ""|" "*|*" "|*"  "*|*[!0-9A-Za-z' '._+-]*)
            ;;
        *)
            _dm_b="$_dm_in"
            while :; do
                case "$_dm_b" in
                    *" "*)
                        _dm_tok="${_dm_b##* }"
                        if _mzd_id_is_semver_tok "$_dm_tok"; then
                            _dm_b="${_dm_b% *}"
                            continue
                        fi
                        ;;
                esac
                break
            done
            case "$_dm_b" in
                *" "*)
                    _dm_tok="${_dm_b##* }"
                    case "$_dm_tok" in
                        [Oo][Ss]) _dm_b="${_dm_b% *}" ;;
                    esac
                    ;;
            esac
            case "$_dm_b" in
                ""|[Mm][Aa][Zz][Dd][Aa]) return 1 ;;
                [Mm][Aa][Zz][Dd][Aa]" "*)
                    _dm_r="${_dm_b#[Mm][Aa][Zz][Dd][Aa] }"
                    [ -n "$_dm_r" ] || return 1
                    _dm_f="Mazda ${_dm_r}"
                    ;;
                *)
                    _dm_f="Mazda ${_dm_b}"
                    ;;
            esac
            if [ "${#_dm_f}" -le "$_dm_max" ]; then
                printf '%s\n' "$_dm_f"
                return 0
            fi
            ;;
    esac
    _ds=$(printf '%s\n' "$_dm_in" | LC_ALL=C tr -cd '\040-\176\011\012' | LC_ALL=C awk -v maxl="$_dm_max" '
        function is_sv(t) { return (t ~ /^[vV]?[0-9]+\.[0-9]/) }
        {
            gsub(/[ \t]+/, " "); sub(/^ /, ""); sub(/ $/, "")
            if ($0 == "") next
            n = split($0, a, " ")
            while (n > 1 && is_sv(a[n])) n--
            if (n > 1 && tolower(a[n]) == "os") n--
            b = a[1]; for (i = 2; i <= n; i++) b = b " " a[i]
            if (b == "" || tolower(b) == "mazda") exit
            if (tolower(substr(b, 1, 6)) == "mazda ") {
                r = substr(b, 7); sub(/^ +/, "", r)
                if (r == "") exit
                f = "Mazda " r
            } else { f = "Mazda " b }
            s = substr(f, 1, maxl); sub(/ +$/, "", s)
            if (s != "") print s
            exit
        }')
    [ -n "$_ds" ] || return 1
    printf '%s\n' "$_ds"
}

# Derive local OS-based BT alias (`<= 64` B) from `MZD_INSTALLED_OS_NAME` -> `os-name` -> `guest.toml`.
mzd_resolve_local_os_bt_alias() {
    _lo_etc="${1:-/etc/mzd}"
    _lo_os=""
    if [ -n "${MZD_INSTALLED_OS_NAME:-}" ]; then
        _lo_os=$(mzd_sanitize_single_line "$MZD_INSTALLED_OS_NAME" 64)
    fi
    if [ -z "$_lo_os" ]; then
        _lo_os=$(mzd_read_regular_single_line "${_lo_etc}/os-name" 64 2>/dev/null || true)
    fi
    if [ -z "$_lo_os" ]; then
        _lo_os=$(mzd_read_guest_name "${_lo_etc}/guest.toml" 2>/dev/null || true)
    fi
    if [ -n "$_lo_os" ]; then
        if _lo_d=$(mzd_derive_mazda_name "$_lo_os" 64); then
            printf '%s\n' "$_lo_d"
            return 0
        fi
    fi
    return 1
}

# Resolve canonical BT / AirPlay friendly alias (1:1 parity with `mzdd` `bt_worker.rs`):
#   1. env `MZD_BT_NAME`  2. `<run_init>/bt-name`  3. `<etc_mzd>/bt-name`
#   4. OS-derived (`MZD_INSTALLED_OS_NAME` -> `os-name` -> `guest.toml`)  5. `"Mazda Connect"`
mzd_resolve_bt_alias() {
    _run_init="${1:-/run/mzd-init}"
    _etc_mzd="${2:-/etc/mzd}"
    if [ -n "${MZD_BT_NAME:-}" ]; then
        _cand=$(mzd_sanitize_single_line "$MZD_BT_NAME" 64)
        if [ -n "$_cand" ]; then printf '%s\n' "$_cand"; return 0; fi
    fi
    for _bt_f in "${_run_init}/bt-name" "${_etc_mzd}/bt-name"; do
        if _cand=$(mzd_read_regular_single_line "$_bt_f" 64); then
            printf '%s\n' "$_cand"
            return 0
        fi
    done
    if _cand=$(mzd_resolve_local_os_bt_alias "$_etc_mzd"); then
        printf '%s\n' "$_cand"
        return 0
    fi
    printf '%s\n' "Mazda Connect"
    return 0
}

# Sanitize a single-line IEEE 802.11 AP SSID: printable ASCII, collapsed spaces, `<= 32` bytes.
sanitize_wifi_ssid() {
    _ws=$(mzd_sanitize_single_line "$1" 32)
    [ -n "$_ws" ] || return 1
    printf '%s\n' "$_ws"
}

# Derive an OS-agnostic 802.11 AP SSID (`<= 32` printable ASCII bytes) from an OS display name.
derive_wifi_ssid_from_os_name() {
    mzd_derive_mazda_name "$1" 32
}

# Read single-line printable SSID (`<= 32` bytes) from a regular non-symlink file.
mzd_read_ssid_file() {
    _sf="$1"
    [ -f "$_sf" ] && [ ! -L "$_sf" ] && [ -r "$_sf" ] || return 1
    _sf_n=0
    while [ "$_sf_n" -lt 8 ] && { IFS= read -r _sf_ln || [ -n "$_sf_ln" ]; }; do
        _sf_n=$((_sf_n + 1))
        case "$_sf_ln" in
            "") continue ;;
            " "*|*" "|*"  "*|*[!0-9A-Za-z' '_.,:+/@-]*) break ;;
            *)
                if [ "${#_sf_ln}" -le 32 ]; then
                    printf '%s\n' "$_sf_ln"
                    return 0
                fi
                break
                ;;
        esac
    done < "$_sf" 2>/dev/null || true
    _sf_s=$(LC_ALL=C tr -cd '\040-\176\011\012' < "$_sf" 2>/dev/null | LC_ALL=C awk '
        { gsub(/[ \t]+/, " "); sub(/^ /, ""); sub(/ $/, "");
          if ($0 != "") { s = substr($0, 1, 32); sub(/ +$/, "", s); if (s != "") { print s; exit } } }')
    [ -n "$_sf_s" ] || return 1
    printf '%s\n' "$_sf_s"
}

# Resolve Layer-1 Wi-Fi AP SSID (`/etc/mzd/wifi-ssid` -> `/etc/mzd/guest.toml` -> `"Mazda Connect"`).
resolve_wifi_ssid() {
    _rw_etc="${1:-/etc/mzd}"
    if _rw_s=$(mzd_read_ssid_file "${_rw_etc}/wifi-ssid"); then
        printf '%s\n' "$_rw_s"
        return 0
    fi
    if _rw_os=$(mzd_read_guest_name "${_rw_etc}/guest.toml"); then
        if _rw_s=$(derive_wifi_ssid_from_os_name "$_rw_os"); then
            printf '%s\n' "$_rw_s"
            return 0
        fi
    fi
    printf '%s\n' "Mazda Connect"
}

# Derive deterministic dual-boot-isolated Bluetooth BD_ADDR from wlan0 MAC:
# 48-bit subtract-1 with borrow across the lower 32 bits PLUS IEEE LAA unicast bit
# (`b0 = (b0 | 0x02) & 0xfe`) so fresh cars never collide with Stock Mazda's factory BD_ADDR.
compute_bt_mac_from_wlan_mac() {
    _cw="$1"
    validate_bt_mac "$_cw" || return 1
    _cw_ifs="$IFS"
    IFS=":"
    # shellcheck disable=SC2086
    set -- $_cw
    IFS="$_cw_ifs"
    [ "$#" -eq 6 ] || return 1
    _cb0=$(( (0x$1 | 0x02) & 0xfe ))
    _cb1=$((0x$2))
    _chi=$(( (0x$3 << 8) | 0x$4 ))
    _clo=$(( (0x$5 << 8) | 0x$6 ))
    if [ "$_clo" -gt 0 ]; then
        _clo=$((_clo - 1))
    else
        _clo=65535
        if [ "$_chi" -gt 0 ]; then
            _chi=$((_chi - 1))
        else
            _chi=65535
        fi
    fi
    _cres=$(printf '%02X:%02X:%02X:%02X:%02X:%02X' \
        "$_cb0" "$_cb1" "$((_chi >> 8))" "$((_chi & 255))" "$((_clo >> 8))" "$((_clo & 255))")
    validate_bt_mac "$_cres" || return 1
    printf '%s\n' "$_cres"
}

# Resolve expected local Bluetooth adapter BD_ADDR (0 forks on steady state):
#   1. Bonded adapter directory under `<bluez_dir>/<ADAPTER>/<PEER>/info` (`[LinkKey]` / `Paired=true`)
#   2. Sole valid-MAC adapter directory under `<bluez_dir>/<ADAPTER>` (only when `adapter_count == 1`)
#   3. Factory `wlan0` MAC - 1 (with LAA bit + full borrow) from `<wlan_addr_file>`
find_expected_bt_adapter_mac() {
    _fb_dir="${1:-/var/lib/bluetooth}"
    _fb_wpath="${2:-/sys/class/net/wlan0/address}"
    _fb_fallback=""
    _fb_count=0
    if [ -d "$_fb_dir" ] && [ ! -L "$_fb_dir" ]; then
        for _fb_ad in "$_fb_dir"/*; do
            [ -d "$_fb_ad" ] && [ ! -L "$_fb_ad" ] || continue
            _fb_bn="${_fb_ad##*/}"
            validate_bt_mac "$_fb_bn" || continue
            _fb_upper=$(_mzd_id_upper_mac "$_fb_bn")
            _fb_count=$((_fb_count + 1))
            _fb_fallback="$_fb_upper"
            for _fb_peer in "$_fb_ad"/*; do
                [ -d "$_fb_peer" ] && [ ! -L "$_fb_peer" ] || continue
                if _mzd_id_info_is_bonded "${_fb_peer}/info"; then
                    printf '%s\n' "$_fb_upper"
                    return 0
                fi
            done
        done
        if [ "$_fb_count" -eq 1 ] && [ -n "$_fb_fallback" ]; then
            printf '%s\n' "$_fb_fallback"
            return 0
        fi
    fi
    if _fb_w=$(_mzd_id_read_token_file "$_fb_wpath"); then
        if _fb_bmac=$(compute_bt_mac_from_wlan_mac "$_fb_w"); then
            printf '%s\n' "$_fb_bmac"
            return 0
        fi
    fi
    return 1
}

# Pure-shell lookup of last-paired peer MAC: vault `last-bt-mac` first, then bonded BlueZ `info` (0 forks!).
mzd_find_last_paired_bt_mac() {
    _lp_dir="$1"
    _lp_vault="${2:-/run/mzd-init/last-bt-mac}"
    if _lp_vmac=$(_mzd_id_read_token_file "$_lp_vault") && validate_bt_mac "$_lp_vmac"; then
        _mzd_id_upper_mac "$_lp_vmac"
        return 0
    fi
    [ -d "$_lp_dir" ] && [ ! -L "$_lp_dir" ] || return 1
    for _lp_ad in "$_lp_dir"/*; do
        [ -d "$_lp_ad" ] && [ ! -L "$_lp_ad" ] || continue
        for _lp_peer in "$_lp_ad"/*; do
            [ -d "$_lp_peer" ] && [ ! -L "$_lp_peer" ] || continue
            _lp_bn="${_lp_peer##*/}"
            validate_bt_mac "$_lp_bn" || continue
            if _mzd_id_info_is_bonded "${_lp_peer}/info"; then
                _mzd_id_upper_mac "$_lp_bn"
                return 0
            fi
        done
    done
    return 1
}
