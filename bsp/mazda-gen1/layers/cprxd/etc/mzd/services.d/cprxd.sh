#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# Reference declarative mzd-pack sidecar service hook for optional `cprxd` layer.
#
# Installed into `/etc/mzd/services.d/cprxd.sh` ONLY when a Guest composes the optional
# `cprxd` sidecar layer via `mzd-pack` (NEVER bundled inside `mzd-kit-base`).
#
# Ultra-lean launcher (sources ONLY the small ~16 KiB zero-fork `/etc/mzd/init/lib-identity.sh`
# shared with Layer-1 `/init` — ZERO `lib-runtime.sh` or `lib-boot-fast.sh` parse on steady-state
# paired RO `p4` boots!):
# - Quarantines `cprxd` sockets inside `/run/cprxd` (`0750`, `CPRX_RUN_DIR=/run/cprxd`) so
#   `/run/mzd` remains 100% pure zero-JSON Layer-1 binary C-ABI (`0750 root:mzd`).
# - Persists CarPlay HAP pairings (`homekit.bin`) and fast-reconnect cache (`bt-last.txt`)
#   strictly inside the vaulted CarPlay directory `/var/lib/greenlight/carplay` (`0700`,
#   matching `init`, `mzd-carrier`, and `mzd-persist`), skipping redundant `mkdir`/`chmod`
#   when already a non-symlink `0700` directory so steady-state RO `p4` boot performs 0 writes!
# - Synchronizes `cprxd`'s AirPlay `/info` & BlueZ friendly name (`CPRX_NAME` / `--name` /
#   `CPRX_BT_ALIAS`) with `mzdd`'s canonical `/run/mzd-init/bt-name` export (single source of truth).
# - Feeds raw H.264 directly into Layer-1 `mzd-vpu` via `--vpu-sock /run/mzd/vpu-stream.sock`.
# - Passes `--bt-coex-path=none` so Layer-1 `mzdd` remains sole writer of `wl12xx/bt_coex_state`.
# - Leaves `CPRX_BOSE_SPLIT` (`bose_nav_split`) at `cprxd`'s safe default `false` (opt-in only).

CPRX_ROOT="${CPRX_ROOT:-}"
case "$CPRX_ROOT" in
    *".."*)
        printf 'CPRXD_FATAL: refusing CPRX_ROOT containing traversal: %s\n' "$CPRX_ROOT" >&2 || true
        exit 1
        ;;
esac

CPRXD_LOG="${CPRX_ROOT}/tmp/cprxd.log"

cprxd_log() {
    printf '%s\n' "$1" >&2 || true
    if [ -d "${CPRX_ROOT}/tmp" ] && [ ! -L "${CPRX_ROOT}/tmp" ] && [ ! -L "$CPRXD_LOG" ]; then
        printf '%s\n' "$1" >> "$CPRXD_LOG" 2>/dev/null || true
    fi
}

cprxd_fatal() {
    cprxd_log "CPRXD_FATAL: $1"
    exit 1
}

# Source Layer-1's shared zero-fork identity library (`lib-identity.sh`) fail-closed on symlinks/non-files.
_cprx_load_identity_lib() {
    if [ -n "${MZD_INIT_DIR:-}" ]; then
        _cid="${MZD_INIT_DIR}/lib-identity.sh"
        [ ! -L "$_cid" ] && [ -f "$_cid" ] && [ -r "$_cid" ] || cprxd_fatal "missing or symlinked identity library: $_cid"
        # shellcheck source=bsp/mazda-gen1/init/lib-identity.sh
        . "$_cid"
        return 0
    fi
    for _cid in \
        "${INIT_DIR:-}/lib-identity.sh" \
        "${CPRX_ROOT}/etc/mzd/init/lib-identity.sh" \
        "/etc/mzd/init/lib-identity.sh"; do
        case "$_cid" in
            /lib-identity.sh) continue ;;
        esac
        if [ -L "$_cid" ]; then
            cprxd_fatal "refusing symlinked identity library: $_cid"
        fi
        if [ -e "$_cid" ] && [ ! -f "$_cid" ]; then
            cprxd_fatal "refusing non-regular identity library: $_cid"
        fi
        if [ -f "$_cid" ] && [ -r "$_cid" ]; then
            # shellcheck source=bsp/mazda-gen1/init/lib-identity.sh
            . "$_cid"
            return 0
        fi
    done
    cprxd_fatal "missing identity library: /etc/mzd/init/lib-identity.sh"
}
_cprx_load_identity_lib

# Thin compatibility wrappers preserving exported helper names for unit tests and callers.
_cprx_validate_mac() { validate_bt_mac "$1"; }
_cprx_validate_psk() { validate_wifi_psk "$1"; }
cprxd_sanitize_single_line() { mzd_sanitize_single_line "$1" 64; }
cprxd_read_regular_single_line() { mzd_read_regular_single_line "$1" 64; }
_cprx_read_guest_name() { mzd_read_guest_name "$1"; }
_cprx_derive_mazda_name() { mzd_derive_mazda_name "$1" "${2:-32}"; }
_cprx_resolve_local_os_bt_alias() { mzd_resolve_local_os_bt_alias "${1:-${CPRX_ROOT}/etc/mzd}"; }
resolve_cprx_bt_alias() {
    mzd_resolve_bt_alias "${1:-${MZD_INIT_RUN_DIR:-${CPRX_ROOT}/run/mzd-init}}" "${2:-${CPRX_ROOT}/etc/mzd}"
}
_cprx_derive_wifi_ssid_from_os_name() { derive_wifi_ssid_from_os_name "$1"; }
_cprx_resolve_wifi_ssid() {
    _rs_tmp="${1:-${CPRX_ROOT}/tmp/mzd-wifi-ssid}"
    _rs_etc="${2:-${CPRX_ROOT}/etc/mzd}"
    if _rs_s=$(mzd_read_ssid_file "$_rs_tmp"); then
        printf '%s\n' "$_rs_s"
        return 0
    fi
    resolve_wifi_ssid "$_rs_etc"
}
_cprx_compute_bt_mac_from_wlan_mac() { compute_bt_mac_from_wlan_mac "$1"; }
_cprx_find_bt_adapter_mac() { find_expected_bt_adapter_mac "$1" "$2"; }
_cprx_find_last_paired_bt_mac() {
    mzd_find_last_paired_bt_mac "$1" "${2:-${CPRX_ROOT}/run/mzd-init/last-bt-mac}"
}

# Check whether a non-symlink directory already has exact mode 0700 (avoids EROFS chmod on RO p4!).
_cprx_dir_is_0700() {
    [ -d "$1" ] && [ ! -L "$1" ] || return 1
    _dm=$(stat -c '%a' "$1" 2>/dev/null || stat -f '%Lp' "$1" 2>/dev/null || true)
    case "$_dm" in
        700|0700) return 0 ;;
    esac
    return 1
}

# Atomically write a single-line 0600 file in `$1` (tmp + chmod + mv; cleans temp on failure).
_cprx_write_0600_line() {
    _w_dst="$1"
    _w_val="$2"
    _w_tmp="${_w_dst}.tmp.$$"
    if ( umask 077 && printf '%s\n' "$_w_val" > "$_w_tmp" && chmod 600 "$_w_tmp" && mv -f "$_w_tmp" "$_w_dst" ); then
        return 0
    fi
    rm -f "$_w_tmp" 2>/dev/null || true
    return 1
}

# Support unit-testing pure helper functions without launching `cprxd`.
if [ "${CPRXD_SOURCE_ONLY:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi

INIT_DIR="${MZD_INIT_DIR:-/etc/mzd/init}"

# Fail loudly if `cprxd` binary is missing, non-executable, or a symlink.
CPRXD_BIN=""
for _cand_bin in "${CPRX_ROOT}/usr/bin/cprxd" "${CPRX_ROOT}/bin/cprxd"; do
    if [ -L "$_cand_bin" ]; then
        cprxd_fatal "refusing symlinked cprxd binary: $_cand_bin"
    elif [ -f "$_cand_bin" ] && [ -x "$_cand_bin" ]; then
        CPRXD_BIN="$_cand_bin"
        break
    fi
done
[ -n "$CPRXD_BIN" ] || cprxd_fatal "cprxd binary missing or not executable (${CPRX_ROOT}/usr/bin/cprxd, ${CPRX_ROOT}/bin/cprxd)"

if [ -L "$INIT_DIR/supervise.sh" ] || [ ! -f "$INIT_DIR/supervise.sh" ] || [ ! -x "$INIT_DIR/supervise.sh" ]; then
    cprxd_fatal "missing, non-executable, or symlinked supervisor: $INIT_DIR/supervise.sh"
fi

# Quarantine `cprxd` sockets inside `/run/cprxd` (fail closed on symlinks).
RUN_DIR="${CPRX_ROOT}/run/cprxd"
if [ -L "${CPRX_ROOT}/run" ] || [ -L "$RUN_DIR" ] || { [ -e "$RUN_DIR" ] && [ ! -d "$RUN_DIR" ]; }; then
    cprxd_fatal "refusing symlinked or non-directory socket dir: $RUN_DIR"
fi
if [ ! -d "$RUN_DIR" ]; then
    mkdir -p "$RUN_DIR" || cprxd_fatal "failed to create socket dir: $RUN_DIR"
fi
chmod 750 "$RUN_DIR" || cprxd_log "CPRXD_WARN: failed to chmod 750 $RUN_DIR"

# Always store CarPlay HAP pairings (`homekit.bin`) and fast-reconnect cache (`bt-last.txt`)
# inside the vaulted CarPlay state directory `/var/lib/greenlight/carplay` (NEVER unpersisted
# `/var/lib/mzd/cprxd`), rejecting any symlinks along the vault path fail-closed.
# On steady-state RO `p4` boot where `$STATE_DIR` is already a non-symlink `0700` directory,
# skip redundant `mkdir`/`chmod` so zero writes occur before `p4 remount,rw`!
STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"
if [ -L "${CPRX_ROOT}/var" ] || [ -L "${CPRX_ROOT}/var/lib" ] || [ -L "${CPRX_ROOT}/var/lib/greenlight" ] \
    || [ -L "$STATE_DIR" ] || { [ -e "$STATE_DIR" ] && [ ! -d "$STATE_DIR" ]; }; then
    cprxd_fatal "refusing symlinked or non-directory vaulted CarPlay dir: $STATE_DIR"
fi
if ! _cprx_dir_is_0700 "$STATE_DIR"; then
    mkdir -p "$STATE_DIR" || cprxd_fatal "failed to create vaulted CarPlay dir: $STATE_DIR"
    chmod 700 "$STATE_DIR" || cprxd_fatal "failed to chmod 700 vaulted CarPlay dir: $STATE_DIR"
fi
if [ -L "$STATE_DIR/homekit.bin" ] || [ -L "$STATE_DIR/bt-last.txt" ] \
    || { [ -e "$STATE_DIR/homekit.bin" ] && [ ! -f "$STATE_DIR/homekit.bin" ]; } \
    || { [ -e "$STATE_DIR/bt-last.txt" ] && [ ! -f "$STATE_DIR/bt-last.txt" ]; }; then
    cprxd_fatal "refusing symlinked or non-regular state file inside $STATE_DIR"
fi

# One-way upgrade migration: ONLY inspect legacy `/var/lib/mzd/cprxd` when a vaulted file is
# absent/empty (0 checks & 0 writes on steady-state paired boots!).
if [ ! -s "$STATE_DIR/homekit.bin" ] || [ ! -s "$STATE_DIR/bt-last.txt" ]; then
    LEGACY_STATE_DIR="${CPRX_ROOT}/var/lib/mzd/cprxd"
    if [ -d "$LEGACY_STATE_DIR" ] && [ ! -L "$LEGACY_STATE_DIR" ]; then
        if [ ! -s "$STATE_DIR/homekit.bin" ] \
            && [ -f "$LEGACY_STATE_DIR/homekit.bin" ] \
            && [ ! -L "$LEGACY_STATE_DIR/homekit.bin" ] \
            && [ -s "$LEGACY_STATE_DIR/homekit.bin" ]; then
            _mig_tmp="$STATE_DIR/homekit.bin.mig.$$"
            if ( umask 077 && cp "$LEGACY_STATE_DIR/homekit.bin" "$_mig_tmp" && chmod 600 "$_mig_tmp" && mv -f "$_mig_tmp" "$STATE_DIR/homekit.bin" ); then
                cprxd_log "CPRXD_VAULT_MIGRATE: migrated legacy homekit.bin -> $STATE_DIR/homekit.bin"
            else
                rm -f "$_mig_tmp" 2>/dev/null || true
                cprxd_fatal "failed to migrate legacy homekit.bin into $STATE_DIR"
            fi
        fi
        if [ ! -s "$STATE_DIR/bt-last.txt" ] \
            && _mzd_id_read_token_into "$LEGACY_STATE_DIR/bt-last.txt" \
            && validate_bt_mac "$_MZD_ID_TOKEN"; then
            if _cprx_write_0600_line "$STATE_DIR/bt-last.txt" "$_MZD_ID_TOKEN"; then
                cprxd_log "CPRXD_VAULT_MIGRATE: migrated legacy bt-last.txt -> $STATE_DIR/bt-last.txt"
            else
                cprxd_log "CPRXD_WARN: failed to migrate legacy bt-last.txt into $STATE_DIR"
            fi
        fi
    fi
fi

# Seed BT fast-reconnect cache in the vaulted CarPlay dir only if absent (0 writes on steady state!).
BLUEZ_DIR="${CPRX_ROOT}/var/lib/bluetooth"
if [ ! -s "$STATE_DIR/bt-last.txt" ]; then
    last_bt=$(_cprx_find_last_paired_bt_mac "$BLUEZ_DIR" "${CPRX_ROOT}/run/mzd-init/last-bt-mac" 2>/dev/null || true)
    if [ -n "$last_bt" ] && validate_bt_mac "$last_bt"; then
        _cprx_write_0600_line "$STATE_DIR/bt-last.txt" "$last_bt" \
            || cprxd_log "CPRXD_WARN: failed to seed $STATE_DIR/bt-last.txt"
    fi
fi

# Bounded <= 3.0 s wait for wlan0 MAC (10 ms poll; 0 forks on steady state!).
WLAN_ADDR_PATH="${CPRX_ROOT}/sys/class/net/wlan0/address"
WLAN_WAIT_TICKS="${CPRX_WLAN_WAIT_TICKS:-300}"
cp_bssid=""
b_i=0
while [ "$b_i" -lt "$WLAN_WAIT_TICKS" ]; do
    if _mzd_id_read_token_into "$WLAN_ADDR_PATH" && validate_bt_mac "$_MZD_ID_TOKEN"; then
        cp_bssid="$_MZD_ID_TOKEN"
        break
    fi
    usleep 10000 2>/dev/null || sleep 1
    b_i=$((b_i + 1))
done

cp_bt_mac=$(_cprx_find_bt_adapter_mac "$BLUEZ_DIR" "$WLAN_ADDR_PATH" 2>/dev/null || true)
validate_bt_mac "$cp_bt_mac" || cp_bt_mac=""

cp_channel="11"
cp_channel_src="default"
WIFI_CH_PATH="${CPRX_ROOT}/run/mzd-init/wifi-channel"
HOSTAPD_CONF_PATH="${CPRX_ROOT}/tmp/hostapd.conf"
if [ -n "${CPRX_WIFI_CH_WAIT_TICKS:-}" ]; then
    WIFI_CH_WAIT_TICKS="$CPRX_WIFI_CH_WAIT_TICKS"
elif [ -n "${CPRX_WLAN_WAIT_TICKS:-}" ]; then
    WIFI_CH_WAIT_TICKS="$CPRX_WLAN_WAIT_TICKS"
else
    # Cover worst-case 2x 3 s opt-in WIFI_AUTO_CHANNEL scan retries before falling back.
    WIFI_CH_WAIT_TICKS="700"
fi
ch_i=0
while [ "$ch_i" -lt "$WIFI_CH_WAIT_TICKS" ]; do
    if _mzd_id_read_token_into "$WIFI_CH_PATH"; then
        case "$_MZD_ID_TOKEN" in
            1|6|11)
                cp_channel="$_MZD_ID_TOKEN"
                cp_channel_src="wifi-channel"
                break
                ;;
        esac
    fi
    if [ -f "$HOSTAPD_CONF_PATH" ] && [ ! -L "$HOSTAPD_CONF_PATH" ] && [ -r "$HOSTAPD_CONF_PATH" ]; then
        cand_ch=""
        while IFS= read -r _hln || [ -n "$_hln" ]; do
            case "$_hln" in
                channel=1|channel=6|channel=11)
                    cand_ch="${_hln#channel=}"
                    break
                    ;;
            esac
        done < "$HOSTAPD_CONF_PATH" 2>/dev/null || true
        case "$cand_ch" in
            1|6|11)
                cp_channel="$cand_ch"
                cp_channel_src="hostapd.conf"
                break
                ;;
        esac
    fi
    usleep 10000 2>/dev/null || sleep 1
    ch_i=$((ch_i + 1))
done

# Fast zero-fork read of pre-staged `/run/mzd-init/wifi-psk`; lazy fallback only if missing!
cp_psk=""
WIFI_PSK_PATH="${CPRX_ROOT}/run/mzd-init/wifi-psk"
if [ -f "$WIFI_PSK_PATH" ] && [ ! -L "$WIFI_PSK_PATH" ] && [ -r "$WIFI_PSK_PATH" ]; then
    _cand_psk=""
    IFS= read -r _cand_psk < "$WIFI_PSK_PATH" 2>/dev/null || [ -n "$_cand_psk" ] || _cand_psk=""
    case "$_cand_psk" in *[!0-9A-Za-z_-]*) _cand_psk=$(_mzd_id_clean_line "$_cand_psk") ;; esac
    if validate_wifi_psk "$_cand_psk"; then
        cp_psk="$_cand_psk"
    fi
fi
if [ -z "$cp_psk" ]; then
    for _psk_lib in "$INIT_DIR/lib-boot-fast.sh" "$INIT_DIR/lib-runtime.sh"; do
        if [ -f "$_psk_lib" ] && [ -r "$_psk_lib" ] && [ ! -L "$_psk_lib" ]; then
            # shellcheck source=bsp/mazda-gen1/init/lib-boot-fast.sh
            . "$_psk_lib"
            cp_psk=$(ensure_atomic_wifi_psk "$WIFI_PSK_PATH" "" "${CPRX_ROOT}/run/mzd-init/wifi-psk.lock" 2>/dev/null || true)
            break
        fi
    done
fi

cp_ssid=$(_cprx_resolve_wifi_ssid "${CPRX_ROOT}/tmp/mzd-wifi-ssid" "${CPRX_ROOT}/etc/mzd")
[ -n "$cp_ssid" ] || cp_ssid="Mazda Connect"

# Eliminate cold-boot wait for `mzdd`'s `/run/mzd-init/bt-name` whenever a deterministic local
# alias is already readable (`MZD_BT_NAME`, `/run/mzd-init/bt-name`, `/etc/mzd/bt-name`, or
# OS-derived `os-name`/`guest.toml`). Only poll when `CPRX_BT_NAME_WAIT_TICKS` is explicitly set
# or no local alias source exists yet (bounded <= 30 ms / 3 x 10 ms).
_bt_wait_explicit=0
if [ -n "${CPRX_BT_NAME_WAIT_TICKS:-}" ]; then
    BT_NAME_WAIT_TICKS="$CPRX_BT_NAME_WAIT_TICKS"
    _bt_wait_explicit=1
else
    BT_NAME_WAIT_TICKS="3"
    if [ -n "${CPRX_WLAN_WAIT_TICKS:-}" ]; then
        case "$CPRX_WLAN_WAIT_TICKS" in
            ''|*[!0-9]*) ;;
            *) [ "$CPRX_WLAN_WAIT_TICKS" -lt "$BT_NAME_WAIT_TICKS" ] && BT_NAME_WAIT_TICKS="$CPRX_WLAN_WAIT_TICKS" ;;
        esac
    fi
fi
case "$BT_NAME_WAIT_TICKS" in ''|*[!0-9]*) BT_NAME_WAIT_TICKS=3 ;; esac
BT_NAME_PATH="${CPRX_ROOT}/run/mzd-init/bt-name"
cp_bt_alias=""
if [ -n "${MZD_BT_NAME:-}" ]; then
    cp_bt_alias=$(cprxd_sanitize_single_line "$MZD_BT_NAME")
fi
if [ -z "$cp_bt_alias" ] && [ ! -L "$BT_NAME_PATH" ] && [ -f "$BT_NAME_PATH" ] && [ -r "$BT_NAME_PATH" ]; then
    cp_bt_alias=$(cprxd_read_regular_single_line "$BT_NAME_PATH" 2>/dev/null || true)
fi
if [ -z "$cp_bt_alias" ] && [ "$_bt_wait_explicit" -eq 0 ] && [ ! -L "$BT_NAME_PATH" ]; then
    cp_bt_alias=$(cprxd_read_regular_single_line "${CPRX_ROOT}/etc/mzd/bt-name" 2>/dev/null || true)
    if [ -z "$cp_bt_alias" ]; then
        cp_bt_alias=$(_cprx_resolve_local_os_bt_alias "${CPRX_ROOT}/etc/mzd" 2>/dev/null || true)
    fi
fi
if [ -z "$cp_bt_alias" ]; then
    bt_n_i=0
    while [ "$bt_n_i" -lt "$BT_NAME_WAIT_TICKS" ]; do
        [ -L "$BT_NAME_PATH" ] && break
        [ -f "$BT_NAME_PATH" ] && [ -r "$BT_NAME_PATH" ] && break
        usleep 10000 2>/dev/null || sleep 0.01 2>/dev/null || sleep 1
        bt_n_i=$((bt_n_i + 1))
    done
    cp_bt_alias=$(resolve_cprx_bt_alias "${CPRX_ROOT}/run/mzd-init" "${CPRX_ROOT}/etc/mzd")
fi
[ -n "$cp_bt_alias" ] || cp_bt_alias="Mazda Connect"

if [ -z "$CPRX_ROOT" ]; then
    export CPRX_RUN_DIR=/run/cprxd
    export CPRX_CONTROL_SOCK=/run/cprxd/control.sock
    export CPRX_HID_SOCK=/run/cprxd/hid.sock
else
    export CPRX_RUN_DIR="$RUN_DIR"
    export CPRX_CONTROL_SOCK="$RUN_DIR/control.sock"
    export CPRX_HID_SOCK="$RUN_DIR/hid.sock"
fi
export CPRX_VPU_SOCK=/run/mzd/vpu-stream.sock
export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"
export CPRX_BT_CACHE="$STATE_DIR/bt-last.txt"
export CPRX_NAME="$cp_bt_alias"
export CPRX_BT_ALIAS="$cp_bt_alias"
[ -n "$cp_bssid" ] && export CPRX_BSSID="$cp_bssid"
[ -n "$cp_bt_mac" ] && export CPRX_BT_MAC="$cp_bt_mac"
export CPRX_CHANNEL="$cp_channel"
export CPRX_IFACE=wlan0
export CPRX_SSID="$cp_ssid"
export CPRX_PASS="$cp_psk"
export CPRX_PRIMARY_INPUT=knob
export CPRX_OEM_RETURN_TAKE_SCREEN=0

cprxd_log "CPRXD_LAUNCH: ssid=${cp_ssid} channel=${cp_channel} source=${cp_channel_src} bssid=${cp_bssid:-none} bt_mac=${cp_bt_mac:-none} alias=${cp_bt_alias}"

if [ -z "$CPRX_ROOT" ]; then
    exec "$INIT_DIR/supervise.sh" cprxd /tmp/cprxd.log 4194304 -- \
        "$CPRXD_BIN" \
        --run-dir /run/cprxd \
        --vpu-sock /run/mzd/vpu-stream.sock \
        --bt-coex-path=none \
        --name "$cp_bt_alias"
else
    exec "$INIT_DIR/supervise.sh" cprxd "$CPRXD_LOG" 4194304 -- \
        "$CPRXD_BIN" \
        --run-dir "$RUN_DIR" \
        --vpu-sock /run/mzd/vpu-stream.sock \
        --bt-coex-path=none \
        --name "$cp_bt_alias"
fi
