#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Dual-mode /run/mzd init, DRM discovery, WDI, base bundle, mzdd logs & opt-out.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 20. mzd-kit Wave B Dual-Mode Init, /run/mzd/* Socket Wiring & Base Bundle
# ---------------------------------------------------------------------------
echo "[20/20] mzd-kit dual-mode /run/mzd init, DRM discovery, WDI/settle handoff & reproducible base bundle"

# 20a: Static wiring in /init for /run/mzd 0750, /etc/mzd/services.d, /var/lib/mzd/guest 0700, mzdd T=0 launch & CarPlay-free base
if grep -Fq 'chmod 750 /run/mzd' "${INIT_ALL[@]}" \
    && ! grep -Fq 'chmod 770 /run/mzd' "${INIT_ALL[@]}" \
    && grep -Fq '/var/lib/mzd/guest' "${INIT_ALL[@]}" \
    && grep -Fq 'boot_stage "mzdd_spawned"' "${INIT_ALL[@]}" \
    && grep -Fq '[ -f /run/mzd/state.shm ] && [ -S /run/mzd/hal.sock ] && [ -S /run/mzd/input.sock ]' "${INIT_ALL[@]}" \
    && grep -Fq -- '-p mzdctl --bin mzdctl' "${BUILD_ALL[@]}" \
    && ! grep -Fq 'cp -f "$OVL/usr/bin/greenlight-carplay-rx"' "${BUILD_ALL[@]}" \
    && grep -Fq '/etc/mzd/services.d/*.sh' "${INIT_ALL[@]}" \
    && grep -Fq -- '--video-sock /run/mzd/video.sock --stream-sock /run/mzd/vpu-stream.sock' "${INIT_ALL[@]}" \
    && grep -Fq 'MZD_CAM_MODE_FILE="$cam_mode_out"' "${INIT_ALL[@]}" \
    && grep -Fq -- '--camera-sock /run/mzd/camera.sock /dev/video6' "${INIT_ALL[@]}" \
    && python3 - "${REPO_DIR}/bsp/mazda-gen1/mtd-allowlist.json" << 'MTD_CHECK_PYEOF'
import json, sys
doc = json.load(open(sys.argv[1], "r", encoding="utf-8"))
assert doc["schema_version"] == 1
b = doc["allowlisted_bootloaders"][0]
assert b["mtd0_sha256"] == "0357368a245908440cdb509d4500bfaac4d3557a7df401ed35b0fbbe4a44304e"
assert b["mtd2_sha256"] == "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc"
assert b["mtd3_sha256"] == "ff0bf2f3f58d23afbd4607bbd40f805a0894d47f764aea6cabddde45ffaf31fc"
assert any(t["trim_id"] == "mazda3-bm-bn-na" and t["verified"] is True for t in doc["trims"])
assert any(t["trim_id"] == "mx5-nd" and t["verified"] is False for t in doc["trims"])
MTD_CHECK_PYEOF
then
    pass "Wave B + Fork A/B: /init locks /run/mzd (0750), runs /etc/mzd/services.d/*.sh, CarPlay-free base, L1 camera/video sockets & mtd-allowlist.json verified"
else
    fail "Wave B + Fork A/B: /init missing /run/mzd 0750, /etc/mzd/services.d/*.sh, CarPlay-free base, L1 sockets, or valid mtd-allowlist.json"
fi

# 20b: Unconditional mzdd + mzd-guest boot & full legacy monolith purge guards
if ! grep -rqE '(/run/greenlight|run/greenlight(/|[^A-Za-z0-9_-]|$)|/etc/greenlight(/|[^A-Za-z0-9_-]|$)|etc/greenlight/)' "${REPO_DIR}/bsp/" \
    && ! grep -rqE 'mzd_runtime_mode|greenlight-vpu|greenlight-h264-shm|greenlight-v4l2-cam|greenlight-carplay-rx|GREENLIGHT_DRIVE_DIAG|greenlight-drive-logs|GREENLIGHT_BENCH_GPS' "${REPO_DIR}/bsp/" \
    && ! grep -qE 'StdinFrameReader|STDIN_FILENO|run_stream_relay|standalone_mode' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq 'struct StreamFrameReader' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq '/run/mzd-init/' "${INIT_ALL[@]}" \
    && grep -Fq '/run/mzd-init/camera-pipeline-mode' "${INIT_ALL[@]}" \
    && grep -Fq '/run/mzd-init/camera-pipeline-mode' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq '"/run/mzd-init/live-usb-dev"' "${REPO_DIR}/bsp/daemons/mzd-persist/src/live_usb.rs" \
    && grep -Fq '"/run/mzd-init/usb-fat32.lock"' "${REPO_DIR}/bsp/daemons/mzd-persist/src/live_usb.rs"; then
    pass "Purge: zero /run/greenlight, /etc/greenlight, mzd_runtime_mode, greenlight-* daemon aliases, or stdin relay in bsp/; unified /run/mzd-init/ verified"
else
    fail "Purge: detected legacy /run/greenlight, /etc/greenlight, mzd_runtime_mode, greenlight-* alias, or stdin relay leftover in bsp/"
fi

# 20c: discover_imx_drm_node skips etnaviv/renderD* and selects exact fsl,imx-drm card node dynamically
MOCK_DRM_SYS="${TMP_ROOT}/mock-sys-drm"
mkdir -p "${MOCK_DRM_SYS}/card0/device" "${MOCK_DRM_SYS}/card1/device" "${MOCK_DRM_SYS}/renderD128/device" "${MOCK_DRM_SYS}/card1-LVDS-1/device"
printf 'DRIVER=etnaviv\nOF_COMPATIBLE_0=fsl,imx-gpu-subsystem\n' > "${MOCK_DRM_SYS}/card0/device/uevent"
printf 'DRIVER=imx-drm\nOF_COMPATIBLE_0=fsl,imx-drm\n' > "${MOCK_DRM_SYS}/card1/device/uevent"
printf 'DRIVER=etnaviv\n' > "${MOCK_DRM_SYS}/renderD128/device/uevent"
printf 'DRIVER=imx-drm\n' > "${MOCK_DRM_SYS}/card1-LVDS-1/device/uevent"
DISCOVERED_DRM=$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; discover_imx_drm_node '${MOCK_DRM_SYS}' '/dev/dri'")
assert_eq "$DISCOVERED_DRM" "/dev/dri/card1" "Wave B: discover_imx_drm_node dynamically selects imx-drm card1 over etnaviv card0"

# 20d: run_early_wdi_kicker yields immediately when /run/mzd/healthy sentinel appears
WDI_MOCK_GPIO="${TMP_ROOT}/wdi-mzd-gpio"
WDI_MZD_HEALTH="${TMP_ROOT}/wdi-mzd-healthy"
mkdir -p "${WDI_MOCK_GPIO}/gpio84"
printf '0\n' > "${WDI_MOCK_GPIO}/gpio84/value"
printf 'status=healthy\n' > "${WDI_MZD_HEALTH}"
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_early_wdi_kicker '${WDI_MOCK_GPIO}' '${WDI_MZD_HEALTH}' 10000 5 100"; then
    pass "Wave B: run_early_wdi_kicker yields immediately when /run/mzd/healthy is present"
else
    fail "Wave B: run_early_wdi_kicker failed to yield on /run/mzd/healthy"
fi

# 20e: Reproducible build-base-image.sh --pack-base-bundle emits byte-identical mzd-kit-base tarball with manifest.json & SHA256SUMS
BUNDLE_SRC="${TMP_ROOT}/bundle-src"
BUNDLE_OUT_1="${TMP_ROOT}/mzd-kit-base-0.2.0-a.tar.gz"
BUNDLE_OUT_2="${TMP_ROOT}/mzd-kit-base-0.2.0-b.tar.gz"
BUNDLE_UNPACK="${TMP_ROOT}/bundle-unpack"
mkdir -p "$BUNDLE_SRC" "$BUNDLE_UNPACK"
printf 'MOCK_ZIMAGE_737_PAYLOAD' > "${BUNDLE_SRC}/zImage"
printf 'MOCK_DTB_FASTBOOT_PAYLOAD' > "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb"
printf 'MOCK_INITRAMFS_CPIO_ZST' > "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst"
printf 'MOCK_OC_KEXEC_JUMP_KO' > "${BUNDLE_SRC}/oc_kexec_jump-hw11.ko"

if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
    --kit-version 0.2.0 --profile fastboot-emmc-boot1 \
    --zimage "${BUNDLE_SRC}/zImage" \
    --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
    --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
    --kexec-ko "${BUNDLE_SRC}/oc_kexec_jump-hw11.ko" \
    --out-bundle "$BUNDLE_OUT_1" >/dev/null \
    && "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
    --kit-version 0.2.0 --profile fastboot-emmc-boot1 \
    --zimage "${BUNDLE_SRC}/zImage" \
    --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
    --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
    --kexec-ko "${BUNDLE_SRC}/oc_kexec_jump-hw11.ko" \
    --out-bundle "$BUNDLE_OUT_2" >/dev/null; then
    H1=$(sha256_file "$BUNDLE_OUT_1")
    H2=$(sha256_file "$BUNDLE_OUT_2")
    assert_eq "$H1" "$H2" "Wave B: build-base-image.sh --pack-base-bundle produces byte-identical reproducible bundles"
    tar -xzf "$BUNDLE_OUT_1" -C "$BUNDLE_UNPACK"
    if python3 - "${BUNDLE_UNPACK}/mzd-kit-base-0.2.0" << 'BUNDLE_CHECK_PYEOF'
import hashlib, json, os, sys
root = sys.argv[1]
manifest = json.load(open(os.path.join(root, "manifest.json"), "r", encoding="utf-8"))
assert manifest["schema_version"] == 1
assert manifest["kit_version"] == "0.2.0"
assert manifest["profile"] == "fastboot-emmc-boot1"
assert manifest["kexec_initrd_addr"] == "0x1C000000"
assert manifest["runtime_dir"] == "/run/mzd"
assert manifest["guest_persist_root"] == "/var/lib/mzd/guest"
for key in ("zimage", "dtb", "initramfs", "kexec_ko"):
    entry = manifest["components"][key]
    data = open(os.path.join(root, entry["path"]), "rb").read()
    assert len(data) == entry["bytes"]
    assert hashlib.sha256(data).hexdigest() == entry["sha256"]
for line in open(os.path.join(root, "SHA256SUMS"), "r", encoding="utf-8"):
    digest, rel = line.strip().split("  ", 1)
    assert hashlib.sha256(open(os.path.join(root, rel), "rb").read()).hexdigest() == digest
BUNDLE_CHECK_PYEOF
    then
        pass "Wave B: mzd-kit-base bundle manifest.json (0x1C000000, /run/mzd) & SHA256SUMS verified"
    else
        fail "Wave B: mzd-kit-base bundle manifest.json or SHA256SUMS verification failed"
    fi
else
    fail "Wave B: build-base-image.sh --pack-base-bundle failed"
fi

if command -v zstd >/dev/null 2>&1; then
    BUNDLE_ZST="${TMP_ROOT}/mzd-kit-base-0.2.0.tar.zst"
    if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
        --kit-version 0.2.0 --profile sd-only \
        --zimage "${BUNDLE_SRC}/zImage" \
        --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
        --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
        --out-bundle "$BUNDLE_ZST" >/dev/null \
        && zstd -t -q "$BUNDLE_ZST"; then
        pass "Wave B: build-base-image.sh --pack-base-bundle emits valid .tar.zst archive"
    else
        fail "Wave B: build-base-image.sh --pack-base-bundle failed .tar.zst emission"
    fi
fi

# 20f: Fail-closed rejection of symlink input to --pack-base-bundle
ln -sf "${BUNDLE_SRC}/zImage" "${BUNDLE_SRC}/zImage.symlink"
if "${REPO_DIR}/bsp/scripts/build-base-image.sh" --pack-base-bundle \
    --kit-version 0.2.0 --profile sd-only \
    --zimage "${BUNDLE_SRC}/zImage.symlink" \
    --dtb "${BUNDLE_SRC}/imx6q-mazda-cmu-fastboot.dtb" \
    --initramfs "${BUNDLE_SRC}/initramfs-hw11-fastboot.cpio.zst" \
    --out-bundle "${TMP_ROOT}/bad.tar.gz" >/dev/null 2>&1; then
    fail "Wave B: --pack-base-bundle must reject symlink input fail-closed"
else
    pass "Wave B: --pack-base-bundle rejects symlink input fail-closed"
fi

# 20g: USB Persistent Flight Recorder in mzdd mode (`mzd-drive-logs/`, allowlisted L1/sidecar/guest
#      logs, `mzdctl diag` flight recorder, `$MZD_GUEST_LOG_DIR` sweep + symlink/secret/cap refusal)
FR_ROOT="${TMP_ROOT}/mzd-fr"
FR_USB="${FR_ROOT}/usb"
FR_PREFIX="${FR_ROOT}/root"
FR_LOGS="${FR_ROOT}/logs"
FR_GUEST_LOGS="${FR_ROOT}/guest-logs"
FR_RUN="${FR_ROOT}/run"
FR_STAGE="${FR_ROOT}/stage"
FR_SOCK_DIR="/tmp/mzd-fr-sock.$$"
mkdir -p "$FR_USB" "$FR_PREFIX/bin" "$FR_LOGS" "$FR_GUEST_LOGS" "$FR_RUN" "$FR_SOCK_DIR"
printf '#!/bin/sh\nexit 0\n' > "$FR_PREFIX/bin/mzdd"
chmod 755 "$FR_PREFIX/bin/mzdd"
: > "$FR_USB/MZD_DRIVE_DIAG"

# Populate L1, sidecar, guest logs + forbidden secrets
printf 'mzdd-line-1\n' > "$FR_LOGS/mzdd.log"
printf 'mzdd-prev-1\n' > "$FR_LOGS/mzdd.log.prev"
printf 'guest-stdout-1\n' > "$FR_LOGS/mzd-guest.log"
printf 'guest-prev-1\n' > "$FR_LOGS/mzd-guest.log.prev"
printf 'cprxd-line-1\n' > "$FR_LOGS/cprxd.log"
printf 'cprxd-prev-1\n' > "$FR_LOGS/cprxd.log.prev"
printf 'SUPER_SECRET_PSK\n' > "$FR_LOGS/wifi-psk"
printf 'wpa_passphrase=SECRET\n' > "$FR_LOGS/hostapd.conf"
printf 'HOMEKIT_SECRET\n' > "$FR_LOGS/homekit.bin"

# Populate structured guest logs + forbidden symlink/dotfile/non-log/unsafe-name files
printf '{"evt":"boot"}\n' > "$FR_GUEST_LOGS/app.jsonl"
printf 'ui-frame-ok\n' > "$FR_GUEST_LOGS/ui.log"
printf 'metric=60fps\n' > "$FR_GUEST_LOGS/metrics.txt"
ln -sf "$FR_LOGS/wifi-psk" "$FR_GUEST_LOGS/evil-symlink.log"
printf 'hidden\n' > "$FR_GUEST_LOGS/.hidden.log"
printf 'secret-conf\n' > "$FR_GUEST_LOGS/hostapd.conf"
printf 'bad-space\n' > "$FR_GUEST_LOGS/bad name.log"

# Mock mzdctl + real AF_UNIX hal.sock so capture_mzdd_flight_recorder runs end-to-end
FR_MOCK_MZDCTL="${FR_ROOT}/mock-mzdctl.sh"
cat > "$FR_MOCK_MZDCTL" << 'FR_MZDCTL_EOF'
#!/bin/sh
[ "$1" = "diag" ] || exit 2
printf '[1234ms] [reverse] engaged=true source=Gpio\n[1400ms] [coex] bt_coex_state=1\n'
FR_MZDCTL_EOF
chmod 755 "$FR_MOCK_MZDCTL"
python3 -c 'import os, socket, sys; p = sys.argv[1]; s = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM); s.bind(p); s.close()' "$FR_SOCK_DIR/hal.sock"

if MZD_GUEST_LOG_DIR="$FR_GUEST_LOGS" \
    MZD_DIAG_MZDCTL_CMD="$FR_MOCK_MZDCTL" \
    MZD_DIAG_HAL_SOCK="$FR_SOCK_DIR/hal.sock" \
    MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="$FR_STAGE" \
    MZD_DIAG_ADV_LOG="${FR_ROOT}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${FR_ROOT}/cam.txt" \
    MZD_DIAG_HEAVY_HW="${FR_ROOT}/hw.txt" \
    MZD_DIAG_TELEM_LOG="${FR_ROOT}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${FR_RUN}/reverse-active" \
    MZD_DIAG_GPIO43_FILE="${FR_RUN}/gpio43" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_USB" --once >/dev/null 2>&1 \
    && [ -d "$FR_USB/mzd-drive-logs/boot-001/logs/guest" ] \
    && [ -d "$FR_USB/mzd-drive-logs/latest/logs/guest" ] \
    && [ ! -d "$FR_USB/greenlight-drive-logs" ] \
    && grep -Fq 'mzdd-line-1' "$FR_USB/mzd-drive-logs/latest/logs/mzdd.log" \
    && grep -Fq 'mzdd-prev-1' "$FR_USB/mzd-drive-logs/latest/logs/mzdd.log.prev" \
    && grep -Fq 'guest-stdout-1' "$FR_USB/mzd-drive-logs/latest/logs/mzd-guest.log" \
    && grep -Fq 'guest-prev-1' "$FR_USB/mzd-drive-logs/latest/logs/mzd-guest.log.prev" \
    && grep -Fq 'cprxd-line-1' "$FR_USB/mzd-drive-logs/latest/logs/cprxd.log" \
    && grep -Fq 'cprxd-prev-1' "$FR_USB/mzd-drive-logs/latest/logs/cprxd.log.prev" \
    && grep -Fq 'source=Gpio' "$FR_USB/mzd-drive-logs/latest/logs/mzdd-flight-recorder.txt" \
    && grep -Fq '{"evt":"boot"}' "$FR_USB/mzd-drive-logs/latest/logs/guest/app.jsonl" \
    && grep -Fq 'ui-frame-ok' "$FR_USB/mzd-drive-logs/latest/logs/guest/ui.log" \
    && grep -Fq 'metric=60fps' "$FR_USB/mzd-drive-logs/latest/logs/guest/metrics.txt" \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/evil-symlink.log" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/.hidden.log" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/hostapd.conf" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/guest/bad name.log" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/wifi-psk" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/hostapd.conf" ] \
    && [ ! -e "$FR_USB/mzd-drive-logs/latest/logs/homekit.bin" ]; then
    pass "Flight Recorder: mzd-drive-logs/boot-001 & latest capture mzdd/guest/cprxd logs, mzdctl diag & \$MZD_GUEST_LOG_DIR while blocking symlinks & secrets"
else
    fail "Flight Recorder: missing expected logs or leaked symlink/secret in mzd-drive-logs/"
fi
rm -rf "$FR_SOCK_DIR"

# 20h: Symlinked MZD_GUEST_LOG_DIR, symlinked MZD_DRIVE_DIAG marker, and 16-file cap fail closed
FR_SYM_USB="${FR_ROOT}/usb-sym"
FR_SYM_GDIR="${FR_ROOT}/guest-dir-sym"
FR_CAP_USB="${FR_ROOT}/usb-cap"
FR_CAP_GDIR="${FR_ROOT}/guest-dir-cap"
mkdir -p "$FR_SYM_USB" "$FR_CAP_USB" "$FR_CAP_GDIR"
ln -sf "$FR_USB/MZD_DRIVE_DIAG" "$FR_SYM_USB/MZD_DRIVE_DIAG"
ln -sf "$FR_GUEST_LOGS" "$FR_SYM_GDIR"
: > "$FR_CAP_USB/MZD_DRIVE_DIAG"
for i in $(seq 1 20); do
    printf 'f%02d\n' "$i" > "$FR_CAP_GDIR/g$(printf '%02d' "$i").log"
done

MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="${FR_ROOT}/stage-sym" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot-sym.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_SYM_USB" --once >/dev/null 2>&1 || true

MZD_GUEST_LOG_DIR="$FR_SYM_GDIR" \
    MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="${FR_ROOT}/stage-gdir-sym" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot-gdir.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_CAP_USB" --once >/dev/null 2>&1 || true
SYM_GDIR_ABSENT=0
[ ! -d "$FR_CAP_USB/mzd-drive-logs/latest/logs/guest" ] && SYM_GDIR_ABSENT=1

rm -rf "$FR_CAP_USB/mzd-drive-logs"
MZD_GUEST_LOG_DIR="$FR_CAP_GDIR" \
    MZD_DIAG_LOG_SRC_DIR="$FR_LOGS" \
    MZD_DIAG_RUN_DIR="$FR_RUN" \
    MZD_DIAG_STAGE_DIR="${FR_ROOT}/stage-cap" \
    MZD_CMUBOOT_LOCK_DIR="${FR_RUN}/cmuboot-cap.lock" \
    MZD_USB_FAT32_LOCK="" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$FR_CAP_USB" --once >/dev/null 2>&1 || true
CAP_COUNT=$(find "$FR_CAP_USB/mzd-drive-logs/latest/logs/guest" -maxdepth 1 -type f 2>/dev/null | wc -l | tr -d ' ')

if [ ! -d "$FR_SYM_USB/mzd-drive-logs" ] && [ "$SYM_GDIR_ABSENT" -eq 1 ] && [ "$CAP_COUNT" -eq 16 ]; then
    pass "Flight Recorder security: rejects symlinked MZD_DRIVE_DIAG & symlinked \$MZD_GUEST_LOG_DIR fail-closed and caps guest sweep at 16 files"
else
    fail "Flight Recorder security check failed (sym_usb_exists=$([ -d "$FR_SYM_USB/mzd-drive-logs" ] && echo 1 || echo 0), sym_gdir_absent=${SYM_GDIR_ABSENT}, cap_count=${CAP_COUNT})"
fi

# 20i: Zero legacy /dev/shm/greenlight-h264-ring in mzd-vpu, opt-in MZD_ENABLE_H264_RING,
#      Wave 23D Golden IRQ affinity split (media/decode/GPU on CPU1, mmc1/LVDS/VIP on CPU0),
#      & MZD_GUEST_LOG_DIR exported in /init
if ! grep -Fq '/dev/shm/greenlight-h264-ring' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq '/dev/shm/mzd-vpu-h264.ring' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq 'MZD_ENABLE_H264_RING' "${REPO_DIR}/bsp/daemons/mzd-vpu/mzd_vpu.cpp" \
    && grep -Fq '*coda*|*vdoa*|*2040000*|*etnaviv*|*gpu*|*imx_drm*) echo 2' "${INIT_ALL[@]}" \
    && grep -Fq '*mmc1*|*2020000*|*200c000*) echo 1' "${INIT_ALL[@]}" \
    && grep -Fq 'export MZD_GUEST_LOG_DIR=/tmp/mzd-guest-logs' "${INIT_ALL[@]}"; then
    pass "Flight Recorder, opt-in H.264 ring & Wave 23D Golden IRQ affinity verified in mzd-vpu and /init"
else
    fail "Flight Recorder, opt-in H.264 ring, or Wave 23D Golden IRQ affinity check failed"
fi

# 20j: Reproducible Linux 7.3.7 kernel patch series completeness (0001..0006, 0008..0024, zero silent orphans)
KPATCH_MISSING=""
KPATCH_COUNT=0
for kp in "${REPO_DIR}"/bsp/mazda-gen1/patches/*.patch; do
    [ -f "$kp" ] || continue
    KPATCH_COUNT=$((KPATCH_COUNT + 1))
    kp_base="$(basename "$kp")"
    kp_num="${kp_base%%-*}"
    if ! grep -Fq "\"bsp/mazda-gen1/patches/${kp_base}\"" "${BUILD_ALL[@]}" \
        || ! grep -Fq "/gl/bsp/mazda-gen1/patches/${kp_base}" "${BUILD_ALL[@]}" \
        || ! grep -Fq "PATCH_GATE_VIOLATION: ${kp_num}" "${BUILD_ALL[@]}"; then
        KPATCH_MISSING="${KPATCH_MISSING} ${kp_base}"
    fi
done
if [ "$KPATCH_COUNT" -eq 24 ] && [ -z "$KPATCH_MISSING" ]; then
    pass "Reproducible kernel patch series: all 24 patches (0001..0006, 0008..0025) wired into build-base-image.sh preflight, apply loop & PATCH_GATE_VIOLATION"
else
    fail "Reproducible kernel patch series mismatch (count=${KPATCH_COUNT}, unwired=${KPATCH_MISSING:-none})"
fi

# 20k: Optional mzdd opt-out (`mzd.mzdd=0|1` & `/etc/mzd/mzdd-disabled`) + fail-closed symlink check
MZDD_OPT_DIR="${TMP_ROOT}/mzdd-opt-out"
mkdir -p "$MZDD_OPT_DIR"
printf 'console=ttymxc1,115200\n' > "${MZDD_OPT_DIR}/cmd-default"
printf 'console=ttymxc1,115200 mzd.mzdd=0\n' > "${MZDD_OPT_DIR}/cmd-disable"
printf 'console=ttymxc1,115200 mzd.mzdd=1\n' > "${MZDD_OPT_DIR}/cmd-enable"
printf 'console=ttymxc1,115200 mzd.mzdd=bogus\n' > "${MZDD_OPT_DIR}/cmd-bogus"
printf '# disabled\n' > "${MZDD_OPT_DIR}/marker-regular"
ln -sf "${MZDD_OPT_DIR}/marker-regular" "${MZDD_OPT_DIR}/marker-symlink"

# 1. Default cmdline + absent marker -> mzdd enabled
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-default'; [ \"\$MZD_ENABLE_MZDD\" = '1' ] && should_launch_mzdd '${MZDD_OPT_DIR}/marker-absent'"; then
    pass "Optional mzdd: enabled by default when neither cmdline nor marker disables it"
else
    fail "Optional mzdd: default should launch mzdd"
fi

# 2. Regular `/etc/mzd/mzdd-disabled` marker (from `[runtime] mzdd = false`) -> mzdd disabled
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-default'; ! should_launch_mzdd '${MZDD_OPT_DIR}/marker-regular'"; then
    pass "Optional mzdd: regular /etc/mzd/mzdd-disabled marker skips mzdd cleanly"
else
    fail "Optional mzdd: regular marker failed to skip mzdd"
fi

# 3. Symlinked marker rejected fail-closed (stays enabled)
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-default'; should_launch_mzdd '${MZDD_OPT_DIR}/marker-symlink'"; then
    pass "Optional mzdd: rejects symlinked mzdd-disabled marker fail-closed"
else
    fail "Optional mzdd: followed symlinked marker"
fi

# 4. Cmdline `mzd.mzdd=0` disables mzdd even without marker
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-disable'; [ \"\$MZD_ENABLE_MZDD\" = '0' ] && ! should_launch_mzdd '${MZDD_OPT_DIR}/marker-absent'"; then
    pass "Optional mzdd: cmdline mzd.mzdd=0 disables mzdd cleanly"
else
    fail "Optional mzdd: cmdline mzd.mzdd=0 failed to disable mzdd"
fi

# 5. Cmdline `mzd.mzdd=1` overrides regular marker (rescue/debug without repacking)
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-enable'; [ \"\$MZD_ENABLE_MZDD\" = '1' ] && should_launch_mzdd '${MZDD_OPT_DIR}/marker-regular'"; then
    pass "Optional mzdd: cmdline mzd.mzdd=1 overrides regular mzdd-disabled marker"
else
    fail "Optional mzdd: cmdline mzd.mzdd=1 failed to override marker"
fi

# 6. Garbage cmdline `mzd.mzdd=bogus` fails closed (stays enabled)
if sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${MZDD_OPT_DIR}/cmd-bogus'; [ \"\$MZD_ENABLE_MZDD\" = '1' ] && should_launch_mzdd '${MZDD_OPT_DIR}/marker-absent'"; then
    pass "Optional mzdd: garbage mzd.mzdd=bogus fails closed (stays enabled)"
else
    fail "Optional mzdd: garbage mzd.mzdd=bogus unexpectedly disabled mzdd"
fi

# 7. Static wiring check on /init: gates mzdd on should_launch_mzdd while always launching guest
if grep -Fq 'if should_launch_mzdd /etc/mzd/mzdd-disabled; then' "${INIT_ALL[@]}" \
    && grep -Fq 'MZD_MZDD_DISABLED:' "${INIT_ALL[@]}" \
    && grep -Fq 'boot_stage "mzdd_skipped"' "${INIT_ALL[@]}" \
    && grep -Fq 'if [ -x /etc/mzd/guest-start.sh ]' "${INIT_ALL[@]}"; then
    pass "Optional mzdd: /init gates /bin/mzdd via should_launch_mzdd and keeps guest launch & recovery intact"
else
    fail "Optional mzdd: /init missing should_launch_mzdd gate or guest launch"
fi

