#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Pre-reveal VPU/camera ordering, deferred startup probes & road-trip rolling logs.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21m-1 (Wave 14A/25): Pre-reveal `launch_vpu` + T=0 `launch_camera` + `-450 ms` `early_radio_spawned` ordering,
#        `hostapd.conf` `ap_max_inactivity=120` + `disassoc_low_ack=0` + `max_num_sta=7`,
#        and BlueZ `main.conf` `Class = 0x200408` + `FastConnectable = true`!
W14_LO_LN=$(grep -n '^ip link set lo up' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W14_REORDER_LN=$(grep -n '^write_sysctl /sys/module/coda_vpu/parameters/disable_reorder 1' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25_CAM_LN=$(grep -n '^launch_camera 10 &$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W14_EARLY_RAD_LN=$(grep -n 'boot_stage "early_radio_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W14_DBGFS_EARLY_LN=$(awk -v s="${W14_LO_LN:-0}" -v e="${W14_EARLY_RAD_LN:-0}" 'NR > s && NR < e && /mount -t debugfs/ { print NR; exit }' "${INIT_DIR}/init")
if [ -n "$W14_LO_LN" ] && [ -n "$W14_REORDER_LN" ] && [ -n "$INIT_VPU_LN" ] && [ -n "$W25_CAM_LN" ] \
    && [ -n "$W14_DBGFS_EARLY_LN" ] && [ -n "$W14_EARLY_RAD_LN" ] \
    && [ "$W14_LO_LN" -gt "$W12_MZDD_LN" ] \
    && [ "$W14_REORDER_LN" -lt "$INIT_VPU_LN" ] \
    && [ "$INIT_VPU_LN" -lt "$W25_CAM_LN" ] \
    && [ "$W25_CAM_LN" -lt "$W14_EARLY_RAD_LN" ] \
    && [ "$W14_EARLY_RAD_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W12_MESA_LN" -lt "$W12_GUEST_LN" ] \
    && ! grep -Fq 'launch_alsa_and_camera' "${INIT_ALL[@]}" \
    && grep -Fq 'max_num_sta=7' "${INIT_ALL[@]}" \
    && grep -Fq 'ap_max_inactivity=120' "${INIT_ALL[@]}" \
    && grep -Fq 'disassoc_low_ack=0' "${INIT_ALL[@]}" \
    && ! grep -Fq 'disassoc_low_ack=1' "${INIT_ALL[@]}" \
    && grep -Fq 'ctrl_interface=/var/run/hostapd' "${INIT_ALL[@]}" \
    && grep -Fq 'Class = 0x200408' "${BUILD_ALL[@]}" \
    && grep -Fq 'FastConnectable = true' "${BUILD_ALL[@]}"; then
    pass "Wave 14A/25 boot & radio ordering (21m-1): disable_reorder -> pre-reveal launch_vpu -> T=0 launch_camera -> early_radio_spawned before stage_mesa, hostapd ap_max_inactivity=120 + disassoc_low_ack=0, and BlueZ Class=0x200408 verified"
else
    fail "Wave 14A/25 boot & radio ordering (21m-1): failed (mzdd=${W12_MZDD_LN} lo=${W14_LO_LN} reorder=${W14_REORDER_LN} vpu=${INIT_VPU_LN} cam=${W25_CAM_LN} dbgfs=${W14_DBGFS_EARLY_LN} er=${W14_EARLY_RAD_LN} mesa=${W12_MESA_LN} guest=${W12_GUEST_LN})"
fi

# 21m-2 (Wave 14A): `cprxd.sh` bounded <= 200 ms poll for `/run/mzd-init/bt-name` catches
#        delayed `mzdd` export cleanly and still rejects symlinked `bt-name` without waiting!
W14_DIR="${TMP_ROOT}/w14a"
W14_CP="${W14_DIR}/cprxd-poll"
W14_CP_INIT="${W14_DIR}/cprxd-poll-init"
mkdir -p "${W14_CP}/usr/bin" "${W14_CP}/tmp" "${W14_CP}/etc/mzd" \
    "${W14_CP}/run/mzd-init" "${W14_CP}/sys/class/net/wlan0" \
    "${W14_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05" \
    "${W14_CP}/var/lib/greenlight/carplay" "$W14_CP_INIT"
cat > "${W14_CP_INIT}/supervise.sh" << 'W14_SUP'
#!/bin/sh
printf 'CPRX_NAME=%s\n' "${CPRX_NAME:-}" > "${CPRX_ROOT}/captured.env"
exit 0
W14_SUP
chmod +x "${W14_CP_INIT}/supervise.sh"
cp -f "${INIT_DIR}/lib-identity.sh" "${W14_CP_INIT}/lib-identity.sh"
printf '#!/bin/sh\nexit 0\n' > "${W14_CP}/usr/bin/cprxd"
chmod +x "${W14_CP}/usr/bin/cprxd"
printf '0c:d9:c1:8d:89:38\n' > "${W14_CP}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233445566778899AABBCCDDEEFF\n' > "${W14_CP}/var/lib/bluetooth/0E:D9:C1:8D:89:37/E4:53:41:B8:C2:05/info"
printf 'HOMEKIT_PAIRED_BLOB_151B' > "${W14_CP}/var/lib/greenlight/carplay/homekit.bin"
printf 'E4:53:41:B8:C2:05\n' > "${W14_CP}/var/lib/greenlight/carplay/bt-last.txt"
printf '11\n' > "${W14_CP}/run/mzd-init/wifi-channel"
printf 'StableCarPsk12345678\n' > "${W14_CP}/run/mzd-init/wifi-psk"
chmod 700 "${W14_CP}/var/lib/greenlight/carplay"
# Simulate `mzdd` writing `/run/mzd-init/bt-name` ~60 ms after `cprxd.sh` starts!
(
    usleep 60000 2>/dev/null || sleep 0.06 2>/dev/null || true
    printf 'Mazda Greenlight\n' > "${W14_CP}/run/mzd-init/bt-name.tmp"
    mv -f "${W14_CP}/run/mzd-init/bt-name.tmp" "${W14_CP}/run/mzd-init/bt-name"
) &
W14_DELAY_PID=$!
W14_CP_RC=0
MZD_INIT_DIR="$W14_CP_INIT" \
CPRX_ROOT="$W14_CP" \
CPRX_WLAN_WAIT_TICKS=1 \
CPRX_BT_NAME_WAIT_TICKS=40 \
MZD_BT_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W14_CP_RC=$?
wait "$W14_DELAY_PID" 2>/dev/null || true
W14_CP_NAME=$(awk -F= '$1 == "CPRX_NAME" { print $2; exit }' "${W14_CP}/captured.env" 2>/dev/null || true)

# Symlinked `/run/mzd-init/bt-name` MUST break poll immediately and fall back to `"Mazda Connect"`!
rm -f "${W14_CP}/run/mzd-init/bt-name" "${W14_CP}/captured.env"
printf 'Evil Alias\n' > "${W14_DIR}/evil-bt-name"
ln -s "${W14_DIR}/evil-bt-name" "${W14_CP}/run/mzd-init/bt-name"
W14_CP_SYM_RC=0
MZD_INIT_DIR="$W14_CP_INIT" \
CPRX_ROOT="$W14_CP" \
CPRX_WLAN_WAIT_TICKS=1 \
CPRX_BT_NAME_WAIT_TICKS=20 \
MZD_BT_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || W14_CP_SYM_RC=$?
W14_CP_SYM_NAME=$(awk -F= '$1 == "CPRX_NAME" { print $2; exit }' "${W14_CP}/captured.env" 2>/dev/null || true)

if [ "$W14_CP_RC" -eq 0 ] && [ "$W14_CP_NAME" = "Mazda Greenlight" ] \
    && [ "$W14_CP_SYM_RC" -eq 0 ] && [ "$W14_CP_SYM_NAME" = "Mazda Connect" ]; then
    pass "Wave 14A cprxd.sh bt-name poll (21m-2): catches delayed mzdd /run/mzd-init/bt-name within bounded poll and rejects symlinks immediately"
else
    fail "Wave 14A cprxd.sh bt-name poll (21m-2): failed (rc=${W14_CP_RC} name='${W14_CP_NAME}' sym_rc=${W14_CP_SYM_RC} sym_name='${W14_CP_SYM_NAME}')"
fi

# 21m-3 (Wave 14A): `drive-diag.sh` defers `heavy_probe reason=startup` until `uptime >= 15 s`
#        (preventing `t=5.83 s` boot/CarPlay contention!), then fires ONCE when uptime reaches >= 15 s,
#        while `--once` mode still executes immediately!
W14_DIAG="${W14_DIR}/diag-defer"
mkdir -p "${W14_DIAG}/usb" "${W14_DIAG}/usb-once" "${W14_DIAG}/logs" "${W14_DIAG}/run" "${W14_DIAG}/stage" "${W14_DIAG}/stage-once"
: > "${W14_DIAG}/usb/MZD_DRIVE_DIAG"
: > "${W14_DIAG}/usb-once/MZD_DRIVE_DIAG"
printf '5.83 12.00\n' > "${W14_DIAG}/proc-uptime"
printf '0\n' > "${W14_DIAG}/gpio43"
printf '0\n' > "${W14_DIAG}/rev"

# (a) `--once` at uptime=5.83s still runs heavy_probe reason=startup immediately.
MZD_CMUBOOT_LOCK_DIR="${W14_DIAG}/lock-once" \
MZD_USB_FAT32_LOCK="${W14_DIAG}/usb-once.lock" \
MZD_DIAG_STAGE_DIR="${W14_DIAG}/stage-once" \
MZD_DIAG_RUN_DIR="${W14_DIAG}/run-once" \
MZD_DIAG_LOG_SRC_DIR="${W14_DIAG}/logs" \
MZD_DIAG_ADV_LOG="${W14_DIAG}/adv-once.log" \
MZD_DIAG_HEAVY_CAM="${W14_DIAG}/hcam-once.txt" \
MZD_DIAG_HEAVY_HW="${W14_DIAG}/hhw-once.txt" \
MZD_DIAG_TELEM_LOG="${W14_DIAG}/telem-once.jsonl" \
MZD_DIAG_REVERSE_FILE="${W14_DIAG}/rev" \
MZD_DIAG_GPIO43_FILE="${W14_DIAG}/gpio43" \
MZD_DIAG_SHM_CAM="${W14_DIAG}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W14_DIAG}/proc-uptime" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=15 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W14_DIAG}/usb-once" --once >/dev/null 2>&1
W14_ONCE_HAS_HEAVY=0
grep -Fq 'heavy_probe reason=startup' "${W14_DIAG}/usb-once/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W14_ONCE_HAS_HEAVY=1

# (b) Long-running daemon at uptime=5.83s MUST defer heavy_probe reason=startup until uptime >= 15s!
MZD_CMUBOOT_LOCK_DIR="${W14_DIAG}/lock" \
MZD_USB_FAT32_LOCK="${W14_DIAG}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W14_DIAG}/stage" \
MZD_DIAG_RUN_DIR="${W14_DIAG}/run" \
MZD_DIAG_LOG_SRC_DIR="${W14_DIAG}/logs" \
MZD_DIAG_ADV_LOG="${W14_DIAG}/adv.log" \
MZD_DIAG_HEAVY_CAM="${W14_DIAG}/hcam.txt" \
MZD_DIAG_HEAVY_HW="${W14_DIAG}/hhw.txt" \
MZD_DIAG_TELEM_LOG="${W14_DIAG}/telem.jsonl" \
MZD_DIAG_REVERSE_FILE="${W14_DIAG}/rev" \
MZD_DIAG_GPIO43_FILE="${W14_DIAG}/gpio43" \
MZD_DIAG_SHM_CAM="${W14_DIAG}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W14_DIAG}/proc-uptime" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=15 \
MZD_DIAG_POLL_US=50000 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W14_DIAG}/usb" >/dev/null 2>&1 &
W14_DIAG_PID=$!
# Wait up to 2 s for initial flush (ADV7180 startup) while uptime is still 5.83 s
w14_w=0
while [ "$w14_w" -lt 40 ] && [ ! -f "${W14_DIAG}/usb/mzd-drive-logs/latest/adv7180-regs.txt" ]; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w14_w=$((w14_w + 1))
done
# Give 2 extra poll ticks at uptime=5.83 s to prove heavy_probe stays deferred!
usleep 150000 2>/dev/null || sleep 0.15 2>/dev/null || true
W14_EARLY_HAS_ADV=0
grep -Fq 'ADV7180 [startup]' "${W14_DIAG}/usb/mzd-drive-logs/latest/adv7180-regs.txt" 2>/dev/null && W14_EARLY_HAS_ADV=1
W14_EARLY_HAS_HEAVY=0
grep -Fq 'heavy_probe reason=startup' "${W14_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W14_EARLY_HAS_HEAVY=1

# Now advance mocked kernel uptime to 15.20 s -> heavy_probe reason=startup MUST fire & flush!
printf '15.20 30.00\n' > "${W14_DIAG}/proc-uptime"
w14_w=0
while [ "$w14_w" -lt 40 ] && ! grep -Fq 'heavy_probe reason=startup uptime=15.20s' "${W14_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w14_w=$((w14_w + 1))
done
W14_LATE_HAS_HEAVY=0
grep -Fq 'heavy_probe reason=startup uptime=15.20s' "${W14_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W14_LATE_HAS_HEAVY=1
kill -TERM "$W14_DIAG_PID" 2>/dev/null || true
wait "$W14_DIAG_PID" 2>/dev/null || true

if [ "$W14_ONCE_HAS_HEAVY" -eq 1 ] && [ "$W14_EARLY_HAS_ADV" -eq 1 ] \
    && [ "$W14_EARLY_HAS_HEAVY" -eq 0 ] && [ "$W14_LATE_HAS_HEAVY" -eq 1 ]; then
    pass "Wave 14A drive-diag.sh defer (21m-3): defers heavy_probe reason=startup at uptime=5.83s, fires cleanly at uptime=15.20s, and keeps --once immediate"
else
    fail "Wave 14A drive-diag.sh defer (21m-3): failed (once=${W14_ONCE_HAS_HEAVY} early_adv=${W14_EARLY_HAS_ADV} early_heavy=${W14_EARLY_HAS_HEAVY} late_heavy=${W14_LATE_HAS_HEAVY})"
fi

# 21m-4 (Wave 14A): `mzd_vpu.cpp` preserves `CMD_STOP` on presented sessions (`had_display_bufs ||
#        session_presented_any`) while skipping redundant `CMD_STOP` on 0-frame disconnects!
W14_DISCONN_BODY=$(awk '/void on_stream_disconnect\(/{p=1} p{print} p && /^    \}$/{exit}' "$W8B_VPU_CPP")
if printf '%s\n' "$W14_DISCONN_BODY" | grep -Fq 'bool session_presented_any = session_first_presented;' \
    && printf '%s\n' "$W14_DISCONN_BODY" | grep -Fq 'if (had_display_bufs || session_presented_any)' \
    && printf '%s\n' "$W14_DISCONN_BODY" | grep -Fq '(void)ipc.send_stop();'; then
    pass "Wave 14A mzd_vpu.cpp disconnect guard (21m-4): preserves CMD_STOP blur/release contract on presented sessions and keeps prewarmed pool on 0-frame disconnect"
else
    fail "Wave 14A mzd_vpu.cpp disconnect guard (21m-4): on_stream_disconnect guard check failed"
fi

# ---------------------------------------------------------------------------
# 21n (Wave 17C): 5 s USB Logging + PID/Fast-SIGTERM Flush + cmdline/interrupts/init.log +
#                 cprxd audio marker flush + OS-Derived AP SSID (`lib-boot-fast.sh` <-> `cprxd.sh`)
# ---------------------------------------------------------------------------
W17_DIR="${TMP_ROOT}/w17c"
mkdir -p "${W17_DIR}"

# 21n-1: OS-derived Wi-Fi AP SSID resolution (`lib-boot-fast.sh` <-> `cprxd.sh` 1:1 parity,
#        ZERO hardcoded guest OS names, 32-byte printable ASCII cap, symlink rejection)
W17_SSID_ETC_OVR="${W17_DIR}/etc-ovr"
W17_SSID_ETC_TOML="${W17_DIR}/etc-toml"
W17_SSID_ETC_OS="${W17_DIR}/etc-os"
W17_SSID_ETC_LONG="${W17_DIR}/etc-long"
W17_SSID_ETC_EMPTY="${W17_DIR}/etc-empty"
W17_SSID_ETC_SYM="${W17_DIR}/etc-sym"
mkdir -p "$W17_SSID_ETC_OVR" "$W17_SSID_ETC_TOML" "$W17_SSID_ETC_OS" "$W17_SSID_ETC_LONG" "$W17_SSID_ETC_EMPTY" "$W17_SSID_ETC_SYM"
printf '  Custom Car WiFi\r\nSecond Line\n' > "${W17_SSID_ETC_OVR}/wifi-ssid"
printf '[guest]\nname = "Greenlight 2.0.0"\n' > "${W17_SSID_ETC_OVR}/guest.toml"
printf '[guest]\nname = "Greenlight 2.0.0"\n' > "${W17_SSID_ETC_TOML}/guest.toml"
printf '[guest]\nname = "Hello CMU OS v1.4.2"\n' > "${W17_SSID_ETC_OS}/guest.toml"
printf '[guest]\nname = "Supercalifragilisticexpialidocious Dashboard"\n' > "${W17_SSID_ETC_LONG}/guest.toml"
printf '[guest]\nname = "Mazda"\n' > "${W17_SSID_ETC_EMPTY}/guest.toml"
printf 'Evil-Symlink-SSID\n' > "${W17_DIR}/sym-target"
ln -s "${W17_DIR}/sym-target" "${W17_SSID_ETC_SYM}/wifi-ssid"
ln -s "${W17_SSID_ETC_TOML}/guest.toml" "${W17_SSID_ETC_SYM}/guest.toml"

W17_LB_OVR=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_OVR'")
W17_CP_OVR=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_OVR'")
W17_LB_TOML=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_TOML'")
W17_CP_TOML=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_TOML'")
W17_LB_OS=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_OS'")
W17_CP_OS=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_OS'")
W17_LB_LONG=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_LONG'")
W17_CP_LONG=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_LONG'")
W17_LB_FALL=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_EMPTY'")
W17_CP_FALL=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_EMPTY'")
W17_LB_SYM=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; resolve_wifi_ssid '$W17_SSID_ETC_SYM'")
W17_CP_SYM=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_resolve_wifi_ssid '${W17_DIR}/no-tmp-ssid' '$W17_SSID_ETC_SYM'")
W17_LB_CTRL=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; derive_wifi_ssid_from_os_name 'Mazda  My*Car	OS 3.1'")
W17_CP_CTRL=$(CPRXD_SOURCE_ONLY=1 sh -c ". '$CPRXD_HOOK'; _cprx_derive_wifi_ssid_from_os_name 'Mazda  My*Car	OS 3.1'")

if [ "$W17_LB_OVR" = "Custom Car WiFi" ] && [ "$W17_CP_OVR" = "$W17_LB_OVR" ] \
    && [ "$W17_LB_TOML" = "Mazda Greenlight" ] && [ "$W17_CP_TOML" = "$W17_LB_TOML" ] \
    && [ "$W17_LB_OS" = "Mazda Hello CMU" ] && [ "$W17_CP_OS" = "$W17_LB_OS" ] \
    && [ "${#W17_LB_LONG}" -le 32 ] && [ "$W17_LB_LONG" = "Mazda Supercalifragilisticexpial" ] && [ "$W17_CP_LONG" = "$W17_LB_LONG" ] \
    && [ "$W17_LB_FALL" = "Mazda Connect" ] && [ "$W17_CP_FALL" = "$W17_LB_FALL" ] \
    && [ "$W17_LB_SYM" = "Mazda Connect" ] && [ "$W17_CP_SYM" = "$W17_LB_SYM" ] \
    && [ "$W17_LB_CTRL" = "Mazda My*Car" ] && [ "$W17_CP_CTRL" = "$W17_LB_CTRL" ] \
    && ! grep -Fq 'WIFI_SSID="MZD-AP"' "${INIT_ALL[@]}" \
    && ! grep -Fq 'cp_ssid="MZD-AP"' "$CPRXD_HOOK"; then
    pass "Wave 17C OS-derived AP SSID (21n-1): /etc/mzd/wifi-ssid -> guest.toml -> Mazda Connect parity verified (<=32B, noglob, symlink-safe)"
else
    fail "Wave 17C OS-derived AP SSID (21n-1): failed (ovr='${W17_LB_OVR}/${W17_CP_OVR}' toml='${W17_LB_TOML}/${W17_CP_TOML}' os='${W17_LB_OS}/${W17_CP_OS}' long='${W17_LB_LONG}/${W17_CP_LONG}' fall='${W17_LB_FALL}/${W17_CP_FALL}' sym='${W17_LB_SYM}/${W17_CP_SYM}' ctrl='${W17_LB_CTRL}/${W17_CP_CTRL}')"
fi

# 21n-2: `drive-diag.sh` 5 s defaults (`FLUSH_TICKS=20`, `ACTIVE_FLUSH_TICKS=20`), `cmdline.txt`,
#        `interrupts.txt`, `logs/init.log`, `drive-diag.pid`, cprxd audio-marker early flush,
#        and fast `SIGTERM` shutdown flush + `drive-diag-flushed` marker (skipping slow heavy probe!)
W17_DIAG="${W17_DIR}/diag"
mkdir -p "${W17_DIAG}/usb" "${W17_DIAG}/logs" "${W17_DIAG}/run" "${W17_DIAG}/stage"
: > "${W17_DIAG}/usb/MZD_DRIVE_DIAG"
printf 'console=ttymxc1,115200 mzd_boot.target=os\n' > "${W17_DIAG}/proc-cmdline"
printf ' 281: 1234 GIC-0 coda-video\n' > "${W17_DIAG}/proc-interrupts"
printf 'BOOT_STAGE init_start 450000\nWIFI_SSID_RESOLVED: ssid=Mazda Greenlight\n' > "${W17_DIAG}/logs/init.log"
printf 'DAEMON_START\n' > "${W17_DIAG}/logs/cprxd.log"
printf '25.00 50.00\n' > "${W17_DIAG}/proc-uptime"
printf '0\n' > "${W17_DIAG}/gpio43"
printf '0\n' > "${W17_DIAG}/rev"

W17_DIAG_OUT="${W17_DIAG}/diag-stdout.log"
MZD_CMUBOOT_LOCK_DIR="${W17_DIAG}/lock" \
MZD_USB_FAT32_LOCK="${W17_DIAG}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W17_DIAG}/stage" \
MZD_DIAG_RUN_DIR="${W17_DIAG}/run" \
MZD_DIAG_LOG_SRC_DIR="${W17_DIAG}/logs" \
MZD_DIAG_ADV_LOG="${W17_DIAG}/adv.log" \
MZD_DIAG_HEAVY_CAM="${W17_DIAG}/hcam.txt" \
MZD_DIAG_HEAVY_HW="${W17_DIAG}/hhw.txt" \
MZD_DIAG_TELEM_LOG="${W17_DIAG}/telem.jsonl" \
MZD_DIAG_REVERSE_FILE="${W17_DIAG}/rev" \
MZD_DIAG_GPIO43_FILE="${W17_DIAG}/gpio43" \
MZD_DIAG_SHM_CAM="${W17_DIAG}/no-shm" \
MZD_DIAG_PROC_UPTIME="${W17_DIAG}/proc-uptime" \
MZD_DIAG_PROC_CMDLINE="${W17_DIAG}/proc-cmdline" \
MZD_DIAG_PROC_INTERRUPTS="${W17_DIAG}/proc-interrupts" \
MZD_DIAG_POLL_US=30000 \
MZD_DIAG_CPRXD_CHECK_TICKS=1 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W17_DIAG}/usb" >"$W17_DIAG_OUT" 2>&1 &
W17_DIAG_PID=$!

# Wait for PID file and initial flush
w17_w=0
while [ "$w17_w" -lt 60 ] && [ ! -f "${W17_DIAG}/usb/mzd-drive-logs/latest/cmdline.txt" ]; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_PID_VAL=""
[ -f "${W17_DIAG}/run/drive-diag.pid" ] && [ ! -L "${W17_DIAG}/run/drive-diag.pid" ] && IFS= read -r W17_PID_VAL < "${W17_DIAG}/run/drive-diag.pid" || true

# Append SETUP_AUDIO_FAILED to cprxd.log -> must trigger immediate early flush!
printf 'SETUP_AUDIO_FAILED: status=400\n' >> "${W17_DIAG}/logs/cprxd.log"
w17_w=0
while [ "$w17_w" -lt 60 ] && ! grep -Fq 'SETUP_AUDIO_FAILED' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/cprxd.log" 2>/dev/null; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_CPRX_FLUSHED=0
grep -Fq 'SETUP_AUDIO_FAILED' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/cprxd.log" 2>/dev/null && W17_CPRX_FLUSHED=1

# Append final marker line and send SIGTERM -> must fast-flush WITHOUT heavy_probe reason=shutdown,
# First verify non-exiting SIGUSR1 fast flush (cancelled ACC-OFF / starter crank-sag):
# stamps drive-diag-flushed, captures new log line, skips shutdown heavy probe, AND STAYS ALIVE!
printf 'SIGUSR1_QUIESCE_LINE\n' >> "${W17_DIAG}/logs/init.log"
rm -f "${W17_DIAG}/run/drive-diag-flushed"
kill -USR1 "$W17_DIAG_PID" 2>/dev/null || true
W17_USR1_OK=0
w17_w=0
while [ "$w17_w" -lt 40 ]; do
    if [ -f "${W17_DIAG}/run/drive-diag-flushed" ] \
        && grep -Fq 'SIGUSR1_QUIESCE_LINE' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" 2>/dev/null; then
        W17_USR1_OK=1
        break
    fi
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_ALIVE_AFTER_USR1=0
kill -0 "$W17_DIAG_PID" 2>/dev/null && W17_ALIVE_AFTER_USR1=1

# Now send SIGTERM and verify fast shutdown flush (captures final line, skips heavy shutdown probe,
# stamps fresh drive-diag-flushed, and cleans up drive-diag.pid)!
rm -f "${W17_DIAG}/run/drive-diag-flushed"
printf 'FINAL_PRE_REBOOT_LINE\n' >> "${W17_DIAG}/logs/init.log"
kill -TERM "$W17_DIAG_PID" 2>/dev/null || true
wait "$W17_DIAG_PID" 2>/dev/null || true

W17_HAS_SHUTDOWN_HEAVY=0
grep -Fq 'heavy_probe reason=shutdown' "${W17_DIAG}/usb/mzd-drive-logs/latest/bt-wifi-alsa.txt" 2>/dev/null && W17_HAS_SHUTDOWN_HEAVY=1

if grep -Fq 'telem_ticks=334 flush_ticks=1000 active_flush_ticks=1000' "$W17_DIAG_OUT" \
    && [ "$W17_PID_VAL" = "$W17_DIAG_PID" ] \
    && [ "$W17_USR1_OK" -eq 1 ] \
    && [ "$W17_ALIVE_AFTER_USR1" -eq 1 ] \
    && [ ! -e "${W17_DIAG}/run/drive-diag.pid" ] \
    && [ -f "${W17_DIAG}/run/drive-diag-flushed" ] && [ ! -L "${W17_DIAG}/run/drive-diag-flushed" ] \
    && grep -Fq 'mzd_boot.target=os' "${W17_DIAG}/usb/mzd-drive-logs/latest/cmdline.txt" \
    && grep -Fq 'coda-video' "${W17_DIAG}/usb/mzd-drive-logs/latest/interrupts.txt" \
    && grep -Fq 'BOOT_STAGE init_start 450000' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" \
    && grep -Fq 'SIGUSR1_QUIESCE_LINE' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" \
    && grep -Fq 'FINAL_PRE_REBOOT_LINE' "${W17_DIAG}/usb/mzd-drive-logs/latest/logs/init.log" \
    && [ "$W17_CPRX_FLUSHED" -eq 1 ] \
    && [ "$W17_HAS_SHUTDOWN_HEAVY" -eq 0 ]; then
    pass "Wave 17C/25 drive-diag.sh (21n-2): 30s flush defaults, drive-diag.pid + cleanup, cmdline/interrupts/init.log, cprxd audio trigger, non-exiting SIGUSR1 flush, & fast SIGTERM flush verified"
else
    fail "Wave 17C/25 drive-diag.sh (21n-2): failed (pid='${W17_PID_VAL}/${W17_DIAG_PID}' usr1=${W17_USR1_OK} alive=${W17_ALIVE_AFTER_USR1} cprx=${W17_CPRX_FLUSHED} shut_heavy=${W17_HAS_SHUTDOWN_HEAVY} flushed=$([ -f "${W17_DIAG}/run/drive-diag-flushed" ] && echo 1 || echo 0))"
fi

# 21n-3: Dormant `--auto-scan` `drive-diag.sh` writes `drive-diag.pid` and on `SIGTERM` stamps
#        `drive-diag-flushed` + removes `drive-diag.pid` immediately with ZERO USB writes!
W17_DORM="${W17_DIR}/diag-dormant"
mkdir -p "${W17_DORM}/usb" "${W17_DORM}/logs" "${W17_DORM}/run" "${W17_DORM}/stage"
MZD_CMUBOOT_LOCK_DIR="${W17_DORM}/lock" \
MZD_USB_FAT32_LOCK="${W17_DORM}/usb.lock" \
MZD_DIAG_STAGE_DIR="${W17_DORM}/stage" \
MZD_DIAG_RUN_DIR="${W17_DORM}/run" \
MZD_DIAG_LOG_SRC_DIR="${W17_DORM}/logs" \
MZD_DIAG_DORMANT_SLEEP_S=30 \
sh "${INIT_DIR}/drive-diag.sh" --dir "${W17_DORM}/usb" --auto-scan >/dev/null 2>&1 &
W17_DORM_PID=$!
w17_w=0
while [ "$w17_w" -lt 40 ] && [ ! -f "${W17_DORM}/run/drive-diag.pid" ]; do
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_DORM_PID_VAL=""
[ -f "${W17_DORM}/run/drive-diag.pid" ] && IFS= read -r W17_DORM_PID_VAL < "${W17_DORM}/run/drive-diag.pid" || true
# First verify dormant SIGUSR1 stamps drive-diag-flushed immediately with 0 USB writes & stays alive!
kill -USR1 "$W17_DORM_PID" 2>/dev/null || true
W17_DORM_USR1=0
w17_w=0
while [ "$w17_w" -lt 40 ]; do
    if [ -f "${W17_DORM}/run/drive-diag-flushed" ]; then
        W17_DORM_USR1=1
        break
    fi
    usleep 50000 2>/dev/null || sleep 0.05 2>/dev/null || sleep 1
    w17_w=$((w17_w + 1))
done
W17_DORM_ALIVE=0
kill -0 "$W17_DORM_PID" 2>/dev/null && W17_DORM_ALIVE=1
rm -f "${W17_DORM}/run/drive-diag-flushed"
kill -TERM "$W17_DORM_PID" 2>/dev/null || true
wait "$W17_DORM_PID" 2>/dev/null || true
if [ "$W17_DORM_PID_VAL" = "$W17_DORM_PID" ] \
    && [ "$W17_DORM_USR1" -eq 1 ] \
    && [ "$W17_DORM_ALIVE" -eq 1 ] \
    && [ ! -e "${W17_DORM}/run/drive-diag.pid" ] \
    && [ -f "${W17_DORM}/run/drive-diag-flushed" ] \
    && [ ! -d "${W17_DORM}/usb/mzd-drive-logs" ]; then
    pass "Wave 17C dormant drive-diag.sh SIGUSR1/SIGTERM (21n-3): SIGUSR1 stamps flushed & stays alive; SIGTERM exits cleanly with 0 USB writes"
else
    fail "Wave 17C dormant drive-diag.sh SIGUSR1/SIGTERM (21n-3): failed (pid='${W17_DORM_PID_VAL}/${W17_DORM_PID}' usr1=${W17_DORM_USR1} alive=${W17_DORM_ALIVE} flushed=$([ -f "${W17_DORM}/run/drive-diag-flushed" ] && echo 1 || echo 0))"
fi

# 21n-4: `boot_stage()` logs directly to `MZD_INIT_LOG` when set (0 extra forks) and skips symlinks!
W17_ILOG="${W17_DIR}/init.log"
W17_ISYM="${W17_DIR}/init-sym.log"
ln -s "${W17_DIR}/init-sym-target" "$W17_ISYM"
MZD_INIT_LOG="$W17_ILOG" sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; boot_stage w17c_smoke" >/dev/null
MZD_INIT_LOG="$W17_ISYM" sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; boot_stage w17c_sym" >/dev/null
if grep -Fq 'BOOT_STAGE w17c_smoke ' "$W17_ILOG" && [ ! -e "${W17_DIR}/init-sym-target" ]; then
    pass "Wave 17C boot_stage init.log capture (21n-4): appends BOOT_STAGE milestones to MZD_INIT_LOG and refuses symlinks"
else
    fail "Wave 17C boot_stage init.log capture (21n-4): failed"
fi

# 21n-5 (Wave 17C Road-Trip Rolling Logs):
#        - MAX_BOOT_DIRS=50 default, 32 MiB log cap, 16 MiB telemetry cap (12 MiB trim keep)
#        - Incremental byte-offset append across 3 flushes:
#          * Flush 1 -> full write; record inode & mtime of unchanged file (cmdline.txt & dbus.log)
#          * Flush 2 (cprxd.log grew, dbus.log & cmdline.txt unchanged) -> cprxd.log delta appended
#            (exact concatenated content, preserved inode!), unchanged files NOT rewritten (mtime untouched!)
#          * Flush 3 (cprxd.log shrunk/rotated) -> clean bounded full-copy resync & offset reset!
#        - Disk-space safety (< 64 MiB free -> prunes oldest boot-* dir while preserving current BOOT_SESSION_DIR!)
W17_RT="${W17_DIR}/roadtrip"
mkdir -p "${W17_RT}/usb/mzd-drive-logs/boot-001" "${W17_RT}/usb/mzd-drive-logs/boot-002" \
    "${W17_RT}/logs" "${W17_RT}/run" "${W17_RT}/stage" "${W17_RT}/offsets"
: > "${W17_RT}/usb/MZD_DRIVE_DIAG"
printf 'old1\n' > "${W17_RT}/usb/mzd-drive-logs/boot-001/dmesg.txt"
printf 'old2\n' > "${W17_RT}/usb/mzd-drive-logs/boot-002/dmesg.txt"
printf 'console=ttymxc1,115200\n' > "${W17_RT}/proc-cmdline"
printf ' 1: 10 irq\n' > "${W17_RT}/proc-interrupts"
printf 'LINE1_INITIAL\n' > "${W17_RT}/logs/cprxd.log"
printf 'STATIC_DBUS_LINE\n' > "${W17_RT}/logs/dbus.log"
printf '25.00 50.00\n' > "${W17_RT}/proc-uptime"
printf '0\n' > "${W17_RT}/gpio43"
printf '0\n' > "${W17_RT}/rev"

# Mock df: returns 30000 KiB (< 64 MiB) while boot-001 still exists, then 200000 KiB once pruned!
cat > "${W17_RT}/mock-df.sh" << 'RTDF_EOF'
#!/bin/sh
if [ -d "$1/boot-001" ]; then
    echo 30000
else
    echo 200000
fi
RTDF_EOF
chmod +x "${W17_RT}/mock-df.sh"

_w17_rt_flush() {
    MZD_CMUBOOT_LOCK_DIR="${W17_RT}/lock" \
    MZD_USB_FAT32_LOCK="${W17_RT}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W17_RT}/stage" \
    MZD_DIAG_RUN_DIR="${W17_RT}/run" \
    MZD_DIAG_SESSION_FILE="${W17_RT}/run/diag-boot-id" \
    MZD_DIAG_OFFSETS_DIR="${W17_RT}/offsets" \
    MZD_DIAG_LOG_SRC_DIR="${W17_RT}/logs" \
    MZD_DIAG_ADV_LOG="${W17_RT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W17_RT}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W17_RT}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W17_RT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${W17_RT}/rev" \
    MZD_DIAG_GPIO43_FILE="${W17_RT}/gpio43" \
    MZD_DIAG_SHM_CAM="${W17_RT}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W17_RT}/proc-uptime" \
    MZD_DIAG_PROC_CMDLINE="${W17_RT}/proc-cmdline" \
    MZD_DIAG_PROC_INTERRUPTS="${W17_RT}/proc-interrupts" \
    MZD_DIAG_TEST_DF_CMD="${W17_RT}/mock-df.sh" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W17_RT}/usb" --once
}

W17_RT_OUT1=$(_w17_rt_flush 2>&1)
W17_RT_BOOT="${W17_RT}/usb/mzd-drive-logs/boot-003"
W17_RT_LATEST="${W17_RT}/usb/mzd-drive-logs/latest"

# Stamp old sentinel mtime (2020-01-01) on unchanged files so Flush 2 proves 0 USB rewrites!
touch -t 202001010000 "${W17_RT_BOOT}/cmdline.txt" "${W17_RT_LATEST}/cmdline.txt" \
    "${W17_RT_BOOT}/logs/dbus.log" "${W17_RT_LATEST}/logs/dbus.log"
W17_MT_CMD_BEFORE=$(stat -c '%Y' "${W17_RT_BOOT}/cmdline.txt" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/cmdline.txt")
W17_MT_DBUS_BEFORE=$(stat -c '%Y' "${W17_RT_BOOT}/logs/dbus.log" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/logs/dbus.log")
W17_INO_CPRX_BEFORE=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")

# Flush 2: append new bytes to cprxd.log ONLY -> delta appended in-place (same inode!),
# unchanged cmdline.txt & dbus.log skipped (sentinel mtime untouched!)
printf 'LINE2_DELTA_APPEND\n' >> "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_MT_CMD_AFTER=$(stat -c '%Y' "${W17_RT_BOOT}/cmdline.txt" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/cmdline.txt")
W17_MT_DBUS_AFTER=$(stat -c '%Y' "${W17_RT_BOOT}/logs/dbus.log" 2>/dev/null || stat -f '%m' "${W17_RT_BOOT}/logs/dbus.log")
W17_INO_CPRX_AFTER=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")
W17_CPRX_AFTER_F2=$(cat "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || true)
W17_CPRX_LATEST_F2=$(cat "${W17_RT_LATEST}/logs/cprxd.log" 2>/dev/null || true)

# Flush 3: simulate log shrink/rotation (`cur_sz < prev_off`) -> clean full-copy resync!
printf 'ROTATED_FRESH\n' > "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_CPRX_AFTER_F3=$(cat "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || true)
W17_CPRX_LATEST_F3=$(cat "${W17_RT_LATEST}/logs/cprxd.log" 2>/dev/null || true)
W17_OFF_F3=$(cat "${W17_RT}/offsets/off.logs__cprxd.log" 2>/dev/null || true)

# Flush 4: simulate partial/mismatched destination failure (`latest` replaced by symlink so
# `_ap_ok=0`) -> must invalidate cached offset so Flush 5 performs clean atomic full resync
# and Flush 6 re-locks in-place incremental delta append!
rm -f "${W17_RT_LATEST}/logs/cprxd.log"
ln -s "${W17_RT}/decoy" "${W17_RT_LATEST}/logs/cprxd.log"
printf 'LINE4_PARTIAL\n' >> "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_OFF_INVALIDATED=0
[ ! -e "${W17_RT}/offsets/off.logs__cprxd.log" ] && W17_OFF_INVALIDATED=1

# Flush 5: remove symlink -> atomic `full` resync repairs both destinations & re-seeds offset!
rm -f "${W17_RT_LATEST}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_INO_RELOCK_BEFORE=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")
W17_OFF_F5=$(cat "${W17_RT}/offsets/off.logs__cprxd.log" 2>/dev/null || true)

# Flush 6: append new delta -> cleanly re-locked into in-place delta append (same inode!)
printf 'LINE6_RELOCKED\n' >> "${W17_RT}/logs/cprxd.log"
_w17_rt_flush >/dev/null 2>&1
W17_INO_RELOCK_AFTER=$(stat -c '%i' "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || stat -f '%i' "${W17_RT_BOOT}/logs/cprxd.log")
W17_CPRX_AFTER_F6=$(cat "${W17_RT_BOOT}/logs/cprxd.log" 2>/dev/null || true)
W17_CPRX_LATEST_F6=$(cat "${W17_RT_LATEST}/logs/cprxd.log" 2>/dev/null || true)
W17_EXP_F6=$(printf 'ROTATED_FRESH\nLINE4_PARTIAL\nLINE6_RELOCKED')

W17_EXP_F2=$(printf 'LINE1_INITIAL\nLINE2_DELTA_APPEND')
if printf '%s\n' "$W17_RT_OUT1" | grep -Fq 'max_boots=50' \
    && grep -Fq 'LOG_COPY_MAX_BYTES=33554432' "${DIAG_ALL[@]}" \
    && grep -Fq 'TELEM_LOG_MAX_BYTES=16777216' "${DIAG_ALL[@]}" \
    && grep -Fq 'TELEM_LOG_TRIM_KEEP_BYTES=12582912' "${DIAG_ALL[@]}" \
    && [ ! -d "${W17_RT}/usb/mzd-drive-logs/boot-001" ] \
    && [ -d "${W17_RT}/usb/mzd-drive-logs/boot-002" ] \
    && [ -d "$W17_RT_BOOT" ] \
    && [ "$W17_MT_CMD_BEFORE" = "$W17_MT_CMD_AFTER" ] \
    && [ "$W17_MT_DBUS_BEFORE" = "$W17_MT_DBUS_AFTER" ] \
    && [ "$W17_INO_CPRX_BEFORE" = "$W17_INO_CPRX_AFTER" ] \
    && [ "$W17_CPRX_AFTER_F2" = "$W17_EXP_F2" ] \
    && [ "$W17_CPRX_LATEST_F2" = "$W17_EXP_F2" ] \
    && [ "$W17_CPRX_AFTER_F3" = "ROTATED_FRESH" ] \
    && [ "$W17_CPRX_LATEST_F3" = "ROTATED_FRESH" ] \
    && [ "$W17_OFF_F3" = "14" ] \
    && [ "$W17_OFF_INVALIDATED" -eq 1 ] \
    && [ "$W17_OFF_F5" = "28" ] \
    && [ "$W17_INO_RELOCK_BEFORE" = "$W17_INO_RELOCK_AFTER" ] \
    && [ "$W17_CPRX_AFTER_F6" = "$W17_EXP_F6" ] \
    && [ "$W17_CPRX_LATEST_F6" = "$W17_EXP_F6" ]; then
    pass "Wave 17C road-trip rolling logs (21n-5): MAX_BOOT_DIRS=50, 32 MiB/16 MiB caps, <64 MiB pruning, incremental delta append (0 B unchanged!), shrink fallback, & partial-dst invalidation/relock verified"
else
    fail "Wave 17C road-trip rolling logs (21n-5): failed (cmd_mt=${W17_MT_CMD_BEFORE}/${W17_MT_CMD_AFTER} dbus_mt=${W17_MT_DBUS_BEFORE}/${W17_MT_DBUS_AFTER} ino=${W17_INO_CPRX_BEFORE}/${W17_INO_CPRX_AFTER} inv=${W17_OFF_INVALIDATED} off5='${W17_OFF_F5}' relock=${W17_INO_RELOCK_BEFORE}/${W17_INO_RELOCK_AFTER} f6='${W17_CPRX_AFTER_F6}')"
fi

