#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: BusyBox trap linter, strap-aware GNSS GPIO init, drive-diag Q3 & AF_UNIX IPC sysctl.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21w: BusyBox 1.19 static trap linter self-test & fail-loud shell-glue verification
W21W_DIR="${TMP_ROOT}/busybox-trap-linter"
mkdir -p "${W21W_DIR}"
W21W_AWK="${W21W_DIR}/lint.awk"
awk '
    /SH_HITS="\$\(awk / { cap = 1; next }
    cap && /'\'' "\$\{tsf\}"\)"/ { cap = 0; exit }
    cap { print }
' "${REPO_DIR}/scripts/check-safety-invariants.sh" > "${W21W_AWK}"

cat > "${W21W_DIR}/bad.sh" << 'BAD_SH'
#!/bin/sh
set -euo pipefail
set -e -o pipefail
arr=(a b)
arr+=(c)
printf 'boom\n' >/dev/null
printf 'a|b\n' >/dev/null
/bin/daemon --foo </dev/null >/dev/null 2>&1 &
/bin/daemon --bar 2>&1 >/dev/null &
BAD_SH

cat > "${W21W_DIR}/good.sh" << 'GOOD_SH'
#!/bin/sh
set -eu
printf '%s\n' "ok" > "/tmp/safe.txt" 2>/dev/null || true
if command -v true >/dev/null 2>&1 && true; then
    /bin/daemon --foo >/tmp/daemon.log 2>&1 &
fi
GOOD_SH

W21W_BAD_HITS="$(awk -f "${W21W_AWK}" "${W21W_DIR}/bad.sh")"
W21W_GOOD_HITS="$(awk -f "${W21W_AWK}" "${W21W_DIR}/good.sh")"

if [ -s "${W21W_AWK}" ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'Bashism set -o pipefail')" -eq 2 ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'Bashism array assignment')" -eq 2 ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'BusyBox 1.19 crash trap')" -eq 2 ] \
    && [ "$(printf '%s\n' "${W21W_BAD_HITS}" | grep -Fc 'Dangerous detached >/dev/null 2>&1 &')" -eq 2 ] \
    && [ -z "${W21W_GOOD_HITS}" ] \
    && ! grep -Fq '/var/lib/mzd/cprxd' "${RT_ALL[@]}" \
    && grep -Fq 'WIFI_PSK_WARN:' "${INIT_ALL[@]}" \
    && grep -Fq 'UDHCPD_LEASE_SYNC_WARN:' "${FAST_ALL[@]}"; then
    pass "BusyBox 1.19 static trap linter & shell-glue hardening (21w): catches pipefail/arrays/printf->/dev/null/detached >/dev/null 2>&1 &, zero false positives on safe redirects, zero /var/lib/mzd/cprxd in lib-runtime.sh"
else
    fail "BusyBox 1.19 static trap linter & shell-glue hardening (21w): failed (bad='${W21W_BAD_HITS}' good='${W21W_GOOD_HITS}')"
fi

# 21x: Runtime strap-aware GNSS GPIO init (Legacy ST Teseo II vs WCP u-blox NEO-M8L) & static DTS guard
GNSS_TEST_ROOT="${TMP_ROOT}/gnss-strap-tests"
mkdir -p "${GNSS_TEST_ROOT}"

run_gnss_strap_case() {
    local case_name="$1"
    local val115="$2"
    local val135="$3"
    local use_symlinks="${4:-0}"
    local gdir="${GNSS_TEST_ROOT}/${case_name}"
    local bdir="${GNSS_TEST_ROOT}/${case_name}-backing"
    mkdir -p "${gdir}" "${bdir}"
    if [ "$use_symlinks" = "1" ]; then
        # Mirror real Linux /sys/class/gpio/gpioN symlinks pointing to device directories
        for p in 115 135 83 161 106 16 84; do
            mkdir -p "${bdir}/gpio${p}"
            ln -s "${bdir}/gpio${p}" "${gdir}/gpio${p}"
        done
    else
        for p in 115 135 83 161 106 16 84; do
            mkdir -p "${gdir}/gpio${p}"
        done
    fi
    printf 'out\n' > "${gdir}/gpio115/direction"
    printf 'out\n' > "${gdir}/gpio135/direction"
    printf '%b' "$val115" > "${gdir}/gpio115/value"
    printf '%b' "$val135" > "${gdir}/gpio135/value"
    printf 'untouched\n' > "${gdir}/gpio83/direction"
    printf 'untouched\n' > "${gdir}/gpio161/direction"
    printf 'out\n' > "${gdir}/gpio106/direction"
    printf 'low\n' > "${gdir}/gpio16/direction"
    printf 'in\n' > "${gdir}/gpio84/direction"
    printf '0\n' > "${gdir}/gpio84/value"
}

# 21x-1: (0,0) Legacy ST Teseo II via init_cold_gpio_safety (with real-sysfs-style symlinked gpioN dirs!)
run_gnss_strap_case "legacy-00" "0\n" "0\n" 1
GNSS_OUT_00="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_cold_gpio_safety '${GNSS_TEST_ROOT}/legacy-00' 0")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio115/direction")" "in" "GNSS strap (0,0): forces gpio115 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio135/direction")" "in" "GNSS strap (0,0): forces gpio135 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio83/direction")" "high" "GNSS strap (0,0) Legacy Teseo II: drives gpio83 (power) -> high"
assert_eq "$(cat "${GNSS_TEST_ROOT}/legacy-00/gpio161/direction")" "low" "GNSS strap (0,0) Legacy Teseo II: drives gpio161 (reset) -> low"
assert_eq "$GNSS_OUT_00" "mzd-init: GNSS_GPIO_INIT rev=legacy-teseo2 tp1056=0 tp1029=0 gpio83=high gpio161=low" "GNSS strap (0,0): emits exact legacy-teseo2 log line"

# 21x-2: (1,0) WCP u-blox NEO-M8L (also verifies CR/LF + surrounding whitespace trimming)
run_gnss_strap_case "wcp-10" " 1 \r\n" "0\r\n" 0
GNSS_OUT_10="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/wcp-10'")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio115/direction")" "in" "GNSS strap (1,0): forces gpio115 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio135/direction")" "in" "GNSS strap (1,0): forces gpio135 direction=in"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio83/direction")" "low" "GNSS strap (1,0) WCP NEO-M8L: drives gpio83 (reset) -> low"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-10/gpio161/direction")" "high" "GNSS strap (1,0) WCP NEO-M8L: drives gpio161 (power) -> high"
assert_eq "$GNSS_OUT_10" "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=1 tp1029=0 gpio83=low gpio161=high" "GNSS strap (1,0): emits exact wcp-ublox-m8l log line"

# 21x-3: (0,1) WCP u-blox NEO-M8L
run_gnss_strap_case "wcp-01" "0\n" "1\n" 1
GNSS_OUT_01="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/wcp-01'")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-01/gpio83/direction")" "low" "GNSS strap (0,1) WCP NEO-M8L: drives gpio83 (reset) -> low"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-01/gpio161/direction")" "high" "GNSS strap (0,1) WCP NEO-M8L: drives gpio161 (power) -> high"
assert_eq "$GNSS_OUT_01" "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=0 tp1029=1 gpio83=low gpio161=high" "GNSS strap (0,1): emits exact wcp-ublox-m8l log line"

# 21x-4: (1,1) WCP u-blox NEO-M8L
run_gnss_strap_case "wcp-11" "1\n" "1\n" 0
GNSS_OUT_11="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/wcp-11'")"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-11/gpio83/direction")" "low" "GNSS strap (1,1) WCP NEO-M8L: drives gpio83 (reset) -> low"
assert_eq "$(cat "${GNSS_TEST_ROOT}/wcp-11/gpio161/direction")" "high" "GNSS strap (1,1) WCP NEO-M8L: drives gpio161 (power) -> high"
assert_eq "$GNSS_OUT_11" "mzd-init: GNSS_GPIO_INIT rev=wcp-ublox-m8l tp1056=1 tp1029=1 gpio83=low gpio161=high" "GNSS strap (1,1): emits exact wcp-ublox-m8l log line"

# 21x-5: Missing straps fail-safe skip without touching gpio83/gpio161
GNSS_MISS="${GNSS_TEST_ROOT}/missing-straps"
mkdir -p "${GNSS_MISS}/gpio83" "${GNSS_MISS}/gpio161"
printf 'untouched\n' > "${GNSS_MISS}/gpio83/direction"
printf 'untouched\n' > "${GNSS_MISS}/gpio161/direction"
GNSS_OUT_MISS="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_MISS}'")"
assert_eq "$(cat "${GNSS_MISS}/gpio83/direction")" "untouched" "GNSS missing straps: leaves gpio83 untouched"
assert_eq "$(cat "${GNSS_MISS}/gpio161/direction")" "untouched" "GNSS missing straps: leaves gpio161 untouched"
if printf '%s\n' "$GNSS_OUT_MISS" | grep -Fq 'mzd-init: GNSS_GPIO_INIT skipped'; then
    pass "GNSS missing straps: logs fail-safe skip and returns 0"
else
    fail "GNSS missing straps: expected skipped log (got: '${GNSS_OUT_MISS}')"
fi

# 21x-6: Invalid / non-binary strap values fail-safe skip without touching gpio83/gpio161
for bad_pair in "bad-two:2\n:0\n" "bad-empty:\n:0\n" "bad-multi:1\n0\n:0\n" "bad-alpha:0\n:x\n"; do
    bad_id="${bad_pair%%:*}"
    bad_rest="${bad_pair#*:}"
    bad_v115="${bad_rest%%:*}"
    bad_v135="${bad_rest#*:}"
    run_gnss_strap_case "${bad_id}" "${bad_v115}" "${bad_v135}" 0
    bad_out="$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; init_gnss_board_gpio '${GNSS_TEST_ROOT}/${bad_id}'")"
    assert_eq "$(cat "${GNSS_TEST_ROOT}/${bad_id}/gpio83/direction")" "untouched" "GNSS invalid strap (${bad_id}): leaves gpio83 untouched"
    assert_eq "$(cat "${GNSS_TEST_ROOT}/${bad_id}/gpio161/direction")" "untouched" "GNSS invalid strap (${bad_id}): leaves gpio161 untouched"
    if printf '%s\n' "$bad_out" | grep -Fq 'mzd-init: GNSS_GPIO_INIT skipped'; then
        pass "GNSS invalid strap (${bad_id}): logs fail-safe skip and returns 0"
    else
        fail "GNSS invalid strap (${bad_id}): expected skipped log (got: '${bad_out}')"
    fi
done

# 21x-7: Static DTS invariant — gps-wakeup-hog & gps-reset-hog removed while lvds-ms-hog & pinctrl_hog remain intact
DTS_BASE_FILE="${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"
if ! grep -Eq 'gps-wakeup-hog|gps-reset-hog' "$DTS_BASE_FILE" \
    && grep -Fq 'lvds-ms-hog {' "$DTS_BASE_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DAT14__GPIO6_IO00' "$DTS_BASE_FILE" \
    && grep -Fq 'MX6QDL_PAD_EIM_D19__GPIO3_IO19' "$DTS_BASE_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DAT15__GPIO6_IO01' "$DTS_BASE_FILE"; then
    pass "GNSS DTS strap-parity (21x-7): gps-wakeup-hog & gps-reset-hog removed while lvds-ms-hog & pinctrl_hog remain intact"
else
    fail "GNSS DTS strap-parity (21x-7): DTS missing expected pinctrl_hog/lvds-ms-hog or still contains static GNSS hogs"
fi

# ==============================================================================
# TEST 21y: drive-diag.sh Q3 hardening — mzdctl diag stderr+fallback, drive-diag.log,
#           mzdctl status, and strictly allowlisted hw-prefs.cfg sanitization
# ==============================================================================
echo "[21y] Testing drive-diag.sh mzdctl diag fallback, mzdctl status, drive-diag.log & hw-prefs.cfg sanitization..."
Q3_ROOT="${TMP_ROOT}/q3-diag"
Q3_SOCK_DIR="$(mktemp -d /tmp/mzd-q3-sock.XXXXXX)"
Q3_USB="${Q3_ROOT}/usb"
Q3_LOGS="${Q3_ROOT}/logs"
Q3_RUN="${Q3_ROOT}/run"
Q3_STAGE="${Q3_ROOT}/stage"
mkdir -p "$Q3_USB" "$Q3_LOGS" "$Q3_RUN"
: > "$Q3_USB/MZD_DRIVE_DIAG"

# Create pre-dumped fallback flight recorder + state.shm + AF_UNIX hal.sock
printf '0000009000ms power fallback_flight_recorder_ok\n' > "$Q3_LOGS/mzdd-flight-recorder.txt"
printf 'MZDS' > "$Q3_SOCK_DIR/state.shm"
python3 -c 'import socket, sys; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind(sys.argv[1]); s.close()' "$Q3_SOCK_DIR/hal.sock"

# Mock mzdctl: `diag` fails with long stderr (>300 bytes) to verify bounded 256 B warning + fallback;
# `status` succeeds cleanly.
Q3_MOCK_MZDCTL="${Q3_ROOT}/mock-mzdctl.sh"
cat > "$Q3_MOCK_MZDCTL" << 'Q3_MZDCTL_EOF'
#!/bin/sh
if [ "$1" = "diag" ]; then
    printf 'error: hal.sock recv failed: invalid HAL field value: setting_key_id %0300d\n' 0 >&2
    exit 1
elif [ "$1" = "status" ]; then
    printf 'power_phase=Running\nacc_on=true\nbattery_mv=12650\n'
    exit 0
fi
exit 2
Q3_MZDCTL_EOF
chmod 755 "$Q3_MOCK_MZDCTL"

# Valid hw-prefs.cfg containing all 22 allowlisted keys + unknown/secret/PII/bad-value lines
Q3_PREFS="${Q3_ROOT}/hw-prefs.cfg"
cat > "$Q3_PREFS" << 'Q3_PREFS_EOF'
# comment line should be skipped
version=1
night_mode=auto
day_pct=80
night_pct=40
night_trim=-2
screen_off_timeout=0
wake_for_nav=1
media_vol=24
nav_vol=28
call_vol=30
music_muted=0
camera_ever_detected=1
camera_mode=auto
hud_equipped=1
ieloop_equipped=none
eq_bass=2
eq_treble=-1
eq_fade=0
eq_balance=1
eq_speed_volume=3
eq_centerpoint=0
eq_audiopilot=1
wifi_psk=SUPER_SECRET_PASSWORD
vehicle_vin=SYNTHETIC_TEST_ID
bt_mac=AA:BB:CC:DD:EE:FF
unknown_future_key=hello
media_vol=24;rm -rf /
night_mode=day with space
Q3_PREFS_EOF

MZD_DIAG_MZDCTL_CMD="$Q3_MOCK_MZDCTL" \
    MZD_DIAG_HAL_SOCK="$Q3_SOCK_DIR/hal.sock" \
    MZD_DIAG_STATE_SHM="$Q3_SOCK_DIR/state.shm" \
    MZD_DIAG_HW_PREFS_FILE="$Q3_PREFS" \
    MZD_DIAG_LOG_SRC_DIR="$Q3_LOGS" \
    MZD_DIAG_RUN_DIR="$Q3_RUN" \
    MZD_DIAG_STAGE_DIR="$Q3_STAGE" \
    MZD_DIAG_ADV_LOG="${Q3_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${Q3_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${Q3_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${Q3_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${Q3_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${Q3_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${Q3_RUN}/cmuboot.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$Q3_USB" --once > "$Q3_LOGS/drive-diag.log" 2>&1

Q3_OUT_LOGS="$Q3_USB/mzd-drive-logs/latest/logs"
if grep -Fq 'fallback_flight_recorder_ok' "$Q3_OUT_LOGS/mzdd-flight-recorder.txt" \
    && grep -Fq 'DRIVE_DIAG_WARN: mzdctl diag failed rc=1 err=error: hal.sock recv failed:' "$Q3_OUT_LOGS/drive-diag.log" \
    && grep -Fq 'power_phase=Running' "$Q3_OUT_LOGS/mzdctl-status.txt" \
    && grep -Fq 'battery_mv=12650' "$Q3_OUT_LOGS/mzdctl-status.txt"; then
    pass "drive-diag Q3 (21y-1): mzdctl diag failure logs bounded stderr into drive-diag.log, falls back to mzdd-flight-recorder.txt, and captures mzdctl-status.txt"
else
    fail "drive-diag Q3 (21y-1): missing fallback flight recorder, drive-diag.log warning, or mzdctl-status.txt"
fi

# Verify bounded stderr warning line stays concise (<= 360 chars total despite >350-byte stderr input)
Q3_WARN_LEN="$(grep -F 'DRIVE_DIAG_WARN: mzdctl diag failed' "$Q3_OUT_LOGS/drive-diag.log" | head -n 1 | wc -c | tr -d ' \t\r\n')"
if [ "${Q3_WARN_LEN:-999}" -le 360 ]; then
    pass "drive-diag Q3 (21y-2): mzdctl diag failure warning stderr is strictly bounded (${Q3_WARN_LEN} B)"
else
    fail "drive-diag Q3 (21y-2): mzdctl diag warning line unexpectedly long (${Q3_WARN_LEN} B)"
fi

# Verify hw-prefs.cfg kept all 22 valid keys and stripped all unknown/secret/PII/unsafe lines
Q3_PREFS_OUT="$Q3_OUT_LOGS/hw-prefs.cfg"
Q3_PREFS_LINES="$(wc -l < "$Q3_PREFS_OUT" 2>/dev/null | tr -d ' \t\r\n')"
if [ "$Q3_PREFS_LINES" = "22" ] \
    && grep -Fxq 'version=1' "$Q3_PREFS_OUT" \
    && grep -Fxq 'night_trim=-2' "$Q3_PREFS_OUT" \
    && grep -Fxq 'camera_mode=auto' "$Q3_PREFS_OUT" \
    && grep -Fxq 'hud_equipped=1' "$Q3_PREFS_OUT" \
    && grep -Fxq 'ieloop_equipped=none' "$Q3_PREFS_OUT" \
    && grep -Fxq 'eq_audiopilot=1' "$Q3_PREFS_OUT" \
    && ! grep -Eq 'wifi_psk|SUPER_SECRET|vehicle_vin|SYNTHETIC_TEST|bt_mac|unknown_future_key|rm -rf|with space' "$Q3_PREFS_OUT"; then
    pass "drive-diag Q3 (21y-3): hw-prefs.cfg preserves exact 22 allowlisted keys and strips unknown/secret/PII/unsafe lines"
else
    fail "drive-diag Q3 (21y-3): hw-prefs.cfg sanitization mismatch (lines=${Q3_PREFS_LINES})"
fi

# Verify symlink hw-prefs.cfg and >16 KiB hw-prefs.cfg fail closed with zero output
Q3_SYM_PREFS="${Q3_ROOT}/hw-prefs-sym.cfg"
ln -sf "$Q3_PREFS" "$Q3_SYM_PREFS"
Q3_BIG_PREFS="${Q3_ROOT}/hw-prefs-big.cfg"
python3 -c 'import sys; open(sys.argv[1], "w").write("version=1\n" + ("# padding\n" * 2000))' "$Q3_BIG_PREFS"

Q3_USB_SYM="${Q3_ROOT}/usb-sym"
Q3_USB_BIG="${Q3_ROOT}/usb-big"
mkdir -p "$Q3_USB_SYM" "$Q3_USB_BIG"
: > "$Q3_USB_SYM/MZD_DRIVE_DIAG"
: > "$Q3_USB_BIG/MZD_DRIVE_DIAG"

MZD_DIAG_HW_PREFS_FILE="$Q3_SYM_PREFS" \
    MZD_DIAG_LOG_SRC_DIR="$Q3_LOGS" \
    MZD_DIAG_RUN_DIR="${Q3_RUN}-sym" \
    MZD_DIAG_STAGE_DIR="${Q3_STAGE}-sym" \
    MZD_CMUBOOT_LOCK_DIR="${Q3_RUN}-sym.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$Q3_USB_SYM" --once > "${Q3_ROOT}/sym.log" 2>&1

MZD_DIAG_HW_PREFS_FILE="$Q3_BIG_PREFS" \
    MZD_DIAG_LOG_SRC_DIR="$Q3_LOGS" \
    MZD_DIAG_RUN_DIR="${Q3_RUN}-big" \
    MZD_DIAG_STAGE_DIR="${Q3_STAGE}-big" \
    MZD_CMUBOOT_LOCK_DIR="${Q3_RUN}-big.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$Q3_USB_BIG" --once > "${Q3_ROOT}/big.log" 2>&1

if [ ! -e "$Q3_USB_SYM/mzd-drive-logs/latest/logs/hw-prefs.cfg" ] \
    && grep -Fq 'refusing symlink hw-prefs' "${Q3_ROOT}/sym.log" \
    && [ ! -e "$Q3_USB_BIG/mzd-drive-logs/latest/logs/hw-prefs.cfg" ] \
    && grep -Fq 'refusing oversized hw-prefs' "${Q3_ROOT}/big.log"; then
    pass "drive-diag Q3 (21y-4): symlinked and >16 KiB hw-prefs.cfg fail closed with explicit warnings"
else
    fail "drive-diag Q3 (21y-4): symlinked or >16 KiB hw-prefs.cfg did not fail closed"
fi
rm -rf "$Q3_SOCK_DIR"

echo "[21z] Testing /init AF_UNIX max_dgram_qlen=512 & tcp_slow_start_after_idle=0 pre-mzdd tuning..."
IPC_TUNE_LN="$(grep -n '^tune_unix_ipc_sysctls$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)"
IPC_MZDD_LN="$(grep -n '^if should_launch_mzdd /etc/mzd/mzdd-disabled; then' "${INIT_DIR}/init" | tail -n 1 | cut -d: -f1)"
if [ -n "$IPC_TUNE_LN" ] && [ -n "$IPC_MZDD_LN" ] && [ "$IPC_TUNE_LN" -lt "$IPC_MZDD_LN" ] \
    && grep -Fq 'write_sysctl "${_ipc_proc}/sys/net/unix/max_dgram_qlen" 512' "${INIT_ALL[@]}" \
    && grep -Fq 'write_sysctl "${_ipc_proc}/sys/net/ipv4/tcp_slow_start_after_idle" 0' "${INIT_ALL[@]}"; then
    pass "hal.sock IPC & TCP sysctls (21z-1): /init sets max_dgram_qlen=512 and tcp_slow_start_after_idle=0 strictly before mzdd launch (line ${IPC_TUNE_LN} < ${IPC_MZDD_LN})"
else
    fail "hal.sock IPC & TCP sysctls (21z-1): /init missing sysctl tuning or wrong ordering (tune=${IPC_TUNE_LN:-none}, mzdd=${IPC_MZDD_LN:-none})"
fi

IPC_MOCK_ROOT="${TMP_ROOT}/ipc-sysctl-mock"
mkdir -p "${IPC_MOCK_ROOT}/rw/sys/net/unix" "${IPC_MOCK_ROOT}/rw/sys/net/ipv4" \
    "${IPC_MOCK_ROOT}/ro/sys/net/unix" "${IPC_MOCK_ROOT}/ro/sys/net/ipv4"
printf '10\n' > "${IPC_MOCK_ROOT}/rw/sys/net/unix/max_dgram_qlen"
printf '1\n' > "${IPC_MOCK_ROOT}/rw/sys/net/ipv4/tcp_slow_start_after_idle"
printf '10\n' > "${IPC_MOCK_ROOT}/ro/sys/net/unix/max_dgram_qlen"
printf '1\n' > "${IPC_MOCK_ROOT}/ro/sys/net/ipv4/tcp_slow_start_after_idle"
chmod 444 "${IPC_MOCK_ROOT}/ro/sys/net/unix/max_dgram_qlen" "${IPC_MOCK_ROOT}/ro/sys/net/ipv4/tcp_slow_start_after_idle"
IPC_FUNCS="${IPC_MOCK_ROOT}/funcs.sh"
sed -n '/^write_sysctl() {/,/^}/p; /^tune_unix_ipc_sysctls() {/,/^}/p' "${INIT_DIR}/init" > "$IPC_FUNCS"
if sh -c ". '$IPC_FUNCS'; tune_unix_ipc_sysctls '${IPC_MOCK_ROOT}/rw' && tune_unix_ipc_sysctls '${IPC_MOCK_ROOT}/ro' && tune_unix_ipc_sysctls '${IPC_MOCK_ROOT}/absent'" 2>"${IPC_MOCK_ROOT}/err.log" \
    && [ "$(cat "${IPC_MOCK_ROOT}/rw/sys/net/unix/max_dgram_qlen")" = "512" ] \
    && [ "$(cat "${IPC_MOCK_ROOT}/rw/sys/net/ipv4/tcp_slow_start_after_idle")" = "0" ] \
    && [ "$(cat "${IPC_MOCK_ROOT}/ro/sys/net/unix/max_dgram_qlen")" = "10" ] \
    && [ "$(cat "${IPC_MOCK_ROOT}/ro/sys/net/ipv4/tcp_slow_start_after_idle")" = "1" ] \
    && [ ! -s "${IPC_MOCK_ROOT}/err.log" ]; then
    pass "hal.sock IPC & TCP sysctls (21z-2): tune_unix_ipc_sysctls writes max_dgram_qlen=512 and tcp_slow_start_after_idle=0 on writable procfs and fails soft with zero stderr on RO/absent procfs"
else
    fail "hal.sock IPC & TCP sysctls (21z-2): tune_unix_ipc_sysctls execution mismatch (qlen=$(cat "${IPC_MOCK_ROOT}/rw/sys/net/unix/max_dgram_qlen" 2>/dev/null), tcp=$(cat "${IPC_MOCK_ROOT}/rw/sys/net/ipv4/tcp_slow_start_after_idle" 2>/dev/null), err=$(cat "${IPC_MOCK_ROOT}/err.log" 2>/dev/null))"
fi
chmod 644 "${IPC_MOCK_ROOT}/ro/sys/net/unix/max_dgram_qlen" "${IPC_MOCK_ROOT}/ro/sys/net/ipv4/tcp_slow_start_after_idle" 2>/dev/null || true

# ==============================================================================
# TEST 21aa: Next-boot USB export & post-sync cleanup of internal p4
#            ACC-OFF shutdown diagnostic tail (`diag-tail/last-shutdown/` ->
#            `boot-<NNN>/prev-shutdown/` & `latest/prev-shutdown/`)
# ==============================================================================
echo "[21aa] Testing drive-diag.sh p4 shutdown-tail export, symlink/secret guards, and post-sync unlink..."
TAIL_ROOT="${TMP_ROOT}/p4-shutdown-tail"
TAIL_USB="${TAIL_ROOT}/usb"
TAIL_P4="${TAIL_ROOT}/p4/diag-tail/last-shutdown"
TAIL_LOGS="${TAIL_ROOT}/logs"
TAIL_RUN="${TAIL_ROOT}/run"
TAIL_STAGE="${TAIL_ROOT}/stage"
mkdir -p "$TAIL_USB" "$TAIL_P4" "$TAIL_LOGS" "$TAIL_RUN"
: > "$TAIL_USB/MZD_DRIVE_DIAG"

# Populate 5 allowlisted regular files + 1 symlinked allowlisted file + 1 secret unallowlisted file
printf 'schema=1\nreason=acc_off_guest_acked\n' > "$TAIL_P4/meta.txt"
printf '0009500ms power acc_off_hostapd_stop\n' > "$TAIL_P4/mzdd-flight-recorder.txt"
printf 'mzdd shutdown line\n' > "$TAIL_P4/mzdd.log"
printf 'guest shutdown ack\n' > "$TAIL_P4/mzd-guest.log"
printf 'cprxd disconnect\n' > "$TAIL_P4/cprxd.log"
printf 'SUPER_SECRET_HOSTAPD_PSK\n' > "${TAIL_ROOT}/outside-secret.txt"
ln -s "${TAIL_ROOT}/outside-secret.txt" "$TAIL_P4/dmesg.txt"
printf 'SECRET_WIFI_PSK\n' > "$TAIL_P4/wifi-psk"

MZD_DIAG_SHUTDOWN_TAIL_DIR="$TAIL_P4" \
    MZD_DIAG_LOG_SRC_DIR="$TAIL_LOGS" \
    MZD_DIAG_RUN_DIR="$TAIL_RUN" \
    MZD_DIAG_STAGE_DIR="$TAIL_STAGE" \
    MZD_DIAG_ADV_LOG="${TAIL_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${TAIL_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${TAIL_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${TAIL_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TAIL_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${TAIL_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${TAIL_RUN}/cmuboot.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$TAIL_USB" --once > "${TAIL_ROOT}/run1.log" 2>&1

TAIL_B1="$TAIL_USB/mzd-drive-logs/boot-001/prev-shutdown"
TAIL_LT="$TAIL_USB/mzd-drive-logs/latest/prev-shutdown"
if grep -Fq 'reason=acc_off_guest_acked' "$TAIL_B1/meta.txt" \
    && grep -Fq 'acc_off_hostapd_stop' "$TAIL_B1/mzdd-flight-recorder.txt" \
    && grep -Fq 'mzdd shutdown line' "$TAIL_B1/mzdd.log" \
    && grep -Fq 'guest shutdown ack' "$TAIL_B1/mzd-guest.log" \
    && grep -Fq 'cprxd disconnect' "$TAIL_B1/cprxd.log" \
    && grep -Fq 'reason=acc_off_guest_acked' "$TAIL_LT/meta.txt" \
    && [ ! -e "$TAIL_B1/dmesg.txt" ] && [ ! -e "$TAIL_B1/wifi-psk" ] \
    && [ ! -e "$TAIL_P4/meta.txt" ] && [ ! -e "$TAIL_P4/mzdd.log" ] && [ ! -e "$TAIL_P4/cprxd.log" ] \
    && [ -L "$TAIL_P4/dmesg.txt" ] && [ -f "$TAIL_P4/wifi-psk" ]; then
    pass "p4 shutdown tail export (21aa-1): exports allowlisted regular files to boot-001/prev-shutdown & latest/prev-shutdown, blocks symlinks & secrets, and unlinks exported files after USB sync"
else
    fail "p4 shutdown tail export (21aa-1): export/cleanup mismatch"
fi

# Clean directory with all 6 regular allowlisted files -> exports all 6 AND prunes empty dir
TAIL_P4_CLEAN="${TAIL_ROOT}/p4-clean/diag-tail/last-shutdown"
mkdir -p "$TAIL_P4_CLEAN"
for _tf in meta.txt mzdd-flight-recorder.txt mzdd.log mzd-guest.log cprxd.log dmesg.txt; do
    printf 'clean-%s\n' "$_tf" > "${TAIL_P4_CLEAN}/${_tf}"
done
MZD_DIAG_SHUTDOWN_TAIL_DIR="$TAIL_P4_CLEAN" \
    MZD_DIAG_LOG_SRC_DIR="$TAIL_LOGS" \
    MZD_DIAG_RUN_DIR="${TAIL_RUN}-2" \
    MZD_DIAG_STAGE_DIR="${TAIL_STAGE}-2" \
    MZD_DIAG_ADV_LOG="${TAIL_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${TAIL_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${TAIL_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${TAIL_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TAIL_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${TAIL_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${TAIL_RUN}-2.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$TAIL_USB" --once > "${TAIL_ROOT}/run2.log" 2>&1

if grep -Fxq 'clean-dmesg.txt' "$TAIL_USB/mzd-drive-logs/boot-002/prev-shutdown/dmesg.txt" \
    && [ ! -d "$TAIL_P4_CLEAN" ]; then
    pass "p4 shutdown tail export (21aa-2): clean 6-file export removes empty last-shutdown directory after USB sync"
else
    fail "p4 shutdown tail export (21aa-2): failed to export clean dmesg.txt or prune empty dir"
fi

# Failed USB flush (symlinked USB prev-shutdown target) MUST NOT unlink p4 tail!
TAIL_USB_FAIL="${TAIL_ROOT}/usb-fail"
TAIL_P4_KEEP="${TAIL_ROOT}/p4-keep/diag-tail/last-shutdown"
mkdir -p "$TAIL_USB_FAIL/mzd-drive-logs/boot-001" "$TAIL_P4_KEEP"
: > "$TAIL_USB_FAIL/MZD_DRIVE_DIAG"
ln -s "${TAIL_ROOT}/outside-dir" "$TAIL_USB_FAIL/mzd-drive-logs/boot-002"
# Pre-create boot-002 prev-shutdown symlink by reusing an existing session id
printf 'boot-001\n' > "${TAIL_ROOT}/keep.session"
ln -s "${TAIL_ROOT}/outside-dir" "$TAIL_USB_FAIL/mzd-drive-logs/boot-001/prev-shutdown"
printf 'keep-me-until-usb-succeeds\n' > "$TAIL_P4_KEEP/meta.txt"
MZD_DIAG_SHUTDOWN_TAIL_DIR="$TAIL_P4_KEEP" \
    MZD_DIAG_SESSION_FILE="${TAIL_ROOT}/keep.session" \
    MZD_DIAG_LOG_SRC_DIR="$TAIL_LOGS" \
    MZD_DIAG_RUN_DIR="${TAIL_RUN}-3" \
    MZD_DIAG_STAGE_DIR="${TAIL_STAGE}-3" \
    MZD_DIAG_ADV_LOG="${TAIL_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${TAIL_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${TAIL_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${TAIL_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TAIL_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${TAIL_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${TAIL_RUN}-3.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$TAIL_USB_FAIL" --once > "${TAIL_ROOT}/run3.log" 2>&1 || true

# Symlinked p4 last-shutdown dir must also fail closed without touching target.
TAIL_P4_SYM="${TAIL_ROOT}/p4-sym/diag-tail/last-shutdown"
mkdir -p "${TAIL_ROOT}/p4-sym/diag-tail"
ln -s "$TAIL_P4_KEEP" "$TAIL_P4_SYM"
TAIL_USB_SYM="${TAIL_ROOT}/usb-sym"
mkdir -p "$TAIL_USB_SYM"
: > "$TAIL_USB_SYM/MZD_DRIVE_DIAG"
MZD_DIAG_SHUTDOWN_TAIL_DIR="$TAIL_P4_SYM" \
    MZD_DIAG_LOG_SRC_DIR="$TAIL_LOGS" \
    MZD_DIAG_RUN_DIR="${TAIL_RUN}-4" \
    MZD_DIAG_STAGE_DIR="${TAIL_STAGE}-4" \
    MZD_DIAG_ADV_LOG="${TAIL_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${TAIL_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${TAIL_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${TAIL_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TAIL_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${TAIL_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${TAIL_RUN}-4.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$TAIL_USB_SYM" --once > "${TAIL_ROOT}/run4.log" 2>&1

if grep -Fxq 'keep-me-until-usb-succeeds' "$TAIL_P4_KEEP/meta.txt" \
    && [ ! -e "$TAIL_USB_SYM/mzd-drive-logs/boot-001/prev-shutdown" ]; then
    pass "p4 shutdown tail export (21aa-3): failed USB flush preserves p4 tail and symlinked p4 tail dir fails closed"
else
    fail "p4 shutdown tail export (21aa-3): failed-flush preservation or symlinked-dir rejection failed"
fi

# Live-USB zero-write guard & partial-RAM-stage protection MUST NEVER unlink p4 tail!
TAIL_LIVE_USB="${TAIL_ROOT}/usb-live"
TAIL_LIVE_P4="${TAIL_ROOT}/p4-live/diag-tail/last-shutdown"
mkdir -p "$TAIL_LIVE_USB" "$TAIL_LIVE_P4"
: > "$TAIL_LIVE_USB/MZD_DRIVE_DIAG"
printf 'keep-on-live-usb\n' > "$TAIL_LIVE_P4/meta.txt"
: > "${TAIL_ROOT}/live-usb-zero-write"
MZD_LIVE_USB_BOOT=1 \
    MZD_DIAG_SHUTDOWN_TAIL_DIR="$TAIL_LIVE_P4" \
    MZD_DIAG_LOG_SRC_DIR="$TAIL_LOGS" \
    MZD_DIAG_RUN_DIR="${TAIL_RUN}-5" \
    MZD_DIAG_STAGE_DIR="${TAIL_STAGE}-5" \
    MZD_DIAG_ADV_LOG="${TAIL_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${TAIL_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${TAIL_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${TAIL_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TAIL_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${TAIL_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${TAIL_RUN}-5.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$TAIL_LIVE_USB" --once > "${TAIL_ROOT}/run5.log" 2>&1
MZD_LIVE_USB_BOOT=0 \
    MZD_DIAG_LIVE_USB_MARKER="${TAIL_ROOT}/live-usb-zero-write" \
    MZD_DIAG_SHUTDOWN_TAIL_DIR="$TAIL_LIVE_P4" \
    MZD_DIAG_LOG_SRC_DIR="$TAIL_LOGS" \
    MZD_DIAG_RUN_DIR="${TAIL_RUN}-6" \
    MZD_DIAG_STAGE_DIR="${TAIL_STAGE}-6" \
    MZD_DIAG_ADV_LOG="${TAIL_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${TAIL_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${TAIL_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${TAIL_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${TAIL_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${TAIL_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${TAIL_RUN}-6.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$TAIL_LIVE_USB" --once > "${TAIL_ROOT}/run6.log" 2>&1

# Partial/truncated copy_bounded_log must discard partial staged file and NOT add to .prev-shutdown-list!
TAIL_PART_STAGE="${TAIL_ROOT}/stage-partial"
mkdir -p "$TAIL_PART_STAGE"
sh -c "
  STAGE_DIR='${TAIL_PART_STAGE}'
  MZD_DIAG_SHUTDOWN_TAIL_DIR='${TAIL_LIVE_P4}'
  copy_bounded_log() { printf 'x' > \"\$2\"; }
  . '${INIT_DIR}/lib-diag-stage.sh'
  stage_prev_shutdown_tail
"
if grep -Fxq 'keep-on-live-usb' "$TAIL_LIVE_P4/meta.txt" \
    && [ ! -e "${TAIL_PART_STAGE}/prev-shutdown/meta.txt" ] \
    && [ ! -s "${TAIL_PART_STAGE}/.prev-shutdown-list" ]; then
    pass "p4 shutdown tail export (21aa-4): Live-USB zero-write guard preserves p4 tail and partial RAM staging rejects truncated files before cleanup"
else
    fail "p4 shutdown tail export (21aa-4): Live-USB guard or partial-staging byte-size check failed"
fi

