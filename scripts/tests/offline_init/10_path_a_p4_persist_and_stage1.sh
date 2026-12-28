#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Path A p4 ext4 persistence, strict p4-only enforcement & Stage 1 MZB1 integration.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# =============================================================================
# 19. Path A `mmcblk0p3:/mzd-boot/persist/` ext4 Persistence & Live-USB Zero-Write
# =============================================================================
P3P_DIR="${TMP_ROOT}/p3-persist-tests"
mkdir -p "$P3P_DIR"

# 19a. `is_p3_persist_mounted_rw` strict mountpoint/fstype/rw/symlink validation (p4-only, rejects p3!)
P3P_MNT_OK="${P3P_DIR}/mnt-rw"
P3P_MNT_P3="${P3P_DIR}/mnt-p3-rejected"
P3P_MNT_WRONGDEV="${P3P_DIR}/mnt-wrongdev"
P3P_MNT_RO="${P3P_DIR}/mnt-ro"
P3P_MNT_FAT="${P3P_DIR}/mnt-vfat"
P3P_MNT_SYM="${P3P_DIR}/mnt-sym"
mkdir -p "$P3P_MNT_OK" "$P3P_MNT_P3" "$P3P_MNT_WRONGDEV" "$P3P_MNT_RO" "$P3P_MNT_FAT"
ln -s "$P3P_MNT_OK" "$P3P_MNT_SYM"
P3P_MOUNTS="${P3P_DIR}/proc-mounts"
cat > "$P3P_MOUNTS" << EOF
/dev/mmcblk0p4 / ext4 ro,noatime,nodiratime 0 0
/dev/mmcblk0p4 ${P3P_MNT_OK} ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/mmcblk0p3 ${P3P_MNT_P3} ext4 rw,nosuid,nodev,noexec,noatime,nodiratime,commit=1 0 0
/dev/sda1 ${P3P_MNT_WRONGDEV} ext4 rw,nosuid,nodev,noexec,noatime 0 0
/dev/mmcblk0p4 ${P3P_MNT_RO} ext4 ro,norw,noatime 0 0
/dev/sda1 ${P3P_MNT_FAT} vfat rw,noatime 0 0
EOF
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_OK}' '${P3P_MOUNTS}'" \
    && sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_OK}/' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_P3}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_WRONGDEV}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_RO}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_FAT}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_MNT_SYM}' '${P3P_MOUNTS}'" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; is_p3_persist_mounted_rw '${P3P_DIR}/missing' '${P3P_MOUNTS}'"; then
    pass "Path A p4-persist (19a): is_p3_persist_mounted_rw enforces exact mmcblk0p4 ext4 rw & rejects p3/wrong-dev/ro/vfat/norw/symlink"
else
    fail "Path A p4-persist (19a): is_p3_persist_mounted_rw validation matrix failed"
fi

# 19b. `mount_ext4_p3_rw_persist` falls back cleanly from -EBUSY rw to ro -> remount,rw,commit=1 & unwinds on remount error
P3P_MOCK_MNT_LOG="${P3P_DIR}/mount-persist.log"
if sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    mount() {
        printf 'mount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'
        case \"\$*\" in
            *'-t ext4 -o rw,'*) return 1 ;;
            *'-t ext4 -o ro,'*) return 0 ;;
            *'-o remount,rw,'*commit=1*) return 0 ;;
            *) return 1 ;;
        esac
    }
    umount() { printf 'umount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'; return 0; }
    mount_ext4_p3_rw_persist /dev/mmcblk0p3 /mnt/p3-persist
" && grep -Fq 'mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev,noexec /dev/mmcblk0p3 /mnt/p3-persist' "$P3P_MOCK_MNT_LOG" \
  && grep -Fq 'mount -o remount,rw,noatime,nodiratime,nosuid,nodev,noexec,commit=1 /mnt/p3-persist' "$P3P_MOCK_MNT_LOG"; then
    pass "Path A p3-persist (19b): mount_ext4_p3_rw_persist falls back from EBUSY rw to ro -> remount,rw,commit=1"
else
    fail "Path A p3-persist (19b): mount_ext4_p3_rw_persist fallback mismatch ($(cat "$P3P_MOCK_MNT_LOG" 2>/dev/null || true))"
fi

rm -f "$P3P_MOCK_MNT_LOG"
if ! sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    mount() {
        printf 'mount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'
        case \"\$*\" in
            *'-t ext4 -o ro,'*) return 0 ;;
            *) return 1 ;;
        esac
    }
    umount() { printf 'umount %s\n' \"\$*\" >> '${P3P_MOCK_MNT_LOG}'; return 0; }
    mount_ext4_p3_rw_persist /dev/mmcblk0p3 /mnt/p3-persist
" && grep -Fq 'umount /mnt/p3-persist' "$P3P_MOCK_MNT_LOG"; then
    pass "Path A p3-persist (19b): mount_ext4_p3_rw_persist unmounts cleanly when remount,rw fails"
else
    fail "Path A p3-persist (19b): mount_ext4_p3_rw_persist failed to unwind on remount error"
fi

# 19c. `init_path_a_p3_persistence` fresh Two-Stage boot -> creates subdirs, pins CSPRNG PSK (never logged), Boot #2 reloads exact PSK + TZ
P3P_FRESH="${P3P_DIR}/fresh"
mkdir -p "${P3P_FRESH}/p3/mzd-boot/os" "${P3P_FRESH}/run-boot" "${P3P_FRESH}/run-init" \
    "${P3P_FRESH}/bt" "${P3P_FRESH}/cp" "${P3P_FRESH}/mzd" "${P3P_FRESH}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_FRESH}/p3/mzd-boot/os/meta.toml"
printf 'target=os\nOS_ID=greenlight\n' > "${P3P_FRESH}/run-boot/p3-booted"

P3P_OUT1=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_FRESH}/p3' '${P3P_FRESH}/run-boot' '${P3P_FRESH}/run-init' '${P3P_FRESH}/bt' '${P3P_FRESH}/cp' '${P3P_FRESH}/mzd' '${P3P_FRESH}/sh'" 2>&1)
P3P_RC1=$?
P3P_PSK1=$(cat "${P3P_FRESH}/p3/mzd-boot/persist/init/wifi-psk" 2>/dev/null || true)
P3P_RUN_PSK1=$(cat "${P3P_FRESH}/run-init/wifi-psk" 2>/dev/null || true)

# Seed persisted TZ and clear volatile run-init before Boot #2
printf 'CST6CDT,M3.2.0,M11.1.0\n' > "${P3P_FRESH}/p3/mzd-boot/persist/init/timezone"
rm -rf "${P3P_FRESH}/run-init"
mkdir -p "${P3P_FRESH}/run-init"
P3P_OUT2=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_FRESH}/p3' '${P3P_FRESH}/run-boot' '${P3P_FRESH}/run-init' '${P3P_FRESH}/bt' '${P3P_FRESH}/cp' '${P3P_FRESH}/mzd' '${P3P_FRESH}/sh'" 2>&1)
P3P_RC2=$?
P3P_RUN_PSK2=$(cat "${P3P_FRESH}/run-init/wifi-psk" 2>/dev/null || true)
P3P_RUN_TZ2=$(cat "${P3P_FRESH}/run-init/timezone" 2>/dev/null || true)

if [ "$P3P_RC1" -eq 0 ] && [ "$P3P_RC2" -eq 0 ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/bluetooth" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/carplay" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/mzd/system" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/mzd/guest" ] \
    && [ -d "${P3P_FRESH}/p3/mzd-boot/persist/shaders" ] \
    && [ ! -e "${P3P_FRESH}/p3/mzd-boot/persist/.boot1-migrated" ] \
    && [ -f "${P3P_FRESH}/run-init/p3-persist-active" ] \
    && [ -n "$P3P_PSK1" ] && [ "$P3P_PSK1" = "$P3P_RUN_PSK1" ] && [ "$P3P_PSK1" = "$P3P_RUN_PSK2" ] \
    && [ "$P3P_RUN_TZ2" = "CST6CDT,M3.2.0,M11.1.0" ] \
    && printf '%s\n' "$P3P_OUT1" | grep -Fq 'MZD_P3_PERSIST_OK:' \
    && printf '%s\n' "$P3P_OUT1" | grep -Fq 'wifi_psk=generated' \
    && printf '%s\n' "$P3P_OUT2" | grep -Fq 'wifi_psk=restored' \
    && ! printf '%s\n%s\n' "$P3P_OUT1" "$P3P_OUT2" | grep -Fq "$P3P_PSK1"; then
    pass "Path A p4-persist (19c): fresh init creates subdirs (zero .boot1-migrated), pins CSPRNG PSK (never logged), & Boot #2 reloads identical PSK + TZ"
else
    fail "Path A p4-persist (19c): fresh/reload init mismatch (rc1=${P3P_RC1} rc2=${P3P_RC2} psk1=${#P3P_PSK1} tz2=${P3P_RUN_TZ2} out1=${P3P_OUT1} out2=${P3P_OUT2})"
fi

# 19d. Pre-seeded UTC0 in /run/mzd-init/timezone is NEVER copied into persistent storage (zero UTC0 poison)
P3P_MIG="${P3P_DIR}/no-utc0-poison"
mkdir -p "${P3P_MIG}/p3/mzd-boot/os" "${P3P_MIG}/run-boot" "${P3P_MIG}/run-init" \
    "${P3P_MIG}/bt" "${P3P_MIG}/cp" "${P3P_MIG}/mzd" "${P3P_MIG}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_MIG}/p3/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${P3P_MIG}/run-boot/p3-booted"
printf 'UTC0\n' > "${P3P_MIG}/run-init/timezone"
P3P_MIG_OUT1=$(MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_MIG}/p3' '${P3P_MIG}/run-boot' '${P3P_MIG}/run-init' '${P3P_MIG}/bt' '${P3P_MIG}/cp' '${P3P_MIG}/mzd' '${P3P_MIG}/sh'" 2>&1)
P3P_MIG_RC1=$?
if [ "$P3P_MIG_RC1" -eq 0 ] \
    && [ ! -e "${P3P_MIG}/p3/mzd-boot/persist/init/timezone" ] \
    && [ ! -e "${P3P_MIG}/p3/mzd-boot/persist/.boot1-migrated" ] \
    && printf '%s\n' "$P3P_MIG_OUT1" | grep -Fq 'wifi_psk=generated'; then
    pass "Path A p4-persist (19d): fresh persist never copies volatile UTC0 poison and never writes retired .boot1-migrated"
else
    fail "Path A p4-persist (19d): UTC0/boot1 guard mismatch (rc1=${P3P_MIG_RC1} out1=${P3P_MIG_OUT1})"
fi

# 19e. Fail-closed guards: Live-USB Try zero-write, missing p3-booted, missing os/meta.toml, symlinked persist/dest
P3P_GUARD_OK=1
# (i) Live-USB Try (MZD_LIVE_USB_BOOT=1) MUST refuse with zero writes!
P3P_TRY="${P3P_DIR}/try-zero-write"
mkdir -p "${P3P_TRY}/p3/mzd-boot/os" "${P3P_TRY}/run-boot" "${P3P_TRY}/run-init" "${P3P_TRY}/bt" "${P3P_TRY}/cp" "${P3P_TRY}/mzd" "${P3P_TRY}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_TRY}/p3/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${P3P_TRY}/run-boot/p3-booted"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_LIVE_USB_BOOT=1; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1 \
    || [ -e "${P3P_TRY}/p3/mzd-boot/persist" ] || [ -e "${P3P_TRY}/run-init/p3-persist-active" ]; then
    P3P_GUARD_OK=0
fi
# (ii) Missing p3-booted guard MUST refuse!
rm -f "${P3P_TRY}/run-boot/p3-booted"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1 \
    || [ -e "${P3P_TRY}/p3/mzd-boot/persist" ]; then
    P3P_GUARD_OK=0
fi
# (iii) Missing os/meta.toml (even if legacy boot-state.toml exists!) MUST refuse loudly!
printf 'target=os\n' > "${P3P_TRY}/run-boot/p3-booted"
rm -f "${P3P_TRY}/p3/mzd-boot/os/meta.toml"
printf 'schema = 1\n' > "${P3P_TRY}/p3/mzd-boot/boot-state.toml"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1; then
    P3P_GUARD_OK=0
fi
rm -f "${P3P_TRY}/p3/mzd-boot/boot-state.toml"
# (iv) Symlinked persist dir OR symlinked runtime destination MUST refuse loudly!
printf 'schema = 1\nname = "Greenlight"\n' > "${P3P_TRY}/p3/mzd-boot/os/meta.toml"
mkdir -p "${P3P_TRY}/evil-target"
ln -s "${P3P_TRY}/evil-target" "${P3P_TRY}/p3/mzd-boot/persist"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1; then
    P3P_GUARD_OK=0
fi
rm -f "${P3P_TRY}/p3/mzd-boot/persist"
rmdir "${P3P_TRY}/bt"
ln -s "${P3P_TRY}/evil-target" "${P3P_TRY}/bt"
if MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/mmcblk0p4 '${P3P_TRY}/p3' '${P3P_TRY}/run-boot' '${P3P_TRY}/run-init' '${P3P_TRY}/bt' '${P3P_TRY}/cp' '${P3P_TRY}/mzd' '${P3P_TRY}/sh'" >/dev/null 2>&1; then
    P3P_GUARD_OK=0
fi
if [ "$P3P_GUARD_OK" -eq 1 ]; then
    pass "Path A p4-persist (19e): fails closed on Live-USB Try (0 writes), missing p3-booted, missing os/meta.toml, and symlinks"
else
    fail "Path A p4-persist (19e): fail-closed guard matrix failed"
fi

# 19f. `settle_mzb1_boot_state` surfaces `mzd-boot mzb1 settle` stderr loudly and returns rc=2 when absent
P3P_MZB1_IMG="${P3P_DIR}/mzb1-boot1.img"
: > "$P3P_MZB1_IMG"
P3P_SET_ERR_BIN="${P3P_DIR}/mock-mzd-boot-err"
cat > "$P3P_SET_ERR_BIN" << 'EOF'
#!/bin/sh
if [ "$1" = "mzb1" ] && [ "$2" = "read" ]; then
    exit 0
fi
echo "mock-mzb1-settle-io-error-detail" >&2
exit 1
EOF
chmod 755 "$P3P_SET_ERR_BIN"
P3P_SET_ERR_RC=0
P3P_SET_ERR_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; settle_mzb1_boot_state '${P3P_SET_ERR_BIN}' '${P3P_MZB1_IMG}' 1" 2>&1) || P3P_SET_ERR_RC=$?
P3P_SET_ABS_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; settle_mzb1_boot_state '${P3P_SET_ERR_BIN}' '${P3P_DIR}/missing-boot1.img' 1" >/dev/null 2>&1 || P3P_SET_ABS_RC=$?
if [ "$P3P_SET_ERR_RC" -eq 1 ] \
    && printf '%s\n' "$P3P_SET_ERR_OUT" | grep -Fq 'mock-mzb1-settle-io-error-detail' \
    && [ "$P3P_SET_ABS_RC" -eq 2 ]; then
    pass "Two-Stage MZB1 (19f): settle_mzb1_boot_state surfaces stderr loudly (rc=1) and returns rc=2 when boot1 absent"
else
    fail "Two-Stage MZB1 (19f): settle_mzb1_boot_state mismatch (err_rc=${P3P_SET_ERR_RC} abs_rc=${P3P_SET_ABS_RC} out=${P3P_SET_ERR_OUT})"
fi

# 19g. `settle-boot.sh` Live-USB Try zero-write refusal & `/init` Path A p3-persist + zero-write wiring
P3P_CMD_TRY="${P3P_DIR}/cmdline-try"
printf 'console=ttymxc1,115200 mzd_boot.live_usb=1\n' > "$P3P_CMD_TRY"
P3P_TRY_SETTLE_OUT=$(MZD_PROC_CMDLINE="$P3P_CMD_TRY" MZD_HEALTH_FILE="${DP_DIR}/healthy-ready" MZD_SETTLE_TIMEOUT_S=1 sh "${INIT_DIR}/settle-boot.sh" "" 2>&1)
P3P_TRY_SETTLE_RC=$?
if [ "$P3P_TRY_SETTLE_RC" -eq 0 ] \
    && printf '%s\n' "$P3P_TRY_SETTLE_OUT" | grep -Fq 'BOOT_SETTLE_SKIPPED: live_usb_zero_write' \
    && grep -Fq 'export MESA_SHADER_CACHE_DIR=/tmp/mesa-shader-cache' "${INIT_ALL[@]}" \
    && grep -Fq 'export XDG_CACHE_HOME=/var/cache' "${INIT_ALL[@]}" \
    && grep -Fq 'MZD_PATH_A_DEV=$(resolve_path_a_data_dev /dev/mmcblk0p4' "${INIT_ALL[@]}" \
    && grep -Fq 'init_path_a_p3_persistence "$MZD_PATH_A_DEV" /mnt/p3-persist' "${INIT_ALL[@]}" \
    && grep -Fq 'MZD_LIVE_USB_ZERO_WRITE:' "${INIT_ALL[@]}" \
    && grep -Fq 'if [ "$MZD_P3_PERSIST_ACTIVE" -eq 0 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ]' "${INIT_ALL[@]}" \
    && grep -Fq 'if [ "$path_a_settle_spawned" -eq 0 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ]' "${INIT_ALL[@]}"; then
    pass "Path A p4-persist (19g): settle-boot.sh skips Live-USB Try (0 writes) and /init wires p4-only persist + zero-write Try cleanly"
else
    fail "Path A p4-persist (19g): Live-USB zero-write or /init p4-persist wiring failed (rc=${P3P_TRY_SETTLE_RC} out=${P3P_TRY_SETTLE_OUT})"
fi

echo ""
echo "[20/20] Two-Stage 4-Partition strict p4-only enforcement (zero legacy p3 fallback, symlink rejection)"

P4_DIR="${TMP_ROOT}/p4-awareness-test"
mkdir -p "${P4_DIR}/dev" "${P4_DIR}/live-p4/mzd-boot"
: > "${P4_DIR}/dev/mmcblk0p3"
: > "${P4_DIR}/dev/mmcblk0p4"

# 20a. Resolves p4 cleanly when p4 exists
P4_GOT=$(MZD_P3_DEV="" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1")
if [ "$P4_GOT" = "${P4_DIR}/dev/mmcblk0p4" ]; then
    pass "Two-Stage p4 (20a): resolve_path_a_data_dev resolves mmcblk0p4 cleanly"
else
    fail "Two-Stage p4 (20a): expected p4, got '${P4_GOT}'"
fi

# 20b. Fails closed when p4 is absent (NEVER falls back to 16 MiB Stage 2 p3!)
rm -f "${P4_DIR}/dev/mmcblk0p4"
P4_FB_RC=0
P4_FB=$(MZD_P3_DEV="" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1") || P4_FB_RC=$?
if [ "$P4_FB_RC" -ne 0 ] && [ -z "$P4_FB" ]; then
    pass "Two-Stage p4 (20b): resolve_path_a_data_dev fails closed when mmcblk0p4 is absent (zero p3 fallback)"
else
    fail "Two-Stage p4 (20b): expected fail-closed rc!=0 & empty output, got rc=${P4_FB_RC} out='${P4_FB}'"
fi

# 20c. Rejects symlinked p4 fail-closed & honors explicit MZD_P3_DEV override
ln -s "${P4_DIR}/dev/mmcblk0p3" "${P4_DIR}/dev/mmcblk0p4"
P4_SYM_RC=0
P4_SYM=$(MZD_P3_DEV="" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1") || P4_SYM_RC=$?
P4_OVR=$(MZD_P3_DEV="/dev/custom-p4" sh -c ". '${INIT_DIR}/lib-runtime.sh'; resolve_path_a_data_dev '${P4_DIR}/dev/mmcblk0p4' 1")
if [ "$P4_SYM_RC" -ne 0 ] && [ -z "$P4_SYM" ] && [ "$P4_OVR" = "/dev/custom-p4" ]; then
    pass "Two-Stage p4 (20c): symlinked p4 rejected fail-closed & explicit MZD_P3_DEV override honored"
else
    fail "Two-Stage p4 (20c): symlink/override check failed (sym_rc=${P4_SYM_RC} sym='${P4_SYM}' ovr='${P4_OVR}')"
fi

# 20d. Live RW /dev/mmcblk0p4 persistence mount & retired legacy settle guard
printf '/dev/mmcblk0p4 %s ext4 rw,nosuid,nodev,noexec,noatime 0 0\n' "${P4_DIR}/live-p4" > "${P4_DIR}/mounts"
if sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    is_p3_persist_mounted_rw '${P4_DIR}/live-p4' '${P4_DIR}/mounts' /dev/mmcblk0p4 \
        && ! is_p3_persist_mounted_rw '${P4_DIR}/live-p4' '${P4_DIR}/mounts' /dev/mmcblk0p3
"; then
    pass "Two-Stage p4 (20d): is_p3_persist_mounted_rw enforces exact /dev/mmcblk0p4 device match"
else
    fail "Two-Stage p4 (20d): is_p3_persist_mounted_rw device match failed for p4"
fi

if ! grep -Fq 'mount_ext4_p3_rw_for_settle' "${RT_ALL[@]}" \
    && ! grep -Fq 'settle_path_a_boot_state' "${RT_ALL[@]}"; then
    pass "Two-Stage p4 (20e): retired legacy boot-state settle helpers removed from lib-runtime.sh"
else
    fail "Two-Stage p4 (20e): retired legacy boot-state settle helpers still present in lib-runtime.sh"
fi

echo ""
echo "[21/21] Stage 1 (#38) Single-Slot MZB1 v2 runtime integration (stage1_ver/target switch_root + MZB1 settle + Live-USB guard)"

S1_DIR="${TMP_ROOT}/stage1-runtime-test"
mkdir -p "${S1_DIR}/p4/mzd-boot/os/rootfs/sbin" "${S1_DIR}/run"
printf '#!/bin/sh\nexit 0\n' > "${S1_DIR}/p4/mzd-boot/os/rootfs/sbin/init"
chmod +x "${S1_DIR}/p4/mzd-boot/os/rootfs/sbin/init"
cat > "${S1_DIR}/p4/mzd-boot/os/meta.toml" <<'S1_META_EOF'
schema = 1
id = "greenlight"
name = "Greenlight"
version = "2.5.0"
rootfs_tar_sha256 = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"
S1_META_EOF
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=os mzd_boot.attempt=1/3\n' > "${S1_DIR}/cmdline-s1"
printf 'console=ttymxc1,115200 mzd_boot.stage1_ver=2.0.0 mzd_boot.target=bogus\n' > "${S1_DIR}/cmdline-badtarget"

# 21a. parse_cmdline extracts stage1_ver & target=os|stage2|bench and rejects invalid target
S1_PARSE=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-s1'
    printf 'ver=%s target=%s\n' \"\$MZD_STAGE1_VER\" \"\$MZD_STAGE1_TARGET\"
")
S1_BAD=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-badtarget'
    printf 'ver=%s target=%s\n' \"\$MZD_STAGE1_VER\" \"\$MZD_STAGE1_TARGET\"
")
if [ "$S1_PARSE" = "ver=2.0.0 target=os" ] && [ "$S1_BAD" = "ver=2.0.0 target=" ]; then
    pass "Stage 1 runtime (21a): parse_cmdline extracts mzd_boot.stage1_ver & target=os while rejecting invalid target"
else
    fail "Stage 1 runtime (21a): parse_cmdline mismatch (ok='${S1_PARSE}' bad='${S1_BAD}')"
fi

# 21b. maybe_run_early_boot_menu is a 0-ms no-op when Stage 1 already dispatched target=os
S1_MOCK_MENU="${S1_DIR}/mock-mzd-boot-no-call"
cat > "$S1_MOCK_MENU" <<'S1_MC_EOF'
#!/bin/sh
echo "UNEXPECTED_MENU_CALL:$*" >> "$S1_CALL_LOG"
exit 1
S1_MC_EOF
chmod +x "$S1_MOCK_MENU"
S1_CALL_LOG="${S1_DIR}/menu-calls.log"
: > "$S1_CALL_LOG"
S1_CALL_LOG="$S1_CALL_LOG" MZD_P3_DIR_MODE=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-s1'
    maybe_run_early_boot_menu '${S1_MOCK_MENU}' '' '' '${S1_DIR}/run' '' '${S1_DIR}/p4' '${S1_DIR}/cmdline-s1'
"
if [ ! -s "$S1_CALL_LOG" ]; then
    pass "Stage 1 runtime (21b): maybe_run_early_boot_menu skips legacy DRM probe on Stage 1 boots"
else
    fail "Stage 1 runtime (21b): maybe_run_early_boot_menu unexpectedly invoked mzd-boot ($(cat "$S1_CALL_LOG"))"
fi

# 21c. try_path_a_mmcblk0p3_boot dispatches Stage 1 target=os directly & stamps p3-booted
S1_DISP_OUT=$(S1_CALL_LOG="$S1_CALL_LOG" MZD_P3_DIR_MODE=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    parse_cmdline '${S1_DIR}/cmdline-s1'
    try_path_a_mmcblk0p3_boot /dev/mmcblk0p4 '${S1_DIR}/p4' '${S1_MOCK_MENU}' '' '' '${S1_DIR}/run' '${S1_DIR}/cmdline-s1'
")
if printf '%s\n' "$S1_DISP_OUT" | grep -Fq "PATH_A_DISPATCH: action=stage1_boot_os target=os stage1_ver=2.0.0 mode=switch_root" \
    && [ ! -s "$S1_CALL_LOG" ] \
    && grep -Fxq "target=os" "${S1_DIR}/run/p3-booted" \
    && grep -Fxq "OS_ID=greenlight" "${S1_DIR}/run/p3-booted" \
    && grep -Fxq "OS_VERSION=2.5.0" "${S1_DIR}/run/p3-booted" \
    && grep -Fxq "ROOTFS_TAR_SHA256=aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa" "${S1_DIR}/run/p3-booted"; then
    pass "Stage 1 runtime (21c): try_path_a_mmcblk0p3_boot dispatches Stage 1 target=os read-only and stamps full p3-booted identity"
else
    fail "Stage 1 runtime (21c): Stage 1 OS dispatch failed (out='${S1_DISP_OUT}' p3-booted='$(cat "${S1_DIR}/run/p3-booted" 2>/dev/null)')"
fi

# 21d. settle-boot.sh settles MZB1 on healthy boot, fails loudly on settle error, and skips on Live-USB Try
S1_MZB1_BIN="${S1_DIR}/mock-mzb1-bin"
S1_MZB1_LOG="${S1_DIR}/mzb1-settle.log"
S1_BOOT1_IMG="${S1_DIR}/boot1.img"
: > "$S1_BOOT1_IMG"
printf 'ready\n' > "${S1_DIR}/healthy"
cat > "$S1_MZB1_BIN" <<'S1_MB_EOF'
#!/bin/sh
printf '%s\n' "$*" >> "$S1_MZB1_LOG"
case "${1:-}:${2:-}" in
    mzb1:read) exit 0 ;;
    mzb1:settle) exit "${S1_MZB1_SETTLE_RC:-0}" ;;
    boot-state:settle) exit 0 ;;
esac
exit 1
S1_MB_EOF
chmod +x "$S1_MZB1_BIN"

: > "$S1_MZB1_LOG"
S1_SETTLE_OUT=$(
    S1_MZB1_LOG="$S1_MZB1_LOG" \
    MZD_HEALTH_FILE="${S1_DIR}/healthy" \
    MZD_SETTLED_STAMP="${S1_DIR}/settled-ok" \
    MZD_PROC_CMDLINE="${S1_DIR}/cmdline-s1" \
    MZD_MENU_BIN="$S1_MZB1_BIN" \
    MZD_BOOT1_DEV="$S1_BOOT1_IMG" \
    MZD_MZB1_ALLOW_REGULAR=1 \
    MZD_P3_DIR_MODE=1 \
    MZD_P3_SETTLE_MNT="${S1_DIR}/p4" \
    MZD_BOOT_RUN_DIR="${S1_DIR}/run" \
    MZD_SETTLE_TIMEOUT_S=2 \
    sh "${INIT_DIR}/settle-boot.sh" "" 2>&1
)
S1_SETTLE_RC=$?

# Fail-loudly check: MZB1 settle error MUST return non-zero!
S1_FAIL_RC=0
S1_MZB1_LOG="$S1_MZB1_LOG" \
S1_MZB1_SETTLE_RC=1 \
MZD_HEALTH_FILE="${S1_DIR}/healthy" \
MZD_SETTLED_STAMP="${S1_DIR}/settled-fail" \
MZD_PROC_CMDLINE="${S1_DIR}/cmdline-s1" \
MZD_MENU_BIN="$S1_MZB1_BIN" \
MZD_BOOT1_DEV="$S1_BOOT1_IMG" \
MZD_MZB1_ALLOW_REGULAR=1 \
MZD_SETTLE_TIMEOUT_S=2 \
sh "${INIT_DIR}/settle-boot.sh" "" >/dev/null 2>&1 || S1_FAIL_RC=$?

# Zero-write Live-USB Try guard: NEVER invoke mzb1 settle!
printf 'console=ttymxc1,115200 mzd_boot.live_usb=1\n' > "${S1_DIR}/cmdline-try"
S1_TRY_LOG="${S1_DIR}/mzb1-try.log"
: > "$S1_TRY_LOG"
S1_TRY_OUT=$(
    S1_MZB1_LOG="$S1_TRY_LOG" \
    MZD_HEALTH_FILE="${S1_DIR}/healthy" \
    MZD_SETTLED_STAMP="${S1_DIR}/settled-try" \
    MZD_PROC_CMDLINE="${S1_DIR}/cmdline-try" \
    MZD_MENU_BIN="$S1_MZB1_BIN" \
    MZD_BOOT1_DEV="$S1_BOOT1_IMG" \
    MZD_MZB1_ALLOW_REGULAR=1 \
    MZD_SETTLE_TIMEOUT_S=2 \
    sh "${INIT_DIR}/settle-boot.sh" "" 2>&1
)
S1_TRY_RC=$?

if [ "$S1_SETTLE_RC" -eq 0 ] \
    && printf '%s\n' "$S1_SETTLE_OUT" | grep -Fq "MZB1_BOOT_SETTLE_OK" \
    && grep -Fq "mzb1 settle" "$S1_MZB1_LOG" \
    && ! grep -Fq "boot-state settle" "$S1_MZB1_LOG" \
    && grep -Fxq "mzb1=1" "${S1_DIR}/settled-ok" \
    && [ "$S1_FAIL_RC" -ne 0 ] \
    && [ "$S1_TRY_RC" -eq 0 ] \
    && printf '%s\n' "$S1_TRY_OUT" | grep -Fq "BOOT_SETTLE_SKIPPED: live_usb_zero_write" \
    && [ ! -s "$S1_TRY_LOG" ]; then
    pass "Stage 1 runtime (21d): settle-boot.sh atomically settles MZB1 without invoking legacy boot-state settle (P1-1), fails loudly on error, and enforces zero-write on Live-USB Try"
else
    fail "Stage 1 runtime (21d): MZB1 settle check failed (rc=${S1_SETTLE_RC} fail_rc=${S1_FAIL_RC} try_rc=${S1_TRY_RC} log='$(cat "$S1_MZB1_LOG" 2>/dev/null)' out='${S1_SETTLE_OUT}')"
fi

# 21e (P1-4): wait_for_stage1_data_dev handles async eMMC probe, strict p4-only resolution
#             (zero fallback to 16 MiB Stage 2 p3!), and loud PATH_A_DISPATCH_FAIL timeout!
S1_WAIT_DIR="${S1_DIR}/wait-dev"
mkdir -p "${S1_WAIT_DIR}"

# Case 1: 0 ms fast-path when p4 already exists
: > "${S1_WAIT_DIR}/p4-fast"
S1_W_FAST=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    wait_for_stage1_data_dev '${S1_WAIT_DIR}/p4-fast' 10 10000 1
")

# Case 2: async eMMC probe where p4 arrives 40 ms later -> resolves p4 cleanly
( sleep 0.04; : > "${S1_WAIT_DIR}/p4-race" ) &
S1_W_RACE=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    wait_for_stage1_data_dev '${S1_WAIT_DIR}/p4-race' 50 10000 1
")
wait

# Case 3: p4 dev node never arrives -> MUST fail loudly (never fall back to 16 MiB Stage 2 p3!)
S1_W_TO_RC=0
S1_W_TO_OUT=$(sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    wait_for_stage1_data_dev '${S1_WAIT_DIR}/p4-never' 3 10000 1
" 2>&1) || S1_W_TO_RC=$?
S1_NOWAIT_OUT=$(MZD_STAGE1_VER=2.0.0 MZD_STAGE1_TARGET=os MZD_STAGE1_DEV_WAITED=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; try_path_a_mmcblk0p3_boot '${S1_WAIT_DIR}/p4-never' '${S1_WAIT_DIR}/mnt' /bin/false '' '' '${S1_WAIT_DIR}/run'" 2>&1 || true)
if [ "$S1_W_FAST" = "${S1_WAIT_DIR}/p4-fast" ] && [ "$S1_W_RACE" = "${S1_WAIT_DIR}/p4-race" ] && [ "$S1_W_TO_RC" -ne 0 ] \
    && printf '%s\n' "$S1_W_TO_OUT" | grep -Fq "PATH_A_DISPATCH_FAIL: stage1 timed out" \
    && grep -Fq 'MZD_STAGE1_DEV_WAITED=0' "${INIT_DIR}/init" && grep -Fq 'MZD_STAGE1_DEV_WAITED=1' "${INIT_DIR}/init" \
    && printf '%s\n' "$S1_NOWAIT_OUT" | grep -Fq "stage1 eMMC data device unavailable" \
    && ! printf '%s\n' "$S1_NOWAIT_OUT" | grep -Fq "stage1 timed out"; then
    pass "Stage 1 runtime (21e): wait_for_stage1_data_dev handles 0ms fast-path, async p4 arrival, single-wait MZD_STAGE1_DEV_WAITED guard, and loud p4-only timeout failure"
else
    fail "Stage 1 runtime (21e): wait_for_stage1_data_dev failed (fast='${S1_W_FAST}' race='${S1_W_RACE}' to_rc=${S1_W_TO_RC} to_out='${S1_W_TO_OUT}' nowait='${S1_NOWAIT_OUT}')"
fi

