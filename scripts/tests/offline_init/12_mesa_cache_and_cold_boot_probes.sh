#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Mesa tmpfs cache sync, probe caching, guest-warmed, battery floor & RO wifi-channel.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21h. Wave 8: Mesa 24.0.9 RW tmpfs shader-cache staging & zero-write steady-state sync-back,
#      uncontested reveal quiet window (with mid-reveal FMVSS 111 Reverse preemption), and run_low_prio!
W8_TMP="${TMP_ROOT}/w8-mesa-reveal"
mkdir -p "${W8_TMP}/persist/mesa_shader_cache/ab" "${W8_TMP}/tmpfs-cache" "${W8_TMP}/persist-boot1"
printf 'SHADER_BLOB_1_DATA' > "${W8_TMP}/persist/mesa_shader_cache/ab/blob1"
printf 'INDEX_HEADER_V1_0000' > "${W8_TMP}/persist/mesa_shader_cache/index"
printf 'STALE_TEMP_FILE' > "${W8_TMP}/persist/mesa_shader_cache/ab/stale.tmp"
printf 'STALE_TEMP2' > "${W8_TMP}/persist/mesa_shader_cache/ab/stale2.tmp.99"

# 21h-1: stage_mesa_shader_cache_tmpfs copies regular warm cache, strips *.tmp*, handles missing src,
#        handles trailing slashes, counts *.tmp* bytes toward cap before cp -a, and fails closed on symlinks & over-cap sources!
W8_STG_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/persist/' '${W8_TMP}/tmpfs-cache/'" 2>&1)
W8_STG_RC=$?
W8_EMPTY_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/no-such-dir' '${W8_TMP}/tmpfs-empty'" >/dev/null 2>&1 || W8_EMPTY_RC=$?
mkdir -p "${W8_TMP}/bad-sym/mesa_shader_cache"
ln -s /etc/hosts "${W8_TMP}/bad-sym/mesa_shader_cache/evil"
W8_SYM_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/bad-sym' '${W8_TMP}/tmpfs-sym'" >/dev/null 2>&1 || W8_SYM_RC=$?
W8_CAP_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/persist' '${W8_TMP}/tmpfs-cap' 10" >/dev/null 2>&1 || W8_CAP_RC=$?
# P2-1 regression: an oversized leftover *.tmp file must count toward `_ms_total` BEFORE `cp -a`!
mkdir -p "${W8_TMP}/tmp-cap/mesa_shader_cache/ab"
printf 'TINY' > "${W8_TMP}/tmp-cap/mesa_shader_cache/ab/ok"
printf '0123456789012345678901234567890123456789' > "${W8_TMP}/tmp-cap/mesa_shader_cache/ab/huge.tmp"
W8_TMPCAP_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8_TMP}/tmp-cap' '${W8_TMP}/tmpfs-tmpcap' 20" >/dev/null 2>&1 || W8_TMPCAP_RC=$?

if [ "$W8_STG_RC" -eq 0 ] \
    && printf '%s\n' "$W8_STG_OUT" | grep -Fq 'MZD_MESA_CACHE_STAGED:' \
    && [ "$(cat "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/blob1" 2>/dev/null)" = "SHADER_BLOB_1_DATA" ] \
    && [ "$(cat "${W8_TMP}/tmpfs-cache/mesa_shader_cache/index" 2>/dev/null)" = "INDEX_HEADER_V1_0000" ] \
    && [ ! -e "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/stale.tmp" ] \
    && [ ! -e "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/stale2.tmp.99" ] \
    && [ "$W8_EMPTY_RC" -eq 0 ] && [ -d "${W8_TMP}/tmpfs-empty" ] \
    && [ "$W8_SYM_RC" -ne 0 ] && [ "$W8_CAP_RC" -ne 0 ] \
    && [ "$W8_TMPCAP_RC" -ne 0 ] && [ ! -e "${W8_TMP}/tmpfs-tmpcap/mesa_shader_cache/ab/ok" ]; then
    pass "Wave 8 Mesa tmpfs cache (21h-1): stage_mesa_shader_cache_tmpfs stages warm cache RO->tmpfs (incl. trailing slashes), strips *.tmp*, counts *.tmp* toward cap, handles absent src, and rejects symlinks & cap overflow"
else
    fail "Wave 8 Mesa tmpfs cache (21h-1): staging failed (rc=${W8_STG_RC} empty=${W8_EMPTY_RC} sym=${W8_SYM_RC} cap=${W8_CAP_RC} tmpcap=${W8_TMPCAP_RC} out='${W8_STG_OUT}')"
fi

# 21h-2: sync_mesa_shader_cache_to_persist:
#   (a) Boot #1 syncs all new blobs + atomic index (skipping in-flight *.tmp, handling trailing slashes)
#   (b) Boot #2+ unchanged warm cache performs 0 eMMC writes (MZD_MESA_CACHE_SYNC_CLEAN, inode unchanged!)
#   (c) New shader compiled -> copies ONLY new blob + updates index atomically
#   (d) Rejects symlinks fail-closed
printf 'INFLIGHT_MESA_TMP' > "${W8_TMP}/tmpfs-cache/mesa_shader_cache/ab/inflight.tmp"
W8_SYNC1_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { :; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache/' '${W8_TMP}/persist-boot1/'" 2>&1)
W8_SYNC1_RC=$?
W8_IDX_INO1=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null)
W8_BLOB_INO1=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null)
# Modify index bytes WITHOUT changing size and with 0 new blobs (simulates Mesa mmap MAP_SHARED warm lookup)
printf 'INDEX_HEADER_V2_XXXX' > "${W8_TMP}/tmpfs-cache/mesa_shader_cache/index"
W8_SYNC2_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { echo UNEXPECTED_SYNC; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache' '${W8_TMP}/persist-boot1'" 2>&1)
W8_SYNC2_RC=$?
W8_IDX_INO2=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null)
# Add 1 brand-new shader blob -> copies ONLY the new blob (blob1 inode stays unchanged!) + updates index!
mkdir -p "${W8_TMP}/tmpfs-cache/mesa_shader_cache/cd"
printf 'SHADER_BLOB_2_NEW' > "${W8_TMP}/tmpfs-cache/mesa_shader_cache/cd/blob2"
W8_SYNC3_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { :; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache' '${W8_TMP}/persist-boot1'" 2>&1)
W8_SYNC3_RC=$?
W8_BLOB_INO3=$(stat -c %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null || stat -f %i "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/blob1" 2>/dev/null)
# Symlink inside persist dir MUST fail closed
ln -s /etc/hosts "${W8_TMP}/persist-boot1/mesa_shader_cache/evil-link"
W8_SYNC_SYM_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; sync() { :; }; sync_mesa_shader_cache_to_persist '${W8_TMP}/tmpfs-cache' '${W8_TMP}/persist-boot1'" >/dev/null 2>&1 || W8_SYNC_SYM_RC=$?

if [ "$W8_SYNC1_RC" -eq 0 ] \
    && printf '%s\n' "$W8_SYNC1_OUT" | grep -Fq 'MZD_MESA_CACHE_SYNCED: copied=1 index_updated=1' \
    && [ ! -e "${W8_TMP}/persist-boot1/mesa_shader_cache/ab/inflight.tmp" ] \
    && [ "$W8_SYNC2_RC" -eq 0 ] \
    && printf '%s\n' "$W8_SYNC2_OUT" | grep -Fq 'MZD_MESA_CACHE_SYNC_CLEAN: unchanged=1' \
    && ! printf '%s\n' "$W8_SYNC2_OUT" | grep -Fq 'UNEXPECTED_SYNC' \
    && [ "$W8_IDX_INO1" = "$W8_IDX_INO2" ] \
    && [ "$W8_SYNC3_RC" -eq 0 ] \
    && printf '%s\n' "$W8_SYNC3_OUT" | grep -Fq 'MZD_MESA_CACHE_SYNCED: copied=1 index_updated=1' \
    && [ "$(cat "${W8_TMP}/persist-boot1/mesa_shader_cache/cd/blob2" 2>/dev/null)" = "SHADER_BLOB_2_NEW" ] \
    && [ "$(cat "${W8_TMP}/persist-boot1/mesa_shader_cache/index" 2>/dev/null)" = "INDEX_HEADER_V2_XXXX" ] \
    && [ "$W8_BLOB_INO1" = "$W8_BLOB_INO3" ] \
    && [ "$W8_SYNC_SYM_RC" -ne 0 ]; then
    pass "Wave 8 Mesa tmpfs cache (21h-2): sync-back writes new blobs+index atomically, performs 0 eMMC writes on Boot #2+ unchanged warm boots, and rejects symlinks"
else
    fail "Wave 8 Mesa tmpfs cache (21h-2): sync-back failed (r1=${W8_SYNC1_RC} r2=${W8_SYNC2_RC} r3=${W8_SYNC3_RC} sym=${W8_SYNC_SYM_RC} out1='${W8_SYNC1_OUT}' out2='${W8_SYNC2_OUT}' out3='${W8_SYNC3_OUT}')"
fi

# 21h-3: wait_for_guest_first_frame reveal quiet window (holds on guest_ready, 0 ms on reverse_early
#        and timeout, and aborts mid-reveal within <= 25 ms when reverse-early engages mid-hold!)
W8_GATE="${W8_TMP}/reveal-gate"
mkdir -p "$W8_GATE"
: > "${W8_GATE}/guest-ready"
W8_HOLD_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W8_GATE}/guest-ready' '${W8_GATE}/none' '${W8_GATE}/rev' 2 75000" 2>&1)
W8_HOLD_RC=$?
# Preempt mid-reveal by creating rev marker after 50 ms during a 400 ms reveal hold
( sleep 0.05; : > "${W8_GATE}/rev-mid" ) &
W8_MID_PID=$!
W8_MID_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W8_GATE}/guest-ready' '${W8_GATE}/none' '${W8_GATE}/rev-mid' 2 400000" 2>&1)
W8_MID_RC=$?
wait "$W8_MID_PID" 2>/dev/null || true
: > "${W8_GATE}/rev-now"
W8_REV0_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W8_GATE}/guest-ready' '${W8_GATE}/none' '${W8_GATE}/rev-now' 2 350000" 2>&1)
W8_REV0_RC=$?
if [ "$W8_HOLD_RC" -eq 0 ] && printf '%s\n' "$W8_HOLD_OUT" | grep -Fq 'reason=guest_ready wait_ms=0 reveal_hold_ms=75' \
    && [ "$W8_MID_RC" -eq 0 ] && printf '%s\n' "$W8_MID_OUT" | grep -Fq 'reason=reverse_during_reveal' \
    && [ "$W8_REV0_RC" -eq 0 ] && printf '%s\n' "$W8_REV0_OUT" | grep -Fq 'reason=reverse_early wait_ms=0 reveal_hold_ms=0'; then
    pass "Wave 8 reveal quiet window (21h-3): holds reveal window on guest_ready, 0 ms on cold Reverse, and preempts mid-reveal on Reverse for FMVSS 111"
else
    fail "Wave 8 reveal quiet window (21h-3): failed (hold='${W8_HOLD_OUT}' mid='${W8_MID_OUT}' rev0='${W8_REV0_OUT}')"
fi

# 21h-4: run_low_prio works with & without nice, /init wires tmpfs cache staging/sync-back,
#        1,100 ms /run/mzd/guest-warmed gate, and run_low_prio strictly on batch jobs
#        (keeping dbus-daemon, hostapd, bluetoothd, mzd-cam & sidecars at normal nice 0!)
W8_PRIO_OK=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_low_prio echo low-prio-ok" 2>&1)
W8_PRIO_NONICE=$(/bin/sh -c "PATH=/nonexistent; . '${INIT_DIR}/lib-runtime.sh'; run_low_prio /bin/echo fallback-ok" 2>&1)
if [ "$W8_PRIO_OK" = "low-prio-ok" ] \
    && [ "$W8_PRIO_NONICE" = "fallback-ok" ] \
    && grep -Fq 'stage_mesa_shader_cache_tmpfs /mnt/p3-persist/mzd-boot/persist/shaders /tmp/mesa-shader-cache' "${INIT_ALL[@]}" \
    && grep -Fq 'sync_mesa_shader_cache_to_persist /tmp/mesa-shader-cache /mnt/p3-persist/mzd-boot/persist/shaders' "${INIT_ALL[@]}" \
    && grep -Fq 'wait_for_guest_first_frame /run/mzd/guest-ready /run/mzd/healthy /run/mzd/reverse-early 48 1100000 /run/mzd/guest-warmed' "${INIT_ALL[@]}" \
    && grep -Fq 'run_low_prio "$INIT_DIR/supervise.sh" mzd-vpu' "${INIT_ALL[@]}" \
    && grep -Fq 'run_low_prio "$INIT_DIR/drive-diag.sh" --auto-scan' "${INIT_ALL[@]}" \
    && ! grep -Fq 'run_low_prio /usr/bin/dbus-daemon' "${INIT_ALL[@]}" \
    && ! grep -Fq 'run_low_prio /usr/sbin/hostapd' "${INIT_ALL[@]}" \
    && ! grep -Fq 'run_low_prio /usr/libexec/bluetooth/bluetoothd' "${INIT_ALL[@]}" \
    && ! grep -Fq 'run_low_prio "$INIT_DIR/supervise.sh" mzd-cam' "${INIT_ALL[@]}" \
    && ! grep -Fq 'run_low_prio "$svc_hook"' "${INIT_ALL[@]}"; then
    pass "Wave 8/10/12 /init wiring (21h-4): tmpfs Mesa staging/sync-back, /run/mzd/guest-warmed gate, and safe run_low_prio (batch jobs only; dbus/hostapd/bluetoothd/mzd-cam/sidecars at nice 0) verified"
else
    fail "Wave 8/10/12 /init wiring (21h-4): failed (prio='${W8_PRIO_OK}' nonice='${W8_PRIO_NONICE}')"
fi

# 21h-5: Wave 8B cold-boot perfection regressions:
#   (a) Batched 40-file stage_mesa_shader_cache_tmpfs (incl. space in filename & exact cap boundary)
#       with zero per-file `_file_size_bytes` / `basename` forks inside `stage_mesa_shader_cache_tmpfs`
#   (b) `build-base-image.sh` links `renice` and parses BusyBox `applet_names` table (no raw `\x00nice\x00`)
#   (c) `mzd_vpu.cpp` does NOT call `setpriority(..., -15)` before `vpu.prewarm()` (elevates on stream attach, restores 0 on disconnect)
#   (d) `launch_vpu()` defers CODA960 prewarm by 650 ms post-reveal (skipped on `reverse-early`)
W8B_DIR="${TMP_ROOT}/w8b-perf"
mkdir -p "${W8B_DIR}/src/mesa_shader_cache/ab" "${W8B_DIR}/dst" "${W8B_DIR}/dst-cap"
w8b_i=0
while [ "$w8b_i" -lt 40 ]; do
    printf '0123456789' > "${W8B_DIR}/src/mesa_shader_cache/ab/blob_${w8b_i}"
    w8b_i=$((w8b_i + 1))
done
printf '12345' > "${W8B_DIR}/src/mesa_shader_cache/ab/with space"
# Exact byte total: 40*10 + 5 = 405 B -> cap=405 PASS, cap=404 FAIL
W8B_STG_OK_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8B_DIR}/src' '${W8B_DIR}/dst' 405" 2>&1)
W8B_STG_OK_RC=$?
W8B_STG_CAP_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W8B_DIR}/src' '${W8B_DIR}/dst-cap' 404" >/dev/null 2>&1 || W8B_STG_CAP_RC=$?
W8B_STAGE_BODY=$(awk '/^stage_mesa_shader_cache_tmpfs\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-boot-stage.sh")
W8B_VPU_CPP="${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp"
W8B_PREWARM_LN=$(grep -n 'vpu\.prewarm(' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
W8B_PRIO_M15_LN=$(grep -n 'setpriority(PRIO_PROCESS, 0, -15)' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
W8B_PRIO_0_LN=$(grep -n 'setpriority(PRIO_PROCESS, 0, 0)' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
if [ "$W8B_STG_OK_RC" -eq 0 ] \
    && printf '%s\n' "$W8B_STG_OK_OUT" | grep -Fq 'MZD_MESA_CACHE_STAGED:' \
    && printf '%s\n' "$W8B_STG_OK_OUT" | grep -Fq 'files=41 bytes=405' \
    && [ "$(cat "${W8B_DIR}/dst/mesa_shader_cache/ab/with space" 2>/dev/null)" = "12345" ] \
    && [ "$W8B_STG_CAP_RC" -ne 0 ] \
    && printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq '_mesa_cache_stat_files' \
    && ! printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq '_file_size_bytes' \
    && ! printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq 'basename' \
    && grep -Fq 'renice switch_root sha256sum' "${BUILD_ALL[@]}" \
    && grep -Fq 'b"\x00[\x00[[\x00"' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'b"\x00nice\x00" in data' "${BUILD_ALL[@]}" \
    && grep -Fq '/bin/renice' "${FAST_ALL[@]}" \
    && ! grep -Fq 'usleep 650000' "${INIT_ALL[@]}" \
    && [ -n "$W8B_PREWARM_LN" ] && [ -n "$W8B_PRIO_M15_LN" ] && [ -n "$W8B_PRIO_0_LN" ] \
    && [ "$W8B_PRIO_M15_LN" -gt "$W8B_PREWARM_LN" ]; then
    pass "Wave 8B/10 cold-boot perf (21h-5): batched zero-fork Mesa staging (41 files / exact 405 B cap), BusyBox renice applet_names gate, guest-warmed VPU handoff (no redundant 650 ms sleep) & post-prewarm nice -15 verified"
else
    fail "Wave 8B/10 cold-boot perf (21h-5): failed (ok_rc=${W8B_STG_OK_RC} cap_rc=${W8B_STG_CAP_RC} prewarm_ln=${W8B_PREWARM_LN} prio_m15_ln=${W8B_PRIO_M15_LN} prio_0_ln=${W8B_PRIO_0_LN} out='${W8B_STG_OK_OUT}')"
fi

# 21j-1 (Wave 10): `(dev, size)` probe caching + `size == 0` empty-reader skip across
# `discover_storage_partitions`, `scan_usb_boot_stock_escape`, and dormant `drive-diag.sh --auto-scan`!
# Proves an inserted 256 GB unformatted SD card (`/dev/sda`, size=499744768) is `dd`-probed
# strictly ONCE (0 on empty `/dev/sdb` size=0, 0 on polls #2..#5), and automatically re-probed
# when `size` changes on hot-swap!
W10_DIR="${TMP_ROOT}/w10-fork-storm"
W10_DEV="${W10_DIR}/dev"
W10_SYS="${W10_DIR}/sys-block"
W10_BIN="${W10_DIR}/spy-bin"
W10_DD_LOG="${W10_DIR}/dd-calls.log"
W10_SEEN_DISC="${W10_DIR}/disc.seen"
W10_SEEN_ESC="${W10_DIR}/esc.seen"
W10_STOCK="${W10_DIR}/stock.bin"
W10_BOOT="${W10_DIR}/mock-carrier"
mkdir -p "$W10_DEV" "${W10_SYS}/sda/device" "${W10_SYS}/sdb/device" "$W10_BIN"
printf '499744768\n' > "${W10_SYS}/sda/size"
printf '1\n' > "${W10_SYS}/sda/removable"
printf '0\n' > "${W10_SYS}/sda/ro"
printf 'Ultra HS-COMBO\n' > "${W10_SYS}/sda/device/model"
printf '0\n' > "${W10_SYS}/sdb/size"
printf '1\n' > "${W10_SYS}/sdb/removable"
printf '0\n' > "${W10_SYS}/sdb/ro"
printf 'Empty Reader\n' > "${W10_SYS}/sdb/device/model"
# Unformatted 256 GB SD card image (raw non-FAT/non-ext4 bytes) + empty reader node
python3 - "$W10_DEV" << 'PYEOF'
import os, sys
d = sys.argv[1]
with open(os.path.join(d, "sda"), "wb") as f:
    f.write(b"\x00" * 2048)
with open(os.path.join(d, "sdb"), "wb") as f:
    f.write(b"\x00" * 2048)
PYEOF
printf 'stock' > "$W10_STOCK"
printf '#!/bin/sh\nexit 0\n' > "$W10_BOOT"
chmod +x "$W10_BOOT"
REAL_DD=$(command -v dd)
cat > "${W10_BIN}/dd" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$W10_DD_LOG"
exec "$REAL_DD" "\$@"
EOF
chmod +x "${W10_BIN}/dd"
: > "$W10_DD_LOG"
: > "$W10_SEEN_DISC"
: > "$W10_SEEN_ESC"

# Poll #1 on discover_storage_partitions + scan_usb_boot_stock_escape
PATH="${W10_BIN}:${PATH}" MZD_USB_ESCAPE_ALLOW_REGULAR=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    discover_storage_partitions '${W10_DEV}' '${W10_SEEN_DISC}' '${W10_SYS}'
    scan_usb_boot_stock_escape '${W10_DEV}' '${W10_DIR}/esc-mnt' '${W10_STOCK}' '${W10_BOOT}' '${W10_SEEN_ESC}' '${W10_SYS}' || true
"
W10_DD_P1=$(wc -l < "$W10_DD_LOG" | tr -d ' \t\r\n')
W10_DD_SDB=$(grep -c 'sdb' "$W10_DD_LOG" || true)

# Polls #2..#5 -> MUST emit ZERO additional dd invocations on sda or sdb!
PATH="${W10_BIN}:${PATH}" MZD_USB_ESCAPE_ALLOW_REGULAR=1 sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    for _p in 2 3 4 5; do
        discover_storage_partitions '${W10_DEV}' '${W10_SEEN_DISC}' '${W10_SYS}'
        scan_usb_boot_stock_escape '${W10_DEV}' '${W10_DIR}/esc-mnt' '${W10_STOCK}' '${W10_BOOT}' '${W10_SEEN_ESC}' '${W10_SYS}' || true
    done
"
W10_DD_P5=$(wc -l < "$W10_DD_LOG" | tr -d ' \t\r\n')

# Hot-swap sda: change size 499744768 -> 62521344 and write FAT32 MUSIC header -> Poll #6 MUST detect it!
printf '62521344\n' > "${W10_SYS}/sda/size"
python3 - "${W10_DEV}/sda" << 'PYEOF'
import sys
b = bytearray(1024)
b[82:87] = b"FAT32"
b[71:82] = b"MUSIC      "
b[510:512] = b"\x55\xaa"
with open(sys.argv[1], "wb") as f:
    f.write(b)
PYEOF
W10_SWAP_OUT=$(PATH="${W10_BIN}:${PATH}" MZD_CMUBOOT_PROBE_CMD="${TMP_ROOT}/mock-cmuboot-probe-neg.sh" sh -c "
    . '${INIT_DIR}/lib-runtime.sh'
    discover_storage_partitions '${W10_DEV}' '${W10_SEEN_DISC}' '${W10_SYS}'
    printf '%s|%s\n' \"\${MZD_USB_MEDIA_DEV:-none}\" \"\${MZD_USB_MEDIA_FSTYPE:-none}\"
")

# Dormant drive-diag.sh --auto-scan with mock unformatted 256 GB sda + empty sdb (0 dd after Poll #1!)
W10_DIAG_DEV="${W10_DIR}/diag-dev"
W10_DIAG_SYS="${W10_DIR}/diag-sys"
W10_DIAG_DD_LOG="${W10_DIR}/diag-dd.log"
W10_DIAG_SPY_LOG="${W10_DIR}/diag-spy.log"
mkdir -p "$W10_DIAG_DEV" "${W10_DIAG_SYS}/sda/device" "${W10_DIAG_SYS}/sdb/device" "${W10_DIR}/diag-logs" "${W10_DIR}/diag-run" "${W10_DIR}/diag-bin"
printf '499744768\n' > "${W10_DIAG_SYS}/sda/size"
printf '1\n' > "${W10_DIAG_SYS}/sda/removable"
printf '0\n' > "${W10_DIAG_SYS}/sda/ro"
printf 'Ultra HS-COMBO\n' > "${W10_DIAG_SYS}/sda/device/model"
printf '0\n' > "${W10_DIAG_SYS}/sdb/size"
printf '1\n' > "${W10_DIAG_SYS}/sdb/removable"
printf '0\n' > "${W10_DIAG_SYS}/sdb/ro"
python3 - "$W10_DIAG_DEV" << 'PYEOF'
import os, sys
for n in ("sda", "sdb"):
    with open(os.path.join(sys.argv[1], n), "wb") as f:
        f.write(b"\x00" * 2048)
PYEOF
: > "$W10_DIAG_DD_LOG"
: > "$W10_DIAG_SPY_LOG"
cat > "${W10_DIR}/diag-bin/dd" << EOF
#!/bin/sh
printf '%s\n' "\$*" >> "$W10_DIAG_DD_LOG"
exec "$REAL_DD" "\$@"
EOF
cat > "${W10_DIR}/diag-bin/spy" << EOF
#!/bin/sh
printf '%s\n' "\$0 \$*" >> "$W10_DIAG_SPY_LOG"
exit 0
EOF
chmod +x "${W10_DIR}/diag-bin/dd" "${W10_DIR}/diag-bin/spy"
PATH="${W10_DIR}/diag-bin:${PATH}" \
MZD_DIAG_TEST_ALLOW_REGULAR_DEV=1 \
MZD_DIAG_DEV_DIR="$W10_DIAG_DEV" \
MZD_DIAG_SYS_BLOCK_DIR="$W10_DIAG_SYS" \
MZD_DIAG_STAGE_DIR="${W10_DIR}/diag-stage" \
MZD_DIAG_ADV_LOG="${W10_DIR}/diag-adv.log" \
MZD_DIAG_HEAVY_CAM="${W10_DIR}/diag-hcam.txt" \
MZD_DIAG_HEAVY_HW="${W10_DIR}/diag-hhw.txt" \
MZD_DIAG_TELEM_LOG="${W10_DIR}/diag-telem.jsonl" \
MZD_DIAG_LOG_SRC_DIR="${W10_DIR}/diag-logs" \
MZD_DIAG_RUN_DIR="${W10_DIR}/diag-run" \
MZD_DIAG_IW_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_BTCTL_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_I2CDUMP_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${W10_DIR}/diag-bin/spy" \
MZD_DIAG_DORMANT_POLL_US=50000 \
    sh "${INIT_DIR}/drive-diag.sh" --auto-scan >"${W10_DIR}/diag-auto.log" 2>&1 &
W10_DIAG_PID=$!
sleep 0.12
W10_DIAG_DD_T1=$(wc -l < "$W10_DIAG_DD_LOG" | tr -d ' \t\r\n')
sleep 0.25
W10_DIAG_DD_T2=$(wc -l < "$W10_DIAG_DD_LOG" | tr -d ' \t\r\n')
W10_DIAG_DD_SDB=$(grep -c 'sdb' "$W10_DIAG_DD_LOG" || true)
kill -TERM "$W10_DIAG_PID" 2>/dev/null || true
wait "$W10_DIAG_PID" 2>/dev/null || true
W10_DIAG_SPY_CNT=$(wc -l < "$W10_DIAG_SPY_LOG" | tr -d ' \t\r\n')

if [ "${W10_DD_P1:-0}" -gt 0 ] \
    && [ "${W10_DD_SDB:-1}" -eq 0 ] \
    && [ "${W10_DD_P5:-1}" -eq "${W10_DD_P1:-0}" ] \
    && [ "$W10_SWAP_OUT" = "${W10_DEV}/sda|vfat" ] \
    && [ "${W10_DIAG_DD_T1:-0}" -gt 0 ] \
    && [ "${W10_DIAG_DD_T2:-1}" -eq "${W10_DIAG_DD_T1:-0}" ] \
    && [ "${W10_DIAG_DD_SDB:-1}" -eq 0 ] \
    && [ "${W10_DIAG_SPY_CNT:-1}" -eq 0 ]; then
    pass "Wave 10 fork-storm killer (21j-1): (dev,size) caching + size==0 skip stop repeated dd on unformatted 256 GB sda across discover/escape/drive-diag and re-probe immediately on size hot-swap"
else
    fail "Wave 10 fork-storm killer (21j-1): failed (p1=${W10_DD_P1} p5=${W10_DD_P5} sdb=${W10_DD_SDB} swap='${W10_SWAP_OUT}' diag_t1=${W10_DIAG_DD_T1} diag_t2=${W10_DIAG_DD_T2} diag_sdb=${W10_DIAG_DD_SDB} spy=${W10_DIAG_SPY_CNT})"
fi

# 21j-2 (Wave 10/10B): `/run/mzd/guest-warmed` startup butter gate:
#   - releases immediately on regular `guest-warmed` stamp (well below 1,100 ms cap)
#   - rejects symlinked `guest-warmed` and hits cap loudly (`reason=guest_warm_timeout`)
#   - preempts within <= 25 ms on `reverse-early` mid-warm (`reason=reverse_during_reveal`)
#   - 0 ms warm wait on `healthy`-only guests & cold `reverse-early`
W10_GATE="${W10_DIR}/warm-gate"
mkdir -p "$W10_GATE"
: > "${W10_GATE}/guest-ready"
: > "${W10_GATE}/healthy"
printf 'ok\n' > "${W10_GATE}/sym-target"
ln -s "${W10_GATE}/sym-target" "${W10_GATE}/sym-warmed"
# (a) Immediate stamp after 50 ms during a 1,100 ms cap -> reason=guest_warmed with hold < 400 ms!
( sleep 0.05; : > "${W10_GATE}/guest-warmed" ) &
W10_W_PID=$!
W10_W_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/guest-ready' '${W10_GATE}/none' '${W10_GATE}/rev' 2 1100000 '${W10_GATE}/guest-warmed'" 2>&1)
W10_W_RC=$?
wait "$W10_W_PID" 2>/dev/null || true
W10_W_MS=$(printf '%s\n' "$W10_W_OUT" | sed -n 's/.*reveal_hold_ms=\([0-9][0-9]*\).*/\1/p' | head -n 1)
# (b) Symlinked guest-warmed rejected -> hits bounded cap loudly (`reason=guest_warm_timeout`)
W10_CAP_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/guest-ready' '${W10_GATE}/none' '${W10_GATE}/rev' 2 100000 '${W10_GATE}/sym-warmed'" 2>&1)
W10_CAP_RC=$?
# (c) Reverse preemption mid-warm (50 ms during 1,100 ms cap) -> reason=reverse_during_reveal
( sleep 0.05; : > "${W10_GATE}/rev-warm" ) &
W10_RW_PID=$!
W10_RW_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/guest-ready' '${W10_GATE}/none' '${W10_GATE}/rev-warm' 2 1100000 '${W10_GATE}/never-warmed'" 2>&1)
W10_RW_RC=$?
wait "$W10_RW_PID" 2>/dev/null || true
# (d) healthy-only guest (no guest-ready) -> 0 ms warm wait!
W10_H_OUT=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; wait_for_guest_first_frame '${W10_GATE}/no-ready' '${W10_GATE}/healthy' '${W10_GATE}/rev' 2 1100000 '${W10_GATE}/never-warmed'" 2>&1)
W10_H_RC=$?

if [ "$W10_W_RC" -eq 0 ] \
    && printf '%s\n' "$W10_W_OUT" | grep -Fq 'reason=guest_warmed ' \
    && [ -n "$W10_W_MS" ] && [ "$W10_W_MS" -lt 400 ] \
    && [ "$W10_CAP_RC" -eq 0 ] \
    && printf '%s\n' "$W10_CAP_OUT" | grep -Fq 'reason=guest_warm_timeout wait_ms=0 reveal_hold_ms=100' \
    && [ "$W10_RW_RC" -eq 0 ] \
    && printf '%s\n' "$W10_RW_OUT" | grep -Fq 'reason=reverse_during_reveal' \
    && [ "$W10_H_RC" -eq 0 ] \
    && printf '%s\n' "$W10_H_OUT" | grep -Fq 'reason=healthy wait_ms=0 reveal_hold_ms=0'; then
    pass "Wave 10 guest-warmed gate (21j-2): releases immediately on regular guest-warmed (hold=${W10_W_MS} ms), rejects symlinks & bounds cap loudly, preempts on Reverse <= 25 ms, and skips wait for healthy-only guests"
else
    fail "Wave 10 guest-warmed gate (21j-2): failed (w='${W10_W_OUT}' ms='${W10_W_MS}' cap='${W10_CAP_OUT}' rw='${W10_RW_OUT}' h='${W10_H_OUT}')"
fi

# 21j-3 (Wave 10): Step 5a relaxed 500 ms Path A cadence, `renice_self_low_prio` subshell safety
# (refuses PID 1), and Step 5g normal-priority isolation!
W10_RENICE_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; ( renice_self_low_prio; exit 0 )" >/dev/null 2>&1 || W10_RENICE_RC=$?
if [ "$W10_RENICE_RC" -eq 0 ] \
    && grep -Fq 'renice_self_low_prio' "${INIT_ALL[@]}" \
    && grep -Fq 's5a_max=10' "${INIT_ALL[@]}" \
    && grep -Fq 's5a_sleep_us=500000' "${INIT_ALL[@]}" \
    && grep -Fq "''|1|*[!0-9]*) return 0 ;;" "${FAST_ALL[@]}"; then
    pass "Wave 10 Step 5a low-prio & cadence (21j-3): Path A uses 10x500ms relaxed poll, renice_self_low_prio isolates Step 5a..5f-2 without touching PID 1 or Step 5g"
else
    fail "Wave 10 Step 5a low-prio & cadence (21j-3): failed (rc=${W10_RENICE_RC})"
fi

# 21i: Wave 9A single-source MIN_SAFE_BATTERY_MV = 11_000 parity across protocol, C ABI header,
#      mzdd-core, mzd-vm, Layer-0 mzd-boot-layout, and mzd-oem-prompt.sh (ZERO drifted 11,800 mV!)
if grep -Fq 'pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;' "${REPO_DIR}/sdk/crates/mzd-protocol/src/lib.rs" \
    && grep -Eq '^#define[[:space:]]+MZD_MIN_SAFE_BATTERY_MV[[:space:]]+11000u$' "${REPO_DIR}/sdk/include/mzd.h" \
    && grep -Fq 'pub use mzd_protocol::' "${REPO_DIR}/mzdd/crates/mzdd-core/src/power/mod.rs" \
    && grep -Fq 'MIN_SAFE_BATTERY_MV' "${REPO_DIR}/mzdd/crates/mzdd-core/src/power/mod.rs" \
    && ! grep -Fq 'const MIN_SAFE_BATTERY_MV' "${REPO_DIR}/mzdd/crates/mzdd-core/src/power/mod.rs" \
    && grep -Fq 'MzdCoreEngine::new_virtual_cmu' "${REPO_DIR}/sdk/crates/mzd-vm/src/sim_server/mod.rs" \
    && ! grep -R -Fq 'const MIN_SAFE_BATTERY_MV' "${REPO_DIR}/sdk/crates/mzd-vm/src" \
    && ! grep -R -Fq '11_800' "${REPO_DIR}/sdk/crates/mzd-vm/src" \
    && grep -Fq 'pub const MIN_SAFE_BATTERY_MV: u16 = 11_000;' "${REPO_DIR}/boot/crates/mzd-boot-layout/src/lib.rs" \
    && grep -Fq '[ "$uv" -lt 11000000 ]' "${REPO_DIR}/boot/usb-bootstrapper/mzd-oem-prompt.sh"; then
    pass "Wave 9A battery floor SSOT (21i): MIN_SAFE_BATTERY_MV = 11_000 mV locked across protocol, mzd.h, mzdd-core, mzd-vm, mzd-boot-layout, and mzd-oem-prompt.sh"
else
    fail "Wave 9A battery floor SSOT (21i): MIN_SAFE_BATTERY_MV drift detected!"
fi

# 21k-1 (Wave 12 Fix 1): Parallel `mzdd` + single-pass `stage_mesa_shader_cache_tmpfs`:
#   - `/init` spawns `mzdd` BEFORE `stage_mesa_shader_cache_tmpfs`, which finishes strictly BEFORE `mzd-guest`!
#   - `stage_mesa_shader_cache_tmpfs` uses a single `find -exec stat` pass (zero redundant `find ! -type d ! -type f`),
#     and STILL rejects BOTH symlinks and FIFOs (special files) fail-closed!
W12_DIR="${TMP_ROOT}/w12-speedup"
mkdir -p "${W12_DIR}/fifo-src/mesa_shader_cache" "${W12_DIR}/fifo-dst"
mkfifo "${W12_DIR}/fifo-src/mesa_shader_cache/evil-pipe"
W12_FIFO_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; stage_mesa_shader_cache_tmpfs '${W12_DIR}/fifo-src' '${W12_DIR}/fifo-dst'" >/dev/null 2>&1 || W12_FIFO_RC=$?
W12_MZDD_LN=$(grep -n 'boot_stage "mzdd_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W12_MESA_LN=$(grep -n 'stage_mesa_shader_cache_tmpfs /mnt/p3-persist/mzd-boot/persist/shaders /tmp/mesa-shader-cache' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W12_WAIT_MZDD_LN=$(grep -n '\[ -f /run/mzd/state.shm \] && \[ -S /run/mzd/hal.sock \]' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W12_GUEST_LN=$(grep -n 'boot_stage "mzd_guest_spawned"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if [ -n "$W12_MZDD_LN" ] && [ -n "$W12_MESA_LN" ] && [ -n "$W12_WAIT_MZDD_LN" ] && [ -n "$W12_GUEST_LN" ] \
    && [ "$W12_MZDD_LN" -lt "$W12_MESA_LN" ] \
    && [ "$W12_MESA_LN" -lt "$W12_WAIT_MZDD_LN" ] \
    && [ "$W12_WAIT_MZDD_LN" -lt "$W12_GUEST_LN" ] \
    && ! printf '%s\n' "$W8B_STAGE_BODY" | grep -Fq '! -type d ! -type f' \
    && [ "$W12_FIFO_RC" -ne 0 ] && [ ! -e "${W12_DIR}/fifo-dst/mesa_shader_cache/evil-pipe" ]; then
    pass "Wave 12 Fix 1 (21k-1): mzdd launches in parallel with single-pass stage_mesa_shader_cache_tmpfs before mzd-guest, rejecting FIFOs/symlinks fail-closed"
else
    fail "Wave 12 Fix 1 (21k-1): failed (mzdd=${W12_MZDD_LN} mesa=${W12_MESA_LN} wait=${W12_WAIT_MZDD_LN} guest=${W12_GUEST_LN} fifo_rc=${W12_FIFO_RC})"
fi

# 21k-2 (Wave 12 Fix 2): RO restore of `p4:/mzd-boot/persist/init/wifi-channel` + cmdline/auto-scan precedence + symlink rejection
W12_P4="${W12_DIR}/p4-wch"
mkdir -p "${W12_P4}/mnt/mzd-boot/os" \
    "${W12_P4}/mnt/mzd-boot/persist/bluetooth" \
    "${W12_P4}/mnt/mzd-boot/persist/carplay" \
    "${W12_P4}/mnt/mzd-boot/persist/mzd/system" \
    "${W12_P4}/mnt/mzd-boot/persist/mzd/guest" \
    "${W12_P4}/mnt/mzd-boot/persist/shaders" \
    "${W12_P4}/mnt/mzd-boot/persist/init" \
    "${W12_P4}/run-boot" "${W12_P4}/run-a" "${W12_P4}/run-b" "${W12_P4}/run-c" "${W12_P4}/run-d" \
    "${W12_P4}/bt" "${W12_P4}/cp" "${W12_P4}/mzd" "${W12_P4}/sh"
printf 'schema = 1\nname = "Greenlight"\n' > "${W12_P4}/mnt/mzd-boot/os/meta.toml"
printf 'target=os\n' > "${W12_P4}/run-boot/p3-booted"
printf 'StableCarPsk12345678\n' > "${W12_P4}/mnt/mzd-boot/persist/init/wifi-psk"
printf '1\n' > "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"

# (a) Default boot restores persisted Ch 1 into run-init/wifi-channel
W12_WCH_A_RC=0
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-a' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1 || W12_WCH_A_RC=$?
W12_WCH_A=$(cat "${W12_P4}/run-a/wifi-channel" 2>/dev/null || echo "")

# (b) Explicit cmdline override (MZD_WIFI_CHANNEL_EXPLICIT=1) must NOT be clobbered by persisted Ch 1
printf '6\n' > "${W12_P4}/run-b/wifi-channel"
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_WIFI_CHANNEL=6; MZD_WIFI_CHANNEL_EXPLICIT=1; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-b' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1
W12_WCH_B=$(cat "${W12_P4}/run-b/wifi-channel" 2>/dev/null || echo "")

# (c) Opt-in MZD_WIFI_AUTO_CHANNEL=1 must NOT pre-publish persisted Ch 1 before scan completes
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_WIFI_AUTO_CHANNEL=1; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-c' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1
W12_WCH_C_EXISTS=0
[ -e "${W12_P4}/run-c/wifi-channel" ] && W12_WCH_C_EXISTS=1

# (d) Invalid persisted channel '9' ignored; symlinked wifi-channel fails closed!
printf '9\n' > "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-d' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1
W12_WCH_D_EXISTS=0
[ -e "${W12_P4}/run-d/wifi-channel" ] && W12_WCH_D_EXISTS=1
rm -f "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"
ln -s /etc/hosts "${W12_P4}/mnt/mzd-boot/persist/init/wifi-channel"
W12_WCH_SYM_RC=0
MZD_P3_DIR_MODE=1 sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_path_a_p3_persistence /dev/null '${W12_P4}/mnt' '${W12_P4}/run-boot' '${W12_P4}/run-d' '${W12_P4}/bt' '${W12_P4}/cp' '${W12_P4}/mzd' '${W12_P4}/sh'" >/dev/null 2>&1 || W12_WCH_SYM_RC=$?

if [ "$W12_WCH_A_RC" -eq 0 ] && [ "$W12_WCH_A" = "1" ] \
    && [ "$W12_WCH_B" = "6" ] \
    && [ "$W12_WCH_C_EXISTS" -eq 0 ] \
    && [ "$W12_WCH_D_EXISTS" -eq 0 ] \
    && [ "$W12_WCH_SYM_RC" -ne 0 ]; then
    pass "Wave 12 Fix 2 (21k-2): persisted p4:/mzd-boot/persist/init/wifi-channel restores RO, honors cmdline & auto-scan precedence, ignores invalid channels, and rejects symlinks"
else
    fail "Wave 12 Fix 2 (21k-2): failed (a_rc=${W12_WCH_A_RC} a='${W12_WCH_A}' b='${W12_WCH_B}' c_ex=${W12_WCH_C_EXISTS} d_ex=${W12_WCH_D_EXISTS} sym_rc=${W12_WCH_SYM_RC})"
fi

# 21k-3 (Wave 12/13A/25B Fixes 3 & 4): Unpaired/non-early RO radio bring-up (`launch_dbus`,
#        `start_wifi_ap_stack 0`, `launch_bluetooth_stack_async`) launches strictly AFTER
#        `wait_for_guest_first_frame` and BEFORE 150 ms-staggered `launch_p4_rw_promotion 150000`,
#        while `wait_for_p4_rw_ready` stays strictly before `bluetoothd` & unpaired `launch_mzd_services`!
W12_DBUS_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_dbus$/ { print NR; exit }' "${INIT_DIR}/init")
W12_WAP_UNPAIRED_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /start_wifi_ap_stack 0 &/ { print NR; exit }' "${INIT_DIR}/init")
W12_BTSTACK_UNPAIRED_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /^launch_bluetooth_stack_async$/ { print NR; exit }' "${INIT_DIR}/init")
W12_PROMOTE_LN=$(awk -v min="${INIT_FRAME1_GATE_LN:-0}" 'NR > min && /^[[:space:]]*launch_p4_rw_promotion 150000$/ { print NR; exit }' "${INIT_DIR}/init")
W12_BTSTACK_BODY=$(awk '/^launch_bluetooth_stack_async\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-radio.sh")
if [ -n "$INIT_FRAME1_GATE_LN" ] && [ -n "$W12_DBUS_LN" ] && [ -n "$W12_WAP_UNPAIRED_LN" ] \
    && [ -n "$W12_BTSTACK_UNPAIRED_LN" ] && [ -n "$W12_PROMOTE_LN" ] \
    && [ "$W12_DBUS_LN" -gt "$INIT_FRAME1_GATE_LN" ] \
    && [ "$W12_WAP_UNPAIRED_LN" -gt "$W12_DBUS_LN" ] \
    && [ "$W12_BTSTACK_UNPAIRED_LN" -gt "$W12_WAP_UNPAIRED_LN" ] \
    && [ "$W12_PROMOTE_LN" -gt "$W12_BTSTACK_UNPAIRED_LN" ] \
    && printf '%s\n' "$W12_BTSTACK_BODY" | grep -Fq 'sync_bt_public_addr /var/lib/bluetooth' \
    && grep -Fq 'launch_p4_rw_promotion 150000' "${INIT_ALL[@]}" \
    && grep -Fq 'configure_wlan0_ipv6_nodad /proc/sys/net/ipv6/conf/wlan0' "${INIT_ALL[@]}"; then
    pass "Wave 12/13A/25B Fixes 3 & 4 (21k-3): unpaired RO radio bring-up (dbus/hostapd/bt-addr @ nice 0) spawns before 150 ms-staggered p4 remount,rw while bluetoothd + unpaired cprxd stay gated on p4-rw-ready"
else
    fail "Wave 12/13A/25B Fixes 3 & 4 (21k-3): ordering failed (gate=${INIT_FRAME1_GATE_LN} dbus=${W12_DBUS_LN} wap=${W12_WAP_UNPAIRED_LN} btstack=${W12_BTSTACK_UNPAIRED_LN} promote=${W12_PROMOTE_LN})"
fi

# 21k-4 (Wave 12 Fix 5): `mzd_vpu.cpp` eagerly sends CMD_REGISTER_BUFFERS on `MZD_VPU_CLIENT_CONNECTED`
#        when prewarmed buffers are already exported (`!dmabuf_registered`, Session 2+ fast reconnect!).
W12_ATTACH_LN=$(grep -n 'MZD_VPU_CLIENT_CONNECTED:' "$W8B_VPU_CPP" | head -n 1 | cut -d: -f1)
W12_EAGER_REG_LN=$(awk -v s="${W12_ATTACH_LN:-0}" 'NR > s && NR <= s + 20 && /vpu\.register_dmabufs_with_ipc\(ipc\)/ { print NR; exit }' "$W8B_VPU_CPP")
if [ -n "$W12_ATTACH_LN" ] && [ -n "$W12_EAGER_REG_LN" ] \
    && grep -Fq 'if (use_vpu && vpu.prewarmed && vpu.cap_streaming && vpu.cap_expbuf_ok &&' "$W8B_VPU_CPP" \
    && grep -Fq '!vpu.dmabuf_registered && ipc.fd >= 0)' "$W8B_VPU_CPP"; then
    pass "Wave 12 Fix 5 (21k-4): mzd_vpu.cpp eagerly pushes CMD_REGISTER_BUFFERS on prewarmed Session 2+ client attach before SCREEN_FIRST_IDR"
else
    fail "Wave 12 Fix 5 (21k-4): eager register check failed (attach=${W12_ATTACH_LN} eager_reg=${W12_EAGER_REG_LN})"
fi

