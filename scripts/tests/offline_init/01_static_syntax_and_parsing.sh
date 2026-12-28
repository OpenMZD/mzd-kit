#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Syntax, static security audit, cmdline/timezone/PSK/BT-MAC parsing & USB discovery.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 1. Syntax & Static Production-Security Audit
# ---------------------------------------------------------------------------
echo "[1/18] POSIX sh / bash syntax & static security audit"
for f in "${INIT_DIR}/init" "${INIT_DIR}"/*.sh "${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"; do
    if sh -n "$f"; then pass "sh -n $(basename "$f")"; else fail "sh -n $(basename "$f")"; fi
done
_bsp_bash_ok=1
for _bf in "${BUILD_ALL[@]}" "${REPO_DIR}/bsp/scripts/build-etnaviv-userspace.sh" "${REPO_DIR}"/bsp/scripts/lib/etnaviv-*.sh "${REPO_DIR}/bsp/scripts/build-slim-radio-userspace.sh"; do
    bash -n "$_bf" || _bsp_bash_ok=0
done
if [ "$_bsp_bash_ok" -eq 1 ]; then
    pass "bash -n build-base-image.sh, build-etnaviv-userspace.sh, bsp/scripts/lib/*.sh & build-slim-radio-userspace.sh"
else
    fail "bash -n failed on one or more bsp/scripts/*.sh files"
fi

if grep -Eq 'greenlight\.(bench|telnet|bench_gps)=1' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"; then
    fail "tracked DTS must NOT enable bench/telnet/bench_gps flags"
else
    pass "tracked DTS contains zero bench/telnet/bench_gps bootargs"
fi

if grep -hEv '^[[:space:]]*#' "${INIT_ALL[@]}" | grep -Fq 'CST6CDT'; then
    fail "/init must NOT hardcode CST6CDT"
else
    pass "/init does not hardcode Madison CST6CDT timezone"
fi

# P0-3 static guard: /init must NEVER invoke telnetd without -b (no 0.0.0.0/wlan0 wildcard bind)
if grep -hEv '^[[:space:]]*#' "${INIT_ALL[@]}" | grep -E '/bin/telnetd[[:space:]]+-' | grep -Fv -- '--help' | grep -Fv -- ' -b ' >/dev/null; then
    fail "/init invokes telnetd without explicit -b bind flag"
else
    pass "P0-3: /init never invokes telnetd without explicit -b eth0 bind"
fi

# P2-4 static guard: build-cmu-image.sh production DTB gate blocks greenlight.bench_overlay=1
if grep -Fq 'greenlight.bench_overlay=1' "${BUILD_ALL[@]}"; then
    pass "P2-4: production DTB security gate forbids greenlight.bench_overlay=1"
else
    fail "P2-4: production DTB security gate missing greenlight.bench_overlay=1"
fi

# Real-silicon HIL polish guards: no obsolete Linux 6.x tcp_thin_dupack & bench-e2e.sh VPU/UI_FPS checks
if grep -Fq 'tcp_thin_dupack' "${INIT_ALL[@]}"; then
    fail "/init must not write obsolete Linux 6.x-removed tcp_thin_dupack sysctl"
else
    pass "/init omits obsolete tcp_thin_dupack sysctl and guards sysctl writes"
fi

# Milestone #2 Phase 1 (#41) + Drive #7 quiet-channel scan & CarPlay contract static guards
# Avoid `grep -Fq` after pipe under `set -o pipefail` (GNU grep SIGPIPE when match appears early in init).
INIT_NONCOMMENT=$(grep -hEv '^[[:space:]]*#' "${INIT_ALL[@]}" || true)
if printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'iw dev wlan0 scan' >/dev/null \
    && ! printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'iw dev wlan0 scan freq' >/dev/null \
    && printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'ip link set wlan0 down' >/dev/null \
    && printf '%s\n' "$INIT_NONCOMMENT" | grep -F 'iw dev wlan0 set type __ap' >/dev/null; then
    pass "Drive #7: /init runs full 2.4 GHz pre-hostapd scan then cleanly brings wlan0 down before __ap"
else
    fail "Drive #7: /init must run full 'iw dev wlan0 scan' (not freq-filtered) and bring wlan0 down before set type __ap"
fi

if printf '%s\n' "$INIT_NONCOMMENT" | grep -Eq '(^|[[:space:]])nice -n'; then
    fail "/init must NOT wrap greenlight-recorder in BusyBox 'nice -n' (missing applet crash-loop)"
else
    pass "#41: /init invokes greenlight-recorder directly without BusyBox nice"
fi

CPRXD_HOOK="${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"
if grep -Fq 'launch_mzd_services' "${INIT_ALL[@]}" \
    && grep -Fq 'vault-unpack --phys 0x37ff2000 --scrub' "${INIT_ALL[@]}" \
    && [ -f "$CPRXD_HOOK" ] \
    && grep -Fq 'export CPRX_RUN_DIR=/run/cprxd' "$CPRXD_HOOK" \
    && grep -Fq -- '--vpu-sock /run/mzd/vpu-stream.sock' "$CPRXD_HOOK" \
    && grep -Fq -- '--bt-coex-path=none' "$CPRXD_HOOK"; then
    pass "Fork B: /init delegates sidecars to /etc/mzd/services.d/*.sh, unpacks 0x37ff2000 vault, and cprxd layer uses /run/cprxd + --bt-coex-path=none"
else
    fail "Fork B: /init missing launch_mzd_services / vault-unpack or cprxd sidecar hook missing /run/cprxd / --bt-coex-path=none contract"
fi

if grep -Fq 'greenlight,inplace-zreladdr;' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'greenlight-vault@37ff2000' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'startup-delay-us = <70000>;' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'quiet clk_ignore_unused rdinit=/init' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"; then
    pass "#41: DTS has quiet bootargs, inplace-zreladdr, vault@37ff2000, and 70 ms reg_wl12xx delay"
else
    fail "#41: DTS missing fast-boot/vault/inplace-zreladdr properties"
fi

if grep -Fq 'CONFIG_KERNEL_LZ4=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_INITRAMFS_COMPRESSION_NONE=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_API=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq '# CONFIG_CRYPTO_DEV_FSL_CAAM_RNG_TEST is not set' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment"; then
    pass "#41: kernel.fragment enables single-pass LZ4 + CAAM TRNG (with RNG_TEST disabled)"
else
    fail "#41: kernel.fragment missing LZ4 or CAAM TRNG settings"
fi

if grep -Fq 'compatible = "ti,wl1285-st";' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'IMX6QDL_CLK_CKO1_SEL' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'IMX6QDL_CLK_CKO1' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && grep -Fq 'IMX6QDL_CLK_CKIL' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" \
    && ! grep -Ev '^[[:space:]]*(\*|/\*)' "${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts" | grep -Fq '"ext_clock"'; then
    pass "#41 P0-1: DTS configures ti,wl1285-st serdev BT (without shared ext_clock) and 32.768 kHz CKO1->CKIL SLOW_CLK"
else
    fail "#41 P0-1: DTS missing ti,wl1285-st serdev node or 32.768 kHz CKO1->CKIL clock assignment"
fi

if grep -Fq 'CONFIG_SERIAL_DEV_BUS=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_SERIAL_DEV_CTRL_TTYPORT=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_BT_HCIUART_SERDEV=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment" \
    && grep -Fq 'CONFIG_BT_HCIUART_LL=y' "${REPO_DIR}/bsp/mazda-gen1/kernel.fragment"; then
    pass "#41 P0-1: kernel.fragment enables SERIAL_DEV_BUS + BT_HCIUART_SERDEV + BT_HCIUART_LL"
else
    fail "#41 P0-1: kernel.fragment missing BT serdev HCILL config options"
fi

if grep -Fq 'release/mzd-persist /preview/mzd-persist' "${BUILD_ALL[@]}" \
    && grep -Fq 'bt-addr --index 0' "${FAST_ALL[@]}" \
    && grep -Fq '0008-bluetooth-hci-ll-fast-baud-fw-download.patch' "${BUILD_ALL[@]}"; then
    pass "#41/#47/#50: build-base-image.sh stages mzd-persist + 0008 hci_ll patch and lib-boot-fast.sh uses native mzd-carrier bt-addr"
else
    fail "#41/#47/#50: missing mzd-persist, 0008 patch, or native mzd-carrier bt-addr wiring"
fi

if [ ! -e "${REPO_DIR}/bsp/mazda-gen1/patches/0007-bluetooth-hci-ldisc-ti-set-bdaddr.patch" ] \
    && [ ! -e "${INIT_DIR}/bt-fast-connect.sh" ] \
    && ! grep -Fq 'catplay_mfi' "${BUILD_ALL[@]}" \
    && grep -Fq 'wl128x-fw-5-sr.bin' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'wl128x-fw-5-mr.bin' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'mkfifo' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'run_btmgmt' "${RT_ALL[@]}" \
    && ! grep -Fq 'btattach' "${INIT_ALL[@]}" \
    && grep -Fq 'MZD_ENABLE_OPENH264' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp"; then
    pass "Phase 1.5 cuts (#50): 0007/bt-fast-connect/btattach/catplay_mfi/wl128x-mr/run_btmgmt/mkfifo removed, wl128x-sr kept, and OpenH264 optional"
else
    fail "Phase 1.5 cuts (#50): legacy dead code still present, wl128x-sr missing, or OpenH264 not optional"
fi

if grep -Fq 'bsp/daemons/mzd-vpu/mzd_vpu.cpp' "${BUILD_ALL[@]}" \
    && grep -Fq 'bsp/daemons/mzd-cam/mzd_cam.c' "${BUILD_ALL[@]}" \
    && grep -Fq 'pack_mzd_kit_base_tarball' "${BUILD_ALL[@]}"; then
    pass "build-base-image.sh compiles in-tree mzd-vpu/mzd-cam and emits reproducible mzd-kit-base tarballs"
else
    fail "build-base-image.sh missing in-tree mzd-vpu/mzd-cam build or mzd-kit-base tarball emitter"
fi

# ---------------------------------------------------------------------------
# 2. parse_cmdline Fail-Closed Production Defaults & Injection Rejection
# ---------------------------------------------------------------------------
echo "[2/18] parse_cmdline fail-closed security & tz/ip parsing"
run_parse() {
    local line="$1"
    local f="${TMP_ROOT}/cmdline"
    printf '%s\n' "$line" > "$f"
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${f}'; printf '%s|%s|%s|%s|%s\n' \"\$MZD_BENCH\" \"\$MZD_TELNET\" \"\$MZD_TZ_CMDLINE\" \"\$MZD_BENCH_IP\" \"\$MZD_BENCH_GW\""
}

out="$(run_parse "console=ttymxc1,115200 cma=128M loglevel=3 clk_ignore_unused rdinit=/init")"
assert_eq "$out" "0|0|||" "production default cmdline disables bench, telnet and leaves lab endpoints empty"

out="$(run_parse "console=ttymxc1,115200 greenlight.bench=1")"
assert_eq "$out" "1|0|||" "greenlight.bench=1 compat token sets MZD_BENCH=1 without auto-enabling telnet"

out="$(run_parse "console=ttymxc1,115200 mzd.bench=1")"
assert_eq "$out" "1|0|||" "mzd.bench=1 sets MZD_BENCH=1 without auto-enabling telnet"

out="$(run_parse "mzd.bench=true mzd.telnet=yes greenlight.bench=true greenlight.telnet=yes")"
assert_eq "$out" "0|0|||" "non-'1' values fail closed"

out="$(run_parse "mzd.bench=1 mzd.telnet=1 mzd.tz=EST5EDT,M3.2.0,M11.1.0 mzd.bench_ip=192.0.2.22/24 mzd.bench_gw=192.0.2.1")"
assert_eq "$out" "1|1|EST5EDT,M3.2.0,M11.1.0|192.0.2.22/24|192.0.2.1" "explicit mzd.* opt-in tokens parsed accurately"

out="$(run_parse "greenlight.bench=1 greenlight.telnet=1 greenlight.tz=EST5EDT,M3.2.0,M11.1.0 greenlight.bench_ip=192.0.2.22/24 greenlight.bench_gw=192.0.2.1")"
assert_eq "$out" "1|1|EST5EDT,M3.2.0,M11.1.0|192.0.2.22/24|192.0.2.1" "legacy greenlight.* cmdline compat tokens parsed accurately into MZD_*"

out="$(run_parse "mzd.tz=../../etc/passwd mzd.bench_ip=999.0.0.1/24 mzd.bench_gw=999.0.0.1")"
assert_eq "$out" "0|0|||" "malicious tz/ip/gw tokens rejected"

# #41: mzd.verbose=1 / greenlight.verbose=1 fail-closed opt-in check
printf 'console=ttymxc1,115200 quiet\n' > "${TMP_ROOT}/cmdline_v0"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_v0'; printf '%s' \"\$MZD_VERBOSE\"")" "0" "#41: MZD_VERBOSE defaults to 0 under quiet production cmdline"
printf 'console=ttymxc1,115200 mzd.verbose=yes\n' > "${TMP_ROOT}/cmdline_vbad"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_vbad'; printf '%s' \"\$MZD_VERBOSE\"")" "0" "#41: non-'1' mzd.verbose fails closed to 0"
printf 'console=ttymxc1,115200 mzd.verbose=1\n' > "${TMP_ROOT}/cmdline_v1"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_v1'; printf '%s' \"\$MZD_VERBOSE\"")" "1" "#41: explicit mzd.verbose=1 sets MZD_VERBOSE=1"
printf 'console=ttymxc1,115200 greenlight.verbose=1\n' > "${TMP_ROOT}/cmdline_v1_compat"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${TMP_ROOT}/cmdline_v1_compat'; printf '%s' \"\$MZD_VERBOSE\"")" "1" "#41: compat greenlight.verbose=1 sets MZD_VERBOSE=1"

# ---------------------------------------------------------------------------
# 3. resolve_timezone & read_wifi_psk (including symlink rejection)
# ---------------------------------------------------------------------------
echo "[3/18] resolve_timezone & read_wifi_psk validation"
DATA_MOCK="${TMP_ROOT}/data"
mkdir -p "${DATA_MOCK}/greenlight-data"

tz_default="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone '' '${DATA_MOCK}'")"
assert_eq "$tz_default" "UTC0" "empty data dir falls back to UTC0"

printf 'PST8PDT,M3.2.0,M11.1.0\n' > "${DATA_MOCK}/greenlight-data/timezone"
tz_data="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone '' '${DATA_MOCK}'")"
assert_eq "$tz_data" "PST8PDT,M3.2.0,M11.1.0" "persisted GL_DATA timezone loaded"

tz_cmd="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone 'UTC+5' '${DATA_MOCK}'")"
assert_eq "$tz_cmd" "UTC+5" "cmdline TZ overrides GL_DATA timezone"

rm -f "${DATA_MOCK}/greenlight-data/timezone"
printf 'EST5EDT\n' > "${TMP_ROOT}/real-tz"
ln -s "${TMP_ROOT}/real-tz" "${DATA_MOCK}/greenlight-data/timezone"
tz_sym="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_timezone '' '${DATA_MOCK}'")"
assert_eq "$tz_sym" "UTC0" "symlinked timezone file rejected"

printf 'MyCarSecretKey2026!\n' > "${DATA_MOCK}/greenlight-data/wifi_psk"
psk_ok="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; read_wifi_psk '${DATA_MOCK}'")"
assert_eq "$psk_ok" "MyCarSecretKey2026!" "valid persisted WPA2 PSK loaded"

printf 'short\n' > "${DATA_MOCK}/greenlight-data/wifi_psk"
psk_bad="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; read_wifi_psk '${DATA_MOCK}'")"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; validate_wifi_psk \"\$1\"" -- "$psk_bad" \
    && [ "$psk_bad" != "short" ] && [ "$psk_bad" != "greenlight2026" ]; then
    pass "too-short WPA2 PSK rejected and replaced by CSPRNG fallback (${#psk_bad} chars)"
else
    fail "invalid fallback WPA2 PSK: '$psk_bad'"
fi
psk_bad_2="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; read_wifi_psk '${DATA_MOCK}'")"
if [ "$psk_bad" != "$psk_bad_2" ]; then
    pass "fallback CSPRNG WPA2 PSKs are unique per invocation"
else
    fail "fallback WPA2 PSK must not be static"
fi

# ---------------------------------------------------------------------------
# 4. Bluetooth MAC validation & GL_DATA / BlueZ paired-device extraction
# ---------------------------------------------------------------------------
echo "[4/18] validate_bt_mac & find_last_paired_bt_mac"
for bad_mac in "" "00:00:00:00:00:00" "ff:ff:ff:ff:ff:ff" "AA:BB:CC:DD:EE" "AA:BB:CC:DD:EE:GG" "AA:BB:CC:DD:EE:FF;id"; do
    if sh -c ". '${INIT_DIR}/lib-runtime.sh'; validate_bt_mac \"\$1\"" -- "$bad_mac"; then
        fail "validate_bt_mac should reject '$bad_mac'"
    else
        pass "validate_bt_mac rejects '$bad_mac'"
    fi
done

# P1-1 regression: pretty-printed multi-line GLP1 (serde_json::to_vec_pretty) with NEWEST listed FIRST!
python3 - "${DATA_MOCK}/greenlight-data/carplay_pairings.glp" << 'PYEOF'
import json, struct, sys
payload = json.dumps({
    "schema_version": 1,
    "controllers": [
        {"controller_id": "alpha-newest-iphone", "bt_mac": "11:22:33:44:55:66", "last_seen_epoch_s": 1799999999},
        {"controller_id": "zeta-old-iphone", "bt_mac": "aa:bb:cc:dd:ee:ff", "last_seen_epoch_s": 100},
        {"controller_id": "z-no-mac", "bt_mac": None, "last_seen_epoch_s": 1800000000},
    ]
}, indent=2).encode("utf-8")
header = b"GLP1" + struct.pack("<II", len(payload), 0x12345678)
with open(sys.argv[1], "wb") as f:
    f.write(header + payload)
PYEOF

found_mac="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${TMP_ROOT}/empty-bluez'")"
assert_eq "$found_mac" "11:22:33:44:55:66" "P1-1: extracts newest last_seen_epoch_s bt_mac from multi-line pretty GLP1 (newest-first)"

# P1-1: fallback to carplay_pairings.glp.bak when primary is missing
mv "${DATA_MOCK}/greenlight-data/carplay_pairings.glp" "${DATA_MOCK}/greenlight-data/carplay_pairings.glp.bak"
found_bak="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${TMP_ROOT}/empty-bluez'")"
assert_eq "$found_bak" "11:22:33:44:55:66" "P1-1: falls back to carplay_pairings.glp.bak when primary absent"
rm -f "${DATA_MOCK}/greenlight-data/carplay_pairings.glp.bak"
BLUEZ_MOCK="${TMP_ROOT}/bluez"
mkdir -p "${BLUEZ_MOCK}/11:22:33:44:55:66/AA:BB:CC:11:22:33" "${BLUEZ_MOCK}/11:22:33:44:55:66/DE:AD:BE:EF:00:01"
printf '[General]\nPaired=false\n' > "${BLUEZ_MOCK}/11:22:33:44:55:66/AA:BB:CC:11:22:33/info"
printf '[General]\nPaired=true\n[LinkKey]\nKey=0123456789ABCDEF\n' > "${BLUEZ_MOCK}/11:22:33:44:55:66/DE:AD:BE:EF:00:01/info"
found_bz="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_bz" "DE:AD:BE:EF:00:01" "falls back to bonded BlueZ /var/lib/bluetooth info file"

# #41: Pre-staged RAM vault /run/mzd-init/last-bt-mac & cprxd bt-last.txt priority + symlink rejection
RUN_MOCK="${TMP_ROOT}/run_mzd_init"
CP_MOCK="${TMP_ROOT}/carplay_state"
mkdir -p "$RUN_MOCK" "$CP_MOCK"
printf 'aa:11:22:33:44:55\n' > "${CP_MOCK}/bt-last.txt"
found_cp="$(MZD_INIT_RUN_DIR="$RUN_MOCK" CPRX_STATE_DIR="$CP_MOCK" sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_cp" "AA:11:22:33:44:55" "#41: cprxd bt-last.txt overrides BlueZ fallback"
printf 'bb:66:77:88:99:aa\n' > "${RUN_MOCK}/last-bt-mac"
found_vault="$(MZD_INIT_RUN_DIR="$RUN_MOCK" CPRX_STATE_DIR="$CP_MOCK" sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_vault" "BB:66:77:88:99:AA" "#41: pre-staged vault last-bt-mac takes highest priority"
rm -f "${RUN_MOCK}/last-bt-mac"
ln -s "${CP_MOCK}/bt-last.txt" "${RUN_MOCK}/last-bt-mac"
printf 'cc:dd:ee:ff:00:11\n' > "${TMP_ROOT}/sym-target-mac"
rm -f "${RUN_MOCK}/last-bt-mac" "${CP_MOCK}/bt-last.txt"
ln -s "${TMP_ROOT}/sym-target-mac" "${RUN_MOCK}/last-bt-mac"
found_sym_reject="$(MZD_INIT_RUN_DIR="$RUN_MOCK" CPRX_STATE_DIR="$CP_MOCK" sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_last_paired_bt_mac '${DATA_MOCK}' '${BLUEZ_MOCK}'")"
assert_eq "$found_sym_reject" "DE:AD:BE:EF:00:01" "#41: symlinked last-bt-mac rejected fail-closed"

# #41/#42 P0 + Drive #2 dual-boot BT MAC isolation: wlan0 - 1 w/ borrow + IEEE LAA bit (0x02) + bonded dir (RFC 7042 doc MACs)
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; compute_bt_mac_from_wlan_mac '00:00:5e:00:53:38'")" "02:00:5E:00:53:37" "#41/#42/Drive #2: compute_bt_mac_from_wlan_mac subtracts 1 + sets IEEE LAA bit (isolated from Stock Mazda)"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; compute_bt_mac_from_wlan_mac '00:00:5e:00:53:00'")" "02:00:5E:00:52:FF" "#41/#42/Drive #2: compute_bt_mac_from_wlan_mac handles 0x00 octet borrow with IEEE LAA bit"
WLAN_ADDR_MOCK="${TMP_ROOT}/wlan0_address"
printf '00:00:5e:00:53:38\n' > "$WLAN_ADDR_MOCK"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_expected_bt_adapter_mac '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'")" "11:22:33:44:55:66" "#41/#42: find_expected_bt_adapter_mac prefers bonded BlueZ adapter dir"
assert_eq "$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; find_expected_bt_adapter_mac '${TMP_ROOT}/empty-bluez' '${WLAN_ADDR_MOCK}'")" "02:00:5E:00:53:37" "#41/#42/Drive #2: find_expected_bt_adapter_mac falls back to LAA wlan0 MAC - 1"

# ---------------------------------------------------------------------------
# 5. Sector-Aligned Live-USB Discovery & CMUBOOT vs /mnt/usb Deconfliction
# ---------------------------------------------------------------------------
echo "[5/18] Sector-aligned FAT32/ext4 Live-USB discovery & CMUBOOT vs /mnt/usb separation"
python3 - "${TMP_ROOT}" << 'PYEOF'
import os, struct, sys

def make_fat32(path, label):
    buf = bytearray(4096)
    buf[71:82] = label.encode("ascii").ljust(11, b" ")[:11]
    buf[82:87] = b"FAT32"
    buf[510:512] = b"\x55\xaa"
    with open(path, "wb") as f:
        f.write(buf)

def make_ext4(path, label, trailing_garbage=b""):
    buf = bytearray(4096)
    struct.pack_into("<H", buf, 1024 + 56, 0xEF53)
    raw = label.encode("ascii") + b"\x00" + trailing_garbage
    buf[1024 + 120:1024 + 136] = raw.ljust(16, b"\x00")[:16]
    with open(path, "wb") as f:
        f.write(buf)

root = sys.argv[1]
# Case A: 1-partition FAT32 Live USB on sda1, Music USB on sdb1,
# plus forbidden internal flash decoys mmcblk0p1 (eMMC usdhc3!), mmcblk1p1, mtdblock0
dev_a = os.path.join(root, "dev_a")
os.makedirs(dev_a)
make_fat32(os.path.join(dev_a, "sda1"), "CMUBOOT")
make_fat32(os.path.join(dev_a, "sdb1"), "MY_MUSIC")
make_fat32(os.path.join(dev_a, "mmcblk0p1"), "CMUBOOT")  # internal eMMC usdhc3 decoy!
make_fat32(os.path.join(dev_a, "mmcblk1p1"), "CMUBOOT")  # internal eMMC decoy!
make_ext4(os.path.join(dev_a, "mtdblock0"), "MTD_DECOY")  # internal MTD decoy!

# Case B: Music USB enumerates FIRST on sda1, Live USB on sdb1
dev_b = os.path.join(root, "dev_b")
os.makedirs(dev_b)
make_fat32(os.path.join(dev_b, "sda1"), "CAR_MP3")
make_fat32(os.path.join(dev_b, "sdb1"), "CMUBOOT")

# Case C: ONLY Greenlight Live USB on sda1, NO external USB music drive
dev_c = os.path.join(root, "dev_c")
os.makedirs(dev_c)
make_fat32(os.path.join(dev_c, "sda1"), "CMUBOOT")

# Case D (P2-3): Two Greenlight Live USBs attached (sda1 + sdb1) plus ext4 USB music on sdc1
dev_d = os.path.join(root, "dev_d")
os.makedirs(dev_d)
make_fat32(os.path.join(dev_d, "sda1"), "CMUBOOT")
make_fat32(os.path.join(dev_d, "sdb1"), "CMUBOOT")
make_ext4(os.path.join(dev_d, "sdc1"), "FLAC_LIB", b"STALE")

# Case E (P0-2): ONLY internal mmcblk0* present -> MUST discover NOTHING!
dev_e = os.path.join(root, "dev_e")
os.makedirs(dev_e)
make_fat32(os.path.join(dev_e, "mmcblk0p1"), "CMUBOOT")
make_ext4(os.path.join(dev_e, "mmcblk0p2"), "EMMC_DEC")
PYEOF

run_disc() {
    local d="$1"
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_storage_partitions '${d}'; printf '%s|%s|%s|%s\n' \"\$(basename \"\${MZD_BOOT_DEV:-none}\")\" \"\${MZD_BOOT_DISK:-none}\" \"\$(basename \"\${MZD_USB_MEDIA_DEV:-none}\")\" \"\${MZD_USB_MEDIA_FSTYPE:-none}\""
}

assert_eq "$(run_disc "${TMP_ROOT}/dev_a")" "sda1|sda|sdb1|vfat" "Case A: Live USB=sda1, Music USB=sdb1 (vfat), mmcblk0/1/mtd ignored"
assert_eq "$(run_disc "${TMP_ROOT}/dev_b")" "sdb1|sdb|sda1|vfat" "Case B: Music USB=sda1 first, Live USB=sdb1 second"
assert_eq "$(run_disc "${TMP_ROOT}/dev_c")" "sda1|sda|none|none" "Case C: No USB music stick -> CMUBOOT never mounted on /mnt/usb"
assert_eq "$(run_disc "${TMP_ROOT}/dev_d")" "sda1|sda|sdc1|ext4" "Case D (P2-3): Two Live USBs skip both CMUBOOTs for media; USB music=sdc1 (ext4)"
assert_eq "$(run_disc "${TMP_ROOT}/dev_e")" "none|none|none|none" "Case E (P0-2): Internal mmcblk0* strictly ignored even when labeled CMUBOOT"

for bad_dev in /dev/mmcblk0 /dev/mmcblk0p1 /dev/mmcblk1p1 /dev/mtdblock0; do
    if sh -c ". '${INIT_DIR}/lib-runtime.sh'; disk_name_of_part \"\$1\" >/dev/null" -- "$bad_dev"; then
        fail "P0-2: disk_name_of_part must reject $bad_dev"
    else
        pass "P0-2: disk_name_of_part rejects $bad_dev"
    fi
done

