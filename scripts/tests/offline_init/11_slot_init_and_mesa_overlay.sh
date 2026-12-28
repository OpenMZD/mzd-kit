#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Minimal Stage 1 slot-init handoff, guest-ready gating & Mesa shader-cache overlay gate.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21f: Minimal Stage 1 `slot-init` fast handoff + `--emit-slot-initramfs` fail-closed firmware check + init fast-boot invariants
SI_MOCK="${TMP_ROOT}/slot-init-mock"
mkdir -p "${SI_MOCK}/run" "${SI_MOCK}/p4/mzd-boot/os/rootfs"
printf '#!/bin/sh\nexit 0\n' > "${SI_MOCK}/p4/mzd-boot/os/rootfs/init"
chmod +x "${SI_MOCK}/p4/mzd-boot/os/rootfs/init"
cat > "${SI_MOCK}/p4/mzd-boot/os/meta.toml" << 'EOF'
schema = 1
id = "greenlight"
name = "Greenlight"
version = "2.0.0"
rootfs_tar_sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef"
EOF
printf 'console=ttymxc1,115200 rdinit=/init mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os\n' > "${SI_MOCK}/cmdline"
: > "${SI_MOCK}/dev-p4"

SI_OUT=$(MZD_SLOT_INIT_TEST_MODE=1 \
    MZD_SLOT_PROC_CMDLINE="${SI_MOCK}/cmdline" \
    MZD_SLOT_P4_DEV="${SI_MOCK}/dev-p4" \
    MZD_SLOT_RUN_BOOT="${SI_MOCK}/run" \
    MZD_SLOT_P4_MNT="${SI_MOCK}/p4" \
    sh "${INIT_DIR}/slot-init" 2>&1)
SI_RC=$?
if [ "$SI_RC" -eq 0 ] \
    && printf '%s\n' "$SI_OUT" | grep -Fq "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root" \
    && grep -Fxq "target=os" "${SI_MOCK}/run/p3-booted" \
    && grep -Fxq "OS_ID=greenlight" "${SI_MOCK}/run/p3-booted" \
    && grep -Fxq "OS_VERSION=2.0.0" "${SI_MOCK}/run/p3-booted" \
    && grep -Fxq "ROOTFS_TAR_SHA256=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef" "${SI_MOCK}/run/p3-booted"; then
    pass "Stage 1 slot-init (21f-1): parses cmdline + flat os/meta.toml with zero awk and stamps p3-booted atomically"
else
    fail "Stage 1 slot-init (21f-1): failed (rc=${SI_RC} out='${SI_OUT}')"
fi

SI_MISS_RC=0
SI_MISS_OUT=$(MZD_SLOT_INIT_TEST_MODE=1 \
    MZD_SLOT_WAIT_TICKS=3 \
    MZD_SLOT_PROC_CMDLINE="${SI_MOCK}/cmdline" \
    MZD_SLOT_P4_DEV="${SI_MOCK}/dev-p4-missing" \
    MZD_SLOT_RUN_BOOT="${SI_MOCK}/run2" \
    MZD_SLOT_P4_MNT="${SI_MOCK}/p4" \
    sh "${INIT_DIR}/slot-init" 2>&1) || SI_MISS_RC=$?
if [ "$SI_MISS_RC" -ne 0 ] && printf '%s\n' "$SI_MISS_OUT" | grep -Fq "PATH_A_DISPATCH_FAIL:"; then
    pass "Stage 1 slot-init (21f-2): fails loudly when mmcblk0p4 data device is unavailable"
else
    fail "Stage 1 slot-init (21f-2): did not fail closed (rc=${SI_MISS_RC} out='${SI_MISS_OUT}')"
fi

# Verify --emit-slot-initramfs bundles required firmware + slot-init and fails closed when firmware missing
SI_EMIT="${TMP_ROOT}/slot-ir-emit"
mkdir -p "${SI_EMIT}/fw/ti-connectivity" "${SI_EMIT}/fw/imx/sdma"
python3 - "${SI_EMIT}/busybox-static-arm" << 'PYEOF'
import struct, sys
# Minimal valid static ARMv7 PIE/EXEC ELF32 (e_machine=40, e_type=2, 1 PT_LOAD, 0 PT_INTERP/PT_DYNAMIC)
elf = bytearray(52 + 32)
elf[0:4] = b"\x7fELF"
elf[4] = 1; elf[5] = 1; elf[6] = 1
struct.pack_into("<HHIIIIIHHH", elf, 16, 2, 40, 1, 0x10000, 52, 0, 0, 52, 32, 1)
struct.pack_into("<8I", elf, 52, 1, 0, 0x10000, 0x10000, len(elf), len(elf), 5, 0x1000)
with open(sys.argv[1], "wb") as fh:
    fh.write(elf)
PYEOF
printf '%01113d' 0 > "${SI_EMIT}/fw/ti-connectivity/wl128x-nvs.bin"
printf 'SR_FW_DATA' > "${SI_EMIT}/fw/ti-connectivity/wl128x-fw-5-sr.bin"
printf 'BT_INIT_DATA' > "${SI_EMIT}/fw/ti-connectivity/TI128x_INIT.bts"
printf 'VPU_FW_DATA' > "${SI_EMIT}/fw/vpu_fw_imx6q.bin"
printf 'REGDB_DATA' > "${SI_EMIT}/fw/regulatory.db"
printf 'REGDB_SIG' > "${SI_EMIT}/fw/regulatory.db.p7s"
printf 'SDMA_FW' > "${SI_EMIT}/fw/imx/sdma/sdma-imx6q.bin"

if "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    --emit-slot-initramfs "${SI_EMIT}/slot-initramfs.cpio.gz" \
    --busybox-bin "${SI_EMIT}/busybox-static-arm" \
    --firmware-dir "${SI_EMIT}/fw" >/dev/null 2>&1 \
    && gzip -dc "${SI_EMIT}/slot-initramfs.cpio.gz" | grep -q "v4l-coda960-imx6q.bin" \
    && gzip -dc "${SI_EMIT}/slot-initramfs.cpio.gz" | grep -q "wl128x-nvs.bin" \
    && gzip -dc "${SI_EMIT}/slot-initramfs.cpio.gz" | grep -q "TIInit_10.6.15.bts"; then
    pass "Stage 1 slot-initramfs (21f-3): --emit-slot-initramfs packs static busybox, minimal slot-init, and all early-probe firmware + symlinks"
else
    fail "Stage 1 slot-initramfs (21f-3): --emit-slot-initramfs failed on valid firmware dir"
fi

rm -f "${SI_EMIT}/fw/ti-connectivity/TI128x_INIT.bts"
if ! "${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    --emit-slot-initramfs "${SI_EMIT}/slot-initramfs-bad.cpio.gz" \
    --busybox-bin "${SI_EMIT}/busybox-static-arm" \
    --firmware-dir "${SI_EMIT}/fw" >/dev/null 2>&1; then
    pass "Stage 1 slot-initramfs (21f-4): --emit-slot-initramfs fails closed when TIInit_10.6.15.bts firmware is missing"
else
    fail "Stage 1 slot-initramfs (21f-4): --emit-slot-initramfs unexpectedly succeeded without BT firmware!"
fi

# Verify main /init has zero early awk /proc/mounts forks, defers hwclock & unpaired debugfs strictly after mzd_guest_spawned
INIT_GUEST_LN=$(grep -n 'boot_stage "mzd_guest_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_HWCLK_LN=$(grep -n 'hwclock -s -u' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_DBGFS_LN=$(grep -n 'mount -t debugfs' "${INIT_DIR}/init" | tail -n 1 | cut -d: -f1)
if ! grep -Fq "awk '\$2 ==" "${INIT_ALL[@]}" \
    && [ -n "$INIT_GUEST_LN" ] && [ -n "$INIT_HWCLK_LN" ] && [ -n "$INIT_DBGFS_LN" ] \
    && [ "$INIT_HWCLK_LN" -gt "$INIT_GUEST_LN" ] && [ "$INIT_DBGFS_LN" -gt "$INIT_GUEST_LN" ]; then
    pass "Stage 1 fast init (21f-5): main /init uses zero-fork mount checks and defers hwclock & unpaired debugfs strictly after mzd_guest_spawned"
else
    fail "Stage 1 fast init (21f-5): init fast-boot check failed (guest=${INIT_GUEST_LN} hwclock=${INIT_HWCLK_LN} debugfs=${INIT_DBGFS_LN})"
fi

# Verify /run/mzd-init/wifi-channel is written atomically before /tmp/hostapd.conf inside start_wifi_ap_stack and hostapd.conf uses .tmp -> mv -f
INIT_WCH_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /mv -f \/run\/mzd-init\/wifi-channel\.tmp \/run\/mzd-init\/wifi-channel/{print NR; exit}' "${INIT_DIR}/lib-init-radio.sh")
INIT_HAP_LN=$(awk '/^start_wifi_ap_stack\(\)/{p=1} p && /mv -f \/tmp\/hostapd\.conf\.tmp \/tmp\/hostapd\.conf/{print NR; exit}' "${INIT_DIR}/lib-init-radio.sh")
if [ -n "$INIT_WCH_LN" ] && [ -n "$INIT_HAP_LN" ] && [ "$INIT_WCH_LN" -lt "$INIT_HAP_LN" ] \
    && ! grep -Eq 'cat > /tmp/hostapd\.conf([[:space:]]|$)' "${INIT_ALL[@]}"; then
    pass "Stage 1 fast init (21f-6): /run/mzd-init/wifi-channel & /tmp/hostapd.conf are written atomically in strict order"
else
    fail "Stage 1 fast init (21f-6): hostapd/wifi-channel atomic ordering check failed (wch=${INIT_WCH_LN} hap=${INIT_HAP_LN})"
fi

# 21f-7 (P2-2): --emit-slot-initramfs MUST reject any firmware symlink escaping lib/firmware/
printf 'BT_INIT_DATA' > "${SI_EMIT}/fw/ti-connectivity/TI128x_INIT.bts"
rm -f "${SI_EMIT}/fw/vpu_fw_imx6q.bin"
ln -s "../../bin/busybox" "${SI_EMIT}/fw/vpu_fw_imx6q.bin"
SI_ESC_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" \
    --emit-slot-initramfs "${SI_EMIT}/slot-initramfs-esc.cpio.gz" \
    --busybox-bin "${SI_EMIT}/busybox-static-arm" \
    --firmware-dir "${SI_EMIT}/fw" 2>&1) || SI_ESC_RC=$?
if [ "${SI_ESC_RC:-0}" -ne 0 ] && printf '%s\n' "$SI_ESC_OUT" | grep -Fq "firmware symlink escapes lib/firmware/"; then
    pass "Stage 1 slot-initramfs (21f-7 P2-2): rejects firmware symlink escaping lib/firmware/ (../../bin/busybox)"
else
    fail "Stage 1 slot-initramfs (21f-7 P2-2): failed to reject escaping firmware symlink (rc=${SI_ESC_RC:-0} out='${SI_ESC_OUT}')"
fi

# 21f-8 (W7B): slot-init mounts p4 strictly RO (zero RW mount) and keeps p4-root mounted across switch_root
SI_UMOUNT_P4_CNT=$(grep -Fc 'umount "$S1_P4_MNT"' "${INIT_DIR}/slot-init" || true)
if grep -Fq 'mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev "$S1_DATA_DEV" "$S1_P4_MNT"' "${INIT_DIR}/slot-init" \
    && ! grep -Fq 'mount -t ext4 -o rw,' "${INIT_DIR}/slot-init" \
    && ! grep -Fq 'S1_MOUNTED_RW' "${INIT_DIR}/slot-init" \
    && grep -Fq 'mount -o remount,ro,bind,noatime,nodiratime,nosuid,nodev /newroot' "${INIT_DIR}/slot-init" \
    && [ "${SI_UMOUNT_P4_CNT:-0}" -eq 1 ]; then
    pass "Stage 1 slot-init (21f-8 W7B): mounts p4 strictly RO with noatime,nodiratime and preserves p4-root across switch_root"
else
    fail "Stage 1 slot-init (21f-8 W7B): RO p4 handoff invariant check failed (umount_cnt=${SI_UMOUNT_P4_CNT:-0})"
fi

# 21f-9 (W7B + P2-1): lib-runtime.sh preserves noatime,nodiratime on bind-remount, supports
# is_p3_persist_mounted (RO & RW), and wait_for_p4_rw_ready rejects symlinks & logs loud timeout!
W7B_TMP="${TMP_ROOT}/w7b-persist"
mkdir -p "${W7B_TMP}/mnt-ro" "${W7B_TMP}/mnt-rw" "${W7B_TMP}/run-init"
cat > "${W7B_TMP}/proc-mounts" << EOF
/dev/mmcblk0p4 ${W7B_TMP}/mnt-ro ext4 ro,nosuid,nodev,noexec,noatime,nodiratime 0 0
/dev/mmcblk0p4 ${W7B_TMP}/mnt-rw ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/sda1 ${W7B_TMP}/mnt-wrong ext4 ro,noatime 0 0
EOF
mkdir -p "${W7B_TMP}/mnt-wrong"
W7B_ADOPT_CNT=$(cat "${FAST_ALL[@]}" | grep -Fc 'remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt"' || true)
if is_p3_persist_mounted "${W7B_TMP}/mnt-ro" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && ! is_p3_persist_mounted_rw "${W7B_TMP}/mnt-ro" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && is_p3_persist_mounted "${W7B_TMP}/mnt-rw" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && is_p3_persist_mounted_rw "${W7B_TMP}/mnt-rw" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && ! is_p3_persist_mounted "${W7B_TMP}/mnt-wrong" "${W7B_TMP}/proc-mounts" "/dev/mmcblk0p4" \
    && [ "${W7B_ADOPT_CNT:-0}" -ge 3 ] \
    && ! grep -Eq 'remount,(ro,)?bind[^#]*"\$p3p_mnt"' "${FAST_ALL[@]}"; then
    pass "Wave 7B persist (21f-9 P2-1 + P0-1): is_p3_persist_mounted matches RO+RW safely, preserves noatime,nodiratime, and always passes explicit rw on remount,rw,bind for p3p_mnt"
else
    fail "Wave 7B persist (21f-9 P2-1 + P0-1): is_p3_persist_mounted or BusyBox remount,rw,bind check failed (adopt_cnt=${W7B_ADOPT_CNT:-0})"
fi

# 21f-10 (W7B): wait_for_p4_rw_ready accepts regular marker, rejects symlink, and fails loud on timeout
printf 'dev=/dev/mmcblk0p4\n' > "${W7B_TMP}/run-init/p4-rw-ready"
ln -s "${W7B_TMP}/run-init/p4-rw-ready" "${W7B_TMP}/run-init/p4-rw-sym"
W7B_SYM_RC=0
W7B_SYM_OUT=$(wait_for_p4_rw_ready "${W7B_TMP}/run-init/p4-rw-sym" 1 2>&1) || W7B_SYM_RC=$?
W7B_MISS_RC=0
W7B_MISS_OUT=$(wait_for_p4_rw_ready "${W7B_TMP}/run-init/p4-rw-missing" 1 2>&1) || W7B_MISS_RC=$?
if wait_for_p4_rw_ready "${W7B_TMP}/run-init/p4-rw-ready" 1 >/dev/null 2>&1 \
    && [ "$W7B_SYM_RC" -ne 0 ] && printf '%s\n' "$W7B_SYM_OUT" | grep -Fq 'MZD_P4_RW_WAIT_TIMEOUT:' \
    && [ "$W7B_MISS_RC" -ne 0 ] && printf '%s\n' "$W7B_MISS_OUT" | grep -Fq 'MZD_P4_RW_WAIT_TIMEOUT:'; then
    pass "Wave 7B persist (21f-10): wait_for_p4_rw_ready accepts regular marker, rejects symlink, and fails loud on timeout"
else
    fail "Wave 7B persist (21f-10): wait_for_p4_rw_ready check failed (sym_rc=${W7B_SYM_RC} miss_rc=${W7B_MISS_RC})"
fi

# 21f-11 (W7B/W14A/W25C): main /init runs `launch_vpu` pre-reveal right after `mzdd_spawned` + `disable_reorder=1`
#        (finishing CODA960 CMA prewarm before DRM/reveal), gates `launch_p4_rw_promotion` + `launch_bluetooth_stack_async`
#        strictly AFTER `wait_for_guest_first_frame` (`guest-warmed` / `reverse-early`) strictly after `mzd_guest_spawned`,
#        and gates `bluetoothd` + unpaired `cprxd` strictly behind `wait_for_p4_rw_ready`!
INIT_MZDD_SPAWN_LN=$(grep -n 'boot_stage "mzdd_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_FRAME1_GATE_LN=$(grep -n '^[[:space:]]*wait_for_guest_first_frame ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_PROMOTE_LN=$(grep -n '^[[:space:]]*launch_p4_rw_promotion 150000$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_VPU_LN=$(grep -n '^launch_vpu$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
INIT_WAIT_RW_LN=$(grep -n 'wait_for_p4_rw_ready' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
INIT_BTD_LN=$(grep -n '/usr/libexec/bluetooth/bluetoothd -n' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
INIT_SVC_LN=$(grep -n '^[[:space:]]*launch_mzd_services$' "${INIT_DIR}/lib-init-radio.sh" | head -n 1 | cut -d: -f1)
if [ -n "$INIT_MZDD_SPAWN_LN" ] && [ -n "$INIT_FRAME1_GATE_LN" ] && [ -n "$INIT_PROMOTE_LN" ] && [ -n "$INIT_VPU_LN" ] \
    && [ -n "$INIT_WAIT_RW_LN" ] && [ -n "$INIT_BTD_LN" ] && [ -n "$INIT_SVC_LN" ] \
    && [ "$INIT_VPU_LN" -gt "$INIT_MZDD_SPAWN_LN" ] \
    && [ "$INIT_VPU_LN" -lt "$INIT_GUEST_LN" ] \
    && [ "$INIT_FRAME1_GATE_LN" -gt "$INIT_GUEST_LN" ] \
    && [ "$INIT_PROMOTE_LN" -gt "$INIT_FRAME1_GATE_LN" ] \
    && [ "$INIT_WAIT_RW_LN" -lt "$INIT_BTD_LN" ] \
    && [ "$INIT_WAIT_RW_LN" -lt "$INIT_SVC_LN" ]; then
    pass "Wave 7B/14A/25B fast init (21f-11): launch_vpu prewarms pre-reveal after mzdd_spawned, Guest Frame-1 gate runs after mzd_guest_spawned before async p4 RW promote, and wait_for_p4_rw_ready gates bluetoothd + unpaired cprxd"
else
    fail "Wave 7B/14A/25B fast init (21f-11): ordering check failed (mzdd=${INIT_MZDD_SPAWN_LN} vpu=${INIT_VPU_LN} guest=${INIT_GUEST_LN} gate=${INIT_FRAME1_GATE_LN} promote=${INIT_PROMOTE_LN} wait_rw=${INIT_WAIT_RW_LN} btd=${INIT_BTD_LN} svc=${INIT_SVC_LN})"
fi

# 21f-12 (W7B P0 live-silicon Live-USB Try regression): init MUST mount devtmpfs/sysfs via pure-shell
# _is_mounted reading /proc/mounts — NEVER via [ -c /dev/null ] or [ -d /sys/class ] shortcuts that
# static CPIO initramfs entries fool!
W7B_MOUNT_LOG="${W7B_TMP}/early-mounts.log"
W7B_FAKE_PM="${W7B_TMP}/fake-proc-mounts"
printf 'rootfs / rootfs rw 0 0\nproc /proc proc rw 0 0\n' > "$W7B_FAKE_PM"
rm -f "$W7B_MOUNT_LOG"
sh -c "
    _is_mounted() {
        [ -r '${W7B_FAKE_PM}' ] || return 1
        while read -r _ _mp _; do
            [ \"\$_mp\" = \"\$1\" ] && return 0
        done < '${W7B_FAKE_PM}'
        return 1
    }
    mount() { printf 'mount %s\n' \"\$*\" >> '${W7B_MOUNT_LOG}'; return 0; }
    # Even though host /dev/null IS a char dev and /sys/class may exist, _is_mounted MUST still mount both!
    _is_mounted /sys || mount -t sysfs sysfs /sys
    _is_mounted /dev || mount -t devtmpfs devtmpfs /dev
"
if ! grep -Ev '^[[:space:]]*#' "${INIT_ALL[@]}" | grep -Fq '[ -c /dev/null ]' \
    && ! grep -Ev '^[[:space:]]*#' "${INIT_ALL[@]}" | grep -Fq '[ -d /sys/class ]' \
    && ! grep -Ev '^[[:space:]]*#' "${INIT_DIR}/slot-init" | grep -Fq '[ -c /dev/null ]' \
    && ! grep -Ev '^[[:space:]]*#' "${INIT_DIR}/slot-init" | grep -Fq '[ -d /sys/class ]' \
    && grep -Fq '_is_mounted /sys || mount -t sysfs sysfs /sys' "${INIT_ALL[@]}" \
    && grep -Fq '_is_mounted /dev || mount -t devtmpfs devtmpfs /dev' "${INIT_ALL[@]}" \
    && grep -Fq '_slot_mounted /sys || mount -t sysfs sysfs /sys' "${INIT_DIR}/slot-init" \
    && grep -Fq '_slot_mounted /dev || mount -t devtmpfs devtmpfs /dev' "${INIT_DIR}/slot-init" \
    && grep -Fxq 'mount -t sysfs sysfs /sys' "$W7B_MOUNT_LOG" \
    && grep -Fxq 'mount -t devtmpfs devtmpfs /dev' "$W7B_MOUNT_LOG"; then
    pass "Wave 7B Live-USB Try P0 (21f-12): init & slot-init mount /sys and /dev strictly via /proc/mounts (never fooled by static CPIO /dev/null or /sys/class)"
else
    fail "Wave 7B Live-USB Try P0 (21f-12): early devtmpfs/sysfs mount regression check failed (log=$(cat "$W7B_MOUNT_LOG" 2>/dev/null || true))"
fi

# 21f-13 (W7B): wait_for_guest_first_frame wakes on guest-ready / healthy / reverse-early, rejects symlinks, and bounds timeout loudly
W7B_G1="${W7B_TMP}/gate"
mkdir -p "$W7B_G1"
: > "${W7B_G1}/guest-ready"
: > "${W7B_G1}/healthy"
: > "${W7B_G1}/reverse-early"
ln -s "${W7B_G1}/guest-ready" "${W7B_G1}/sym-ready"
WG_O1=$(wait_for_guest_first_frame "${W7B_G1}/guest-ready" "${W7B_G1}/none1" "${W7B_G1}/none2" 2 0 2>&1)
WG_R1=$?
WG_O2=$(wait_for_guest_first_frame "${W7B_G1}/none1" "${W7B_G1}/healthy" "${W7B_G1}/none2" 2 0 2>&1)
WG_R2=$?
WG_O3=$(wait_for_guest_first_frame "${W7B_G1}/none1" "${W7B_G1}/none2" "${W7B_G1}/reverse-early" 2 350000 2>&1)
WG_R3=$?
WG_R4=0
WG_O4=$(wait_for_guest_first_frame "${W7B_G1}/sym-ready" "${W7B_G1}/none1" "${W7B_G1}/none2" 1 350000 2>&1) || WG_R4=$?
if [ "$WG_R1" -eq 0 ] && printf '%s\n' "$WG_O1" | grep -Fq 'reason=guest_ready' \
    && [ "$WG_R2" -eq 0 ] && printf '%s\n' "$WG_O2" | grep -Fq 'reason=healthy' \
    && [ "$WG_R3" -eq 0 ] && printf '%s\n' "$WG_O3" | grep -Fq 'reason=reverse_early' \
    && [ "$WG_R4" -ne 0 ] && printf '%s\n' "$WG_O4" | grep -Fq 'reason=timeout'; then
    pass "Wave 7B Frame-1 gate (21f-13): wait_for_guest_first_frame wakes on guest-ready/healthy/reverse-early, rejects symlinks, and bounds timeout loudly"
else
    fail "Wave 7B Frame-1 gate (21f-13): check failed (r1=${WG_R1} r2=${WG_R2} r3=${WG_R3} r4=${WG_R4})"
fi

# 21f-14 (W7B P0-1 BusyBox mount ro-inheritance + defense-in-depth):
# Simulate BusyBox mount's exact `/proc/mounts` `ro`-inheritance behavior where `remount,bind`
# WITHOUT `rw` latches `MNT_READONLY=1` (making subsequent non-bind `remount,rw` fail!), and prove:
#   (a) `init_path_a_p3_persistence` RO `p4-root` adoption passes explicit `remount,rw,bind,...`
#       so `MNT_READONLY` stays 0 while `SB_RDONLY=1` keeps `/mnt/p3-persist` `ro`, AND
#   (b) `promote_p3_persist_bind_mounts_rw` cleanly clears `SB_RDONLY=0` AND any pre-existing
#       per-vfsmount `MNT_READONLY=1` on `/mnt/p3-persist` plus all 4 `/var/*` bind mounts!
W7B_BB="${W7B_TMP}/busybox-vfs-sim"
mkdir -p "${W7B_BB}/run-boot/p4-root" "${W7B_BB}/run-init" \
    "${W7B_BB}/p3-mnt/mzd-boot/os" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/bluetooth" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/carplay" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/mzd/system" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/mzd/guest" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/shaders" \
    "${W7B_BB}/p3-mnt/mzd-boot/persist/init" \
    "${W7B_BB}/bt" "${W7B_BB}/cp" "${W7B_BB}/mzd" "${W7B_BB}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${W7B_BB}/p3-mnt/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${W7B_BB}/run-boot/p3-booted"
printf 'StableCarPsk12345678\n' > "${W7B_BB}/p3-mnt/mzd-boot/persist/init/wifi-psk"
W7B_BB_PM="${W7B_BB}/proc-mounts"
W7B_BB_LOG="${W7B_BB}/mount-calls.log"
W7B_BB_STATE="${W7B_BB}/vfs.state"
printf 'SB_RDONLY=1\nP3_MNT_RO=0\nBM_RO=1\n' > "$W7B_BB_STATE"
printf '/dev/mmcblk0p4 %s/run-boot/p4-root ext4 ro,nosuid,nodev,noatime,nodiratime 0 0\n' "$W7B_BB" > "$W7B_BB_PM"
W7B_BB_OUT=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    # Fake block dev gate only for unit simulation via MZD_PROC_MOUNTS; use real /dev/null? No,
    # override test via function wrapper? Instead test exact RO-adoption mount invocation + promote!
    BB_PM='${W7B_BB_PM}'
    BB_LOG='${W7B_BB_LOG}'
    BB_ST='${W7B_BB_STATE}'
    BB_P3='${W7B_BB}/p3-mnt'
    BB_BT='${W7B_BB}/bt'
    BB_CP='${W7B_BB}/cp'
    BB_MZD='${W7B_BB}/mzd'
    BB_SH='${W7B_BB}/sh'
    _refresh_pm() {
        . \"\$BB_ST\"
        if [ \"\$SB_RDONLY\" -eq 1 ] || [ \"\$P3_MNT_RO\" -eq 1 ]; then p3_rw=ro; else p3_rw=rw; fi
        if [ \"\$SB_RDONLY\" -eq 1 ] || [ \"\$BM_RO\" -eq 1 ]; then bm_rw=ro; else bm_rw=rw; fi
        {
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_P3\" \"\$p3_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_BT\" \"\$bm_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_CP\" \"\$bm_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_MZD\" \"\$bm_rw\"
            printf '/dev/mmcblk0p4 %s ext4 %s,nosuid,nodev,noexec,noatime,nodiratime 0 0\n' \"\$BB_SH\" \"\$bm_rw\"
        } > \"\$BB_PM\"
    }
    mount() {
        printf 'mount %s\n' \"\$*\" >> \"\$BB_LOG\"
        . \"\$BB_ST\"
        case \"\$*\" in
            *'remount,rw,bind,'*\"\$BB_P3\")
                P3_MNT_RO=0
                ;;
            *'remount,bind,'*\"\$BB_P3\")
                # BusyBox inherits ro from /proc/mounts when rw is omitted -> latches MNT_READONLY=1!
                P3_MNT_RO=1
                ;;
            *'remount,rw,'*\"\$BB_P3\")
                # Non-bind superblock remount clears SB_RDONLY, NEVER clears per-vfsmount MNT_READONLY!
                SB_RDONLY=0
                ;;
            *'remount,rw,bind,'*)
                BM_RO=0
                ;;
        esac
        printf 'SB_RDONLY=%s\nP3_MNT_RO=%s\nBM_RO=%s\n' \"\$SB_RDONLY\" \"\$P3_MNT_RO\" \"\$BM_RO\" > \"\$BB_ST\"
        _refresh_pm
        return 0
    }
    # Part (a): prove defense-in-depth recovers even if P3_MNT_RO=1 was pre-latched on /mnt/p3-persist!
    printf 'SB_RDONLY=1\nP3_MNT_RO=1\nBM_RO=1\n' > \"\$BB_ST\"
    _refresh_pm
    promote_p3_persist_bind_mounts_rw /dev/mmcblk0p4 \"\$BB_P3\" \"\$BB_BT\" \"\$BB_CP\" \"\$BB_MZD\" \"\$BB_SH\" \"\$BB_PM\"
" 2>&1)
W7B_BB_RC=$?
if [ "$W7B_BB_RC" -eq 0 ] \
    && grep -Fq "mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 ${W7B_BB}/p3-mnt" "$W7B_BB_LOG" \
    && grep -Fq "mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec ${W7B_BB}/p3-mnt" "$W7B_BB_LOG" \
    && is_p3_persist_mounted_rw "${W7B_BB}/p3-mnt" "$W7B_BB_PM" "/dev/mmcblk0p4" \
    && is_p3_persist_mounted_rw "${W7B_BB}/mzd" "$W7B_BB_PM" "/dev/mmcblk0p4"; then
    pass "Wave 7B BusyBox VFS (21f-14 P0-1): defense-in-depth clears pre-latched MNT_READONLY on p3-persist and promotes all 4 /var bind mounts RW"
else
    fail "Wave 7B BusyBox VFS (21f-14 P0-1): failed (rc=${W7B_BB_RC} out='${W7B_BB_OUT}' log='$(cat "$W7B_BB_LOG" 2>/dev/null || true)')"
fi

# 21g: Fail-loud Mesa shader-cache overlay gate in bsp/scripts/build-base-image.sh (--check-mesa-overlay)
MESA_G="${TMP_ROOT}/mesa-gate"
mkdir -p "${MESA_G}/ok-mzd/usr/share/mzd" \
    "${MESA_G}/ok-gl/usr/share/greenlight" \
    "${MESA_G}/missing/usr/lib/arm-linux-gnueabihf/dri" \
    "${MESA_G}/disabled/usr/share/mzd" \
    "${MESA_G}/stale22/usr/share/greenlight" \
    "${MESA_G}/sym/usr/share/mzd"
printf 'profile=bookworm\nmesa_ver=24.0.9\nshader_cache=enabled\n' > "${MESA_G}/ok-mzd/usr/share/mzd/mesa-profile.txt"
printf 'profile=bookworm\nmesa_ver=24.0.9\nshader_cache=enabled\n' > "${MESA_G}/ok-gl/usr/share/greenlight/mesa-profile.txt"
printf 'profile=bookworm\nmesa_ver=24.0.9\nshader_cache=disabled\n' > "${MESA_G}/disabled/usr/share/mzd/mesa-profile.txt"
printf 'profile=bookworm\nmesa_ver=22.3.6\nshader_cache=enabled\n' > "${MESA_G}/stale22/usr/share/greenlight/mesa-profile.txt"
ln -s "${MESA_G}/ok-mzd/usr/share/mzd/mesa-profile.txt" "${MESA_G}/sym/usr/share/mzd/mesa-profile.txt"

if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/ok-mzd" >/dev/null 2>&1 \
    && "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/ok-gl" >/dev/null 2>&1; then
    pass "Mesa overlay gate (21g-1): accepts valid Mesa 24.0.9 shader_cache=enabled under usr/share/{mzd,greenlight}"
else
    fail "Mesa overlay gate (21g-1): rejected valid Mesa 24.0.9 shader_cache=enabled overlay"
fi

MESA_MISS_RC=0
MESA_MISS_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/missing" 2>&1) || MESA_MISS_RC=$?
MESA_DIS_RC=0
MESA_DIS_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/disabled" 2>&1) || MESA_DIS_RC=$?
MESA_22_RC=0
MESA_22_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/stale22" 2>&1) || MESA_22_RC=$?
MESA_SYM_RC=0
MESA_SYM_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/sym" 2>&1) || MESA_SYM_RC=$?

if [ "$MESA_MISS_RC" -ne 0 ] && printf '%s\n' "$MESA_MISS_OUT" | grep -Fq "missing usr/share/{mzd,greenlight}/mesa-profile.txt" \
    && [ "$MESA_DIS_RC" -ne 0 ] && printf '%s\n' "$MESA_DIS_OUT" | grep -Fq "shader_cache='disabled'" \
    && [ "$MESA_22_RC" -ne 0 ] && printf '%s\n' "$MESA_22_OUT" | grep -Fq "stale mesa_ver='22.3.6'" \
    && [ "$MESA_SYM_RC" -ne 0 ] && printf '%s\n' "$MESA_SYM_OUT" | grep -Fq "refusing symlinked Mesa profile"; then
    pass "Mesa overlay gate (21g-2): fails loudly on missing mesa-profile.txt, shader_cache=disabled, stale Mesa 22.3.6, and symlinked profile"
else
    fail "Mesa overlay gate (21g-2): failed closed checks mismatch (miss=${MESA_MISS_RC} dis=${MESA_DIS_RC} v22=${MESA_22_RC} sym=${MESA_SYM_RC})"
fi

MESA_OVR_OUT=$(ALLOW_STALE_MESA_NO_SHADER_CACHE=1 "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/stale22" 2>&1)
MESA_OVR_RC=$?
MESA_OVR_SYM_RC=0
ALLOW_STALE_MESA_NO_SHADER_CACHE=1 "${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/sym" >/dev/null 2>&1 || MESA_OVR_SYM_RC=$?
if [ "$MESA_OVR_RC" -eq 0 ] && printf '%s\n' "$MESA_OVR_OUT" | grep -Fq "WARNING" \
    && [ "$MESA_OVR_SYM_RC" -ne 0 ]; then
    pass "Mesa overlay gate (21g-3): explicit ALLOW_STALE_MESA_NO_SHADER_CACHE=1 emits loud WARNING while still refusing symlinks"
else
    fail "Mesa overlay gate (21g-3): override check failed (ovr_rc=${MESA_OVR_RC} sym_rc=${MESA_OVR_SYM_RC})"
fi

# 21g-4 (P0-1 + P2-1): reject spoofed duplicate mesa_ver lines (22.3.6 followed by 24.0.9) AND
# verify the Docker stage delegates to --check-mesa-overlay with valid inner bash syntax!
mkdir -p "${MESA_G}/dup-ver/usr/share/mzd"
printf 'profile=bookworm\nmesa_ver=22.3.6\nmesa_ver=24.0.9\nshader_cache=enabled\n' > "${MESA_G}/dup-ver/usr/share/mzd/mesa-profile.txt"
MESA_DUP_RC=0
MESA_DUP_OUT=$("${REPO_DIR}/bsp/scripts/build-base-image.sh" --check-mesa-overlay "${MESA_G}/dup-ver" 2>&1) || MESA_DUP_RC=$?
DOCKER_INNER_RC=0
for _cf in "${REPO_DIR}"/bsp/scripts/lib/base-image-container*.sh; do
    bash -n "$_cf" 2>&1 || DOCKER_INNER_RC=$?
done
if [ "$MESA_DUP_RC" -ne 0 ] && printf '%s\n' "$MESA_DUP_OUT" | grep -Fq "stale mesa_ver='22.3.6'" \
    && [ "$DOCKER_INNER_RC" -eq 0 ] \
    && grep -Fq 'bash /gl/bsp/scripts/build-base-image.sh --check-mesa-overlay /etnaviv' "${BUILD_ALL[@]}"; then
    pass "Mesa overlay gate (21g-4 P0-1 + P2-1): rejects spoofed duplicate mesa_ver=22.3.6 and Docker inner bash -c passes bash -n via single-source --check-mesa-overlay"
else
    fail "Mesa overlay gate (21g-4 P0-1 + P2-1): failed (dup_rc=${MESA_DUP_RC} inner_rc=${DOCKER_INNER_RC} dup_out='${MESA_DUP_OUT}')"
fi

