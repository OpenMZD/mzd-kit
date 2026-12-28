#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Drive #7/#9 SSI1 reset, quiet Wi-Fi auto-channel, wlcore AP CAM & diag rotation.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 18. Drive #7: Patch 0013 SSI1 Reset, Full-Scan Quiet Wi-Fi Channel,
#     3-Hour Flight-Recorder Logging, Crash Archives & v4l2-cam Timestamps
# ---------------------------------------------------------------------------
echo "[16/18] Drive #7 SSI1 reset, Wi-Fi auto-channel, flight-recorder telemetry & crash archives"

# 18a: Patch 0013 + build-cmu-image.sh fail-closed gate
P0013="${REPO_DIR}/bsp/mazda-gen1/patches/0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch"
if [ -f "$P0013" ] \
    && grep -Fq 'fsl_ssi_imx_reset_stale_regs' "$P0013" \
    && grep -Fq 'writel(0, iomem + REG_SSI_SCR);' "$P0013" \
    && grep -Fq 'writel(0, iomem + REG_SSI_STCR);' "$P0013" \
    && grep -Fq 'writel(0, iomem + REG_SSI_SRCR);' "$P0013" \
    && grep -Fq '0013-asoc-fsl-ssi-reset-stale-registers-on-probe.patch' "${BUILD_ALL[@]}" \
    && grep -Fq 'PATCH_GATE_VIOLATION: 0013' "${BUILD_ALL[@]}"; then
    pass "Drive #7: Patch 0013 resets stale i.MX SSI1 Dual-FIFO regs pre-regmap & wired into build-cmu-image.sh gate"
else
    fail "Drive #7: Patch 0013 or build-cmu-image.sh fail-closed gate missing!"
fi

# 18b: select_quiet_wifi_channel() ±20 MHz overlap scoring + tie-break 11 -> 1 -> 6 (Wave 24B Trial E2: Ch 11 + interworking=1 + mmc1=CPU0, off Apple AWDL Ch 6)
# shellcheck source=../bsp/mazda-gen1/init/lib-runtime.sh
. "${INIT_DIR}/lib-runtime.sh"
D7_GARAGE=$(printf 'BSS 02:00:5e:00:53:a1(on wlan0)\n\tfreq: 2422\n\tsignal: -55.00 dBm\n\tSSID: Home1\nBSS 02:00:5e:00:53:a2(on wlan0)\n\tfreq: 2422\n\tsignal: -56.00 dBm\n\tSSID: Home2\n' | select_quiet_wifi_channel)
assert_eq "$D7_GARAGE" "selected=11 ch1=2/-55 ch6=2/-55 ch11=0/none" \
    "Drive #7: Ch 3 (2422 MHz @ -55 dBm) overlaps Ch 1 & Ch 6 (±20 MHz) and selects clean Ch 11"

D7_EMPTY=$(printf '' | select_quiet_wifi_channel)
assert_eq "$D7_EMPTY" "selected=11 ch1=0/none ch6=0/none ch11=0/none" \
    "Wave 24B Trial E2 Golden RF: empty Wi-Fi scan tie-breaks deterministically 11 -> 1 -> 6 to Ch 11 (off AWDL Ch 6)"

D7_TIE16=$(printf 'BSS aa:11:22:33:44:55(on wlan0)\n\tfreq: 2462\n\tsignal: -50.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D7_TIE16" "selected=1 ch1=0/none ch6=0/none ch11=1/-50" \
    "Wave 24B Trial E2 Golden RF: Ch 11 congested with Ch 1 & Ch 6 empty tie-breaks 11 -> 1 -> 6 to Ch 1 (avoids AWDL Ch 6)"

D9_TIE111=$(printf 'BSS aa:11:22:33:44:66(on wlan0)\n\tfreq: 2437\n\tsignal: -50.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D9_TIE111" "selected=11 ch1=0/none ch6=1/-50 ch11=0/none" \
    "Wave 24B Trial E2 Golden RF: Ch 6 congested with Ch 1 & Ch 11 empty tie-breaks 11 -> 1 -> 6 to Ch 11"

D9_ONLY1=$(printf 'BSS aa:11:22:33:44:66(on wlan0)\n\tfreq: 2437\n\tsignal: -50.00 dBm\nBSS aa:11:22:33:44:77(on wlan0)\n\tfreq: 2462\n\tsignal: -50.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D9_ONLY1" "selected=1 ch1=0/none ch6=1/-50 ch11=1/-50" \
    "Drive #9: Ch 6 & Ch 11 congested with Ch 1 clean selects Ch 1"

D7_PICK6=$(printf 'BSS aa:01:02:03:04:05(on wlan0)\n\tfreq: 2462\n\tsignal: -52.00 dBm\nBSS aa:01:02:03:04:06(on wlan0)\n\tfreq: 2412\n\tsignal: -58.00 dBm\nBSS aa:01:02:03:04:07(on wlan0)\n\tfreq: 2437\n\tsignal: -85.00 dBm\n' | select_quiet_wifi_channel)
assert_eq "$D7_PICK6" "selected=6 ch1=1/-58 ch6=1/-85 ch11=1/-52" \
    "Drive #7: Ch 11 & Ch 1 strong vs Ch 6 weak selects Ch 6"

# 18c: /init quiet-channel auto-scan default (fallback Ch 11), zero-DAD wlan0, LAA BMAC & static_lease udhcpd wiring
SCAN_LINE=$(grep -n 'iw dev wlan0 scan' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
PERSIST_WAIT_LINE=$(grep -n '\[ -f /run/mzd-init/persist-ready \]' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
NODAD_LINE=$(grep -n 'configure_wlan0_ipv6_nodad' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
WLAN_UP_LINE=$(grep -n 'ip link set wlan0 up' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
HOSTAPD_LINE=$(grep -n '/usr/sbin/hostapd -B' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
if grep -Fq 'channel=${WIFI_CH}' "${INIT_ALL[@]}" \
    && grep -Fq '/run/mzd-init/wifi-channel' "${INIT_ALL[@]}" \
    && grep -Fq '/run/mzd-init/wifi-auto-channel' "${INIT_ALL[@]}" \
    && grep -Fq 'WIFI_AUTO_CHANNEL:' "${INIT_ALL[@]}" \
    && grep -Fq 'WIFI_CH="11"' "${INIT_ALL[@]}" \
    && grep -Fq 'WIFI_INIT_CH="${MZD_WIFI_CHANNEL:-11}"' "${INIT_ALL[@]}" \
    && grep -Fq 'if [ "$MZD_WIFI_AUTO_CHANNEL" = "1" ]; then' "${INIT_ALL[@]}" \
    && grep -Fq 'BT_FIRST=$(printf "%02x" $(( (0x$FIRST_HEX | 0x02) & 0xfe ))' "${INIT_ALL[@]}" \
    && grep -Fq 'generate_udhcpd_conf /tmp/udhcpd.conf' "${INIT_ALL[@]}" \
    && grep -Fq 'udhcpd_fast_args /bin/udhcpd' "${INIT_ALL[@]}" \
    && [ -n "$SCAN_LINE" ] && [ -n "$PERSIST_WAIT_LINE" ] && [ "$SCAN_LINE" -lt "$PERSIST_WAIT_LINE" ] \
    && [ -n "$NODAD_LINE" ] && [ -n "$WLAN_UP_LINE" ] && [ "$NODAD_LINE" -lt "$WLAN_UP_LINE" ] \
    && [ -n "$HOSTAPD_LINE" ] && [ "$NODAD_LINE" -lt "$HOSTAPD_LINE" ]; then
    pass "Wave 24B Trial E2 Wi-Fi Fix: /init defaults to Ch 11 fallback + quiet-channel scan before persist-ready, sets LAA BMAC, wlan0 IPv6 nodad before UP/hostapd & static_lease udhcpd.conf"
else
    fail "Wave 24B Trial E2 Wi-Fi Fix: /init missing Ch 11 default, scan guard, LAA BMAC, nodad ordering, or static_lease udhcpd wiring (scan=${SCAN_LINE}, persist=${PERSIST_WAIT_LINE}, nodad=${NODAD_LINE}, up=${WLAN_UP_LINE}, hostapd=${HOSTAPD_LINE})"
fi

# 18c-2: parse_cmdline defaults fast single-fw boot (MZD_WIFI_AUTO_CHANNEL=0) + Ch 11 (off Apple AWDL Ch 6),
#        supports opt-in mzd.wifi_auto_channel=1, tracks explicit channel override, and fails closed to Ch 11
W2_CMD_DEF="${TMP_ROOT}/w2-cmdline-default"
printf 'console=ttymxc1,115200 root=/dev/ram0\n' > "$W2_CMD_DEF"
parse_cmdline "$W2_CMD_DEF"
assert_eq "$MZD_WIFI_CHANNEL" "11" "Wave 24B Trial E2 Wi-Fi Fix: default MZD_WIFI_CHANNEL is 11 (off Apple AWDL Ch 6)"
assert_eq "$MZD_WIFI_CHANNEL_EXPLICIT" "0" "Wave 24B Trial E2 Wi-Fi Fix: default MZD_WIFI_CHANNEL_EXPLICIT is 0"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "0" "Wave 24B Trial E2 Wi-Fi Fix: default MZD_WIFI_AUTO_CHANNEL is 0 (no cold-boot double fw scan)"

W2_CMD_OPT="${TMP_ROOT}/w2-cmdline-opt"
printf 'console=ttymxc1 greenlight.wifi_channel=6 greenlight.wifi_auto_channel=1\n' > "$W2_CMD_OPT"
parse_cmdline "$W2_CMD_OPT"
assert_eq "$MZD_WIFI_CHANNEL" "6" "Wave 24B Trial E2 Wi-Fi Fix: greenlight.wifi_channel=6 compat override accepted"
assert_eq "$MZD_WIFI_CHANNEL_EXPLICIT" "1" "Wave 24B Trial E2 Wi-Fi Fix: explicit wifi_channel marks MZD_WIFI_CHANNEL_EXPLICIT=1"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "1" "Wave 24B Trial E2 Wi-Fi Fix: greenlight.wifi_auto_channel=1 opt-in scan accepted"

W2_CMD_ENV="${TMP_ROOT}/w2-cmdline-env"
printf 'MZD_WIFI_CHANNEL=1 MZD_WIFI_AUTO_CHANNEL=1\n' > "$W2_CMD_ENV"
parse_cmdline "$W2_CMD_ENV"
assert_eq "$MZD_WIFI_CHANNEL" "1" "Wave 24B Trial E2 Wi-Fi Fix: MZD_WIFI_CHANNEL=1 token accepted"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "1" "Wave 24B Trial E2 Wi-Fi Fix: MZD_WIFI_AUTO_CHANNEL=1 opt-in accepted"

W2_CMD_BAD="${TMP_ROOT}/w2-cmdline-bad"
printf 'mzd.wifi_channel=3 mzd.wifi_auto_channel=yes\n' > "$W2_CMD_BAD"
parse_cmdline "$W2_CMD_BAD"
assert_eq "$MZD_WIFI_CHANNEL" "11" "Wave 24B Trial E2 Wi-Fi Fix: invalid non-1/6/11 channel fails closed to Ch 11"
assert_eq "$MZD_WIFI_CHANNEL_EXPLICIT" "0" "Wave 24B Trial E2 Wi-Fi Fix: invalid wifi_channel leaves MZD_WIFI_CHANNEL_EXPLICIT=0"
assert_eq "$MZD_WIFI_AUTO_CHANNEL" "0" "Wave 24B Trial E2 Wi-Fi Fix: non-0/1 wifi_auto_channel fails closed to default 0"

# 18c-3: configure_wlan0_ipv6_nodad writes 0 strictly to all 5 wlan0 IPv6 DAD knobs
W2_IPV6_DIR="${TMP_ROOT}/w2-ipv6-wlan0"
mkdir -p "$W2_IPV6_DIR"
for k in disable_ipv6 accept_dad dad_transmits enhanced_dad autoconf; do
    printf '1\n' > "${W2_IPV6_DIR}/${k}"
done
configure_wlan0_ipv6_nodad "$W2_IPV6_DIR"
W2_NODAD_OK=1
for k in disable_ipv6 accept_dad dad_transmits enhanced_dad autoconf; do
    v=$(cat "${W2_IPV6_DIR}/${k}" 2>/dev/null || echo "err")
    [ "$v" = "0" ] || W2_NODAD_OK=0
done
assert_eq "$W2_NODAD_OK" "1" "Wave2 Fast-Boot: configure_wlan0_ipv6_nodad sets disable_ipv6/accept_dad/dad_transmits/enhanced_dad/autoconf=0"

# 18c-4: generate_udhcpd_conf validates, deduplicates, caps static_lease entries & rejects symlinks
W2_BASE_CONF="${TMP_ROOT}/w2-base-udhcpd.conf"
cat > "$W2_BASE_CONF" << 'EOF'
interface wlan0
start 192.168.100.100
end 192.168.100.200
opt subnet 255.255.255.0
opt lease 86400
lease_file /var/lib/misc/udhcpd.leases
static_lease 00:11:22:33:44:55 192.168.100.199
EOF
W2_LEASES="${TMP_ROOT}/w2-dhcp-leases.txt"
cat > "$W2_LEASES" << 'EOF'
# comment line
02:00:5E:00:53:F8 192.168.100.103
02:00:5e:00:53:f8 192.168.100.104
02:aa:bb:cc:dd:01 192.168.100.103
02:aa:bb:cc:dd:02 192.168.100.105
01:00:5e:00:00:fb 192.168.100.106
00:00:00:00:00:00 192.168.100.107
02:aa:bb:cc:dd:03 192.168.100.1
02:aa:bb:cc:dd:04 192.168.100.201
02:aa:bb:cc:dd:05 198.51.100.5
EOF
W2_OUT_CONF="${TMP_ROOT}/w2-runtime-udhcpd.conf"
generate_udhcpd_conf "$W2_OUT_CONF" "$W2_LEASES" "$W2_BASE_CONF" 8
W2_STATIC_LINES=$(grep -E '^static_lease ' "$W2_OUT_CONF" || true)
W2_EXPECTED_STATIC=$(printf 'static_lease 02:00:5e:00:53:f8 192.168.100.103\nstatic_lease 02:aa:bb:cc:dd:02 192.168.100.105')
assert_eq "$W2_STATIC_LINES" "$W2_EXPECTED_STATIC" \
    "Wave2 Fast-Boot: generate_udhcpd_conf normalizes MACs, deduplicates MAC+IP, and drops multicast/zero/out-of-pool entries"
if grep -Fq 'auto_time 15' "$W2_OUT_CONF" && grep -Fq 'pidfile /run/mzd-init/udhcpd.pid' "$W2_OUT_CONF"; then
    pass "Wave2 Fast-Boot: generate_udhcpd_conf injects auto_time 15 & pidfile /run/mzd-init/udhcpd.pid"
else
    fail "Wave2 Fast-Boot: generate_udhcpd_conf missing auto_time 15 or pidfile"
fi

W2_SYM_LEASES="${TMP_ROOT}/w2-dhcp-leases-sym.txt"
ln -sf "$W2_LEASES" "$W2_SYM_LEASES"
W2_OUT_SYM="${TMP_ROOT}/w2-runtime-udhcpd-sym.conf"
generate_udhcpd_conf "$W2_OUT_SYM" "$W2_SYM_LEASES" "$W2_BASE_CONF" 8
W2_SYM_STATIC=$(grep -E '^static_lease ' "$W2_OUT_SYM" || true)
assert_eq "$W2_SYM_STATIC" "" "Wave2 Fast-Boot: generate_udhcpd_conf refuses symlinked dhcp-leases.txt fail-closed"

# 18c-5: udhcpd_fast_args detects BusyBox `-a MSEC` capability cleanly
W2_MOCK_UDHCPD_NEW="${TMP_ROOT}/w2-udhcpd-new"
cat > "$W2_MOCK_UDHCPD_NEW" << 'EOF'
#!/bin/sh
echo "Usage: udhcpd [-fS] [-I ADDR] [-a MSEC] [CONFFILE]" >&2
EOF
chmod +x "$W2_MOCK_UDHCPD_NEW"
assert_eq "$(udhcpd_fast_args "$W2_MOCK_UDHCPD_NEW")" "-a 0" \
    "Wave2 Fast-Boot: udhcpd_fast_args emits '-a 0' when BusyBox udhcpd advertises -a"

W2_MOCK_UDHCPD_OLD="${TMP_ROOT}/w2-udhcpd-old"
cat > "$W2_MOCK_UDHCPD_OLD" << 'EOF'
#!/bin/sh
echo "Usage: udhcpd [-fS] [-I ADDR] [CONFFILE]" >&2
EOF
chmod +x "$W2_MOCK_UDHCPD_OLD"
assert_eq "$(udhcpd_fast_args "$W2_MOCK_UDHCPD_OLD")" "" \
    "Wave2 Fast-Boot: udhcpd_fast_args returns empty cleanly when BusyBox udhcpd lacks -a"

# 18d: supervise.sh crash archives on non-zero exit (never overwritten across rapid restarts)
D7_CRASH_DIR="${TMP_ROOT}/d7-crashes"
D7_SUP_RUN="${TMP_ROOT}/d7-sup-run"
D7_SUP_LOG="${TMP_ROOT}/d7-sup.log"
mkdir -p "$D7_CRASH_DIR" "$D7_SUP_RUN"
cat > "${TMP_ROOT}/d7-mock-dmesg.sh" << 'EOF'
#!/bin/sh
echo "[   12.345] MOCK_DMESG_LINE_FOR_CRASH_ARCHIVE"
EOF
chmod +x "${TMP_ROOT}/d7-mock-dmesg.sh"
MZD_SUPERVISE_RUN_DIR="$D7_SUP_RUN" \
MZD_SUPERVISE_CRASH_DIR="$D7_CRASH_DIR" \
MZD_SUPERVISE_DMESG_CMD="${TMP_ROOT}/d7-mock-dmesg.sh" \
MZD_SUPERVISE_MAX_RESTARTS=2 \
MZD_SUPERVISE_BACKOFF_MAX=1 \
    sh "${INIT_DIR}/supervise.sh" d7-vpu "$D7_SUP_LOG" 65536 -- /bin/sh -c 'echo "VPU_FATAL_BOOM"; exit 42' >/dev/null 2>&1
D7_CR_COUNT=$(ls -1 "${D7_CRASH_DIR}"/crash-d7-vpu-*.txt 2>/dev/null | wc -l | tr -d ' \t\r\n')
D7_CR_FIRST=$(ls -1 "${D7_CRASH_DIR}"/crash-d7-vpu-*.txt 2>/dev/null | head -n 1 || true)
if [ "$D7_CR_COUNT" -eq 2 ] \
    && [ -n "$D7_CR_FIRST" ] \
    && grep -Fq 'CRASH_ARCHIVE: service=d7-vpu' "$D7_CR_FIRST" \
    && grep -Fq 'exit_code=42' "$D7_CR_FIRST" \
    && grep -Fq 'VPU_FATAL_BOOM' "$D7_CR_FIRST" \
    && grep -Fq 'MOCK_DMESG_LINE_FOR_CRASH_ARCHIVE' "$D7_CR_FIRST"; then
    pass "Drive #7: supervise.sh preserves distinct crash archives (rc + log tail + dmesg tail) on repeated non-zero exits"
else
    fail "Drive #7: supervise.sh crash archive failed (count=${D7_CR_COUNT}, first=${D7_CR_FIRST})"
fi

# Clean rc=0 exit must NOT create a crash archive
D7_CLEAN_CR="${TMP_ROOT}/d7-clean-crashes"
mkdir -p "$D7_CLEAN_CR"
MZD_SUPERVISE_RUN_DIR="$D7_SUP_RUN" \
MZD_SUPERVISE_CRASH_DIR="$D7_CLEAN_CR" \
MZD_SUPERVISE_MAX_RESTARTS=1 \
    sh "${INIT_DIR}/supervise.sh" d7-ok "${TMP_ROOT}/d7-ok.log" 65536 -- /bin/sh -c 'exit 0' >/dev/null 2>&1
if [ -z "$(ls -1 "${D7_CLEAN_CR}"/crash-*.txt 2>/dev/null || true)" ]; then
    pass "Drive #7: supervise.sh does NOT emit crash archive on clean rc=0 exit"
else
    fail "Drive #7: supervise.sh unexpectedly emitted crash archive on rc=0 exit"
fi

# 18e: drive-diag.sh per-boot rotation (boot-001..boot-004 keeping max 3), 4 MiB retention,
#      telemetry.jsonl JSON validity (all 24 fields), zero I2C/BT hammering on periodic ticks,
#      first-audio heavy probe, and immediate crash archive flush!
D7_USB="${TMP_ROOT}/d7-usb"
D7_LOGS="${TMP_ROOT}/d7-logs"
D7_RUN="${TMP_ROOT}/d7-run"
D7_WLCORE="${TMP_ROOT}/d7-wlcore"
D7_THERM="${TMP_ROOT}/d7-thermal"
D7_PCM="${TMP_ROOT}/d7-pcm-status"
D7_AUTOCH="${TMP_ROOT}/d7-wifi-auto-channel"
D7_WIFICH="${TMP_ROOT}/d7-wifi-channel"
D7_CODEC_CNT="${TMP_ROOT}/d7-codec-count"
mkdir -p "$D7_USB" "$D7_LOGS" "$D7_RUN" "${D7_WLCORE}/phy0/wlcore"
: > "${D7_USB}/MZD_DRIVE_DIAG"
echo "WIFI_AUTO_CHANNEL: selected=11 ch1=2/-55 ch6=2/-55 ch11=0/none elapsed_ms=185" > "$D7_AUTOCH"
echo "11" > "$D7_WIFICH"
echo "54321" > "$D7_THERM"
echo "state: PREPARED" > "$D7_PCM"
echo "1234" > "${D7_RUN}/mzdd.pid"
echo "5678" > "${D7_RUN}/mzd-vpu.pid"
echo "9999" > "${D7_RUN}/supervise-mzdd.pid"
echo "17" > "${D7_WLCORE}/phy0/wlcore/retry_count"
echo "2" > "${D7_WLCORE}/phy0/wlcore/excessive_retries"
cat > "${D7_WLCORE}/phy0/wlcore/driver_state" << 'EOF'
tx_blocks_available = 40
sg_enabled = 1
ap_fw_ps_map = 0x0
recovery_count = 0
EOF
cat > "${TMP_ROOT}/d7-mock-iw.sh" << 'EOF'
#!/bin/sh
if [ "$3" = "info" ]; then
    echo "Interface wlan0"
    echo "	channel 11 (2462 MHz), width: 20 MHz, center1: 2462 MHz"
    echo "	txpower 20.00 dBm"
elif [ "$3" = "station" ]; then
    echo "Station 02:00:5e:00:53:71 (on wlan0)"
    echo "	inactive time:	30 ms"
    echo "	rx packets:	21815"
    echo "	tx packets:	8712"
    echo "	tx retries:	26"
    echo "	tx failed:	1"
    echo "	rx drop misc:	0"
    echo "	signal avg:	-50 dBm"
    echo "	rx bitrate:	52.0 MBit/s MCS 5"
fi
EOF
cat > "${TMP_ROOT}/d7-mock-ssi1.sh" << 'EOF'
#!/bin/sh
echo "SCR(0x02028010)=0x0000105b STCR(0x0202801c)=0x0000028d SRCR(0x02028020)=0x0000020d CCM_CCGR5=0x000c0000"
EOF
cat > "${TMP_ROOT}/d7-mock-codec-cnt.sh" << EOF
#!/bin/sh
echo x >> "${D7_CODEC_CNT}"
echo "00: 00 00 00 10 04"
EOF
chmod +x "${TMP_ROOT}/d7-mock-iw.sh" "${TMP_ROOT}/d7-mock-ssi1.sh" "${TMP_ROOT}/d7-mock-codec-cnt.sh"

# Write a >512 KiB (700 KiB) cprxd.log to verify 4 MiB unclipped copy (start & end markers preserved!)
python3 - "${D7_LOGS}/cprxd.log" << 'PYEOF'
import sys
with open(sys.argv[1], "w") as f:
    f.write("D7_START_MINUTE_ZERO\n")
    f.write(("A" * 1023 + "\n") * 700)
    f.write("D7_END_HOUR_THREE\n")
PYEOF

# Run 4 simulated boots with MAX_BOOTS=3 -> boot-001 must be pruned, boot-002..004 kept!
for b_i in 1 2 3 4; do
    rm -f "${TMP_ROOT}/d7-telem-${b_i}.jsonl"
    MZD_CMUBOOT_LOCK_DIR="${TMP_ROOT}/d7.lock" \
    MZD_DIAG_STAGE_DIR="${TMP_ROOT}/d7-stage" \
    MZD_DIAG_ADV_LOG="${TMP_ROOT}/d7-adv-${b_i}.log" \
    MZD_DIAG_HEAVY_CAM="${TMP_ROOT}/d7-hcam-${b_i}.txt" \
    MZD_DIAG_HEAVY_HW="${TMP_ROOT}/d7-hhw-${b_i}.txt" \
    MZD_DIAG_TELEM_LOG="${TMP_ROOT}/d7-telem-${b_i}.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/d7-no-rev" \
    MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/d7-no-g43" \
    MZD_DIAG_SHM_CAM="${TMP_ROOT}/d7-no-shm" \
    MZD_DIAG_LOG_SRC_DIR="$D7_LOGS" \
    MZD_DIAG_RUN_DIR="$D7_RUN" \
    MZD_DIAG_IW_CMD="${TMP_ROOT}/d7-mock-iw.sh" \
    MZD_DIAG_WLCORE_ROOT="$D7_WLCORE" \
    MZD_DIAG_WIFI_AUTO_CH_LOG="$D7_AUTOCH" \
    MZD_DIAG_WIFI_CH_FILE="$D7_WIFICH" \
    MZD_DIAG_SSI1_REGS_CMD="${TMP_ROOT}/d7-mock-ssi1.sh" \
    MZD_DIAG_THERMAL_FILE="$D7_THERM" \
    MZD_DIAG_PCM_STATUS_FILE="$D7_PCM" \
    MZD_DIAG_CODEC_I2CDUMP_CMD="${TMP_ROOT}/d7-mock-codec-cnt.sh" \
    MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
    MZD_DIAG_MAX_BOOTS=3 \
        sh "${INIT_DIR}/drive-diag.sh" --dir "$D7_USB" --once >/dev/null 2>&1
done

D7_LOGS_ROOT="${D7_USB}/mzd-drive-logs"
if [ ! -d "${D7_LOGS_ROOT}/boot-001" ] \
    && [ -d "${D7_LOGS_ROOT}/boot-002" ] \
    && [ -d "${D7_LOGS_ROOT}/boot-003" ] \
    && [ -d "${D7_LOGS_ROOT}/boot-004" ] \
    && [ -f "${D7_LOGS_ROOT}/latest/telemetry.jsonl" ]; then
    pass "Drive #7: drive-diag.sh creates monotonic boot-<NNN>/ folders, prunes oldest beyond max_boots & updates latest/"
else
    fail "Drive #7: per-boot rotation failed: $(ls -1 "$D7_LOGS_ROOT" 2>/dev/null || true)"
fi

if grep -Fq 'D7_START_MINUTE_ZERO' "${D7_LOGS_ROOT}/boot-004/logs/cprxd.log" 2>/dev/null \
    && grep -Fq 'D7_END_HOUR_THREE' "${D7_LOGS_ROOT}/boot-004/logs/cprxd.log" 2>/dev/null \
    && grep -Fq 'WIFI_AUTO_CHANNEL: selected=11' "${D7_LOGS_ROOT}/boot-004/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'SCR(0x02028010)=0x0000105b' "${D7_LOGS_ROOT}/boot-004/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'excessive_retries = 2' "${D7_LOGS_ROOT}/boot-004/bt-wifi-alsa.txt" 2>/dev/null; then
    pass "Drive #7: drive-diag.sh preserves >512 KiB (4 MiB cap) service logs + WIFI_AUTO_CHANNEL + SSI1 regs + wlcore stats"
else
    fail "Drive #7: drive-diag.sh clipped 700 KiB log or missed Drive #7 bt-wifi-alsa.txt sections"
fi

if python3 - "${D7_LOGS_ROOT}/boot-004/telemetry.jsonl" << 'PYEOF'
import json, sys
lines = [l.strip() for l in open(sys.argv[1]) if l.strip()]
assert len(lines) >= 1, "empty telemetry.jsonl"
row = json.loads(lines[-1])
expected_keys = {
    "uptime_s", "ch", "txpower", "rssi_avg", "rx_bitrate", "tx_pkts", "tx_retries",
    "tx_failed", "rx_pkts", "rx_drop", "inactive_ms", "wl_retries", "wl_exc",
    "ap_fw_ps", "sg_coex", "wl_recovery", "tx_blocks", "load1", "mem_free_mb",
    "soc_temp_mc", "ssi1_scr", "ssi1_stcr", "ssi1_srcr", "service_pids",
}
missing = expected_keys - set(row.keys())
assert not missing, f"missing keys: {missing}"
assert row["ch"] == 11, row["ch"]
assert row["txpower"] == 20.0, row["txpower"]
assert row["rssi_avg"] == -50, row["rssi_avg"]
assert row["rx_bitrate"] == "52.0 MBit/s MCS 5", row["rx_bitrate"]
assert row["tx_pkts"] == 8712 and row["tx_retries"] == 26 and row["tx_failed"] == 1
assert row["rx_pkts"] == 21815 and row["rx_drop"] == 0 and row["inactive_ms"] == 30
assert row["wl_retries"] == 17 and row["wl_exc"] == 2
assert row["ap_fw_ps"] == "0x0" and row["sg_coex"] == 1 and row["wl_recovery"] == 0 and row["tx_blocks"] == 40
assert row["soc_temp_mc"] == 54321
assert row["ssi1_scr"] == "0x0000105b" and row["ssi1_stcr"] == "0x0000028d" and row["ssi1_srcr"] == "0x0000020d"
assert row["service_pids"].get("mzdd") == 1234
assert row["service_pids"].get("mzd-vpu") == 5678
assert "supervise-mzdd" not in row["service_pids"]
PYEOF
then
    pass "Drive #7: telemetry.jsonl parses as strict JSON with all 24 flight-recorder fields accurate"
else
    fail "Drive #7: telemetry.jsonl validation failed: $(cat "${D7_LOGS_ROOT}/boot-004/telemetry.jsonl" 2>/dev/null || true)"
fi

# Verify daemon mode: ZERO periodic I2C hammering across multiple telemetry/flush ticks,
# ONCE-only heavy probe on first PCM RUNNING, and immediate crash archive flush!
mkdir -p "${TMP_ROOT}/d7-bin"
cat > "${TMP_ROOT}/d7-bin/usleep" << 'EOF'
#!/bin/sh
sleep 0.05
EOF
chmod +x "${TMP_ROOT}/d7-bin/usleep"
rm -f "$D7_CODEC_CNT" "${TMP_ROOT}/d7-daemon-telem.jsonl"
echo "state: PREPARED" > "$D7_PCM"
PATH="${TMP_ROOT}/d7-bin:${PATH}" \
MZD_CMUBOOT_LOCK_DIR="${TMP_ROOT}/d7.lock" \
MZD_DIAG_STAGE_DIR="${TMP_ROOT}/d7-dstage" \
MZD_DIAG_ADV_LOG="${TMP_ROOT}/d7-dadv.log" \
MZD_DIAG_HEAVY_CAM="${TMP_ROOT}/d7-dhcam.txt" \
MZD_DIAG_HEAVY_HW="${TMP_ROOT}/d7-dhhw.txt" \
MZD_DIAG_TELEM_LOG="${TMP_ROOT}/d7-daemon-telem.jsonl" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/d7-no-rev" \
MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/d7-no-g43" \
MZD_DIAG_SHM_CAM="${TMP_ROOT}/d7-no-shm" \
MZD_DIAG_LOG_SRC_DIR="$D7_LOGS" \
MZD_DIAG_RUN_DIR="$D7_RUN" \
MZD_DIAG_IW_CMD="${TMP_ROOT}/d7-mock-iw.sh" \
MZD_DIAG_WLCORE_ROOT="$D7_WLCORE" \
MZD_DIAG_WIFI_AUTO_CH_LOG="$D7_AUTOCH" \
MZD_DIAG_WIFI_CH_FILE="$D7_WIFICH" \
MZD_DIAG_SSI1_REGS_CMD="${TMP_ROOT}/d7-mock-ssi1.sh" \
MZD_DIAG_THERMAL_FILE="$D7_THERM" \
MZD_DIAG_PCM_STATUS_FILE="$D7_PCM" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${TMP_ROOT}/d7-mock-codec-cnt.sh" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
MZD_DIAG_POLL_US=50000 \
MZD_DIAG_TELEM_TICKS=2 \
MZD_DIAG_FLUSH_TICKS=4 \
MZD_DIAG_MAX_BOOTS=5 \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$D7_USB" >/dev/null 2>&1 &
D7_PID=$!
for _w in $(seq 1 30); do
    TELEM_ROWS_MID=$(wc -l < "${TMP_ROOT}/d7-daemon-telem.jsonl" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    [ "${TELEM_ROWS_MID:-0}" -ge 2 ] && break
    sleep 0.1
done
CODEC_AFTER_TICKS=$(wc -l < "$D7_CODEC_CNT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
TELEM_ROWS_MID=$(wc -l < "${TMP_ROOT}/d7-daemon-telem.jsonl" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
# Trigger first CarPlay audio active + new crash archive!
echo "state: RUNNING" > "$D7_PCM"
echo "CRASH_ARCHIVE: service=mzd-vpu exit_code=139" > "${D7_LOGS}/crash-mzd-vpu-99.txt"
for _w in $(seq 1 20); do
    CODEC_AFTER_AUDIO=$(wc -l < "$D7_CODEC_CNT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    [ "${CODEC_AFTER_AUDIO:-0}" -ge 2 ] && break
    sleep 0.1
done
CODEC_AFTER_AUDIO=$(wc -l < "$D7_CODEC_CNT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
kill -TERM "$D7_PID" 2>/dev/null || true
wait "$D7_PID" 2>/dev/null || true

if [ "$CODEC_AFTER_TICKS" -eq 1 ] \
    && [ "$TELEM_ROWS_MID" -ge 2 ] \
    && [ "$CODEC_AFTER_AUDIO" -eq 2 ] \
    && [ -f "${D7_LOGS_ROOT}/boot-005/logs/crash-mzd-vpu-99.txt" ] \
    && [ -f "${D7_LOGS_ROOT}/latest/logs/crash-mzd-vpu-99.txt" ]; then
    pass "Drive #7: zero periodic I2C hammering (1x boot, 1x first-audio), continuous telemetry rows & immediate crash flush"
else
    fail "Drive #7: daemon telemetry/heavy-probe gating failed (codec_ticks=${CODEC_AFTER_TICKS}, telem_mid=${TELEM_ROWS_MID}, codec_audio=${CODEC_AFTER_AUDIO})"
fi

# 18f: greenlight-v4l2-cam unified monotonic timestamps + untouched restart_stream() on adv7182_in_lock
if grep -Fq 'static void cam_log(' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq '[%llu.%03llu] %s' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq 'restart_stream(fd, nbufs, "adv7182_in_lock")' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c"; then
    pass "Drive #7: greenlight-v4l2-cam uses unified CLOCK_MONOTONIC cam_log() and preserves adv7182_in_lock resync"
else
    fail "Drive #7: greenlight-v4l2-cam missing monotonic cam_log() or adv7182_in_lock resync"
fi

# ---------------------------------------------------------------------------
# 19. Drive #9: Patch 0014 wlcore AP CAM + Open Connect hostapd & TCP Parity
# ---------------------------------------------------------------------------
echo "[17/18] Drive #9 Patch 0014 wlcore AP CAM & Open Connect Wi-Fi/TCP Parity"

P0014="${REPO_DIR}/bsp/mazda-gen1/patches/0014-wlcore-ap-sleep-auth-cam.patch"
if [ -f "$P0014" ] \
    && grep -Fq 'wl1271_acx_sleep_auth(wl, WL1271_PSM_CAM);' "$P0014" \
    && grep -Fq '0014-wlcore-ap-sleep-auth-cam.patch' "${BUILD_ALL[@]}" \
    && grep -Fq 'PATCH_GATE_VIOLATION: 0014' "${BUILD_ALL[@]}"; then
    pass "Drive #9: Patch 0014 forces AP WL1271_PSM_CAM (sleep_auth=0) & wired into build-cmu-image.sh fail-closed gate"
else
    fail "Drive #9: Patch 0014 or build-cmu-image.sh fail-closed gate missing!"
fi

# ===========================================================================
# GOLDEN RF/AP & IRQ INVARIANT GATE (Wave 24B Trial E2 — Empirically Proven Bench A/B:
# Ch 11 + interworking=1 + mmc1=CPU0)
# WARNING: NEVER alter ANY hostapd RF/AP, 802.11u interworking, default
# channel, sysctl, or IRQ affinity parameter locked below without a
# single-variable live Mazda i.MX6Q + WL1285Q silicon A/B proof receipt!
# ===========================================================================
if grep -Fq 'interworking=1' "${INIT_ALL[@]}" \
    && grep -Fq 'internet=0' "${INIT_ALL[@]}" \
    && grep -Fq 'asra=0' "${INIT_ALL[@]}" \
    && grep -Fq 'esr=0' "${INIT_ALL[@]}" \
    && grep -Fq 'uesa=0' "${INIT_ALL[@]}" \
    && grep -Fq 'venue_group=10' "${INIT_ALL[@]}" \
    && grep -Fq 'venue_type=1' "${INIT_ALL[@]}" \
    && grep -Fq 'access_network_type=4' "${INIT_ALL[@]}" \
    && grep -Fq 'beacon_int=40' "${INIT_ALL[@]}" \
    && ! grep -Fq 'beacon_int=20' "${INIT_ALL[@]}" \
    && grep -Fq 'uapsd_advertisement_enabled=0' "${INIT_ALL[@]}" \
    && ! grep -Fq 'uapsd_advertisement_enabled=1' "${INIT_ALL[@]}" \
    && awk '
        /iw dev wlan0 set power_save off/ && !seen_hostapd { pre_ps = 1 }
        /\/usr\/sbin\/hostapd -B/ { seen_hostapd = 1 }
        END { exit (!pre_ps && seen_hostapd) ? 0 : 1 }
    ' "${INIT_DIR}/lib-init-radio.sh" \
    && grep -Fq 'ap_max_inactivity=120' "${INIT_ALL[@]}" \
    && grep -Fq 'disassoc_low_ack=0' "${INIT_ALL[@]}" \
    && ! grep -Fq 'disassoc_low_ack=1' "${INIT_ALL[@]}" \
    && grep -Fq 'wpa_group_rekey=86400' "${INIT_ALL[@]}" \
    && grep -Fq 'tx_queue_data0_aifs=1' "${INIT_ALL[@]}" \
    && grep -Fq 'tx_queue_data1_aifs=1' "${INIT_ALL[@]}" \
    && grep -Fq 'tx_queue_data2_cwmax=63' "${INIT_ALL[@]}" \
    && grep -Fq 'wmm_enabled=1' "${INIT_ALL[@]}" \
    && grep -Fq 'ieee80211n=1' "${INIT_ALL[@]}" \
    && grep -Fq 'dtim_period=1' "${INIT_ALL[@]}" \
    && grep -Fq 'channel=${WIFI_CH}' "${INIT_ALL[@]}" \
    && grep -Fq 'WIFI_CH="11"' "${INIT_ALL[@]}" \
    && ! grep -Fq 'WIFI_CH="6"' "${INIT_ALL[@]}" \
    && grep -Fq 'MZD_WIFI_CHANNEL="11"' "${FAST_ALL[@]}" \
    && ! grep -Fq 'MZD_WIFI_CHANNEL="6"' "${FAST_ALL[@]}" \
    && ! grep -Fq 'selected=6' "${INIT_ALL[@]}" \
    && ! grep -Fq 'selected=6' "${RT_ALL[@]}" \
    && grep -Fq 'tcp_low_latency 1' "${INIT_ALL[@]}" \
    && grep -Fq 'tcp_rmem "4096 262144 1048576"' "${INIT_ALL[@]}" \
    && grep -Fq 'tcp_wmem "4096 65536 770048"' "${INIT_ALL[@]}"; then
    pass "Wave 24B Trial E2 Golden RF/AP Invariant: /init enforces 802.11u interworking=1 (internet=0/asra=0/esr=0/uesa=0/venue=10:1/ant=4), default Ch 11 (zero Ch 6 defaults/fallbacks), beacon_int=40, uapsd=0, zero pre-hostapd iw power_save off, AP EDCA tx_queue_data*, wpa_group_rekey=86400, tcp_low_latency=1, and bounded tcp_rmem/wmem"
else
    fail "Wave 24B Trial E2 Golden RF/AP Invariant: /init hostapd/sysctl/channel template violated golden RF/AP gate!"
fi

if ! grep -Fq 'cur_rev=$(read_reverse_state)' "${DIAG_ALL[@]}" \
    && grep -Fq 'is_reverse_fast_active' "${DIAG_ALL[@]}" \
    && grep -Fq 'rev_exit_heavy_done' "${DIAG_ALL[@]}" \
    && grep -Fq 'POLL_INTERVAL_US="${MZD_DIAG_POLL_US:-500000}"' "${DIAG_ALL[@]}"; then
    pass "Wave 20A: drive-diag.sh uses zero-fork steady-state Reverse poll, 500 ms interruptible cadence, & 1x-per-boot deferred reverse_exit heavy snapshot"
else
    fail "Wave 20A: drive-diag.sh fork-storm / deferred reverse_exit guard missing!"
fi

