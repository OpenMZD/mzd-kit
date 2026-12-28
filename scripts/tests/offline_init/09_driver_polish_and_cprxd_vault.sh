#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Real-driver polish, dormant hotplug & cprxd.sh vaulted state/migration/alias hygiene.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 17. Real-Driver Polish Pass:
#     (1) Path A Live-USB Dev Override hijack prevention
#     (2) Immediate ~2 s Path A settle-boot.sh with NO USB stick
#     (3) 2-Hour Hotplug USB/SD Flight-Recorder Logging + 4 MiB RAM log caps + .prev coverage
DP_DIR="${TMP_ROOT}/init-drive-polish"
mkdir -p "${DP_DIR}/run-p3" "${DP_DIR}/run-legacy" "${DP_DIR}/run-sym"
printf 'target=os\n' > "${DP_DIR}/run-p3/p3-booted"
ln -s "${DP_DIR}/run-p3/p3-booted" "${DP_DIR}/run-sym/p3-booted"
printf 'console=ttymxc1,115200 mzd.direct_ibc=1\n' > "${DP_DIR}/cmd-ibc"
printf 'console=ttymxc1,115200 greenlight.direct_ibc=1\n' > "${DP_DIR}/cmd-gl-ibc"
printf 'console=ttymxc1,115200 mzd.direct_ibc=1 mzd_boot.live_usb=1\n' > "${DP_DIR}/cmd-liveusb"
printf 'console=ttymxc1,115200\n' > "${DP_DIR}/cmd-plain"

# 17a. Item 1: `should_run_legacy_live_usb_override` blocks hijack on Path A `p3-booted` & `live_usb=1`,
#      while keeping legacy Split-TOOB `direct_ibc=1` intact, and `/init` wires the guard.
if ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-ibc' '${DP_DIR}/run-p3'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-gl-ibc' '${DP_DIR}/run-p3'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-liveusb' '${DP_DIR}/run-legacy'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-plain' '${DP_DIR}/run-legacy'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-ibc' '${DP_DIR}/run-legacy'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-gl-ibc' '${DP_DIR}/run-legacy'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; should_run_legacy_live_usb_override '${DP_DIR}/cmd-ibc' '${DP_DIR}/run-sym'" \
    && grep -Fq '[ ! -f /run/mzd-boot/p3-booted ]' "${INIT_ALL[@]}" \
    && grep -Fq 'should_run_legacy_live_usb_override /proc/cmdline /run/mzd-boot' "${INIT_ALL[@]}"; then
    pass "Drive polish (Item 1): Path A p3-booted suppresses background live-usb-boot --scan-dev hijack"
else
    fail "Drive polish (Item 1): Live-USB hijack guard failed"
fi

# 17b. Item 2: Immediate Path A `settle-boot.sh ""` runs in Step 1b (before Step 5 USB discovery),
#      never runs twice in Step 5f, and exits 0 cleanly with NO USB stick plugged in!
DP_S1B_LINE=$(grep -n 'settle-boot.sh" ""' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
DP_S5_CALL_LINE=$(grep -n 'run_postboot_storage_and_bench' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
DP_DISC_LINE=$(grep -n 'discover_storage_partitions /dev' "${INIT_DIR}/lib-init-postboot.sh" | head -n 1 | cut -d: -f1)
DP_S5F_LINE=$(grep -n 'if \[ "\$path_a_settle_spawned" -eq 0 \]' "${INIT_DIR}/lib-init-postboot.sh" | head -n 1 | cut -d: -f1)
if [ -n "$DP_S1B_LINE" ] && [ -n "$DP_S5_CALL_LINE" ] && [ -n "$DP_DISC_LINE" ] && [ -n "$DP_S5F_LINE" ] \
    && [ "$DP_S1B_LINE" -lt "$DP_S5_CALL_LINE" ] && [ "$DP_DISC_LINE" -lt "$DP_S5F_LINE" ]; then
    pass "Drive polish (Item 2): /init spawns Path A settle-boot.sh before USB discovery and guards Step 5f against duplicate launch"
else
    fail "Drive polish (Item 2): /init Path A settle ordering/dedup failed (s1b=${DP_S1B_LINE} disc=${DP_DISC_LINE} s5f=${DP_S5F_LINE})"
fi

DP_P3_EMPTY_DEV="${DP_DIR}/empty-dev"
mkdir -p "${DP_P3_EMPTY_DEV}"
: > "${DP_DIR}/boot1.img"
printf 'ready\n' > "${DP_DIR}/healthy-ready"
cat > "${DP_DIR}/mock-mzd-boot-settle" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "${DP_DIR}/settle-args.log"
[ "\$1" = "mzb1" ] && { [ "\$2" = "read" ] || [ "\$2" = "settle" ]; } && exit 0
exit 1
EOF
chmod +x "${DP_DIR}/mock-mzd-boot-settle"
rm -f "${DP_DIR}/settle-args.log"
DP_SETTLE_OUT=$(MZD_P3_DEV=/dev/mmcblk0p4 \
    MZD_BOOT1_DEV="${DP_DIR}/boot1.img" \
    MZD_MZB1_ALLOW_REGULAR=1 \
    MZD_MENU_BIN="${DP_DIR}/mock-mzd-boot-settle" \
    MZD_HEALTH_FILE="${DP_DIR}/healthy-ready" \
    MZD_SETTLED_STAMP="${DP_DIR}/settled-stamp" \
    MZD_BOOT_RUN_DIR="${DP_DIR}/run-p3" \
    MZD_DEV_DIR="${DP_P3_EMPTY_DEV}" \
    MZD_SETTLE_TIMEOUT_S=2 \
    sh "${INIT_DIR}/settle-boot.sh" "" 2>&1)
DP_SETTLE_RC=$?
if [ "$DP_SETTLE_RC" -eq 0 ] \
    && printf '%s\n' "$DP_SETTLE_OUT" | grep -Fq 'PATH_A_BOOT_SETTLE_OK:' \
    && ! printf '%s\n' "$DP_SETTLE_OUT" | grep -Fq 'BOOT_SETTLE_SKIPPED' \
    && [ -f "${DP_DIR}/settled-stamp" ] \
    && grep -Fq "mzb1 settle --boot1 ${DP_DIR}/boot1.img" "${DP_DIR}/settle-args.log"; then
    pass "Drive polish (Item 2): settle-boot.sh \"\" settles MZB1 v2 immediately on ready and exits 0 with zero USB sticks"
else
    fail "Drive polish (Item 2): USB-less MZB1 v2 settle failed (rc=${DP_SETTLE_RC} out=${DP_SETTLE_OUT})"
fi

# 17c. Item 3 static wiring: 4 MiB supervise log caps (mzdd, mzd-guest, cprxd), 128M /tmp tmpfs,
#      and unconditional Path A `drive-diag.sh --auto-scan` launch (independent of MZD_BOOT_DEV).
CPRXD_HOOK="${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"
if grep -Fq 'supervise.sh" mzdd /tmp/mzdd.log 4194304' "${INIT_ALL[@]}" \
    && grep -Fq 'supervise.sh" mzd-guest /tmp/mzd-guest.log 4194304' "${INIT_ALL[@]}" \
    && ! grep -Fq '524288' "${INIT_ALL[@]}" \
    && grep -Fq 'supervise.sh" cprxd /tmp/cprxd.log 4194304' "$CPRXD_HOOK" \
    && grep -Fq 'size=128M,mode=1777 tmpfs /tmp' "${INIT_ALL[@]}" \
    && grep -Fq 'drive-diag.sh" --auto-scan' "${INIT_ALL[@]}"; then
    pass "Drive polish (Item 3): 4 MiB RAM log rotation caps, 128M /tmp tmpfs & unconditional Path A drive-diag --auto-scan wired"
else
    fail "Drive polish (Item 3): missing 4 MiB supervise caps, 128M /tmp tmpfs, or --auto-scan wiring"
fi

# 17d. Item 3 device-filter safety: `is_removable_writable_sd_disk` strictly allows ONLY removable
#      writable `sd[a-z]` disks (NEVER `mmcblk0`, `ffx00`, `mtd0`, non-removable, or RO OEM Nav SD!).
DP_SYS="${DP_DIR}/sys-block"
mkdir -p "${DP_SYS}/sda/sda1" "${DP_SYS}/sdb/sdb1" "${DP_SYS}/sdc/sdc1" "${DP_SYS}/sdd/sdd1" "${DP_SYS}/mmcblk0"
printf '1\n' > "${DP_SYS}/sda/removable"; printf '0\n' > "${DP_SYS}/sda/ro"; printf '0\n' > "${DP_SYS}/sda/sda1/ro"
printf '1\n' > "${DP_SYS}/sdb/removable"; printf '1\n' > "${DP_SYS}/sdb/ro"
printf '0\n' > "${DP_SYS}/sdc/removable"; printf '0\n' > "${DP_SYS}/sdc/ro"
printf '1\n' > "${DP_SYS}/sdd/removable"; printf '0\n' > "${DP_SYS}/sdd/ro"; printf '1\n' > "${DP_SYS}/sdd/sdd1/ro"
printf '0\n' > "${DP_SYS}/mmcblk0/removable"; printf '0\n' > "${DP_SYS}/mmcblk0/ro"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sda sda1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sdb sdb1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sdc sdc1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk sdd sdd1 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk mmcblk0 mmcblk0p3 '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk ffx00 '' '${DP_SYS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_removable_writable_sd_disk mtd0 '' '${DP_SYS}'"; then
    pass "Drive polish (Item 3): is_removable_writable_sd_disk allows writable USB/SD only & blocks eMMC/NAND/RO OEM Nav SD"
else
    fail "Drive polish (Item 3): is_removable_writable_sd_disk filter matrix failed"
fi

# 17e. Item 3 + Wave 10 dormant hotplug flight-recorder behavioral proof:
#      (a) Starts DORMANT with NO MZD_DRIVE_DIAG -> ZERO RAM telemetry rows, ZERO iw/bluetoothctl/
#          i2cdump probes, and ZERO USB writes while unarmed!
#      (b) Mid-drive hotplug of regular MZD_DRIVE_DIAG -> arms immediately (attach snapshot +
#          full 4 MiB logs + .prev rotated logs, ZERO secrets) to boot-001/ & latest/
#      (c) Mid-drive unplug -> detaches gracefully & returns to dormant (ZERO new telemetry rows,
#          ZERO new iw/bluetoothctl/i2cdump probes, ZERO USB writes)
#      (d) Mid-drive replug -> re-arms cleanly and flushes updated logs to boot-002/ & latest/
#      (e) Symlinked MZD_DRIVE_DIAG on hotplug -> rejected fail-closed (no boot-003/)
#      (f) SIGTERM while dormant -> exits cleanly with ZERO shutdown probes!
HP_USB="${DP_DIR}/hp-usb"
HP_LOGS="${DP_DIR}/hp-logs"
HP_RUN="${DP_DIR}/hp-run"
HP_TELEM="${DP_DIR}/hp-telem.jsonl"
HP_OUT_LOG="${DP_DIR}/hp-diag.log"
HP_PROBE_LOG="${DP_DIR}/hp-probe-calls.log"
HP_BIN="${DP_DIR}/hp-spy-bin"
mkdir -p "$HP_USB" "$HP_LOGS" "$HP_RUN" "$HP_BIN"
printf 'MZDD_CURRENT_LINE\n' > "${HP_LOGS}/mzdd.log"
printf 'MZDD_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/mzdd.log.prev"
printf 'GUEST_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/mzd-guest.log.prev"
printf 'CPRXD_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/cprxd.log.prev"
printf 'VPU_PREV_ROTATED_HOUR_1\n' > "${HP_LOGS}/vpu-daemon.log.prev"
printf 'wpa_passphrase=HOTPLUG_SECRET_NEVER_COPY\n' > "${HP_LOGS}/hostapd.conf"
printf 'HOTPLUG_SECRET_PSK\n' > "${HP_LOGS}/wifi-psk"
printf 'HOTPLUG_SECRET_HOMEKIT\n' > "${HP_LOGS}/homekit.bin"
: > "$HP_PROBE_LOG"
cat > "${HP_BIN}/iw" << EOF
#!/bin/sh
echo "iw \$*" >> "$HP_PROBE_LOG"
exit 0
EOF
cat > "${HP_BIN}/bluetoothctl" << EOF
#!/bin/sh
echo "bluetoothctl \$*" >> "$HP_PROBE_LOG"
exit 0
EOF
cat > "${HP_BIN}/i2cdump-spy" << EOF
#!/bin/sh
echo "i2cdump \$*" >> "$HP_PROBE_LOG"
exit 0
EOF
chmod +x "${HP_BIN}/iw" "${HP_BIN}/bluetoothctl" "${HP_BIN}/i2cdump-spy"

PATH="${TMP_ROOT}/d7-bin:${PATH}" \
MZD_CMUBOOT_LOCK_DIR="${DP_DIR}/hp.lock" \
MZD_DIAG_STAGE_DIR="${DP_DIR}/hp-stage" \
MZD_DIAG_ADV_LOG="${DP_DIR}/hp-adv.log" \
MZD_DIAG_HEAVY_CAM="${DP_DIR}/hp-hcam.txt" \
MZD_DIAG_HEAVY_HW="${DP_DIR}/hp-hhw.txt" \
MZD_DIAG_TELEM_LOG="$HP_TELEM" \
MZD_DIAG_SESSION_FILE="${DP_DIR}/hp-session-id" \
MZD_DIAG_REVERSE_FILE="${DP_DIR}/hp-no-rev" \
MZD_DIAG_GPIO43_FILE="${DP_DIR}/hp-no-g43" \
MZD_DIAG_SHM_CAM="${DP_DIR}/hp-no-shm" \
MZD_DIAG_LOG_SRC_DIR="$HP_LOGS" \
MZD_DIAG_RUN_DIR="$HP_RUN" \
MZD_DIAG_IW_CMD="${HP_BIN}/iw" \
MZD_DIAG_BTCTL_CMD="${HP_BIN}/bluetoothctl" \
MZD_DIAG_I2CDUMP_CMD="${HP_BIN}/i2cdump-spy" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${HP_BIN}/i2cdump-spy" \
MZD_DIAG_DORMANT_POLL_US=50000 \
MZD_DIAG_POLL_US=50000 \
MZD_DIAG_TELEM_TICKS=2 \
MZD_DIAG_FLUSH_TICKS=200 \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$HP_USB" --auto-scan >"$HP_OUT_LOG" 2>&1 &
HP_PID=$!

# (a) Wait ~250 ms (~5 dormant cycles) with NO MZD_DRIVE_DIAG -> verify 0 probes, 0 telem, 0 writes!
sleep 0.25
HP_PROBES_PRE=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_DORMANT_ZERO_PRE=0
if [ "${HP_PROBES_PRE:-0}" -eq 0 ] && [ ! -e "$HP_TELEM" ] && [ ! -e "${HP_USB}/mzd-drive-logs" ] \
    && grep -Fq 'DRIVE_DIAG_AUTOSCAN_START: mode=dormant' "$HP_OUT_LOG" 2>/dev/null; then
    HP_DORMANT_ZERO_PRE=1
fi

# (b) Mid-drive hotplug: create regular MZD_DRIVE_DIAG -> expect immediate arm + attach snapshot + flush!
: > "${HP_USB}/MZD_DRIVE_DIAG"
for _w in $(seq 1 40); do
    [ -f "${HP_USB}/mzd-drive-logs/boot-001/telemetry.jsonl" ] \
        && [ -f "${HP_USB}/mzd-drive-logs/latest/logs/vpu-daemon.log.prev" ] && break
    sleep 0.05
done
HP_B1_ROWS=$(wc -l < "${HP_USB}/mzd-drive-logs/boot-001/telemetry.jsonl" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_B1_HAS_ATTACH=0
grep -Fq 'heavy_probe reason=attach' "${HP_USB}/mzd-drive-logs/boot-001/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'ADV7180 [attach]' "${HP_USB}/mzd-drive-logs/boot-001/adv7180-regs.txt" 2>/dev/null \
    && HP_B1_HAS_ATTACH=1

# (c) Mid-drive unplug: remove MZD_DRIVE_DIAG -> expect graceful detach & return to zero-probe dormant!
rm -f "${HP_USB}/MZD_DRIVE_DIAG"
for _w in $(seq 1 40); do
    grep -Fq 'DRIVE_DIAG_DETACHED:' "$HP_OUT_LOG" 2>/dev/null && break
    sleep 0.05
done
HP_ROWS_DETACHED_START=$(wc -l < "$HP_TELEM" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_PROBES_DETACHED_START=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
printf 'MZDD_AFTER_UNPLUG_MARKER\n' >> "${HP_LOGS}/mzdd.log"
sleep 0.25
HP_ROWS_DETACHED_NOW=$(wc -l < "$HP_TELEM" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_PROBES_DETACHED_NOW=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
HP_DORMANT_AFTER_UNPLUG=0
if [ "${HP_ROWS_DETACHED_NOW:-0}" -eq "${HP_ROWS_DETACHED_START:-0}" ] \
    && [ "${HP_PROBES_DETACHED_NOW:-0}" -eq "${HP_PROBES_DETACHED_START:-0}" ] \
    && ! grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/latest/logs/mzdd.log" 2>/dev/null; then
    HP_DORMANT_AFTER_UNPLUG=1
fi

# (d) Mid-drive replug: re-create regular MZD_DRIVE_DIAG -> expect clean re-arm & boot-002/ flush!
: > "${HP_USB}/MZD_DRIVE_DIAG"
for _w in $(seq 1 40); do
    grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/boot-002/logs/mzdd.log" 2>/dev/null && break
    sleep 0.05
done

# (e) Unplug again & place a SYMLINK MZD_DRIVE_DIAG -> must stay dormant (no boot-003/)!
rm -f "${HP_USB}/MZD_DRIVE_DIAG"
sleep 0.25
printf 'decoy\n' > "${DP_DIR}/hp-sym-target"
ln -s "${DP_DIR}/hp-sym-target" "${HP_USB}/MZD_DRIVE_DIAG"
sleep 0.25
HP_PROBES_BEFORE_TERM=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)

kill -TERM "$HP_PID" 2>/dev/null || true
wait "$HP_PID" 2>/dev/null || true
HP_PROBES_AFTER_TERM=$(wc -l < "$HP_PROBE_LOG" 2>/dev/null | tr -d ' \t\r\n' || echo 0)

if [ "$HP_DORMANT_ZERO_PRE" -eq 1 ] \
    && [ "${HP_B1_ROWS:-0}" -ge 1 ] \
    && [ "$HP_B1_HAS_ATTACH" -eq 1 ] \
    && grep -Fq 'DRIVE_DIAG_HOTPLUG_ARMED:' "$HP_OUT_LOG" \
    && grep -Fq 'MZDD_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/mzdd.log.prev" 2>/dev/null \
    && grep -Fq 'GUEST_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/mzd-guest.log.prev" 2>/dev/null \
    && grep -Fq 'CPRXD_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/cprxd.log.prev" 2>/dev/null \
    && grep -Fq 'VPU_PREV_ROTATED_HOUR_1' "${HP_USB}/mzd-drive-logs/boot-001/logs/vpu-daemon.log.prev" 2>/dev/null \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-001/logs/hostapd.conf" ] \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-001/logs/wifi-psk" ] \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-001/logs/homekit.bin" ] \
    && [ "$HP_DORMANT_AFTER_UNPLUG" -eq 1 ] \
    && grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/boot-002/logs/mzdd.log" 2>/dev/null \
    && grep -Fq 'MZDD_AFTER_UNPLUG_MARKER' "${HP_USB}/mzd-drive-logs/latest/logs/mzdd.log" 2>/dev/null \
    && [ ! -e "${HP_USB}/mzd-drive-logs/boot-003" ] \
    && [ "${HP_PROBES_AFTER_TERM:-0}" -eq "${HP_PROBES_BEFORE_TERM:-0}" ] \
    && [ ! -e "${DP_DIR}/hp-stage" ]; then
    pass "Drive polish + Wave 10 (Item 3): dormant auto-scan emits 0 iw/bt/i2c/writes unarmed, arms on hotplug with attach snapshot+.prev logs, drops back to dormant on unplug/SIGTERM & rejects symlinks"
else
    fail "Drive polish + Wave 10 (Item 3): dormant hotplug test failed (zero_pre=${HP_DORMANT_ZERO_PRE} probes_pre=${HP_PROBES_PRE} b1_rows=${HP_B1_ROWS} attach=${HP_B1_HAS_ATTACH} dorm_unplug=${HP_DORMANT_AFTER_UNPLUG} term_probes=${HP_PROBES_BEFORE_TERM}->${HP_PROBES_AFTER_TERM} log=$(cat "$HP_OUT_LOG" 2>/dev/null))"
fi

echo ""
echo "[18/18] cprxd.sh vaulted CarPlay state dir, legacy migration, BT alias parity & fail-loudly hygiene"

CPRXD_HOOK="${REPO_DIR}/bsp/mazda-gen1/layers/cprxd/etc/mzd/services.d/cprxd.sh"
CP_DIR="${TMP_ROOT}/cprxd-hook-test"
mkdir -p "$CP_DIR"

# 18a. Static contract check
if grep -Fq 'STATE_DIR="${CPRX_ROOT}/var/lib/greenlight/carplay"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_HOMEKIT="$STATE_DIR/homekit.bin"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_BT_CACHE="$STATE_DIR/bt-last.txt"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_NAME="$cp_bt_alias"' "$CPRXD_HOOK" \
    && grep -Fq 'export CPRX_BT_ALIAS="$cp_bt_alias"' "$CPRXD_HOOK" \
    && grep -Fq -- '--name "$cp_bt_alias"' "$CPRXD_HOOK" \
    && ! grep -Ev '^[[:space:]]*#' "$CPRXD_HOOK" | grep -Eq '(^|[[:space:];])STATE_DIR=.*(/var/lib/mzd/cprxd)|mkdir.*/var/lib/mzd/cprxd|export[[:space:]]+CPRX_BOSE_SPLIT='; then
    pass "cprxd.sh static contract: defaults to vaulted /var/lib/greenlight/carplay, exports CPRX_NAME/CPRX_BT_ALIAS/--name, keeps CPRX_BOSE_SPLIT default false"
else
    fail "cprxd.sh static contract violated"
fi

# 18b. Fresh install behavioral proof (empty vaulted dir, NO pre-existing homekit.bin)
CP_MOCK_INIT="${CP_DIR}/mock-init"
mkdir -p "$CP_MOCK_INIT"
cp -f "${INIT_DIR}/lib-identity.sh" "${INIT_DIR}"/lib-boot-*.sh "${INIT_DIR}"/lib-runtime*.sh "${CP_MOCK_INIT}/"
cat > "${CP_MOCK_INIT}/supervise.sh" << 'SUP_EOF'
#!/bin/sh
env_out="${CPRX_ROOT}/captured.env"
argv_out="${CPRX_ROOT}/captured.argv"
{
    printf 'CPRX_RUN_DIR=%s\n' "${CPRX_RUN_DIR:-}"
    printf 'CPRX_HOMEKIT=%s\n' "${CPRX_HOMEKIT:-}"
    printf 'CPRX_BT_CACHE=%s\n' "${CPRX_BT_CACHE:-}"
    printf 'CPRX_NAME=%s\n' "${CPRX_NAME:-}"
    printf 'CPRX_BT_ALIAS=%s\n' "${CPRX_BT_ALIAS:-}"
    printf 'CPRX_BOSE_SPLIT=%s\n' "${CPRX_BOSE_SPLIT:-<unset>}"
} > "$env_out"
: > "$argv_out"
for a in "$@"; do
    printf '%s\n' "$a" >> "$argv_out"
done
exit 0
SUP_EOF
chmod +x "${CP_MOCK_INIT}/supervise.sh"

CP_FRESH="${CP_DIR}/fresh"
mkdir -p "${CP_FRESH}/usr/bin" "${CP_FRESH}/tmp" "${CP_FRESH}/etc/mzd" \
    "${CP_FRESH}/run/mzd-init" "${CP_FRESH}/sys/class/net/wlan0" "${CP_FRESH}/var/lib/bluetooth/AA:BB:CC:DD:EE:01/11:22:33:44:55:66"
printf '#!/bin/sh\nexit 0\n' > "${CP_FRESH}/usr/bin/cprxd"
chmod +x "${CP_FRESH}/usr/bin/cprxd"
printf 'aa:bb:cc:dd:ee:02\n' > "${CP_FRESH}/sys/class/net/wlan0/address"
printf '[LinkKey]\nKey=00112233\n' > "${CP_FRESH}/var/lib/bluetooth/AA:BB:CC:DD:EE:01/11:22:33:44:55:66/info"
printf 'Mazda Greenlight\n' > "${CP_FRESH}/run/mzd-init/bt-name"
printf '11\n' > "${CP_FRESH}/run/mzd-init/wifi-channel"

CP_FRESH_RC=0
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_FRESH}/run/mzd-init" \
CPRX_ROOT="$CP_FRESH" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || CP_FRESH_RC=$?

CP_FRESH_MODE=$(ls -ld "${CP_FRESH}/var/lib/greenlight/carplay" | awk '{print substr($1, 1, 10)}')
if [ "$CP_FRESH_RC" -eq 0 ] \
    && [ -d "${CP_FRESH}/var/lib/greenlight/carplay" ] \
    && [ "$CP_FRESH_MODE" = "drwx------" ] \
    && [ ! -e "${CP_FRESH}/var/lib/mzd/cprxd" ] \
    && grep -Fxq "CPRX_HOMEKIT=${CP_FRESH}/var/lib/greenlight/carplay/homekit.bin" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_BT_CACHE=${CP_FRESH}/var/lib/greenlight/carplay/bt-last.txt" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_NAME=Mazda Greenlight" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_BT_ALIAS=Mazda Greenlight" "${CP_FRESH}/captured.env" \
    && grep -Fxq "CPRX_BOSE_SPLIT=<unset>" "${CP_FRESH}/captured.env" \
    && grep -Fxq -- "--name" "${CP_FRESH}/captured.argv" \
    && grep -Fxq "Mazda Greenlight" "${CP_FRESH}/captured.argv" \
    && grep -Fxq "11:22:33:44:55:66" "${CP_FRESH}/var/lib/greenlight/carplay/bt-last.txt"; then
    pass "cprxd.sh fresh install: uses vaulted /var/lib/greenlight/carplay (never creates /var/lib/mzd/cprxd), seeds bt-last.txt & syncs Mazda Greenlight alias"
else
    fail "cprxd.sh fresh install failed (rc=${CP_FRESH_RC} env=$(cat "${CP_FRESH}/captured.env" 2>/dev/null) argv=$(cat "${CP_FRESH}/captured.argv" 2>/dev/null))"
fi

# 18c. Legacy migration from /var/lib/mzd/cprxd -> /var/lib/greenlight/carplay (plus no-clobber & symlink reject)
CP_MIG="${CP_DIR}/migrate"
mkdir -p "${CP_MIG}/usr/bin" "${CP_MIG}/tmp" "${CP_MIG}/etc/mzd" \
    "${CP_MIG}/run/mzd-init" "${CP_MIG}/sys/class/net/wlan0" "${CP_MIG}/var/lib/mzd/cprxd"
printf '#!/bin/sh\nexit 0\n' > "${CP_MIG}/usr/bin/cprxd"
chmod +x "${CP_MIG}/usr/bin/cprxd"
printf 'aa:bb:cc:dd:ee:02\n' > "${CP_MIG}/sys/class/net/wlan0/address"
printf 'LEGACY_HAP_PAIRING_BLOB_V1' > "${CP_MIG}/var/lib/mzd/cprxd/homekit.bin"
printf '22:33:44:55:66:77\n' > "${CP_MIG}/var/lib/mzd/cprxd/bt-last.txt"

CP_MIG_RC=0
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_MIG}/run/mzd-init" \
CPRX_ROOT="$CP_MIG" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || CP_MIG_RC=$?

CP_MIG_MODE=$(ls -l "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin" 2>/dev/null | awk '{print substr($1, 1, 10)}')
MIG_OK=0
if [ "$CP_MIG_RC" -eq 0 ] \
    && [ "$CP_MIG_MODE" = "-rw-------" ] \
    && [ "$(cat "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin" 2>/dev/null)" = "LEGACY_HAP_PAIRING_BLOB_V1" ] \
    && [ "$(cat "${CP_MIG}/var/lib/greenlight/carplay/bt-last.txt" 2>/dev/null)" = "22:33:44:55:66:77" ] \
    && grep -Fq 'CPRXD_VAULT_MIGRATE: migrated legacy homekit.bin' "${CP_MIG}/tmp/cprxd.log"; then
    MIG_OK=1
fi

# Re-run after modifying vaulted homekit.bin -> legacy file must NEVER clobber existing vaulted file!
printf 'VAULTED_NEWER_PAIRING_V2' > "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin"
printf 'OLD_STALE_LEGACY_V0' > "${CP_MIG}/var/lib/mzd/cprxd/homekit.bin"
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_MIG}/run/mzd-init" \
CPRX_ROOT="$CP_MIG" \
CPRX_WLAN_WAIT_TICKS=1 \
MZD_BT_NAME="" \
MZD_INSTALLED_OS_NAME="" \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || MIG_OK=0

# Symlinked legacy homekit.bin must NEVER be migrated!
CP_MIG_SYM="${CP_DIR}/migrate-sym"
mkdir -p "${CP_MIG_SYM}/usr/bin" "${CP_MIG_SYM}/tmp" "${CP_MIG_SYM}/etc/mzd" \
    "${CP_MIG_SYM}/run/mzd-init" "${CP_MIG_SYM}/sys/class/net/wlan0" "${CP_MIG_SYM}/var/lib/mzd/cprxd"
printf '#!/bin/sh\nexit 0\n' > "${CP_MIG_SYM}/usr/bin/cprxd"
chmod +x "${CP_MIG_SYM}/usr/bin/cprxd"
printf 'aa:bb:cc:dd:ee:02\n' > "${CP_MIG_SYM}/sys/class/net/wlan0/address"
printf 'SECRET_HOST_FILE' > "${CP_DIR}/legacy-sym-target"
ln -s "${CP_DIR}/legacy-sym-target" "${CP_MIG_SYM}/var/lib/mzd/cprxd/homekit.bin"
MZD_INIT_DIR="$CP_MOCK_INIT" \
MZD_INIT_RUN_DIR="${CP_MIG_SYM}/run/mzd-init" \
CPRX_ROOT="$CP_MIG_SYM" \
CPRX_WLAN_WAIT_TICKS=1 \
sh "$CPRXD_HOOK" >/dev/null 2>&1 || MIG_OK=0

if [ "$MIG_OK" -eq 1 ] \
    && [ "$(cat "${CP_MIG}/var/lib/greenlight/carplay/homekit.bin" 2>/dev/null)" = "VAULTED_NEWER_PAIRING_V2" ] \
    && [ ! -e "${CP_MIG_SYM}/var/lib/greenlight/carplay/homekit.bin" ]; then
    pass "cprxd.sh legacy migration: atomically migrates legacy homekit.bin/bt-last.txt, never clobbers vaulted files & ignores legacy symlinks"
else
    fail "cprxd.sh legacy migration test failed (rc=${CP_MIG_RC} mig_ok=${MIG_OK})"
fi

# 18d. Canonical BT alias reader priority (`MZD_BT_NAME` -> `/run/mzd-init/bt-name` -> `/etc/mzd/bt-name` -> `Mazda Connect`)
CP_ALIAS_RUN="${CP_DIR}/alias-run"
CP_ALIAS_ETC="${CP_DIR}/alias-etc"
mkdir -p "$CP_ALIAS_RUN" "$CP_ALIAS_ETC"

a_fallback=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
printf 'My Custom Roadster\n' > "${CP_ALIAS_ETC}/bt-name"
a_etc=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_ETC}/bt-name"
printf 'Symlink ETC\n' > "${CP_DIR}/sym-etc-target"
ln -s "${CP_DIR}/sym-etc-target" "${CP_ALIAS_ETC}/bt-name"
a_etc_sym=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_ETC}/bt-name"
printf 'My Custom Roadster\n' > "${CP_ALIAS_ETC}/bt-name"
printf 'Mazda Greenlight\n' > "${CP_ALIAS_RUN}/bt-name"
a_run=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_RUN}/bt-name"
printf 'Symlink RUN\n' > "${CP_DIR}/sym-run-target"
ln -s "${CP_DIR}/sym-run-target" "${CP_ALIAS_RUN}/bt-name"
a_run_sym=$(MZD_BT_NAME="" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")
rm -f "${CP_ALIAS_RUN}/bt-name"
printf 'Mazda Greenlight\n' > "${CP_ALIAS_RUN}/bt-name"
a_env_bt=$(MZD_BT_NAME="Env Mazda" sh -c "CPRXD_SOURCE_ONLY=1 . '$CPRXD_HOOK'; resolve_cprx_bt_alias '$CP_ALIAS_RUN' '$CP_ALIAS_ETC'")

if [ "$a_fallback" = "Mazda Connect" ] \
    && [ "$a_etc" = "My Custom Roadster" ] \
    && [ "$a_etc_sym" = "Mazda Connect" ] \
    && [ "$a_run" = "Mazda Greenlight" ] \
    && [ "$a_run_sym" = "My Custom Roadster" ] \
    && [ "$a_env_bt" = "Env Mazda" ] \
    && ! grep -Fq 'cprxd_parse_guest_toml_name' "$CPRXD_HOOK" \
    && ! grep -Fq 'cprxd_derive_bt_name_from_os_name' "$CPRXD_HOOK"; then
    pass "cprxd.sh canonical BT alias reader honors MZD_BT_NAME -> /run/mzd-init/bt-name -> /etc/mzd/bt-name -> Mazda Connect, rejects symlinks & removes duplicated guest.toml awk"
else
    fail "cprxd.sh canonical BT alias mismatch (fb='$a_fallback' etc='$a_etc' etc_sym='$a_etc_sym' run='$a_run' run_sym='$a_run_sym' env_bt='$a_env_bt')"
fi

# 18e. Fail-loudly hygiene (missing binary, symlinked binary, symlinked vault dir, symlinked homekit.bin, symlinked run dir)
CP_FAIL_OK=1
# (i) Missing cprxd binary MUST exit non-zero and emit CPRXD_FATAL (never silent exit 0!)
CP_NOBIN="${CP_DIR}/nobin"
mkdir -p "${CP_NOBIN}/tmp"
NOBIN_RC=0
NOBIN_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_NOBIN" sh "$CPRXD_HOOK" 2>&1) || NOBIN_RC=$?
if [ "$NOBIN_RC" -eq 0 ] || ! printf '%s\n' "$NOBIN_OUT" | grep -Fq 'CPRXD_FATAL: cprxd binary missing'; then
    CP_FAIL_OK=0
fi

# (ii) Symlinked /usr/bin/cprxd MUST fail loudly!
CP_SYMBIN="${CP_DIR}/symbin"
mkdir -p "${CP_SYMBIN}/usr/bin" "${CP_SYMBIN}/tmp"
ln -s "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMBIN}/usr/bin/cprxd"
SYMBIN_RC=0
SYMBIN_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMBIN" sh "$CPRXD_HOOK" 2>&1) || SYMBIN_RC=$?
if [ "$SYMBIN_RC" -eq 0 ] || ! printf '%s\n' "$SYMBIN_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked cprxd binary'; then
    CP_FAIL_OK=0
fi

# (iii) Symlinked /var/lib/greenlight/carplay MUST fail loudly!
CP_SYMV="${CP_DIR}/symvault"
mkdir -p "${CP_SYMV}/usr/bin" "${CP_SYMV}/tmp" "${CP_SYMV}/var/lib/greenlight" "${CP_DIR}/real-target-dir"
cp -f "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMV}/usr/bin/cprxd"
ln -s "${CP_DIR}/real-target-dir" "${CP_SYMV}/var/lib/greenlight/carplay"
SYMV_RC=0
SYMV_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMV" sh "$CPRXD_HOOK" 2>&1) || SYMV_RC=$?
if [ "$SYMV_RC" -eq 0 ] || ! printf '%s\n' "$SYMV_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked or non-directory vaulted CarPlay dir'; then
    CP_FAIL_OK=0
fi

# (iv) Symlinked homekit.bin inside vaulted dir MUST fail loudly!
CP_SYMHK="${CP_DIR}/symhk"
mkdir -p "${CP_SYMHK}/usr/bin" "${CP_SYMHK}/tmp" "${CP_SYMHK}/var/lib/greenlight/carplay"
cp -f "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMHK}/usr/bin/cprxd"
ln -s "${CP_DIR}/legacy-sym-target" "${CP_SYMHK}/var/lib/greenlight/carplay/homekit.bin"
SYMHK_RC=0
SYMHK_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMHK" sh "$CPRXD_HOOK" 2>&1) || SYMHK_RC=$?
if [ "$SYMHK_RC" -eq 0 ] || ! printf '%s\n' "$SYMHK_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked or non-regular state file'; then
    CP_FAIL_OK=0
fi

# (v) Symlinked /run/cprxd MUST fail loudly!
CP_SYMRUN="${CP_DIR}/symrun"
mkdir -p "${CP_SYMRUN}/usr/bin" "${CP_SYMRUN}/tmp" "${CP_SYMRUN}/run"
cp -f "${CP_FRESH}/usr/bin/cprxd" "${CP_SYMRUN}/usr/bin/cprxd"
ln -s "${CP_DIR}/real-target-dir" "${CP_SYMRUN}/run/cprxd"
SYMRUN_RC=0
SYMRUN_OUT=$(MZD_INIT_DIR="$CP_MOCK_INIT" CPRX_ROOT="$CP_SYMRUN" sh "$CPRXD_HOOK" 2>&1) || SYMRUN_RC=$?
if [ "$SYMRUN_RC" -eq 0 ] || ! printf '%s\n' "$SYMRUN_OUT" | grep -Fq 'CPRXD_FATAL: refusing symlinked or non-directory socket dir'; then
    CP_FAIL_OK=0
fi

if [ "$CP_FAIL_OK" -eq 1 ]; then
    pass "cprxd.sh fail-loudly hygiene: missing binary, symlinked binary, symlinked vault dir, symlinked homekit.bin & symlinked /run/cprxd all fail loudly (rc!=0 + CPRXD_FATAL)"
else
    fail "cprxd.sh fail-loudly check failed (nobin=${NOBIN_RC} symbin=${SYMBIN_RC} symv=${SYMV_RC} symhk=${SYMHK_RC} symrun=${SYMRUN_RC})"
fi

