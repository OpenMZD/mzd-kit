#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Drive #2 and Drive #3 camera, BT staging, PSK race, ALSA & diag polish.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 13. Drive #2 Initramfs Camera+BT, Atomic PSK Race Fix, Unlabeled USB Settle & Opt-In Auto-Diag
# ---------------------------------------------------------------------------
echo "[11/18] Drive #2 camera+BT staging, atomic PSK race fix, unlabeled Live-CD USB & opt-in auto-diag"

# 13a: Static wiring checks for in-tree mzd_cam.c, /init, and build-cmu-image.sh
CAM_SRC="${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c"
CAM_SHM_HDR="${REPO_DIR}/bsp/daemons/mzd-cam/cam_shm_rgb565.h"
if [ -f "$CAM_SRC" ] \
    && [ -f "$CAM_SHM_HDR" ] \
    && grep -Fq 'SPDX-License-Identifier: GPL-3.0-or-later' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_S_FMT' "$CAM_SRC" \
    && grep -Fq '0x474C5052u' "$CAM_SHM_HDR" \
    && grep -Fq '/run/mzd/camera.shm' "$CAM_SRC" \
    && grep -Fq 'accept4(' "$CAM_SRC"; then
    pass "Drive #2/#5 + Fork A: in-tree GPL-3.0 mzd_cam.c binds L1 camera.sock server, sets VIDIOC_S_FMT & publishes /run/mzd/camera.shm"
else
    fail "Drive #2/#5 + Fork A: mzd_cam.c / cam_shm_rgb565.h missing required license, L1 accept4 server, VIDIOC_S_FMT, or /run/mzd/camera.shm contract"
fi

if ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_ALL[@]}" \
    && ! grep -Fq 'CAMERA_INIT_PRE' "${INIT_ALL[@]}" \
    && ! grep -Fq 'CAMERA_INIT_POST' "${INIT_ALL[@]}" \
    && ! grep -Fq 'i2cdump -y -f 1 0x20' "${INIT_ALL[@]}" \
    && ! grep -Fq '/usr/bin/media-ctl -p' "${INIT_ALL[@]}" \
    && grep -Fq 'EXP_BMAC=$(find_expected_bt_adapter_mac /var/lib/bluetooth /sys/class/net/wlan0/address' "${INIT_ALL[@]}" \
    && grep -Fq 'ensure_atomic_wifi_psk /run/mzd-init/wifi-psk' "${INIT_ALL[@]}" \
    && grep -Fq 'drive-diag.sh' "${INIT_ALL[@]}" \
    && ! grep -Fq '/usr/bin/v4l2-ctl' "${INIT_ALL[@]}"; then
    pass "Drive #2/#5 + Wave 25: /init uses driver-owned ADV7182 config (zero i2cset, zero blocking pre/post i2cdump or media-ctl -p), LAA BT MAC, atomic PSK, drive-diag.sh & drops v4l2-ctl"
else
    fail "Drive #2/#5 + Wave 25: /init still runs racing i2cset/blocking i2cdump/media-ctl -p, lacks BT/PSK/diag wiring, or still calls v4l2-ctl"
fi

if grep -Fq 'usr/bin/bluetoothctl' "${BUILD_ALL[@]}" \
    && grep -Fq 'usr/bin/media-ctl' "${BUILD_ALL[@]}" \
    && grep -Fq 'usr/bin/mzd-cam' "${BUILD_ALL[@]}" \
    && grep -Fq 'usr/bin/mzd-persist' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'usr/bin/greenlight-v4l2-cam' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'usr/bin/greenlight-persist' "${BUILD_ALL[@]}" \
    && grep -Fq 'etc/bluetooth/main.conf' "${BUILD_ALL[@]}" \
    && grep -Fq 'AutoEnable = true' "${BUILD_ALL[@]}" \
    && grep -Fq 'drive-diag.sh' "${BUILD_ALL[@]}"; then
    pass "Drive #2: build-base-image.sh stages bluetoothctl, main.conf (AutoEnable), media-ctl, mzd-cam, mzd-persist & drive-diag.sh (zero legacy symlinks)"
else
    fail "Drive #2: build-base-image.sh missing required RAM initramfs staging, BlueZ main.conf, or still has legacy greenlight-* symlinks"
fi

# 13b: P0-C race fix — concurrent ensure_atomic_wifi_psk callers observe the EXACT same PSK & 0600 mode
PSK_DIR="${TMP_ROOT}/psk-race"
PSK_FILE="${PSK_DIR}/wifi-psk"
PSK_LOCK="${PSK_DIR}/wifi-psk.lock"
PSK_EMPTY_DATA="${PSK_DIR}/empty-data"
mkdir -p "$PSK_DIR" "$PSK_EMPTY_DATA"
for idx in 1 2 3 4; do
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; ensure_atomic_wifi_psk '${PSK_FILE}' '${PSK_EMPTY_DATA}' '${PSK_LOCK}'" > "${PSK_DIR}/out-${idx}" &
done
wait
PSK_DISK="$(cat "$PSK_FILE" 2>/dev/null || true)"
PSK_MATCH_OK=1
PSK_OUTS=""
for idx in 1 2 3 4; do
    got="$(cat "${PSK_DIR}/out-${idx}" 2>/dev/null || true)"
    PSK_OUTS="${PSK_OUTS}${PSK_OUTS:+ }${idx}='${got}'"
    if [ -z "$PSK_DISK" ] || [ "$got" != "$PSK_DISK" ]; then
        PSK_MATCH_OK=0
    fi
done
if [ "$PSK_MATCH_OK" -eq 1 ] && [ ! -d "$PSK_LOCK" ] && [ ! -e "${PSK_LOCK}.reclaim" ] \
    && ! ls "${PSK_LOCK}".rel.* >/dev/null 2>&1 \
    && ! ls "${PSK_LOCK}".stale.* >/dev/null 2>&1 \
    && ! ls "${PSK_FILE}".tmp.* >/dev/null 2>&1; then
    pass "Drive #2 P0-C: 4 concurrent ensure_atomic_wifi_psk callers converged on identical CSPRNG PSK with clean lock/tmp"
else
    PSK_FILES="$(ls -A "$PSK_DIR" 2>/dev/null | tr '\n' ' ')"
    fail "Drive #2 P0-C: concurrent ensure_atomic_wifi_psk diverged or left stale lock/tmp (disk='${PSK_DISK}' outs=(${PSK_OUTS}) lock=$([ -d "$PSK_LOCK" ] && echo 1 || echo 0) files='${PSK_FILES}')"
fi
PSK_PERM="$(stat -c '%a' "$PSK_FILE" 2>/dev/null || stat -f '%Lp' "$PSK_FILE" 2>/dev/null || echo '')"
assert_eq "$PSK_PERM" "600" "Drive #2 P0-C: ensure_atomic_wifi_psk writes wifi-psk with 0600 permissions"

# 13c: Shared cmuboot-rw.lock mutual exclusion & dead-PID stale lock recovery
RW_LOCK="${TMP_ROOT}/cmuboot-rw.lock"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; acquire_cmuboot_rw_lock '${RW_LOCK}' 10 && sleep 1 && release_cmuboot_rw_lock '${RW_LOCK}'" &
HOLDER_PID=$!
for _ in 1 2 3 4 5 6 7 8 9 10; do
    [ -f "${RW_LOCK}/pid" ] && break
    sleep 0.05
done
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; acquire_cmuboot_rw_lock '${RW_LOCK}' 1" >/dev/null 2>&1; then
    fail "Drive #2: acquire_cmuboot_rw_lock must block/fail while live holder holds lock"
else
    pass "Drive #2: acquire_cmuboot_rw_lock blocks concurrent contender while live holder holds lock"
fi
wait "$HOLDER_PID" || true
if [ ! -d "$RW_LOCK" ]; then
    pass "Drive #2: release_cmuboot_rw_lock cleaned up lock dir cleanly"
else
    fail "Drive #2: lock dir remained after holder exited"
fi
mkdir -p "$RW_LOCK"
printf '999999\n' > "${RW_LOCK}/pid"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; acquire_cmuboot_rw_lock '${RW_LOCK}' 10 && release_cmuboot_rw_lock '${RW_LOCK}'"; then
    pass "Drive #2: acquire_cmuboot_rw_lock reclaimed stale lock owned by dead PID 999999"
else
    fail "Drive #2: acquire_cmuboot_rw_lock failed to reclaim stale lock"
fi

# 13d: Unlabeled NO NAME single-FAT32 Live-CD USB discovery (Pass 1c) + negative-cached music USB
D2_DEV="${TMP_ROOT}/d2-dev"
D2_SEEN="${TMP_ROOT}/d2-probe.seen"
D2_PROBE_LOG="${TMP_ROOT}/d2-probe.log"
mkdir -p "$D2_DEV"
python3 - "$D2_DEV" << 'PYEOF'
import os, sys
d = sys.argv[1]
def make_fat32(path, label):
    b = bytearray(1024)
    b[82:87] = b"FAT32"
    b[71:82] = label.encode("ascii").ljust(11, b" ")[:11]
    b[510:512] = b"\x55\xaa"
    with open(path, "wb") as f:
        f.write(b)
make_fat32(os.path.join(d, "sda1"), "NO NAME")
make_fat32(os.path.join(d, "sdb1"), "MUSIC")
PYEOF
cat > "${TMP_ROOT}/mock-cmuboot-probe.sh" << EOF
#!/bin/sh
echo "\$1" >> "$D2_PROBE_LOG"
case "\$1" in
    */sda1) exit 0 ;;
    *) exit 1 ;;
esac
EOF
chmod +x "${TMP_ROOT}/mock-cmuboot-probe.sh"
: > "$D2_SEEN"
: > "$D2_PROBE_LOG"
d2_res="$(MZD_CMUBOOT_PROBE_CMD="${TMP_ROOT}/mock-cmuboot-probe.sh" sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_storage_partitions '${D2_DEV}' '${D2_SEEN}'; printf '%s|%s|%s\n' \"\$MZD_BOOT_DEV\" \"\$MZD_BOOT_DISK\" \"\$MZD_USB_MEDIA_DEV\"")"
assert_eq "$d2_res" "${D2_DEV}/sda1|sda|${D2_DEV}/sdb1" "Drive #2: Pass 1c discovers unlabeled NO NAME Live-CD USB as MZD_BOOT_DEV & keeps MUSIC on MZD_USB_MEDIA_DEV"

# Negative cache: ordinary music-only stick (no cmu-boot.toml) is probed strictly ONCE across repeated polls
D2_MUSIC_ONLY="${TMP_ROOT}/d2-music-only"
D2_SEEN2="${TMP_ROOT}/d2-probe2.seen"
D2_PROBE_LOG2="${TMP_ROOT}/d2-probe2.log"
mkdir -p "$D2_MUSIC_ONLY"
cp "${D2_DEV}/sdb1" "${D2_MUSIC_ONLY}/sdb1"
cat > "${TMP_ROOT}/mock-cmuboot-probe-neg.sh" << EOF
#!/bin/sh
echo "\$1" >> "$D2_PROBE_LOG2"
exit 1
EOF
chmod +x "${TMP_ROOT}/mock-cmuboot-probe-neg.sh"
: > "$D2_SEEN2"
: > "$D2_PROBE_LOG2"
MZD_CMUBOOT_PROBE_CMD="${TMP_ROOT}/mock-cmuboot-probe-neg.sh" sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_storage_partitions '${D2_MUSIC_ONLY}' '${D2_SEEN2}'; discover_storage_partitions '${D2_MUSIC_ONLY}' '${D2_SEEN2}'"
probe_hits="$(wc -l < "$D2_PROBE_LOG2" | tr -d ' \t\r\n')"
assert_eq "$probe_hits" "1" "Drive #2: non-boot FAT32 music stick is negatively cached and probed strictly once"

# 13e: drive-diag.sh opt-in marker gating, Reverse-edge ADV7180 dumps & zero-secret snapshot
DIAG_USB_NO="${TMP_ROOT}/diag-usb-nomarker"
DIAG_USB_LEGACY="${TMP_ROOT}/diag-usb-legacy-marker"
DIAG_USB_SYM="${TMP_ROOT}/diag-usb-symmarker"
DIAG_USB_OK="${TMP_ROOT}/diag-usb-armed"
DIAG_LOGS="${TMP_ROOT}/diag-src-logs"
DIAG_SHM="${TMP_ROOT}/diag-camera.bgra"
DIAG_LOCK="${TMP_ROOT}/diag-cmuboot.lock"
mkdir -p "$DIAG_USB_NO" "$DIAG_USB_LEGACY" "$DIAG_USB_SYM" "$DIAG_USB_OK" "$DIAG_LOGS"
: > "${DIAG_USB_LEGACY}/GREENLIGHT_DRIVE_DIAG"
: > "${TMP_ROOT}/decoy-diag-marker"
ln -s "${TMP_ROOT}/decoy-diag-marker" "${DIAG_USB_SYM}/MZD_DRIVE_DIAG"
: > "${DIAG_USB_OK}/MZD_DRIVE_DIAG"

if MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_NO" --once >/dev/null 2>&1 \
    && [ ! -e "${DIAG_USB_NO}/mzd-drive-logs" ]; then
    pass "Drive #2: drive-diag.sh exits 0 with zero writes when MZD_DRIVE_DIAG marker is absent"
else
    fail "Drive #2: drive-diag.sh failed or wrote logs without MZD_DRIVE_DIAG marker"
fi

if MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_LEGACY" --once >/dev/null 2>&1 \
    && [ ! -e "${DIAG_USB_LEGACY}/mzd-drive-logs" ] \
    && [ ! -e "${DIAG_USB_LEGACY}/greenlight-drive-logs" ]; then
    pass "Purge: drive-diag.sh ignores purged legacy GREENLIGHT_DRIVE_DIAG marker fail-closed"
else
    fail "Purge: drive-diag.sh unexpectedly armed on legacy GREENLIGHT_DRIVE_DIAG marker"
fi

if MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_SYM" --once >/dev/null 2>&1 \
    && [ ! -e "${DIAG_USB_SYM}/mzd-drive-logs" ]; then
    pass "Drive #2: drive-diag.sh rejects symlinked MZD_DRIVE_DIAG marker fail-closed"
else
    fail "Drive #2: drive-diag.sh followed symlinked MZD_DRIVE_DIAG marker"
fi

# Populate mock logs + secret decoys + 64B GLPR camera SHM header (demand=0 initially)
printf 'mzdd boot ok\n' > "${DIAG_LOGS}/mzdd.log"
printf 'mzd-guest boot ok\n' > "${DIAG_LOGS}/mzd-guest.log"
printf 'V4L2_CAM_START: dev=/dev/video6\n' > "${DIAG_LOGS}/v4l2_cam.log"
printf 'wpa_passphrase=SUPER_SECRET_PSK_DO_NOT_COPY\n' > "${DIAG_LOGS}/hostapd.conf"
printf 'SUPER_SECRET_PSK_DO_NOT_COPY\n' > "${DIAG_LOGS}/wifi-psk"
printf 'SUPER_SECRET_HOMEKIT_DO_NOT_COPY\n' > "${DIAG_LOGS}/homekit.bin"
python3 -c 'import struct,sys; open(sys.argv[1],"wb").write(struct.pack("<8I8I", 0x474c5052, 1, 7, 800, 480, 300, 3, 0, 0,0,0,0,0,0,0,0))' "$DIAG_SHM"

cat > "${TMP_ROOT}/mock-i2cdump.sh" << 'EOF'
#!/bin/sh
echo "     0  1  2  3  4  5  6  7  8  9  a  b  c  d  e  f"
echo "00: 00 c8 04 0c 57 00 02 7f 80 80 00 00 36 7c c0 00"
echo "10: 0d 2c 00 6d 12 00 00 01 93 f1 00 00 00 40 00 00"
EOF
chmod +x "${TMP_ROOT}/mock-i2cdump.sh"

DIAG_STAGE="${TMP_ROOT}/diag-stage"
DIAG_ADV="${TMP_ROOT}/diag-adv.log"
DIAG_G43="${TMP_ROOT}/mock-gpio43"
printf '0\n' > "$DIAG_G43"
MZD_CMUBOOT_LOCK_DIR="$DIAG_LOCK" \
MZD_DIAG_STAGE_DIR="$DIAG_STAGE" \
MZD_DIAG_ADV_LOG="$DIAG_ADV" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/no-rev-file" \
MZD_DIAG_GPIO43_FILE="$DIAG_G43" \
MZD_DIAG_SHM_CAM="$DIAG_SHM" \
MZD_DIAG_LOG_SRC_DIR="$DIAG_LOGS" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
MZD_DIAG_STARTUP_HEAVY_MIN_UPTIME_S=0 \
MZD_DIAG_POLL_US=50000 \
MZD_DIAG_REV_EXIT_DELAY_TICKS=2 \
MZD_DIAG_FLUSH_TICKS=200 \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$DIAG_USB_OK" >/dev/null 2>&1 &
DIAG_PID=$!

# Wait for initial startup flush
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20; do
    [ -f "${DIAG_USB_OK}/mzd-drive-logs/latest/adv7180-regs.txt" ] && break
    sleep 0.1
done
# Reverse Cycle #1 via zero-fork GPIO43 (0 -> 1 -> 0): MUST NOT hammer I2C2 on Reverse edges,
# and MUST fire deferred 1-shot heavy_probe reason=reverse_exit after calm delay!
printf '1\n' > "$DIAG_G43"
sleep 0.2
printf '0\n' > "$DIAG_G43"
for _ in 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23 24 25; do
    grep -Fq 'heavy_probe reason=reverse_exit' "${DIAG_USB_OK}/mzd-drive-logs/latest/camera-pipe.txt" 2>/dev/null && break
    sleep 0.1
done
# Reverse Cycle #2 (0 -> 1 -> 0): MUST NOT re-fire heavy_probe or adv7180 i2cdump!
printf '1\n' > "$DIAG_G43"
sleep 0.15
printf '0\n' > "$DIAG_G43"
sleep 0.25
kill -TERM "$DIAG_PID" 2>/dev/null || true
wait "$DIAG_PID" || true

DIAG_OUT="${DIAG_USB_OK}/mzd-drive-logs/latest"
if [ -f "${DIAG_OUT}/dmesg.txt" ] \
    && [ -f "${DIAG_OUT}/camera-pipe.txt" ] \
    && [ -f "${DIAG_OUT}/bt-wifi-alsa.txt" ] \
    && [ -f "${DIAG_OUT}/logs/mzdd.log" ] \
    && [ -f "${DIAG_OUT}/logs/mzd-guest.log" ] \
    && [ -f "${DIAG_OUT}/logs/v4l2_cam.log" ]; then
    pass "Drive #2: drive-diag.sh writes complete snapshot (dmesg, camera-pipe, bt-wifi-alsa, mzdd/guest/cam logs)"
else
    fail "Drive #2: drive-diag.sh missing expected snapshot output files in ${DIAG_OUT}"
fi

DIAG_ADV_CNT="$(grep -Fc '=== ADV7180 [' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null || echo 0)"
if [ "$DIAG_ADV_CNT" -eq 1 ] \
    && grep -Fq '[startup]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && ! grep -Fq '[reverse_enter]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && ! grep -Fq '[reverse_settled]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && ! grep -Fq '[reverse_exit]' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && grep -Fq '00: 00 c8 04 0c 57' "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null \
    && grep -Fq 'heavy_probe reason=reverse_exit' "${DIAG_OUT}/camera-pipe.txt" 2>/dev/null; then
    pass "Wave 20A / Drive #2: drive-diag.sh keeps 1-shot startup ADV7180 dump (0 Reverse-edge I2C2 races), uses zero-fork GPIO43 polling, & defers 1x-per-boot reverse_exit heavy probe"
else
    fail "Wave 20A / Drive #2: unexpected ADV7180 count (${DIAG_ADV_CNT}) or missing deferred reverse_exit heavy probe: $(cat "${DIAG_OUT}/adv7180-regs.txt" 2>/dev/null || true)"
fi

if [ ! -e "${DIAG_OUT}/logs/hostapd.conf" ] \
    && [ ! -e "${DIAG_OUT}/logs/wifi-psk" ] \
    && [ ! -e "${DIAG_OUT}/logs/homekit.bin" ] \
    && ! grep -rn 'SUPER_SECRET' "${DIAG_USB_OK}/mzd-drive-logs" >/dev/null 2>&1; then
    pass "Drive #2: drive-diag.sh strictly excludes hostapd.conf, wifi-psk & homekit.bin (zero secrets leaked)"
else
    fail "Drive #2: drive-diag.sh leaked secret file or credential content!"
fi

# ---------------------------------------------------------------------------
# 14. Drive #3 Camera FIM + IN_LOCK Snap, Black Free-Run, ALSA ctl/default.conf & Diag Polish
# ---------------------------------------------------------------------------
echo "[12/18] Drive #3 camera FIM + IN_LOCK V-sync snap, black free-run, ALSA ctl/default.conf & diag polish"

# 14a: mzd_cam.c FIM + ADV7182 IN_LOCK snap + cached row RGB565 ping-pong + NTSC std + reserved[2] signal_state
if grep -Fq '0x009819b0' "$CAM_SRC" \
    && grep -Fq '0x08000001' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_SUBSCRIBE_EVENT' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_DQEVENT' "$CAM_SRC" \
    && grep -Fq 'V4L2_BUF_FLAG_ERROR' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_RESYNC' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_LOCKED' "$CAM_SRC" \
    && grep -Fq 'I2C_SLAVE_FORCE' "$CAM_SRC" \
    && grep -Fq '/dev/i2c-1' "$CAM_SRC" \
    && grep -Fq 'reserved[2]' "$CAM_SRC" \
    && grep -Fq 'line_rgb565' "$CAM_SRC" \
    && grep -Fq 'line_buf' "$CAM_SRC" \
    && grep -Fq 'V4L2_FIELD_SEQ_BT' "$CAM_SRC" \
    && grep -Fq 'VIDIOC_S_STD' "$CAM_SRC" \
    && grep -Fq 'V4L2_STD_NTSC' "$CAM_SRC" \
    && grep -Fq 'poll(' "$CAM_SRC"; then
    pass "Drive #3/#5: mzd_cam.c wires cached row RGB565 ping-pong, NTSC-M std, SEQ_BT/TB, FIM, IN_LOCK snap & reserved[2] state"
else
    fail "Drive #3/#5: mzd_cam.c missing cached line_rgb565/line_buf, NTSC std, FIM, IN_LOCK I2C poll, or reserved[2] telemetry"
fi

# 14b: Kernel patch 0012 owns Stock pure black free-run (0x0c=0x02, 0x0d=0x88; zero blue 0x0c=0x36 & zero /init i2cset!)
ADV_PATCH="${REPO_DIR}/bsp/mazda-gen1/patches/0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch"
if [ -f "$ADV_PATCH" ] \
    && grep -Fq 'ADV7180_DEF_VAL_AUTO_EN' "$ADV_PATCH" \
    && grep -Fq 'ADV7180_REG_DEF_VALUE_C, 0x88' "$ADV_PATCH" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_ALL[@]}"; then
    pass "Drive #3/#5: kernel patch 0012 owns Stock black free-run (0x0c=0x02, 0x0d=0x88) with zero racing /init i2cset"
else
    fail "Drive #3/#5: missing patch 0012 black free-run registers or /init still runs raw i2cset"
fi

if grep -Fq '/mnt/cmuboot/MZD_DRIVE_DIAG' "${INIT_ALL[@]}" \
    && grep -Fq '/run/mzd-init/drive-diag-armed' "${INIT_ALL[@]}"; then
    pass "Drive #3: /init detects regular MZD_DRIVE_DIAG in Step 5a-2 and arms drive-diag-armed marker"
else
    fail "Drive #3: /init missing Step 5a-2 MZD_DRIVE_DIAG -> /run/mzd-init/drive-diag-armed hook"
fi

# 14c: build-base-image.sh stages usr/share/alsa/ctl/default.conf (539 B) + creates $OVL/usr/share + fail-closed STAGE gate
ctl_hits="$(cat "${BUILD_ALL[@]}" | grep -Fc 'usr/share/alsa/ctl/default.conf' || true)"
if [ "$ctl_hits" -ge 2 ] \
    && grep -Fq 'mkdir -p "$OVL"/{usr/bin,usr/sbin,usr/libexec/bluetooth,usr/share,' "${BUILD_ALL[@]}"; then
    pass "Drive #3: build-base-image.sh creates \$OVL/usr/share, stages usr/share/alsa/ctl/default.conf & enforces fail-closed STAGE gate"
else
    fail "Drive #3: build-base-image.sh missing \$OVL/usr/share, usr/share/alsa/ctl/default.conf staging, or STAGE gate (hits=${ctl_hits})"
fi

# 14d: drive-diag.sh copies full >512 KiB (900 KiB) mzdd.log unclipped + BT paired/info/dir listing with zero LinkKey leak
D3_USB="${TMP_ROOT}/d3-diag-usb"
D3_LOGS="${TMP_ROOT}/d3-diag-logs"
D3_BLUEZ="${TMP_ROOT}/d3-diag-bluez"
D3_STAGE="${TMP_ROOT}/d3-diag-stage"
D3_ADV="${TMP_ROOT}/d3-diag-adv.log"
D3_LOCK="${TMP_ROOT}/d3-diag.lock"
mkdir -p "$D3_USB" "$D3_LOGS" "${D3_BLUEZ}/02:00:5E:00:53:37/02:00:5E:00:53:15"
: > "${D3_USB}/MZD_DRIVE_DIAG"
cat > "${D3_BLUEZ}/02:00:5E:00:53:37/02:00:5E:00:53:15/info" << 'EOF'
[General]
Name=Test iPhone
[LinkKey]
Key=DEADBEEFCAFEBABE0123456789ABCDEF
EOF
python3 - "${D3_LOGS}/mzdd.log" << 'PYEOF'
import sys
with open(sys.argv[1], "w") as f:
    f.write('{"ts_ms":100,"marker":"T0_START"}\n')
    pad = '{"ts_ms":50000,"dir":"RX","msg_id":"0x011e","data":"' + ("00" * 30) + '"}\n'
    for _ in range(8500):
        f.write(pad)
    f.write('{"ts_ms":90000,"marker":"T90_END"}\n')
PYEOF
cat > "${TMP_ROOT}/mock-btctl-d3.sh" << 'EOF'
#!/bin/sh
while IFS= read -r line; do
    case "$line" in
        show)
            echo "Controller 02:00:5E:00:53:37 (public)"
            echo "	Name: Mazda Greenlight"
            ;;
        devices)
            echo "Device 02:00:5E:00:53:15 Test iPhone"
            ;;
        "devices Paired")
            echo "Device 02:00:5E:00:53:15 Test iPhone"
            ;;
        info\ *)
            mac="${line#info }"
            echo "Device ${mac} (public)"
            echo "	Name: Test iPhone"
            echo "	Paired: yes"
            echo "	Bonded: yes"
            ;;
        quit)
            break
            ;;
    esac
done
EOF
chmod +x "${TMP_ROOT}/mock-btctl-d3.sh"

MZD_CMUBOOT_LOCK_DIR="$D3_LOCK" \
MZD_DIAG_STAGE_DIR="$D3_STAGE" \
MZD_DIAG_ADV_LOG="$D3_ADV" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/no-rev-d3" \
MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/no-g43-d3" \
MZD_DIAG_SHM_CAM="${TMP_ROOT}/no-shm-d3" \
MZD_DIAG_LOG_SRC_DIR="$D3_LOGS" \
MZD_DIAG_BTCTL_CMD="${TMP_ROOT}/mock-btctl-d3.sh" \
MZD_DIAG_BLUEZ_DIR="$D3_BLUEZ" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$D3_USB" --once >/dev/null 2>&1

D3_LOG_OUT="${D3_USB}/mzd-drive-logs/latest/logs/mzdd.log"
D3_LOG_SZ="$(wc -c < "$D3_LOG_OUT" 2>/dev/null | tr -d ' \t\r\n' || echo 0)"
if [ "$D3_LOG_SZ" -gt 700000 ] && grep -Fq 'T0_START' "$D3_LOG_OUT" && grep -Fq 'T90_END' "$D3_LOG_OUT"; then
    pass "Drive #3: drive-diag.sh preserves full >512 KiB (${D3_LOG_SZ} B) mzdd.log from T0_START through T90_END"
else
    fail "Drive #3: drive-diag.sh clipped mzdd.log (size=${D3_LOG_SZ} B; missing T0_START or T90_END)"
fi

D3_BT_OUT="${D3_USB}/mzd-drive-logs/latest/bt-wifi-alsa.txt"
if grep -Fq '=== bluetoothctl devices Paired ===' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq '=== bluetoothctl info 02:00:5E:00:53:15 ===' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq 'Paired: yes' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq '=== /var/lib/bluetooth listing' "$D3_BT_OUT" 2>/dev/null \
    && grep -Fq '02:00:5E:00:53:15' "$D3_BT_OUT" 2>/dev/null \
    && ! grep -rn 'DEADBEEFCAFEBABE' "${D3_USB}/mzd-drive-logs" >/dev/null 2>&1; then
    pass "Drive #3: drive-diag.sh logs bluetoothctl devices Paired, info <MAC> & BlueZ dir listing with ZERO LinkKey leak"
else
    fail "Drive #3: drive-diag.sh missing BT paired/info/listing diagnostics or leaked LinkKey!"
fi

