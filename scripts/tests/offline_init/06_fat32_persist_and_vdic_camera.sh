#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Drive #8 FAT32 Live-USB persistence helpers & IPU2 VDIC 60p camera deinterlacer.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 20: Drive #8 Track 4 — On-Demand FAT32 Live-USB Persistence & Shared Lock Helpers
echo "[18/18] Drive #8 On-Demand FAT32 Live-USB Persistence Helpers"
D8_ROOT="${TMP_ROOT}/d8-liveusb"
D8_USB="${D8_ROOT}/usb"
D8_RUN="${D8_ROOT}/run"
D8_BZ="${D8_ROOT}/bluez"
D8_CP="${D8_ROOT}/carplay"
D8_MNT="${D8_ROOT}/mnt"
D8_LOCK="${D8_ROOT}/usb-fat32.lock"
D8_CALLS="${D8_ROOT}/persist-calls.log"
D8_LOG="${D8_ROOT}/persist-init.log"
mkdir -p "$D8_USB" "$D8_RUN" "$D8_BZ" "$D8_CP" "$D8_MNT"
touch "${D8_USB}/cmu-boot.toml" "${D8_USB}/mzd-carrier"

# 20a: run_with_usb_fat32_lock mutual exclusion (holder blocks contender -> returns 75!)
D8_LOCK_HELD="${D8_ROOT}/usb-fat32.held"
rm -f "$D8_LOCK_HELD"
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_with_usb_fat32_lock '${D8_LOCK}' 2 sh -c ': > \"\$1\"; sleep 1' _ '${D8_LOCK_HELD}'" &
D8_HOLD_PID=$!
for _ in $(seq 1 40); do
    [ -f "$D8_LOCK_HELD" ] && break
    kill -0 "$D8_HOLD_PID" 2>/dev/null || break
    sleep 0.05
done
D8_CONTEND_RC=0
sh -c ". '${INIT_DIR}/lib-runtime.sh'; run_with_usb_fat32_lock '${D8_LOCK}' 0 true" >/dev/null 2>&1 || D8_CONTEND_RC=$?
wait "$D8_HOLD_PID" || true
if [ "$D8_CONTEND_RC" -eq 75 ]; then
    pass "Drive #8: run_with_usb_fat32_lock blocks concurrent contender while live holder runs (rc=75)"
else
    fail "Drive #8: run_with_usb_fat32_lock expected rc=75 on contention, got rc=${D8_CONTEND_RC}"
fi

# 20b: init_live_usb_persistence first-boot path (vault_complete=0 -> restore -> wifi-psk -> publish live-usb-dev)
cat > "${D8_ROOT}/mock-persist.sh" << EOF
#!/bin/sh
echo "\$*" >> "${D8_CALLS}"
sub="\$1"
shift
out=""
while [ "\$#" -gt 0 ]; do
    case "\$1" in
        --out|--wifi-psk-out) out="\$2"; shift 2 ;;
        *) shift ;;
    esac
done
case "\$sub" in
    restore)
        exit 0
        ;;
    status)
        exit 0
        ;;
    wifi-psk)
        if [ -e "${D8_RUN}/live-usb-dev" ]; then
            echo "LIVE_USB_DEV_PUBLISHED_TOO_EARLY" >> "${D8_CALLS}"
        fi
        if [ -n "\$out" ]; then
            printf 'LiveUsbPersistedPsk88\n' > "\$out"
        fi
        exit 0
        ;;
esac
exit 1
EOF
chmod +x "${D8_ROOT}/mock-persist.sh"
: > "$D8_CALLS"
if MZD_PERSIST_BIN="${D8_ROOT}/mock-persist.sh" MZD_PERSIST_INIT_LOG="$D8_LOG" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_live_usb_persistence '${D8_USB}' '${D8_RUN}' '${D8_BZ}' '${D8_CP}' '${D8_MNT}' '${D8_LOCK}' 0" >/dev/null 2>&1; then
    D8_PUB="$(cat "${D8_RUN}/live-usb-dev" 2>/dev/null || true)"
    D8_PSK="$(cat "${D8_RUN}/wifi-psk" 2>/dev/null || true)"
    if [ "$D8_PUB" = "$D8_USB" ] && [ "$D8_PSK" = "LiveUsbPersistedPsk88" ] \
        && grep -Fq "restore --live-usb-dir ${D8_USB}" "$D8_CALLS" \
        && grep -Fq "wifi-psk --live-usb-dir ${D8_USB}" "$D8_CALLS" \
        && ! grep -Fq "LIVE_USB_DEV_PUBLISHED_TOO_EARLY" "$D8_CALLS"; then
        pass "Drive #8: init_live_usb_persistence (first boot) runs RO restore, pins Wi-Fi PSK, then publishes live-usb-dev"
    else
        fail "Drive #8: init_live_usb_persistence first-boot mismatch (pub=${D8_PUB}, psk=${D8_PSK})"
    fi
else
    fail "Drive #8: init_live_usb_persistence returned non-zero on valid mock Live-USB"
fi

# 20c: init_live_usb_persistence warm-boot path (vault_complete=1 + existing PSK -> RO status only, ZERO RW wifi-psk burst!)
: > "$D8_CALLS"
rm -f "${D8_RUN}/live-usb-dev"
if MZD_PERSIST_BIN="${D8_ROOT}/mock-persist.sh" MZD_PERSIST_INIT_LOG="$D8_LOG" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_live_usb_persistence '${D8_USB}' '${D8_RUN}' '${D8_BZ}' '${D8_CP}' '${D8_MNT}' '${D8_LOCK}' 1" >/dev/null 2>&1; then
    D8_PUB2="$(cat "${D8_RUN}/live-usb-dev" 2>/dev/null || true)"
    if [ "$D8_PUB2" = "$D8_USB" ] \
        && grep -Fq "status --live-usb-dir ${D8_USB}" "$D8_CALLS" \
        && ! grep -Fq "restore " "$D8_CALLS" \
        && ! grep -Fq "wifi-psk " "$D8_CALLS"; then
        pass "Drive #8: init_live_usb_persistence (vault_complete=1) runs strictly RO status and avoids overwriting live BlueZ/FAT32"
    else
        fail "Drive #8: init_live_usb_persistence warm-boot calls unexpected: $(cat "$D8_CALLS")"
    fi
else
    fail "Drive #8: init_live_usb_persistence warm-boot returned non-zero"
fi

# 20d: init_live_usb_persistence fail-closed path (rejected stick must NOT publish live-usb-dev!)
cat > "${D8_ROOT}/mock-persist-fail.sh" << 'EOF'
#!/bin/sh
exit 1
EOF
chmod +x "${D8_ROOT}/mock-persist-fail.sh"
D8_RUN_FAIL="${D8_ROOT}/run-fail"
mkdir -p "$D8_RUN_FAIL"
if MZD_PERSIST_BIN="${D8_ROOT}/mock-persist-fail.sh" MZD_PERSIST_INIT_LOG="$D8_LOG" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; init_live_usb_persistence '${D8_USB}' '${D8_RUN_FAIL}' '${D8_BZ}' '${D8_CP}' '${D8_MNT}' '${D8_LOCK}' 0" >/dev/null 2>&1; then
    fail "Drive #8: init_live_usb_persistence must fail closed when mzd-persist rejects device"
elif [ ! -e "${D8_RUN_FAIL}/live-usb-dev" ]; then
    pass "Drive #8: init_live_usb_persistence fails closed and never publishes live-usb-dev for rejected drives"
else
    fail "Drive #8: init_live_usb_persistence leaked live-usb-dev after rejection"
fi

# ---------------------------------------------------------------------------
# 21. Track 4 (#68): IPU2 VDIC 60p Hardware Deinterlacer & Fail-Safe Fallback
# ---------------------------------------------------------------------------
echo "[19/19] #68 IPU2 VDIC 60p hardware deinterlacer, topology verifier, fallback & C unit tests"

VDIC_TMP="${TMP_ROOT}/vdic-60p"
mkdir -p "$VDIC_TMP"

# 21a: parse_cmdline MZD_CAM_VDIC default=0 (safe weave_30i) and opt-in mzd.cam_vdic=1 / greenlight.cam_vdic=1 override
printf 'console=ttymxc1,115200 quiet\n' > "${VDIC_TMP}/cmd-def"
printf 'console=ttymxc1,115200 greenlight.cam_vdic=1 mzd.cam_vdic=0 quiet\n' > "${VDIC_TMP}/cmd-off"
printf 'console=ttymxc1,115200 mzd.cam_vdic=0 mzd.cam_vdic=1\n' > "${VDIC_TMP}/cmd-on"
VDIC_DEF="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${VDIC_TMP}/cmd-def'; echo \"\$MZD_CAM_VDIC\"")"
VDIC_OFF="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${VDIC_TMP}/cmd-off'; echo \"\$MZD_CAM_VDIC\"")"
VDIC_ON="$(sh -c ". '${INIT_DIR}/lib-runtime.sh'; parse_cmdline '${VDIC_TMP}/cmd-on'; echo \"\$MZD_CAM_VDIC\"")"
if [ "$VDIC_DEF" = "0" ] && [ "$VDIC_OFF" = "0" ] && [ "$VDIC_ON" = "1" ]; then
    pass "#68: parse_cmdline defaults MZD_CAM_VDIC=0 (weave_30i) and honors mzd.cam_vdic/greenlight.cam_vdic=0/1 toggle"
else
    fail "#68: parse_cmdline MZD_CAM_VDIC mismatch (def=${VDIC_DEF}, off=${VDIC_OFF}, on=${VDIC_ON})"
fi

# 21b: verify_vdic_camera_topology() against real Mazda3 CMU media-ctl -p format
cat > "${VDIC_TMP}/topo-vdic-ok.txt" << 'EOF'
- entity 71: ipu2_vdic (3 pads, 3 links)
             type V4L2 subdev subtype Unknown flags 0
             device node name /dev/v4l-subdev7
	pad0: Sink
		[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		<- "ipu2_csi0":1 []
		<- "ipu2_csi1":1 [ENABLED]
	pad1: Sink
		[fmt:UYVY8_2X8/640x480@1/30 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
	pad2: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		-> "ipu2_ic_prp":0 [ENABLED]

- entity 75: ipu2_ic_prp (3 pads, 5 links)
             type V4L2 subdev subtype Unknown flags 0
             device node name /dev/v4l-subdev8
	pad0: Sink
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		<- "ipu2_vdic":2 [ENABLED]
		<- "ipu2_csi1":1 []
	pad1: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none]
		-> "ipu2_ic_prpenc":0 []
	pad2: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none]
		-> "ipu2_ic_prpvf":0 [ENABLED]

- entity 88: ipu2_ic_prpvf (2 pads, 2 links)
             type V4L2 subdev subtype Unknown flags 0
             device node name /dev/v4l-subdev10
	pad0: Sink
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		<- "ipu2_ic_prp":2 [ENABLED]
	pad1: Source
		[fmt:AYUV8_1X32/720x480@1001/60000 field:none colorspace:srgb xfer:srgb ycbcr:601 quantization:lim-range]
		-> "ipu2_ic_prpvf capture":0 [ENABLED]

- entity 107: ipu2_csi1 (3 pads, 4 links)
              type V4L2 subdev subtype Unknown flags 0
              device node name /dev/v4l-subdev11
	pad0: Sink
		[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]
		<- "ipu2_csi1_mux":2 [ENABLED]
	pad1: Source
		[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]
		-> "ipu2_ic_prp":0 []
		-> "ipu2_vdic":0 [ENABLED]
	pad2: Source
		[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]
		-> "ipu2_csi1 capture":0 []

- entity 133: adv7180 1-0020 (1 pad, 1 link)
              type V4L2 subdev subtype Decoder flags 0
              device node name /dev/v4l-subdev14
	pad0: Source
		[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate colorspace:smpte170m]
		-> "ipu2_csi1_mux":1 [ENABLED]
EOF

if sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-vdic-ok.txt"; then
    pass "#68: verify_vdic_camera_topology accepts valid Mazda3 IPU2 VDIC 60p graph"
else
    fail "#68: verify_vdic_camera_topology rejected valid VDIC 60p graph"
fi

# Negative topology mutations: /dev/video7 enabled, prpvf:0 still seq-bt, or prpenc enabled
sed 's/-> "ipu2_csi1 capture":0 \[\]/-> "ipu2_csi1 capture":0 [ENABLED]/' "${VDIC_TMP}/topo-vdic-ok.txt" > "${VDIC_TMP}/topo-bad-vid7.txt"
sed 's/-> "ipu2_ic_prpenc":0 \[\]/-> "ipu2_ic_prpenc":0 [ENABLED]/' "${VDIC_TMP}/topo-vdic-ok.txt" > "${VDIC_TMP}/topo-bad-prpenc.txt"
awk '
    /entity 88: ipu2_ic_prpvf/ { in_vf = 1 }
    /entity 107:/ { in_vf = 0 }
    in_vf { gsub(/field:none/, "field:seq-bt") }
    { print }
' "${VDIC_TMP}/topo-vdic-ok.txt" > "${VDIC_TMP}/topo-bad-field.txt"

if ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-bad-vid7.txt" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-bad-prpenc.txt" \
    && ! sh -c ". '${INIT_DIR}/lib-runtime.sh'; verify_vdic_camera_topology" < "${VDIC_TMP}/topo-bad-field.txt"; then
    pass "#68: verify_vdic_camera_topology rejects /dev/video7 active, VDIC->PRPENC, and non-progressive prpvf:0"
else
    fail "#68: verify_vdic_camera_topology failed to reject invalid VDIC topology mutation"
fi

# 21c: configure_camera_media_pipeline() full mock behavioral suite (happy VDIC, link err fallback,
#      verify err fallback, absent VDIC entity fallback, and GL_CAM_VDIC=0 / weave A/B mode)
cat > "${VDIC_TMP}/mock-media-ctl.sh" << 'EOF'
#!/bin/sh
echo "CALL: $*" >> "${MOCK_MCTL_LOG}"
case "$1" in
    -p)
        if [ "${MOCK_MCTL_HAS_VDIC:-1}" = "0" ]; then
            echo "- entity 133: adv7180 1-0020 (1 pad, 1 link)"
            exit 0
        fi
        if [ "${MOCK_MCTL_BAD_VERIFY:-0}" = "1" ] && grep -Fq "ipu2_vdic" "${MOCK_MCTL_LOG}" 2>/dev/null; then
            cat "${MOCK_MCTL_BAD_TOPO}"
            exit 0
        fi
        cat "${MOCK_MCTL_OK_TOPO}"
        exit 0
        ;;
    -l|-V)
        if [ "${MOCK_MCTL_FAIL_VDIC:-0}" = "1" ]; then
            case "$2" in
                *ipu2_vdic*) exit 1 ;;
            esac
        fi
        exit 0
        ;;
    -r)
        exit 0
        ;;
esac
exit 0
EOF
chmod +x "${VDIC_TMP}/mock-media-ctl.sh"

# Scenario 1: Opt-in VDIC 60p path (MZD_CAM_VDIC=1)
: > "${VDIC_TMP}/calls-ok.log"
rm -f "${VDIC_TMP}/mode-ok"
V_OUT1="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-ok.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-ok'")"
if [ "$(cat "${VDIC_TMP}/mode-ok" 2>/dev/null)" = "vdic_60p" ] \
    && printf '%s\n' "$V_OUT1" | grep -Fq 'CAMERA_PIPELINE_MODE: mode=vdic_60p field=none fps=59.94' \
    && grep -Fq "'ipu2_csi1':1->'ipu2_vdic':0[1]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_vdic':2->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_vdic':0[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_vdic':2[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" "${VDIC_TMP}/calls-ok.log" \
    && grep -Fq "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480@1001/60000 field:none]" "${VDIC_TMP}/calls-ok.log" \
    && ! grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-ok.log"; then
    pass "#68: configure_camera_media_pipeline wires opt-in VDIC 60p path & records vdic_60p"
else
    fail "#68: configure_camera_media_pipeline VDIC 60p opt-in mismatch (out=${V_OUT1})"
fi

# Scenario 2: Automatic fail-safe fallback when opt-in VDIC link/format fails
: > "${VDIC_TMP}/calls-fail.log"
rm -f "${VDIC_TMP}/mode-fail"
V_OUT2="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-fail.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" MOCK_MCTL_FAIL_VDIC=1 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-fail'")"
R_COUNT2="$(grep -c '^CALL: -r$' "${VDIC_TMP}/calls-fail.log" 2>/dev/null || echo 0)"
if [ "$(cat "${VDIC_TMP}/mode-fail" 2>/dev/null)" = "weave_30i" ] \
    && [ "$R_COUNT2" -eq 2 ] \
    && printf '%s\n' "$V_OUT2" | grep -Fq 'CAMERA_PIPELINE_MODE: mode=weave_30i field=seq-bt fps=29.97 reason=vdic_setup_failed' \
    && grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-fail.log" \
    && grep -Fq "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${VDIC_TMP}/calls-fail.log"; then
    pass "#68: configure_camera_media_pipeline auto-resets (-r) & falls back to weave_30i on VDIC error"
else
    fail "#68: configure_camera_media_pipeline VDIC error fallback failed (r_count=${R_COUNT2}, out=${V_OUT2})"
fi

# Scenario 3: Automatic fallback when post-verify detects mismatched topology
: > "${VDIC_TMP}/calls-vfail.log"
rm -f "${VDIC_TMP}/mode-vfail"
V_OUT3="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-vfail.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" \
    MOCK_MCTL_BAD_VERIFY=1 MOCK_MCTL_BAD_TOPO="${VDIC_TMP}/topo-bad-field.txt" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-vfail'")"
if [ "$(cat "${VDIC_TMP}/mode-vfail" 2>/dev/null)" = "weave_30i" ] \
    && printf '%s\n' "$V_OUT3" | grep -Fq 'reason=vdic_verify_failed' \
    && grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${VDIC_TMP}/calls-vfail.log"; then
    pass "#68: configure_camera_media_pipeline falls back to weave_30i on topology post-verify failure"
else
    fail "#68: configure_camera_media_pipeline verify fallback failed (out=${V_OUT3})"
fi

# Scenario 4: Absent ipu2_vdic entity (with MZD_CAM_VDIC=1) -> clean weave_30i fallback without touching VDIC
: > "${VDIC_TMP}/calls-novdic.log"
rm -f "${VDIC_TMP}/mode-novdic"
V_OUT4="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-novdic.log" MOCK_MCTL_HAS_VDIC=0 \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; MZD_CAM_VDIC=1; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-novdic'")"
if [ "$(cat "${VDIC_TMP}/mode-novdic" 2>/dev/null)" = "weave_30i" ] \
    && printf '%s\n' "$V_OUT4" | grep -Fq 'reason=no_vdic_entity' \
    && ! grep -Fq "ipu2_vdic" "${VDIC_TMP}/calls-novdic.log"; then
    pass "#68: configure_camera_media_pipeline falls back cleanly when ipu2_vdic entity is absent"
else
    fail "#68: configure_camera_media_pipeline absent-VDIC fallback failed (out=${V_OUT4})"
fi

# Scenario 5: Default production mode (MZD_CAM_VDIC=0) cleanly bypasses VDIC and wires weave_30i
: > "${VDIC_TMP}/calls-ab.log"
rm -f "${VDIC_TMP}/mode-ab"
V_OUT5="$(MOCK_MCTL_LOG="${VDIC_TMP}/calls-ab.log" MOCK_MCTL_OK_TOPO="${VDIC_TMP}/topo-vdic-ok.txt" \
    sh -c ". '${INIT_DIR}/lib-runtime.sh'; configure_camera_media_pipeline auto '${VDIC_TMP}/mock-media-ctl.sh' '${VDIC_TMP}/mode-ab'")"
if [ "$(cat "${VDIC_TMP}/mode-ab" 2>/dev/null)" = "weave_30i" ] \
    && printf '%s\n' "$V_OUT5" | grep -Fq 'reason=default_30i' \
    && ! grep -Fq "ipu2_vdic" "${VDIC_TMP}/calls-ab.log"; then
    pass "#68: default MZD_CAM_VDIC=0 cleanly bypasses VDIC and wires weave_30i"
else
    fail "#68: default MZD_CAM_VDIC=0 weave_30i selection failed (out=${V_OUT5})"
fi

# 21d: Compile & execute all 5 host C11 unit test suites for mzd-cam (incl. Wave 19A cam_stream_gate)
if command -v cc >/dev/null 2>&1; then
    CAM_TEST_OK=1
    for ctest in test_cam_pipeline_mode test_cam_dmabuf_ipc test_cam_resync_policy test_cam_shm_rgb565 test_cam_stream_gate; do
        if cc -std=c11 -O2 -Wall -Wextra -Werror -pedantic \
            -I"${REPO_DIR}/bsp/daemons/mzd-cam" \
            "${REPO_DIR}/bsp/daemons/mzd-cam/${ctest}.c" \
            -o "${VDIC_TMP}/${ctest}" 2>"${VDIC_TMP}/${ctest}.err" \
            && "${VDIC_TMP}/${ctest}" >/dev/null 2>&1; then
            :
        else
            CAM_TEST_OK=0
            echo "  [detail] ${ctest} failed: $(cat "${VDIC_TMP}/${ctest}.err" 2>/dev/null)"
        fi
    done
    if [ "$CAM_TEST_OK" -eq 1 ]; then
        pass "#68: all 5 C11 host unit tests (pipeline_mode, dmabuf_ipc, resync_policy, shm_rgb565, stream_gate) pass with -Wall -Wextra -Werror -pedantic"
    else
        fail "#68: one or more mzd-cam C11 host unit tests failed"
    fi
fi

# 21e: Static wiring checks for VDIC auto-detect, 6-buf 60p ring, runtime fallback, and drive-diag
if grep -Fq 'get_prpvf_sink_pad_field' "$CAM_SRC" \
    && grep -Fq 'assert_vdic_high_motion' "$CAM_SRC" \
    && grep -Fq 'trigger_vdic_weave_fallback' "$CAM_SRC" \
    && grep -Fq 'cam_pipeline_detect_from_prpvf_sink' "$CAM_SRC" \
    && grep -Fq 'cam_pipeline_vdic_frame_timed_out' "$CAM_SRC" \
    && grep -Fq 'camera-pipeline-mode' "${DIAG_ALL[@]}"; then
    pass "#68: mzd_cam.c & drive-diag.sh wire VDIC auto-detect, HIGH_MOTION, runtime weave fallback & mode telemetry"
else
    fail "#68: mzd_cam.c or drive-diag.sh missing VDIC auto-detect, runtime fallback, or telemetry wiring"
fi

