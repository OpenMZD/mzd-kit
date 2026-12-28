#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Post-warmed p4 promotion, cprxd zero-fork alias matrix, USB flush & quiet heavy_probe.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 21u (Wave 25C): Eliminate 744 ms `p4 remount,rw` Reveal Stall + Early `/tmp/mzd-wifi-ssid`
#                 + Zero-Fork / Zero-Sleep `cprxd.sh` Name Resolution
# ---------------------------------------------------------------------------
W25C_DIR="${TMP_ROOT}/w25c"
mkdir -p "${W25C_DIR}"

# 21u-1: `p4 remount,rw` stays strictly AFTER `wait_for_guest_first_frame` AND `ensure_full_runtime_lib`
#        (0 ms delay on `MZD_EARLY_RADIO=1`, 150 ms on `MZD_EARLY_RADIO=0`), AND `start_wifi_ap_stack`
#        resolves & atomically publishes `/tmp/mzd-wifi-ssid` BEFORE waiting for `/sys/class/net/wlan0`!
W25C_ENSURE_POST_LN=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^ensure_full_runtime_lib$/ { print NR; exit }' "${INIT_DIR}/init")
W25C_PROM0_LN=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_p4_rw_promotion 0$/ { print NR; exit }' "${INIT_DIR}/init")
W25C_PROM150_LN=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_p4_rw_promotion 150000$/ { print NR; exit }' "${INIT_DIR}/init")
W25C_WAP_SSID_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /mv -f \/tmp\/mzd-wifi-ssid\.tmp \/tmp\/mzd-wifi-ssid/{print NR; exit}' "${INIT_DIR}/lib-init-radio.sh")
W25C_WAP_WLAN_WAIT_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /\[ -d \/sys\/class\/net\/wlan0 \] && break/{print NR; exit}' "${INIT_DIR}/lib-init-radio.sh")
if [ -n "$W25C_ENSURE_POST_LN" ] && [ -n "$W25C_PROM0_LN" ] && [ -n "$W25C_PROM150_LN" ] \
    && [ "$W25C_PROM0_LN" -gt "$W25C_ENSURE_POST_LN" ] \
    && [ "$W25C_PROM150_LN" -gt "$W25C_PROM0_LN" ] \
    && [ -n "$W25C_WAP_SSID_LN" ] && [ -n "$W25C_WAP_WLAN_WAIT_LN" ] \
    && [ "$W25C_WAP_SSID_LN" -lt "$W25C_WAP_WLAN_WAIT_LN" ]; then
    pass "Wave 25C p4 post-warmed & early SSID publish (21u-1): launch_p4_rw_promotion 0/150000 strictly post-guest-warmed & post-ensure_full_runtime_lib, and start_wifi_ap_stack publishes /tmp/mzd-wifi-ssid before wlan0 wait"
else
    fail "Wave 25C p4 post-warmed & early SSID publish (21u-1): failed (ensure=${W25C_ENSURE_POST_LN:-?} p0=${W25C_PROM0_LN:-?} p150=${W25C_PROM150_LN:-?} ssid_ln=${W25C_WAP_SSID_LN:-?} wlan_ln=${W25C_WAP_WLAN_WAIT_LN:-?})"
fi

# 21u-2: Spy `tr`/`awk`/`usleep`/`sleep` behavioral proof on `cprxd.sh`:
#   (a) Real Greenlight-style `/etc/mzd/guest.toml` (with UTF-8 comment) and NO `/run/mzd-init/bt-name`
#       and NO `/tmp/mzd-wifi-ssid` -> 0 calls to `tr`, `awk`, `usleep`, `sleep` AND resolves
#       `CPRX_SSID=Mazda Greenlight` + `CPRX_NAME=Mazda Greenlight`!
#   (b) Pre-published `/tmp/mzd-wifi-ssid` + `/etc/mzd/bt-name` -> 0 calls to `tr`/`awk`/`usleep`/`sleep`
#       and honors separate Wi-Fi SSID vs BT alias!
#   (c) Completely absent local alias sources (no `guest.toml`/`os-name`/`bt-name`/`/run/mzd-init/bt-name`)
#       with unset `CPRX_BT_NAME_WAIT_TICKS` -> bounded to EXACTLY 3 `usleep` ticks (<= 30 ms, NOT 200 ms!)
#       and falls back to `"Mazda Connect"`!
W25C_SPY_BIN="${W25C_DIR}/spy-bin"
W25C_SPY_LOG="${W25C_DIR}/spy.log"
mkdir -p "$W25C_SPY_BIN"
for _tool in tr awk usleep sleep; do
    cat > "${W25C_SPY_BIN}/${_tool}" << EOF
#!/bin/sh
printf '%s %s\n' "${_tool}" "\$*" >> "${W25C_SPY_LOG}"
exit 0
EOF
    chmod +x "${W25C_SPY_BIN}/${_tool}"
done

W25C_CP="${W25C_DIR}/cp-fast"
W25C_CP_INIT="${W25C_DIR}/cp-fast-init"
mkdir -p "${W25C_CP}/usr/bin" "${W25C_CP}/tmp" "${W25C_CP}/etc/mzd" \
    "${W25C_CP}/run/mzd-init" "${W25C_CP}/sys/class/net/wlan0" \
    "${W25C_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W25C_CP}/var/lib/greenlight/carplay" "$W25C_CP_INIT"
cat > "${W25C_CP_INIT}/supervise.sh" << 'W25C_SUP'
#!/bin/sh
printf 'CPRX_SSID=%s\nCPRX_NAME=%s\nCPRX_BT_ALIAS=%s\n' "${CPRX_SSID:-}" "${CPRX_NAME:-}" "${CPRX_BT_ALIAS:-}" > "${CPRX_ROOT}/captured.env"
exit 0
W25C_SUP
chmod +x "${W25C_CP_INIT}/supervise.sh"
cp -f "${INIT_DIR}/lib-identity.sh" "${W25C_CP_INIT}/lib-identity.sh"
printf '#!/bin/sh\nexit 0\n' > "${W25C_CP}/usr/bin/cprxd"
chmod +x "${W25C_CP}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W25C_CP}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W25C_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W25C_CP}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W25C_CP}/var/lib/greenlight/carplay/bt-last.txt"
printf '11\n' > "${W25C_CP}/run/mzd-init/wifi-channel"
printf 'StableCarPsk12345678\n' > "${W25C_CP}/run/mzd-init/wifi-psk"
chmod 700 "${W25C_CP}/var/lib/greenlight/carplay"
cat > "${W25C_CP}/etc/mzd/guest.toml" << 'W25C_TOML'
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit Guest Application Manifest (v1) — Greenlight OS Infotainment Guest

[runtime]
name = "Wrong Section"

[guest]
id = "greenlight"
namespace = "ignored"
name = "Greenlight"
version = "2.0.0"
W25C_TOML

# (a) guest.toml present, NO /run/mzd-init/bt-name, NO /tmp/mzd-wifi-ssid -> 0 forks & 0 sleeps!
: > "$W25C_SPY_LOG"
W25C_A_RC=0
PATH="${W25C_SPY_BIN}:${PATH}" \
MZD_INIT_DIR="$W25C_CP_INIT" \
CPRX_ROOT="$W25C_CP" \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W25C_A_RC=$?
W25C_A_SPY=$(cat "$W25C_SPY_LOG" 2>/dev/null || true)
W25C_A_ENV=$(cat "${W25C_CP}/captured.env" 2>/dev/null || true)

# (b) /tmp/mzd-wifi-ssid + /etc/mzd/bt-name present -> 0 forks & 0 sleeps, separate SSID vs BT alias!
printf 'Mazda Greenlight\n' > "${W25C_CP}/tmp/mzd-wifi-ssid"
printf 'My Custom Mazda\n' > "${W25C_CP}/etc/mzd/bt-name"
rm -f "${W25C_CP}/captured.env"
: > "$W25C_SPY_LOG"
W25C_B_RC=0
PATH="${W25C_SPY_BIN}:${PATH}" \
MZD_INIT_DIR="$W25C_CP_INIT" \
CPRX_ROOT="$W25C_CP" \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W25C_B_RC=$?
W25C_B_SPY=$(cat "$W25C_SPY_LOG" 2>/dev/null || true)
W25C_B_ENV=$(cat "${W25C_CP}/captured.env" 2>/dev/null || true)

# (c) NO local alias sources -> waits AT MOST 3 ticks (<= 30 ms, NOT 20 ticks / 200 ms!) & falls back to Mazda Connect
rm -f "${W25C_CP}/etc/mzd/guest.toml" "${W25C_CP}/etc/mzd/bt-name" "${W25C_CP}/tmp/mzd-wifi-ssid" "${W25C_CP}/captured.env"
: > "$W25C_SPY_LOG"
W25C_C_RC=0
PATH="${W25C_SPY_BIN}:${PATH}" \
MZD_INIT_DIR="$W25C_CP_INIT" \
CPRX_ROOT="$W25C_CP" \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W25C_C_RC=$?
W25C_C_TICKS=$(grep -c '^usleep 10000$' "$W25C_SPY_LOG" 2>/dev/null || true)
W25C_C_NONUSLEEP=$(grep -cv '^usleep 10000$' "$W25C_SPY_LOG" 2>/dev/null || true)
[ -n "$W25C_C_TICKS" ] || W25C_C_TICKS=0
[ -n "$W25C_C_NONUSLEEP" ] || W25C_C_NONUSLEEP=0
W25C_C_ENV=$(cat "${W25C_CP}/captured.env" 2>/dev/null || true)

if [ "$W25C_A_RC" -eq 0 ] && [ -z "$W25C_A_SPY" ] \
    && printf '%s\n' "$W25C_A_ENV" | grep -Fxq 'CPRX_SSID=Mazda Greenlight' \
    && printf '%s\n' "$W25C_A_ENV" | grep -Fxq 'CPRX_NAME=Mazda Greenlight' \
    && printf '%s\n' "$W25C_A_ENV" | grep -Fxq 'CPRX_BT_ALIAS=Mazda Greenlight' \
    && [ "$W25C_B_RC" -eq 0 ] && [ -z "$W25C_B_SPY" ] \
    && printf '%s\n' "$W25C_B_ENV" | grep -Fxq 'CPRX_SSID=Mazda Greenlight' \
    && printf '%s\n' "$W25C_B_ENV" | grep -Fxq 'CPRX_NAME=My Custom Mazda' \
    && [ "$W25C_C_RC" -eq 0 ] && [ "$W25C_C_TICKS" -eq 3 ] && [ "$W25C_C_NONUSLEEP" -eq 0 ] \
    && printf '%s\n' "$W25C_C_ENV" | grep -Fxq 'CPRX_SSID=Mazda Connect' \
    && printf '%s\n' "$W25C_C_ENV" | grep -Fxq 'CPRX_NAME=Mazda Connect'; then
    pass "Wave 25C cprxd.sh zero-fork/zero-sleep fast path (21u-2): 0 tr/awk/usleep calls with guest.toml or bt-name/mzd-wifi-ssid, and <=30 ms (3-tick) bounded wait when all local alias sources are absent"
else
    fail "Wave 25C cprxd.sh zero-fork/zero-sleep fast path (21u-2): failed (a_rc=${W25C_A_RC} a_spy='${W25C_A_SPY}' a_env='${W25C_A_ENV}' b_rc=${W25C_B_RC} b_spy='${W25C_B_SPY}' c_rc=${W25C_C_RC} c_ticks=${W25C_C_TICKS} c_non=${W25C_C_NONUSLEEP} c_env='${W25C_C_ENV}')"
fi

# 21u-3: `cprxd.sh` pure-shell `guest.toml` / `os-name` / `_cprx_derive_mazda_name` edge-case & symlink matrix
W25C_MAT="${W25C_DIR}/matrix"
mkdir -p "${W25C_MAT}/sq" "${W25C_MAT}/crlf" "${W25C_MAT}/osname" "${W25C_MAT}/os-sym" "${W25C_MAT}/long" "${W25C_MAT}/run-sym"
printf "[guest]\nname = 'Hello CMU OS v1.4.2'\n" > "${W25C_MAT}/sq/guest.toml"
printf '[guest]\r\nname = "Greenlight 2.0.0"\r\n' > "${W25C_MAT}/crlf/guest.toml"
printf 'Greenlight OS\n' > "${W25C_MAT}/osname/os-name"
printf '[guest]\nname = "Ignored Toml"\n' > "${W25C_MAT}/osname/guest.toml"
printf 'Evil OS\n' > "${W25C_MAT}/evil-os"
ln -s "${W25C_MAT}/evil-os" "${W25C_MAT}/os-sym/os-name"
printf '[guest]\nname = "Fallback OS 1.2"\n' > "${W25C_MAT}/os-sym/guest.toml"
printf '[guest]\nname = "Supercalifragilisticexpialidocious Dashboard"\n' > "${W25C_MAT}/long/guest.toml"
ln -s "${W25C_MAT}/evil-os" "${W25C_MAT}/run-sym/bt-name"

W25C_SQ=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/sq'")
W25C_CRLF=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/crlf'")
W25C_OSN=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/osname'")
W25C_OSSYM=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/os-sym'")
W25C_LONG_BT=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/empty-run' '${W25C_MAT}/long'")
W25C_LONG_SSID=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W25C_MAT}/no-tmp' '${W25C_MAT}/long'")
W25C_RUNSYM=$(MZD_BT_NAME="" MZD_INSTALLED_OS_NAME="" CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; resolve_cprx_bt_alias '${W25C_MAT}/run-sym' '${W25C_MAT}/crlf'")

if [ "$W25C_SQ" = "Mazda Hello CMU" ] \
    && [ "$W25C_CRLF" = "Mazda Greenlight" ] \
    && [ "$W25C_OSN" = "Mazda Greenlight" ] \
    && [ "$W25C_OSSYM" = "Mazda Fallback" ] \
    && [ "$W25C_LONG_BT" = "Mazda Supercalifragilisticexpialidocious Dashboard" ] \
    && [ "$W25C_LONG_SSID" = "Mazda Supercalifragilisticexpial" ] \
    && [ "$W25C_RUNSYM" = "Mazda Greenlight" ]; then
    pass "Wave 25C cprxd.sh alias & guest.toml parity matrix (21u-3): single-quote, CRLF, os-name precedence, symlink rejection, and 64B BT vs 32B SSID cap verified"
else
    fail "Wave 25C cprxd.sh alias & guest.toml parity matrix (21u-3): failed (sq='${W25C_SQ}' crlf='${W25C_CRLF}' osn='${W25C_OSN}' ossym='${W25C_OSSYM}' long_bt='${W25C_LONG_BT}' long_ssid='${W25C_LONG_SSID}' runsym='${W25C_RUNSYM}')"
fi

# ---------------------------------------------------------------------------
# 21v (Wave 26): High-Res 1 Hz Wi-Fi Spike Telemetry, `wlcore/fw_stats`,
#                Post-90 s Radio Snapshot & Zero-Interference `drive-diag.sh`
# ---------------------------------------------------------------------------
W26_DIR="${TMP_ROOT}/w26"
mkdir -p "${W26_DIR}/bin"

# 21v-1: Targeted USB flush — ZERO global `sync` on normal periodic `remount,ro` success;
#        global `sync` strictly fires as fallback on `FAST_SHUTDOWN=1` OR `remount,ro` failure;
#        `flush_snapshot()` propagates `FAST_SHUTDOWN` into `--locked-flush`!
awk '
    /^is_mountpoint_active\(\)/ { p = 1 }
    p { print }
    p && /^    if \[ "\$LOCK_HELD" -eq 1 \]; then/ { print "        :"; print "    fi"; print "}"; exit }
' "${INIT_DIR}/lib-diag-mount.sh" > "${W26_DIR}/mount-fns.sh"

cat > "${W26_DIR}/bin/mount" << 'W26_MNT_EOF'
#!/bin/sh
printf 'MOUNT %s\n' "$*" >> "$W26_MNT_LOG"
case "${W26_FAIL_PATTERN:-}" in
    '') exit 0 ;;
    *)
        case "$*" in
            *$W26_FAIL_PATTERN*) exit 32 ;;
        esac
        exit 0
        ;;
esac
W26_MNT_EOF
cat > "${W26_DIR}/bin/umount" << 'W26_UMNT_EOF'
#!/bin/sh
printf 'UMOUNT %s\n' "$*" >> "$W26_MNT_LOG"
exit 0
W26_UMNT_EOF
cat > "${W26_DIR}/bin/sync" << 'W26_SYNC_EOF'
#!/bin/sh
printf 'SYNC\n' >> "$W26_MNT_LOG"
exit 0
W26_SYNC_EOF
cat > "${W26_DIR}/bin/usleep" << 'W26_USL_EOF'
#!/bin/sh
exit 0
W26_USL_EOF
chmod +x "${W26_DIR}/bin/mount" "${W26_DIR}/bin/umount" "${W26_DIR}/bin/sync" "${W26_DIR}/bin/usleep"

# (a) Normal periodic flush (`FAST_SHUTDOWN=0`, `remount,ro` OK) -> 0 global `sync` calls!
W26_LOG_NORM="${W26_DIR}/mnt-norm.log"
: > "$W26_LOG_NORM"
PATH="${W26_DIR}/bin:${PATH}" W26_MNT_LOG="$W26_LOG_NORM" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w26-mnt"
    MOUNTED_BY_US=1
    MOUNTED_RW=1
    LOCK_HELD=0
    FAST_SHUTDOWN=0
    . "'"${W26_DIR}/mount-fns.sh"'"
    cleanup_mount
' 2>/dev/null
W26_SYNC_NORM=$(grep -c '^SYNC$' "$W26_LOG_NORM" 2>/dev/null || true)
[ -n "$W26_SYNC_NORM" ] || W26_SYNC_NORM=0

# (b) Explicit shutdown flush (`FAST_SHUTDOWN=1`, `remount,ro` OK) -> 1 global `sync` fallback!
W26_LOG_SHUT="${W26_DIR}/mnt-shut.log"
: > "$W26_LOG_SHUT"
PATH="${W26_DIR}/bin:${PATH}" W26_MNT_LOG="$W26_LOG_SHUT" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w26-mnt"
    MOUNTED_BY_US=1
    MOUNTED_RW=1
    LOCK_HELD=0
    FAST_SHUTDOWN=1
    . "'"${W26_DIR}/mount-fns.sh"'"
    cleanup_mount
' 2>/dev/null
W26_SYNC_SHUT=$(grep -c '^SYNC$' "$W26_LOG_SHUT" 2>/dev/null || true)
[ -n "$W26_SYNC_SHUT" ] || W26_SYNC_SHUT=0

# (c) `remount,ro` failure fallback (`FAST_SHUTDOWN=0`) -> DRIVE_DIAG_WARN + 1 global `sync`!
W26_LOG_FAIL="${W26_DIR}/mnt-fail.log"
: > "$W26_LOG_FAIL"
W26_FAIL_ERR=$(PATH="${W26_DIR}/bin:${PATH}" W26_MNT_LOG="$W26_LOG_FAIL" W26_FAIL_PATTERN="remount,ro" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w26-mnt"
    MOUNTED_BY_US=1
    MOUNTED_RW=1
    LOCK_HELD=0
    FAST_SHUTDOWN=0
    . "'"${W26_DIR}/mount-fns.sh"'"
    cleanup_mount
' 2>&1)
W26_SYNC_FAIL=$(grep -c '^SYNC$' "$W26_LOG_FAIL" 2>/dev/null || true)
[ -n "$W26_SYNC_FAIL" ] || W26_SYNC_FAIL=0

if [ "$W26_SYNC_NORM" -eq 0 ] \
    && grep -Fq 'MOUNT -o remount,ro,' "$W26_LOG_NORM" \
    && grep -Fq 'UMOUNT /tmp/w26-mnt' "$W26_LOG_NORM" \
    && [ "$W26_SYNC_SHUT" -eq 1 ] \
    && [ "$W26_SYNC_FAIL" -eq 1 ] \
    && printf '%s\n' "$W26_FAIL_ERR" | grep -Fq 'DRIVE_DIAG_WARN: remount,ro failed' \
    && grep -Fq 'FAST_SHUTDOWN="${FAST_SHUTDOWN:-0}"' "${DIAG_ALL[@]}"; then
    pass "Wave 26 targeted USB flush (21v-1): 0 global sync on normal periodic remount,ro, and global sync preserved on FAST_SHUTDOWN=1 and remount,ro failure"
else
    fail "Wave 26 targeted USB flush (21v-1): failed (norm=${W26_SYNC_NORM} shut=${W26_SYNC_SHUT} fail=${W26_SYNC_FAIL} err='${W26_FAIL_ERR}')"
fi

# 21v-2: `is_carplay_session_live()` suppresses `bluetoothctl` during live CarPlay while
#        preserving BlueZ dir listing, `iw survey`, `wlcore/fw_stats`, AND re-enabling
#        `bluetoothctl` after `SESSION_ENDED` / `DAEMON_START`; plus deduplicating
#        `cprxd_audio_event` vs deferred `startup` heavy probes!
W26_BT="${W26_DIR}/bt-live"
mkdir -p "${W26_BT}/usb" "${W26_BT}/logs" "${W26_BT}/run" "${W26_BT}/stage" \
    "${W26_BT}/bluez/02:00:5E:00:53:01/02:00:5E:00:53:15" \
    "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats"
: > "${W26_BT}/usb/MZD_DRIVE_DIAG"
printf '0\n' > "${W26_BT}/rev"
printf '0\n' > "${W26_BT}/gpio43"
printf '20.00 40.00\n' > "${W26_BT}/proc-uptime"
printf '0\n' > "${W26_BT}/wlcore/phy0/wlcore/sleep_auth"
printf '12\n' > "${W26_BT}/wlcore/phy0/wlcore/retry_count"
printf '1\n' > "${W26_BT}/wlcore/phy0/wlcore/excessive_retries"
printf 'ap_fw_ps_map = 0x0\nsg_enabled = 0\ntx_blocks_available = 38\ntx_queue_count[0] = 1\ntx_queue_count[1] = 2\ntx_queue_count[2] = 3\ntx_queue_count[3] = 4\n' > "${W26_BT}/wlcore/phy0/wlcore/driver_state"
printf '0\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/tx_internal_desc_overflow"
printf '42\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/rx_fcs_err"
printf '7\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/pwr_ps_enter"
printf '0\n' > "${W26_BT}/wlcore/phy0/wlcore/wl12xx/fw_stats/event_tx_stuck"
printf 'fw_single_file_counter = 99\n' > "${W26_BT}/wlcore/phy0/wlcore/fw_stats"

W26_BTCTL_CNT="${W26_BT}/btctl.cnt"
cat > "${W26_BT}/mock-btctl.sh" << EOF
#!/bin/sh
echo x >> "${W26_BTCTL_CNT}"
echo "Controller 02:00:5E:00:53:01 Mazda Greenlight"
echo "Device 02:00:5E:00:53:15 iPhone"
EOF
cat > "${W26_BT}/mock-iw.sh" << 'EOF'
#!/bin/sh
if [ "$3" = "info" ]; then
    echo "Interface wlan0"
    echo "	channel 11 (2462 MHz), width: 20 MHz"
    echo "	txpower 25.00 dBm"
elif [ "$3" = "station" ]; then
    echo "Station 02:00:5e:00:53:15 (on wlan0)"
    echo "	inactive time:	12 ms"
    echo "	rx packets:	1000"
    echo "	tx packets:	2000"
    echo "	tx retries:	5"
    echo "	tx failed:	0"
    echo "	rx drop misc:	0"
    echo "	signal avg:	-44 dBm"
    echo "	rx bitrate:	65.0 MBit/s MCS 7"
    echo "	tx bitrate:	52.0 MBit/s MCS 5"
elif [ "$3" = "survey" ]; then
    echo "Survey data from wlan0"
    echo "	frequency:			2462 MHz [in use]"
    echo "	noise:				-96 dBm"
fi
EOF
W26_CODEC_CNT="${W26_BT}/codec.cnt"
cat > "${W26_BT}/mock-codec.sh" << EOF
#!/bin/sh
echo x >> "${W26_CODEC_CNT}"
echo "00: 00 00 00 10"
EOF
chmod +x "${W26_BT}/mock-btctl.sh" "${W26_BT}/mock-iw.sh" "${W26_BT}/mock-codec.sh"

_w26_run_once() {
    MZD_CMUBOOT_LOCK_DIR="${W26_BT}/lock" \
    MZD_USB_FAT32_LOCK="${W26_BT}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W26_BT}/stage" \
    MZD_DIAG_RUN_DIR="${W26_BT}/run" \
    MZD_DIAG_LOG_SRC_DIR="${W26_BT}/logs" \
    MZD_DIAG_ADV_LOG="${W26_BT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W26_BT}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W26_BT}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W26_BT}/telem.jsonl" \
    MZD_DIAG_WIFI_1HZ_LOG="${W26_BT}/wifi-1hz.jsonl" \
    MZD_DIAG_WLCORE_POST90="${W26_BT}/post90.txt" \
    MZD_DIAG_REVERSE_FILE="${W26_BT}/rev" \
    MZD_DIAG_GPIO43_FILE="${W26_BT}/gpio43" \
    MZD_DIAG_SHM_CAM="${W26_BT}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W26_BT}/proc-uptime" \
    MZD_DIAG_BTCTL_CMD="${W26_BT}/mock-btctl.sh" \
    MZD_DIAG_BLUEZ_DIR="${W26_BT}/bluez" \
    MZD_DIAG_IW_CMD="${W26_BT}/mock-iw.sh" \
    MZD_DIAG_WLCORE_ROOT="${W26_BT}/wlcore" \
    MZD_DIAG_CODEC_I2CDUMP_CMD="${W26_BT}/mock-codec.sh" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W26_BT}/usb" --once >/dev/null 2>&1
}

# (a) Live CarPlay session active -> bluetoothctl skipped (0 calls!), wlcore/fw_stats & iw survey captured!
printf '[ 5.0s LIFE cprxd] DAEMON_START\n[ 6.5s LIFE cprxd] SESSION_CONNECTED: wireless=true\n' > "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT" "$W26_CODEC_CNT"
_w26_run_once
W26_LIVE_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_LIVE_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_LIVE_HW=$(cat "${W26_BT}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null || true)

# (b) Real cprxd `SESSION_DISCONNECTED` -> bluetoothctl runs cleanly again!
printf '[ 90.0s LIFE cprxd] SESSION_DISCONNECTED: reason=bye\n' >> "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT"
_w26_run_once
W26_ENDED_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_ENDED_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_ENDED_HW=$(cat "${W26_BT}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null || true)

# (c) `DAEMON_SHUTDOWN` AND crash restart (`DAEMON_START`) -> NOT live -> bluetoothctl runs!
printf '[ 95.0s LIFE cprxd] SESSION_CONNECTED\n[ 96.0s LIFE cprxd] DAEMON_SHUTDOWN: reason=signal\n' >> "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT"
_w26_run_once
W26_SHUT_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_SHUT_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')

printf '[ 97.0s LIFE cprxd] SESSION_CONNECTED\n[ 98.0s LIFE cprxd] DAEMON_START\n' >> "${W26_BT}/logs/cprxd.log"
rm -f "$W26_BTCTL_CNT"
_w26_run_once
W26_RESTART_BT_CALLS=0
[ -f "$W26_BTCTL_CNT" ] && W26_RESTART_BT_CALLS=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')

# (d) Deduplication: audio event fires at uptime=10s (<15s) -> advancing to uptime=16s MUST NOT run startup heavy probe again!
W26_DEDUP="${W26_DIR}/dedup"
mkdir -p "${W26_DEDUP}/usb" "${W26_DEDUP}/logs" "${W26_DEDUP}/run" "${W26_DEDUP}/stage"
: > "${W26_DEDUP}/usb/MZD_DRIVE_DIAG"
printf '0\n' > "${W26_DEDUP}/rev"
printf '0\n' > "${W26_DEDUP}/gpio43"
printf '6.00 12.00\n' > "${W26_DEDUP}/proc-uptime"
printf '[ 5.0s LIFE cprxd] DAEMON_START\n[ 6.0s LIFE cprxd] SESSION_CONNECTED\n' > "${W26_DEDUP}/logs/cprxd.log"
rm -f "$W26_CODEC_CNT" "$W26_BTCTL_CNT"
MZD_CMUBOOT_LOCK_DIR="${W26_DEDUP}/lock" \
MZD_USB_FAT32_LOCK="${W26_DEDUP}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W26_DEDUP}/stage" \
MZD_DIAG_RUN_DIR="${W26_DEDUP}/run" \
MZD_DIAG_LOG_SRC_DIR="${W26_DEDUP}/logs" \
MZD_DIAG_ADV_LOG="${W26_DEDUP}/adv.log" \
MZD_DIAG_HEAVY_CAM="${W26_DEDUP}/hcam.txt" \
MZD_DIAG_HEAVY_HW="${W26_DEDUP}/hhw.txt" \
MZD_DIAG_TELEM_LOG="${W26_DEDUP}/telem.jsonl" \
MZD_DIAG_WIFI_1HZ_LOG="${W26_DEDUP}/wifi-1hz.jsonl" \
MZD_DIAG_WLCORE_POST90="${W26_DEDUP}/post90.txt" \
MZD_DIAG_REVERSE_FILE="${W26_DEDUP}/rev" \
MZD_DIAG_GPIO43_FILE="${W26_DEDUP}/gpio43" \
MZD_DIAG_SHM_CAM="${W26_DEDUP}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W26_DEDUP}/proc-uptime" \
MZD_DIAG_BTCTL_CMD="${W26_BT}/mock-btctl.sh" \
MZD_DIAG_IW_CMD="${W26_BT}/mock-iw.sh" \
MZD_DIAG_WLCORE_ROOT="${W26_BT}/wlcore" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${W26_BT}/mock-codec.sh" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=15 \
MZD_DIAG_WLCORE_POST_UPTIME_S=90 \
MZD_DIAG_POLL_US=30000 \
MZD_DIAG_CPRXD_CHECK_TICKS=1 \
MZD_DIAG_FLUSH_TICKS=100 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W26_DEDUP}/usb" >/dev/null 2>&1 &
W26_DD_PID=$!
w26_w=0
while [ "$w26_w" -lt 60 ] && [ ! -f "${W26_DEDUP}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" ]; do
    usleep 30000 2>/dev/null || sleep 0.03 2>/dev/null || sleep 1
    w26_w=$((w26_w + 1))
done
printf '10.50 21.00\n' > "${W26_DEDUP}/proc-uptime"
printf '[10.5s LIFE cprxd] CARPLAY_OPEN_AUDIO\n' >> "${W26_DEDUP}/logs/cprxd.log"
w26_w=0
while [ "$w26_w" -lt 60 ] && ! grep -Fq 'heavy_probe reason=cprxd_audio_event' "${W26_DEDUP}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null; do
    usleep 30000 2>/dev/null || sleep 0.03 2>/dev/null || sleep 1
    w26_w=$((w26_w + 1))
done
printf '16.50 33.00\n' > "${W26_DEDUP}/proc-uptime"
usleep 200000 2>/dev/null || sleep 0.2 2>/dev/null || true
W26_DD_CODEC_BEFORE_P90=0
[ -f "$W26_CODEC_CNT" ] && W26_DD_CODEC_BEFORE_P90=$(wc -l < "$W26_CODEC_CNT" | tr -d ' \t\r\n')
W26_DD_BT_BEFORE_P90=0
[ -f "$W26_BTCTL_CNT" ] && W26_DD_BT_BEFORE_P90=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_P90_EARLY_EXISTS=0
[ -f "${W26_DEDUP}/usb/mzd-drive-logs/latest/wlcore-post90.txt" ] && W26_P90_EARLY_EXISTS=1

# 21v-3 (same daemon!): Advance uptime to 91.50 s -> calm 1-shot `wlcore-post90.txt` lands on USB
# with ZERO additional bluetoothctl or codec i2cdump calls!
printf '91.50 183.00\n' > "${W26_DEDUP}/proc-uptime"
w26_w=0
while [ "$w26_w" -lt 60 ] && [ ! -f "${W26_DEDUP}/usb/mzd-drive-logs/latest/wlcore-post90.txt" ]; do
    usleep 30000 2>/dev/null || sleep 0.03 2>/dev/null || sleep 1
    w26_w=$((w26_w + 1))
done
printf '95.00 190.00\n' > "${W26_DEDUP}/proc-uptime"
usleep 150000 2>/dev/null || sleep 0.15 2>/dev/null || true
kill -TERM "$W26_DD_PID" 2>/dev/null || true
wait "$W26_DD_PID" 2>/dev/null || true

W26_DD_CODEC_AFTER_P90=0
[ -f "$W26_CODEC_CNT" ] && W26_DD_CODEC_AFTER_P90=$(wc -l < "$W26_CODEC_CNT" | tr -d ' \t\r\n')
W26_DD_BT_AFTER_P90=0
[ -f "$W26_BTCTL_CNT" ] && W26_DD_BT_AFTER_P90=$(wc -l < "$W26_BTCTL_CNT" | tr -d ' \t\r\n')
W26_P90_TXT=$(cat "${W26_DEDUP}/usb/mzd-drive-logs/latest/wlcore-post90.txt" 2>/dev/null || true)

if [ "$W26_LIVE_BT_CALLS" -eq 0 ] \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq '(bluetoothctl skipped: live CarPlay session active' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq '02:00:5E:00:53:15' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq '=== iw dev wlan0 survey dump ===' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'noise:' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'fw_single_file_counter = 99' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'rx_fcs_err = 42' \
    && printf '%s\n' "$W26_LIVE_HW" | grep -Fq 'pwr_ps_enter = 7' \
    && [ "$W26_ENDED_BT_CALLS" -ge 1 ] \
    && printf '%s\n' "$W26_ENDED_HW" | grep -Fq '=== bluetoothctl devices Paired ===' \
    && [ "$W26_SHUT_BT_CALLS" -ge 1 ] \
    && [ "$W26_RESTART_BT_CALLS" -ge 1 ] \
    && [ "$W26_DD_CODEC_BEFORE_P90" -eq 1 ] \
    && [ "$W26_DD_BT_BEFORE_P90" -eq 0 ] \
    && ! grep -Fq 'heavy_probe reason=startup' "${W26_DEDUP}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null; then
    pass "Wave 26 quiet heavy_probe & dedup (21v-2): skips bluetoothctl during live CarPlay (0 calls), re-enables after SESSION_DISCONNECTED/DAEMON_SHUTDOWN/DAEMON_START, captures iw survey + wl12xx/fw_stats, and deduplicates startup vs audio heavy probes"
else
    fail "Wave 26 quiet heavy_probe & dedup (21v-2): failed (live_bt=${W26_LIVE_BT_CALLS} end_bt=${W26_ENDED_BT_CALLS} shut_bt=${W26_SHUT_BT_CALLS} rst_bt=${W26_RESTART_BT_CALLS} dd_codec=${W26_DD_CODEC_BEFORE_P90} dd_bt=${W26_DD_BT_BEFORE_P90})"
fi

if [ "$W26_P90_EARLY_EXISTS" -eq 0 ] \
    && [ "$W26_DD_CODEC_AFTER_P90" -eq "$W26_DD_CODEC_BEFORE_P90" ] \
    && [ "$W26_DD_BT_AFTER_P90" -eq 0 ] \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq '=== wlcore_post90 uptime=91.50s ===' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq '=== iw dev wlan0 station dump ===' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq '=== iw dev wlan0 survey dump ===' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq 'tx_internal_desc_overflow = 0' \
    && printf '%s\n' "$W26_P90_TXT" | grep -Fq 'rx_fcs_err = 42' \
    && ! printf '%s\n' "$W26_P90_TXT" | grep -Fq 'bluetoothctl' \
    && ! printf '%s\n' "$W26_P90_TXT" | grep -Fq 'amixer'; then
    pass "Wave 26 post-90s calm WL1273 snapshot (21v-3): 1-shot wlcore-post90.txt fires strictly >=90s with iw station+survey+driver_state+wl12xx/fw_stats and 0 bluetoothctl/i2cdump/amixer calls"
else
    fail "Wave 26 post-90s calm WL1273 snapshot (21v-3): failed (early=${W26_P90_EARLY_EXISTS} codec=${W26_DD_CODEC_BEFORE_P90}->${W26_DD_CODEC_AFTER_P90} bt=${W26_DD_BT_AFTER_P90})"
fi

