#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: mzd-carrier settle, supervise.sh, bt-addr wiring, cold DTS/Kconfig/vault & rescue.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 6. Real End-to-End settle-boot.sh + Real mzd-carrier Integration
# ---------------------------------------------------------------------------
echo "[6/18] Real mzd-carrier settle gating & atomic state reset"
BOOT_BIN="${CARGO_TARGET_DIR:-${REPO_DIR}/target}/debug/mzd-carrier"
if [ ! -x "$BOOT_BIN" ]; then
    if ! command -v cargo >/dev/null 2>&1; then
        for cargo_dir in "${HOME}/.cargo/bin" /opt/homebrew/opt/rustup/bin /usr/local/opt/rustup/bin; do
            if [ -x "${cargo_dir}/cargo" ]; then
                export PATH="${cargo_dir}:${PATH}"
                break
            fi
        done
    fi
    cargo build --manifest-path "${REPO_DIR}/Cargo.toml" -p mzd-carrier --bin mzd-carrier --quiet
fi

ART_MOCK="${TMP_ROOT}/artifacts"
CMUBOOT_MOCK="${TMP_ROOT}/cmuboot"
mkdir -p "$ART_MOCK" "$CMUBOOT_MOCK"
python3 - "$ART_MOCK" << 'PYEOF'
import gzip, os, struct, sys
d = sys.argv[1]
# Valid ELF32 ARM header for oc_kexec_jump-hw11.ko
elf = bytearray(64)
elf[0:4] = b"\x7fELF"
elf[4] = 1  # ELFCLASS32
elf[5] = 1  # ELFDATA2LSB
struct.pack_into("<HH", elf, 16, 1, 40)  # ET_REL, EM_ARM
with open(os.path.join(d, "oc_kexec_jump-hw11.ko"), "wb") as f:
    f.write(elf)
# Valid ARM zImage magic (0x016f2818 at offset 36, >= 4096 bytes)
zimg = bytearray(4096)
struct.pack_into("<III", zimg, 36, 0x016F2818, 0, len(zimg))
with open(os.path.join(d, "zImage-7.3.7-greenlight-hw11"), "wb") as f:
    f.write(zimg)
# Valid FDT header (0xd00dfeed + totalsize)
dtb = bytearray(64)
struct.pack_into(">II", dtb, 0, 0xD00DFEED, len(dtb))
with open(os.path.join(d, "imx6q-mazda-cmu.dtb"), "wb") as f:
    f.write(dtb)
# Valid gzip initramfs
with gzip.open(os.path.join(d, "initramfs-hw11.cpio.gz"), "wb") as f:
    f.write(b"070701" + b"0" * 104 + b"TRAILER!!!\x00")
PYEOF

"$BOOT_BIN" pack --artifact-dir "$ART_MOCK" --out-dir "$CMUBOOT_MOCK" --max-unsettled-boots 2 >/dev/null
# Simulate an unsettled boot (boot 1 decremented 2 -> 1 before kexec)
MANIFEST_SHA="$(grep '^manifest_sha256=' "${CMUBOOT_MOCK}/cmu-boot.state" | cut -d= -f2)"
cat > "${CMUBOOT_MOCK}/cmu-boot.state" << EOF
schema=1
status=unsettled
remaining_attempts=1
max_attempts=2
boot_count=1
manifest_sha256=${MANIFEST_SHA}
EOF

HEALTH_MOCK="${TMP_ROOT}/run/healthy"
SETTLED_MOCK="${TMP_ROOT}/run/settled"
mkdir -p "${TMP_ROOT}/run"

# 7a: Unhealthy (missing stamp) MUST refuse settle and leave remaining_attempts=1
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=1 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null 2>&1; then
    fail "settle-boot.sh must fail when health marker is missing"
else
    pass "settle-boot.sh refuses settle when daemon is unhealthy"
fi
assert_eq "$(grep '^remaining_attempts=' "${CMUBOOT_MOCK}/cmu-boot.state")" "remaining_attempts=1" "unhealthy boot leaves remaining_attempts=1"

# 7b: Symlink health stamp MUST fail closed
printf 'status=healthy\n' > "${TMP_ROOT}/decoy-healthy"
ln -s "${TMP_ROOT}/decoy-healthy" "$HEALTH_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=1 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null 2>&1; then
    fail "settle-boot.sh must reject symlinked health marker"
else
    pass "settle-boot.sh rejects symlinked health marker"
fi
rm -f "$HEALTH_MOCK"

# 7b-2: Bogus / partial health file content MUST still fail closed
printf 'not-ready\n' > "$HEALTH_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=1 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null 2>&1; then
    fail "settle-boot.sh must reject bogus health marker content"
else
    pass "settle-boot.sh rejects bogus health marker content"
fi
rm -f "$HEALTH_MOCK"

# 7c: Legitimate regular health file (`status=healthy`) -> real mzd-carrier settle succeeds & resets attempts to 2!
printf 'status=healthy\nmode=kodo_gles2\nvip_acks=3\nwdi_kicks=2\n' > "$HEALTH_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=2 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null; then
    pass "settle-boot.sh invokes real mzd-carrier settle when healthy (status=healthy)"
else
    fail "settle-boot.sh failed on healthy daemon (status=healthy)"
fi
assert_eq "$(grep '^status=' "${CMUBOOT_MOCK}/cmu-boot.state")" "status=settled" "cmu-boot.state status reset to settled"
assert_eq "$(grep '^remaining_attempts=' "${CMUBOOT_MOCK}/cmu-boot.state")" "remaining_attempts=2" "cmu-boot.state remaining_attempts restored to 2"
assert_eq "$(grep '^boot_count=' "${CMUBOOT_MOCK}/cmu-boot.state")" "boot_count=1" "cmu-boot.state preserves boot_count=1"

# 7d: Exact `mzdd` `/run/mzd/healthy` payload (`ready\n`) MUST also settle cleanly (Phase 5 P0)!
cat > "${CMUBOOT_MOCK}/cmu-boot.state" << 'EOF'
schema = 1
status = "booting"
remaining_attempts = 1
boot_count = 2
EOF
printf 'ready\n' > "$HEALTH_MOCK"
rm -f "$SETTLED_MOCK"
if MZD_HEALTH_FILE="$HEALTH_MOCK" MZD_SETTLED_STAMP="$SETTLED_MOCK" MZD_SETTLE_TIMEOUT_S=2 MZD_BOOT_BIN="$BOOT_BIN" \
    sh "${INIT_DIR}/settle-boot.sh" --dir-mode "$CMUBOOT_MOCK" >/dev/null; then
    pass "settle-boot.sh settles cleanly on mzdd 'ready' /run/mzd/healthy sentinel"
else
    fail "settle-boot.sh failed on mzdd 'ready' /run/mzd/healthy sentinel"
fi
assert_eq "$(grep '^status=' "${CMUBOOT_MOCK}/cmu-boot.state")" "status=settled" "cmu-boot.state status reset to settled on mzdd ready"
assert_eq "$(grep '^remaining_attempts=' "${CMUBOOT_MOCK}/cmu-boot.state")" "remaining_attempts=2" "cmu-boot.state remaining_attempts restored to 2 on mzdd ready"

# 7e: settle-boot.sh reuses already-mounted RO USB block device via remount,rw -> settle -> remount,ro
#     instead of failing EBUSY (rc=15) when /dev/sdb1 is already mounted RO at /run/mzd/usb-bundle/sdb1!
REUSE_TMP="${TMP_ROOT}/settle-reuse"
REUSE_BIN="${REUSE_TMP}/bin"
REUSE_MNT="${REUSE_TMP}/usb-bundle-sdb1"
REUSE_MOUNTS="${REUSE_TMP}/proc-mounts"
REUSE_MOUNT_LOG="${REUSE_TMP}/mount.log"
REUSE_UMOUNT_LOG="${REUSE_TMP}/umount.log"
mkdir -p "$REUSE_BIN" "$REUSE_MNT"
cp -R "${CMUBOOT_MOCK}/." "$REUSE_MNT/"
cat > "${REUSE_MNT}/cmu-boot.state" << 'EOF'
schema=1
status=unsettled
remaining_attempts=1
max_attempts=2
boot_count=1
skip_next_boot=false
EOF
printf '/dev/sdb1 %s vfat ro,nosuid,nodev,noexec,relatime 0 0\n' "$REUSE_MNT" > "$REUSE_MOUNTS"
cat > "${REUSE_BIN}/mount" << EOF
#!/bin/sh
printf 'MOUNT: %s\n' "\$*" >> "${REUSE_MOUNT_LOG}"
exit 0
EOF
cat > "${REUSE_BIN}/umount" << EOF
#!/bin/sh
printf 'UMOUNT: %s\n' "\$*" >> "${REUSE_UMOUNT_LOG}"
exit 0
EOF
chmod +x "${REUSE_BIN}/mount" "${REUSE_BIN}/umount"
: > "$REUSE_MOUNT_LOG"
: > "$REUSE_UMOUNT_LOG"
if PATH="${REUSE_BIN}:$PATH" \
    MZD_PROC_MOUNTS="$REUSE_MOUNTS" \
    MZD_BOOT_BIN="$BOOT_BIN" \
    MZD_SETTLE_TEST_ALLOW_NONBLOCK=1 \
    sh "${INIT_DIR}/settle-boot.sh" --locked-mount /dev/sdb1 >/dev/null 2>&1; then
    pass "settle-boot.sh reuses already-mounted RO USB mountpoint without EBUSY"
else
    fail "settle-boot.sh failed to reuse already-mounted RO USB mountpoint"
fi
if grep -Fq "MOUNT: -o remount,rw,noatime,sync,nosuid,nodev,noexec ${REUSE_MNT}" "$REUSE_MOUNT_LOG"; then
    pass "settle-boot.sh remounts existing RO mountpoint RW (preserving nosuid,nodev,noexec) before settle"
else
    fail "settle-boot.sh did not remount existing RO mountpoint RW with security flags (log=$(cat "$REUSE_MOUNT_LOG" 2>/dev/null))"
fi
if grep -Fq "MOUNT: -o remount,ro,noatime,nosuid,nodev,noexec ${REUSE_MNT}" "$REUSE_MOUNT_LOG"; then
    pass "settle-boot.sh restores existing RO mountpoint back to RO (preserving nosuid,nodev,noexec) after settle"
else
    fail "settle-boot.sh did not restore existing RO mountpoint RO with security flags (log=$(cat "$REUSE_MOUNT_LOG" 2>/dev/null))"
fi
assert_eq "$(wc -l < "$REUSE_UMOUNT_LOG" | tr -d ' \t\r\n')" "0" "settle-boot.sh NEVER unmounts reused existing mountpoint"
assert_eq "$(grep '^status=' "${REUSE_MNT}/cmu-boot.state")" "status=settled" "settle-boot.sh settled cmu-boot.state on reused mountpoint"
assert_eq "$(grep '^remaining_attempts=' "${REUSE_MNT}/cmu-boot.state")" "remaining_attempts=2" "settle-boot.sh restored remaining_attempts=2 on reused mountpoint"

# ---------------------------------------------------------------------------
# 7. supervise.sh Crash-Restart, Log Rotation & Clean SIGTERM
# ---------------------------------------------------------------------------
echo "[7/18] supervise.sh crash-restart, bounded log rotation & SIGTERM"
SUP_RUN="${TMP_ROOT}/sup-run"
SUP_LOG="${TMP_ROOT}/sup.log"
CRASH_COUNT="${TMP_ROOT}/crash-count"
cat > "${TMP_ROOT}/crasher.sh" << 'EOF'
#!/bin/sh
c=0
[ -f "$1" ] && c=$(cat "$1")
c=$((c + 1))
echo "$c" > "$1"
echo "012345678901234567890123456789012345678901234567890123456789-run-$c"
exit 42
EOF
chmod +x "${TMP_ROOT}/crasher.sh"

MZD_SUPERVISE_RUN_DIR="$SUP_RUN" MZD_SUPERVISE_MAX_RESTARTS=2 MZD_SUPERVISE_BACKOFF_MAX=1 \
    sh "${INIT_DIR}/supervise.sh" test-crash "$SUP_LOG" 64 -- "${TMP_ROOT}/crasher.sh" "$CRASH_COUNT"
assert_eq "$(cat "$CRASH_COUNT")" "2" "supervise.sh restarted crashing child twice"
if [ -f "${SUP_LOG}.prev" ]; then
    pass "supervise.sh rotated oversized log to .prev"
else
    fail "supervise.sh did not rotate log above max_log_bytes"
fi
if [ ! -e "${SUP_RUN}/test-crash.pid" ] && [ ! -e "${SUP_RUN}/supervise-test-crash.pid" ]; then
    pass "supervise.sh cleaned up PID files on exit"
else
    fail "supervise.sh left stale PID files"
fi

MZD_SUPERVISE_RUN_DIR="$SUP_RUN" sh "${INIT_DIR}/supervise.sh" test-term "${TMP_ROOT}/term.log" 4096 -- sleep 30 &
SUP_PID=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -f "${SUP_RUN}/test-term.pid" ] && break
    sleep 0.1
done
CHILD_PID="$(cat "${SUP_RUN}/test-term.pid" 2>/dev/null || echo "")"
kill -TERM "$SUP_PID"
wait "$SUP_PID" || true
if [ -n "$CHILD_PID" ] && ! kill -0 "$CHILD_PID" 2>/dev/null; then
    pass "supervise.sh forwarded SIGTERM and terminated child cleanly"
else
    fail "supervise.sh did not terminate child PID '$CHILD_PID'"
fi

# ---------------------------------------------------------------------------
# 9. Cold-Boot WL1285Q BD_ADDR Programming via Native `mzd-carrier bt-addr` (#47/#50)
# ---------------------------------------------------------------------------
echo "[8/18] sync_bt_public_addr native mzd-carrier bt-addr wiring (cold, warm, wlan0-1 fallback)"

if "$BOOT_BIN" --help 2>&1 | grep -Fq "mzd-carrier bt-addr"; then
    pass "#47/#50: real mzd-carrier supports native bt-addr subcommand"
else
    fail "#47/#50: real mzd-carrier missing bt-addr subcommand"
fi

BT_ADDR_LOG="${TMP_ROOT}/bt-pubaddr-calls.log"
cat > "${TMP_ROOT}/mock-boot-btaddr.sh" << EOF
#!/bin/sh
echo "mzd-carrier \$*" >> "$BT_ADDR_LOG"
changed="\${MOCK_BT_CHANGED:-1}"
mac=""
for a in "\$@"; do mac="\$a"; done
echo "BT_ADDR_OK: index=0 addr=\$mac changed=\$changed"
exit 0
EOF
chmod +x "${TMP_ROOT}/mock-boot-btaddr.sh"

# Cold boot (changed=1, bonded BlueZ adapter dir): emits BT_ADDR_OK + BT_BDADDR_PROGRAMMED under </dev/null
: > "$BT_ADDR_LOG"
sync_out="$(MOCK_BT_CHANGED=1 MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'" </dev/null)"
if printf '%s\n' "$sync_out" | grep -Fq "BT_ADDR_OK: index=0 addr=11:22:33:44:55:66 changed=1" \
    && printf '%s\n' "$sync_out" | grep -Fq "BT_BDADDR_PROGRAMMED: hci0 addr=11:22:33:44:55:66 target=11:22:33:44:55:66" \
    && grep -Fq "mzd-carrier bt-addr --index 0 --timeout-ms 8000 11:22:33:44:55:66" "$BT_ADDR_LOG"; then
    pass "#47/#50: cold boot invokes mzd-carrier bt-addr with 8000 ms timeout and emits BT_BDADDR_PROGRAMMED"
else
    fail "#47/#50: unexpected cold bt-addr output='$sync_out' log='$(cat "$BT_ADDR_LOG")'"
fi

# Warm boot (changed=0): single call, emits BT_ADDR_OK only (no redundant BT_BDADDR_PROGRAMMED)
: > "$BT_ADDR_LOG"
warm_out="$(MOCK_BT_CHANGED=0 MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'" </dev/null)"
if printf '%s\n' "$warm_out" | grep -Fq "BT_ADDR_OK: index=0 addr=11:22:33:44:55:66 changed=0" \
    && ! printf '%s\n' "$warm_out" | grep -Fq "BT_BDADDR_PROGRAMMED"; then
    pass "#47/#50: warm boot matching BD_ADDR completes in single bt-addr call (changed=0)"
else
    fail "#47/#50: unexpected warm bt-addr output='$warm_out' log='$(cat "$BT_ADDR_LOG")'"
fi

# Empty BlueZ dir fallback: derives LAA wlan0 MAC - 1 (02:00:5E:00:53:37) and passes to bt-addr
: > "$BT_ADDR_LOG"
fb_out="$(MOCK_BT_CHANGED=1 MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${TMP_ROOT}/empty-bluez' '${WLAN_ADDR_MOCK}'" </dev/null)"
if grep -Fq "mzd-carrier bt-addr --index 0 --timeout-ms 8000 02:00:5E:00:53:37" "$BT_ADDR_LOG" \
    && printf '%s\n' "$fb_out" | grep -Fq "BT_BDADDR_PROGRAMMED: hci0 addr=02:00:5E:00:53:37 target=02:00:5E:00:53:37"; then
    pass "#47/#50/Drive #2: empty BlueZ fallback passes dual-boot-isolated LAA wlan0 MAC - 1 to native mzd-carrier bt-addr (8000 ms)"
else
    fail "#47/#50/Drive #2: unexpected LAA wlan0-1 fallback output='$fb_out' log='$(cat "$BT_ADDR_LOG")'"
fi

# Loud failure check: when mzd-carrier bt-addr fails, sync_bt_public_addr MUST log BT_ADDR_SYNC_FAIL loudly
cat > "${TMP_ROOT}/mock-boot-btaddr-fail.sh" << 'EOF'
#!/bin/sh
echo "BT_ADDR_FAIL: MGMT timeout: hci0 did not appear within 8000 ms" >&2
exit 1
EOF
chmod +x "${TMP_ROOT}/mock-boot-btaddr-fail.sh"
bt_fail_out="$(MZD_BOOT_BIN="${TMP_ROOT}/mock-boot-btaddr-fail.sh" MZD_BT_TEST_NO_SLEEP=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync_bt_public_addr '${BLUEZ_MOCK}' '${WLAN_ADDR_MOCK}'" </dev/null 2>&1)"
if printf '%s\n' "$bt_fail_out" | grep -Fq "BT_ADDR_SYNC_FAIL: target=11:22:33:44:55:66 rc=1" \
    && printf '%s\n' "$bt_fail_out" | grep -Fq "MGMT timeout"; then
    pass "#47/#50/W7: sync_bt_public_addr logs BT_ADDR_SYNC_FAIL loudly on bt-addr error"
else
    fail "#47/#50/W7: sync_bt_public_addr swallowed bt-addr failure (out='$bt_fail_out')"
fi

# ---------------------------------------------------------------------------
# 9. Phase 2 Gate 2A Cold Direct-IBC DTS, CONFIG_KEXEC=y & /init Safety Net (#46)
# ---------------------------------------------------------------------------
echo "[9/18] Direct-IBC cold DTS/Kconfig, gpio106/DO_WDI safety net & CMUBOOT vault (#46)"
DTS_FILE="${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"
KFRAG_FILE="${REPO_DIR}/bsp/mazda-gen1/kernel.fragment"

if grep -Fq 'MX6QDL_PAD_EIM_D31__GPIO3_IO31' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_KEY_ROW4__GPIO4_IO15' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DATA_EN__GPIO5_IO20' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_CSI0_DAT14__GPIO6_IO00' "$DTS_FILE" \
    && grep -Fq 'MX6QDL_PAD_DISP0_DAT12__GPIO5_IO06' "$DTS_FILE" \
    && grep -Fq 'power-supply = <&reg_lvds_ser>;' "$DTS_FILE" \
    && grep -Fq 'reset-gpios = <&gpio5 6 GPIO_ACTIVE_LOW>;' "$DTS_FILE" \
    && grep -Fq 'line-name = "DO_LVDS_MS";' "$DTS_FILE" \
    && ! grep -Eq '^[[:space:]]*&gpio4[[:space:]]*\{' "$DTS_FILE" \
    && ! awk '/reg_lvds_ser:/,/\};/' "$DTS_FILE" | grep -Eq 'regulator-(boot|always)-on'; then
    pass "#46: DTS has cold-IBC USB VBUS ALT5, MAX9259 LVDS PWDNB (panel-owned, zero boot-on/always-on), AIC310x reset-gpios & zero &gpio4 hog"
else
    fail "#46: DTS missing cold-IBC pinmux/regulator/reset-gpios, unexpectedly hogged &gpio4, or reg_lvds_ser still sets boot-on/always-on"
fi

if grep -Fq 'CONFIG_HOTPLUG_CPU=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_PM_SLEEP=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_SUSPEND=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_KEXEC=y' "$KFRAG_FILE" \
    && grep -Fq 'CONFIG_PREEMPT=y' "$KFRAG_FILE" \
    && grep -Fq '# CONFIG_PREEMPT_VOLUNTARY is not set' "$KFRAG_FILE" \
    && grep -Fq '# CONFIG_CRASH_DUMP is not set' "$KFRAG_FILE" \
    && grep -Fq '# CONFIG_PROC_VMCORE is not set' "$KFRAG_FILE"; then
    pass "#46: kernel.fragment enables CONFIG_KEXEC=y + CONFIG_PREEMPT=y (+PM_SLEEP/SUSPEND/HOTPLUG_CPU) with CRASH_DUMP disabled"
else
    fail "#46: kernel.fragment missing CONFIG_KEXEC=y, CONFIG_PREEMPT=y, or CRASH_DUMP lock-off"
fi

if grep -Fq 'export MESA_SHADER_CACHE_DIR=/tmp/mesa-shader-cache' "${INIT_ALL[@]}" \
    && grep -Fq 'export MESA_SHADER_CACHE_MAX_SIZE=32M' "${INIT_ALL[@]}" \
    && grep -Fq 'init_cold_gpio_safety /sys/class/gpio' "${INIT_ALL[@]}" \
    && grep -Fq 'run_early_wdi_kicker /sys/class/gpio /run/mzd/healthy' "${INIT_ALL[@]}" \
    && grep -Fq 'while [ "$i" -lt 800 ]; do' "${INIT_ALL[@]}" \
    && grep -Fq 'unpack_cmuboot_vault_file /mnt/cmuboot/mzd-vault.bin' "${INIT_ALL[@]}" \
    && grep -Fq '/bin/sh </dev/console >/dev/console 2>&1' "${INIT_ALL[@]}"; then
    pass "#46: /init wires cold GPIO safety, early WDI kicker, 8s persist-ready, CMUBOOT vault, Mesa cache & UART2 shell"
else
    fail "#46: /init missing one or more Direct-IBC safety-net hooks"
fi

# 11a: init_cold_gpio_safety sets gpio106 (DI_ACC_SENSE) -> in, gpio16 (MFi reset) -> high, and gpio84 (DO_WDI) -> low + initial pulse
GPIO_MOCK="${TMP_ROOT}/mock-gpio"
mkdir -p "${GPIO_MOCK}/gpio106" "${GPIO_MOCK}/gpio16" "${GPIO_MOCK}/gpio84"
printf 'out\n' > "${GPIO_MOCK}/gpio106/direction"
printf 'low\n' > "${GPIO_MOCK}/gpio16/direction"
printf 'in\n' > "${GPIO_MOCK}/gpio84/direction"
printf '0\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_cold_gpio_safety '${GPIO_MOCK}' 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio106/direction")" "in" "#46: init_cold_gpio_safety forces gpio106 (DI_ACC_SENSE) direction=in"
assert_eq "$(cat "${GPIO_MOCK}/gpio16/direction")" "high" "#46: init_cold_gpio_safety releases gpio16 (MFi 2.0C reset) direction=high"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/direction")" "low" "#46: init_cold_gpio_safety configures gpio84 (DO_WDI) direction=low"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "0" "#46: init_cold_gpio_safety completes DO_WDI pulse back to 0"

# 11b: run_early_wdi_kicker kicks while unhealthy/symlinked-healthy and yields on regular healthy marker
WDI_HEALTH="${TMP_ROOT}/wdi-healthy"
printf 'x\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${GPIO_MOCK}' '${WDI_HEALTH}' 0 2 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "0" "#46: run_early_wdi_kicker pulses DO_WDI when healthy marker is absent"

printf 'status=healthy\n' > "${TMP_ROOT}/real-wdi-healthy"
ln -s "${TMP_ROOT}/real-wdi-healthy" "$WDI_HEALTH"
printf 'x\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${GPIO_MOCK}' '${WDI_HEALTH}' 0 1 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "0" "#46: run_early_wdi_kicker ignores symlinked healthy marker (fail-closed)"

rm -f "$WDI_HEALTH"
printf 'status=healthy\n' > "$WDI_HEALTH"
printf 'untouched\n' > "${GPIO_MOCK}/gpio84/value"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${GPIO_MOCK}' '${WDI_HEALTH}' 0 5 0"
assert_eq "$(cat "${GPIO_MOCK}/gpio84/value")" "untouched" "#46: run_early_wdi_kicker yields cleanly once regular healthy marker exists"

# 11c: unpack_cmuboot_vault_file unpacks a real <8192 B mzd-vault.bin via real mzd-carrier!
VDATA_REAL="${TMP_ROOT}/cmuboot-vdata"
VOUT_BIN="${TMP_ROOT}/cmuboot-mzd-vault.bin"
VRUN_DST="${TMP_ROOT}/cmuboot-run"
VBT_DST="${TMP_ROOT}/cmuboot-bt"
VCP_DST="${TMP_ROOT}/cmuboot-cp"
mkdir -p "${VDATA_REAL}" "$VRUN_DST" "$VBT_DST" "$VCP_DST"
printf 'DirectIbcSecretKey2026!\n' > "${VDATA_REAL}/wifi_psk"
printf 'CST6CDT,M3.2.0,M11.1.0\n' > "${VDATA_REAL}/timezone"
printf 'AA:BB:CC:DD:EE:11\n' > "${VDATA_REAL}/last_paired_iphone_mac"
"$BOOT_BIN" vault-pack --data-dir "$VDATA_REAL" --out "$VOUT_BIN" >/dev/null
VOUT_SZ="$(wc -c < "$VOUT_BIN" | tr -d ' \t\r\n')"
if [ "$VOUT_SZ" -gt 16 ] && [ "$VOUT_SZ" -lt 8192 ] \
    && MZD_BOOT_BIN="$BOOT_BIN" TMPDIR="$TMP_ROOT" sh -c ". '${INIT_DIR}/lib-runtime.sh'; unpack_cmuboot_vault_file '${VOUT_BIN}' '${VRUN_DST}' '${VBT_DST}' '${VCP_DST}'"; then
    pass "#46: unpack_cmuboot_vault_file unpacked real ${VOUT_SZ} B (<8192 B) CMUBOOT vault via mzd-carrier"
else
    fail "#46: unpack_cmuboot_vault_file failed on real ${VOUT_SZ} B CMUBOOT vault"
fi
assert_eq "$(cat "${VRUN_DST}/wifi-psk")" "DirectIbcSecretKey2026!" "#46: CMUBOOT vault restored wifi-psk"
assert_eq "$(cat "${VRUN_DST}/timezone")" "CST6CDT,M3.2.0,M11.1.0" "#46: CMUBOOT vault restored timezone"
assert_eq "$(cat "${VRUN_DST}/last-bt-mac")" "AA:BB:CC:DD:EE:11" "#46: CMUBOOT vault restored last-bt-mac"
if ! ls "${TMP_ROOT}"/.cmuboot-vault.*.bin >/dev/null 2>&1; then
    pass "#46: unpack_cmuboot_vault_file scrubbed and removed temporary 8 KiB pad file"
else
    fail "#46: unpack_cmuboot_vault_file left temporary pad file behind"
fi
ln -s "$VOUT_BIN" "${TMP_ROOT}/sym-vault.bin"
if MZD_BOOT_BIN="$BOOT_BIN" TMPDIR="$TMP_ROOT" sh -c ". '${INIT_DIR}/lib-runtime.sh'; unpack_cmuboot_vault_file '${TMP_ROOT}/sym-vault.bin' '${VRUN_DST}' '${VBT_DST}' '${VCP_DST}'"; then
    fail "#46: unpack_cmuboot_vault_file must reject symlinked vault file"
else
    pass "#46: unpack_cmuboot_vault_file rejects symlinked vault file fail-closed"
fi

# ---------------------------------------------------------------------------
# 10. Retired boot1 GLC1 Restore Guard, Crash-Loop Rescue & USB Escape Hatch (#52)
# ---------------------------------------------------------------------------
echo "[10/18] Retired boot1 GLC1 persistence guard, crash-loop auto-rescue & headless USB escape hatch (#52)"

# 12a: Legacy GLC1/GLB1 boot1 persistence restore & .boot1-migrated migration are permanently retired
if ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; type restore_boot1_persistence >/dev/null 2>&1" \
    && ! grep -Fq 'restore_boot1_persistence' "${INIT_ALL[@]}" \
    && ! grep -Fq '.boot1-migrated' "${RT_ALL[@]}"; then
    pass "#52 / Wave 9B-1: legacy restore_boot1_persistence and .boot1-migrated migration permanently retired"
else
    fail "#52 / Wave 9B-1: stale restore_boot1_persistence or .boot1-migrated references remain"
fi

# 12b: supervise.sh --crash-rescue-stock validates numeric window, ignores 2 crashes, triggers on 3rd within 30s, rejects symlinks
RESCUE_MOCK_BOOT="${TMP_ROOT}/mock-rescue-boot"
RESCUE_BOOT_LOG="${TMP_ROOT}/mock-rescue-boot.args"
cat > "$RESCUE_MOCK_BOOT" << EOF
#!/bin/sh
printf '%s\n' "\$*" > "$RESCUE_BOOT_LOG"
exit 0
EOF
chmod 755 "$RESCUE_MOCK_BOOT"
printf 'TOOB' > "${TMP_ROOT}/p2b-ffx00-stock.bin"

if sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-badwin.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-ffx00-stock.bin" 30s -- /bin/sh -c 'exit 0' >/dev/null 2>&1; then
    fail "#52: supervise.sh must reject non-numeric crash-rescue window '30s'"
else
    pass "#52: supervise.sh rejects non-numeric crash-rescue window '30s' fail-closed"
fi

rm -f "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${TMP_ROOT}/sup-r2" MZD_SUPERVISE_MAX_RESTARTS=2 MZD_SUPERVISE_BACKOFF_MAX=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-r2.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-ffx00-stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
if [ ! -e "$RESCUE_BOOT_LOG" ]; then
    pass "#52: supervise.sh 2 crashes do NOT prematurely invoke kexec-stock"
else
    fail "#52: supervise.sh 2 crashes prematurely invoked kexec-stock"
fi

rm -f "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${TMP_ROOT}/sup-r3" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-r3.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-ffx00-stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
assert_eq "$(cat "$RESCUE_BOOT_LOG" 2>/dev/null || echo none)" "kexec-stock --ffx00-image ${TMP_ROOT}/p2b-ffx00-stock.bin" \
    "#52: supervise.sh 3 crashes in <=30s invokes exact kexec-stock --ffx00-image rescue"

ln -s "${TMP_ROOT}/p2b-ffx00-stock.bin" "${TMP_ROOT}/p2b-sym-stock.bin"
rm -f "$RESCUE_BOOT_LOG"
MZD_SUPERVISE_RUN_DIR="${TMP_ROOT}/sup-rsym" MZD_SUPERVISE_MAX_RESTARTS=3 MZD_SUPERVISE_BACKOFF_MAX=0 MZD_BOOT_BIN="$RESCUE_MOCK_BOOT" \
    sh "${INIT_DIR}/supervise.sh" mzdd "${TMP_ROOT}/sup-rsym.log" 65536 --crash-rescue-stock "${TMP_ROOT}/p2b-sym-stock.bin" 30 -- /bin/sh -c 'exit 1' >/dev/null 2>&1
if [ ! -e "$RESCUE_BOOT_LOG" ]; then
    pass "#52: supervise.sh rejects symlinked stock rescue image fail-closed"
else
    fail "#52: supervise.sh invoked kexec-stock on symlinked stock image"
fi

# 12c: check_usb_dir_boot_stock triggers on regular boot-stock/greenlight-boot-stock, rejects symlinks & absent stock image
mkdir -p "${TMP_ROOT}/esc-u1" "${TMP_ROOT}/esc-u2" "${TMP_ROOT}/esc-u3"
: > "${TMP_ROOT}/esc-u1/boot-stock"
: > "${TMP_ROOT}/esc-u2/greenlight-boot-stock"
ln -s "${TMP_ROOT}/esc-u1/boot-stock" "${TMP_ROOT}/esc-u3/boot-stock"

if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u1' '${TMP_ROOT}/p2b-ffx00-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    pass "#52: check_usb_dir_boot_stock triggers on regular boot-stock"
else
    fail "#52: check_usb_dir_boot_stock missed regular boot-stock"
fi
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u2' '${TMP_ROOT}/p2b-ffx00-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    pass "#52: check_usb_dir_boot_stock triggers on regular greenlight-boot-stock"
else
    fail "#52: check_usb_dir_boot_stock missed regular greenlight-boot-stock"
fi
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u3' '${TMP_ROOT}/p2b-ffx00-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    fail "#52: check_usb_dir_boot_stock must reject symlinked boot-stock"
else
    pass "#52: check_usb_dir_boot_stock rejects symlinked boot-stock fail-closed"
fi
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; check_usb_dir_boot_stock '${TMP_ROOT}/esc-u1' '${TMP_ROOT}/nonexistent-stock.bin' '${RESCUE_MOCK_BOOT}' /dev/sdb1" >/dev/null 2>&1; then
    fail "#52: check_usb_dir_boot_stock must no-op when stock image absent"
else
    pass "#52: check_usb_dir_boot_stock no-ops cleanly when stock image absent (SD-only safe)"
fi

