#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Drive #4-#6 ADV7182 BT.656-4 camera pipeline, VPU prewarm & audio clock checks.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# ---------------------------------------------------------------------------
# 15. Drive #4 Camera Zero-Roll / No-1s-Reset, VPU Prewarm SPS Compatibility & Retro Gates
# ---------------------------------------------------------------------------
echo "[13/18] Drive #4 camera adi,adv7182 + FIM/0x60 fixes, VPU prewarm SPS compatibility & AGENTS.md retro gates"

DTS_FILE="${REPO_DIR}/bsp/mazda-gen1/imx6q-mazda-cmu.dts"
if grep -Fq 'compatible = "adi,adv7182";' "$DTS_FILE" \
    && ! grep -Fq 'compatible = "adi,adv7180";' "$DTS_FILE"; then
    pass "Drive #4: imx6q-mazda-cmu.dts declares compatible = \"adi,adv7182\" (stops adv7180_set_std 0x00=0x50 clobber)"
else
    fail "Drive #4: imx6q-mazda-cmu.dts still declares adi,adv7180 instead of adi,adv7182"
fi

if grep -Fq 'configure_camera_media_pipeline' "${INIT_ALL[@]}" \
    && grep -Fq 'adv7182 1-0020' "${FAST_ALL[@]}" \
    && grep -Fq 'adv7180 1-0020' "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_csi1':0[fmt:UYVY8_2X8/720x240@1001/30000 field:alternate]" "${FAST_ALL[@]}" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${INIT_ALL[@]}" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${FAST_ALL[@]}" \
    && ! grep -Fq 'i2cset -y -f 1 0x20' "${RT_ALL[@]}"; then
    pass "Drive #4/#5: /init + lib-boot-fast.sh auto-detect adv7182/adv7180 entity, set ipu2_csi1:0 @1001/30000 NTSC-M nominal, & execute zero raw i2cset writes"
else
    fail "Drive #4/#5: /init + lib-boot-fast.sh missing adv7182 entity detect, @1001/30000 CSI nominal, or still runs raw i2cset"
fi

if grep -Fq '0x00981970' "$CAM_SRC" \
    && grep -Fq '0x009819b1' "$CAM_SRC" \
    && grep -Fq '0x009819b2' "$CAM_SRC" \
    && grep -Fq '0x009819b3' "$CAM_SRC" \
    && grep -Fq '0x009819b4' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_reapply_regs' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_write_reg' "$CAM_SRC" \
    && grep -Fq 'cam_resync_policy.h' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_FIM_CAP_REACHED' "$CAM_SRC"; then
    pass "Drive #4/#5: mzd_cam.c enables V4L2 Fast Switch (0x00981970), tunes FIM controls, drops ALL raw I2C writes & enforces bounded resync policy"
else
    fail "Drive #4/#5: mzd_cam.c missing Fast Switch/FIM/bounded policy or still contains raw I2C writes"
fi

if command -v cc >/dev/null 2>&1; then
    if cc -std=c11 -Wall -Wextra -Werror -O2 \
        "${REPO_DIR}/bsp/daemons/mzd-cam/test_cam_resync_policy.c" \
        -o "${TMP_ROOT}/test_cam_resync_policy" >/dev/null 2>&1 \
        && "${TMP_ROOT}/test_cam_resync_policy" >/dev/null 2>&1; then
        pass "Drive #4: bsp/daemons/mzd-cam/test_cam_resync_policy.c host unit tests PASS"
    else
        fail "Drive #4: bsp/daemons/mzd-cam/test_cam_resync_policy.c failed to compile or pass"
    fi
fi

if command -v c++ >/dev/null 2>&1; then
    if c++ -std=c++17 -Wall -Wextra -Werror -O2 \
        "${REPO_DIR}/bsp/daemons/mzd-vpu/test_sps_policy.cpp" \
        -o "${TMP_ROOT}/test_sps_policy" >/dev/null 2>&1 \
        && "${TMP_ROOT}/test_sps_policy" >/dev/null 2>&1; then
        pass "Drive #4: bsp/daemons/mzd-vpu/test_sps_policy.cpp host unit tests PASS (warm prewarmed=1 on compatible 800x480 SPS)"
    else
        fail "Drive #4: bsp/daemons/mzd-vpu/test_sps_policy.cpp failed to compile or pass"
    fi
fi

AGENTS_MD="${REPO_DIR}/AGENTS.md"
if grep -Fq 'Zero-Brick Hardware Invariants' "$AGENTS_MD" \
    && grep -Fq 'mmcblk0p2' "$AGENTS_MD" \
    && grep -Fq 'FMVSS 111' "$AGENTS_MD" \
    && grep -Fq 'DRM/GBM/GLES2' "$AGENTS_MD"; then
    pass "mzd-kit: AGENTS.md encodes all mandatory Zero-Brick, mmcblk0p2, FMVSS 111 Reverse & Direct DRM invariants"
else
    fail "mzd-kit: AGENTS.md missing Zero-Brick, mmcblk0p2, FMVSS 111 Reverse, or Direct DRM invariant"
fi

if grep -Fq 'ln -sf aplay "$STAGE/usr/bin/arecord"' "${BUILD_ALL[@]}" \
    && grep -Fq 'ln -sf aplay "$OVL/usr/bin/arecord"' "${BUILD_ALL[@]}" \
    && grep -Fq 'usr/bin/arecord' "${BUILD_ALL[@]}" \
    && grep -Fq 'readlink "$STAGE/usr/bin/arecord"' "${BUILD_ALL[@]}"; then
    pass "Drive #4: build-cmu-image.sh stages 0-byte usr/bin/arecord -> aplay symlink in OVL + RAM initramfs with fail-closed STAGE gate"
else
    fail "Drive #4: build-cmu-image.sh missing usr/bin/arecord -> aplay symlink or fail-closed STAGE gate"
fi

if grep -Fq 'open(dev, O_RDWR | O_NONBLOCK)' "$CAM_SRC" \
    && grep -Fq 'cam_drain_events_nonblocking' "$CAM_SRC" \
    && grep -Fq 'poll(&pfd, 1, 0)' "$CAM_SRC" \
    && grep -Fq 'POLLPRI' "$CAM_SRC"; then
    pass "Drive #4/#6: mzd_cam.c opens capture device O_NONBLOCK & guards VIDIOC_DQEVENT behind non-blocking poll(POLLPRI, 0)"
else
    fail "Drive #4/#6: mzd_cam.c missing O_NONBLOCK open or non-blocking poll(POLLPRI, 0) guard in drain_fim_events"
fi

if grep -Fq '/usr/bin/amixer -D hw:0 sset "PCM" 127' "${INIT_ALL[@]}" \
    && grep -Fq '/usr/bin/amixer -D hw:0 sset "Line" 4 unmute' "${INIT_ALL[@]}" \
    && ! grep -Fq 'sset "Line" 127' "${INIT_ALL[@]}" \
    && ! grep -Fq 'sset "PCM" 127 unmute' "${INIT_ALL[@]}"; then
    pass "Drive #4 benchfix: /init configures TLV320 via -D hw:0 with PCM 127 (no invalid unmute) & Stock Line 4 (+4 dB, never Line 127)"
else
    fail "Drive #4 benchfix: /init still uses -c 0 / PCM unmute / Line 127 (+9 dB) instead of -D hw:0 PCM 127 + Line 4 unmute"
fi

# ---------------------------------------------------------------------------
# 16. Drive #5/#6 Camera Stock BT.656-4 Kernel Patch 0012, Zero Racing I2C & 2-Slot RGB565 Ping-Pong SHM
# ---------------------------------------------------------------------------
echo "[14/18] Drive #5/#6 ADV7182 kernel patch 0012 (Stock BT.656-4 + diff-CVBS), zero post-STREAMON I2C & 2-slot RGB565 ping-pong SHM"

if [ -f "$ADV_PATCH" ] \
    && grep -Fq 'ADV7182_EXTENDED_OUTPUT_CONTROL_BT656_4' "$ADV_PATCH" \
    && grep -Fq '0xD5' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_VSYNC_FIELD_CTL_1_BT656_4' "$ADV_PATCH" \
    && grep -Fq '0x02' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_REG_NTSC_V_BIT_BEGIN' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_NTSC_V_BIT_BEGIN_DEFAULT' "$ADV_PATCH" \
    && grep -Fq '0x25' "$ADV_PATCH" \
    && grep -Fq 'ADV7180_NTSC_V_BIT_END_MANUAL_NVEND' "$ADV_PATCH" \
    && grep -Fq '0x4F' "$ADV_PATCH" \
    && ! grep -Fq 'ADV7182_NTSC_V_BIT_END_IMX_VSC2' "$ADV_PATCH" \
    && ! grep -Fq '0x85' "$ADV_PATCH" \
    && grep -Fq 'ADV7182_REG_DRIVE_STRENGTH' "$ADV_PATCH" \
    && grep -Fq 'adi,default-input' "$ADV_PATCH" \
    && grep -Fq 'select_input(state, state->input)' "$ADV_PATCH" \
    && grep -Fq 'adv7180_select_page(state, 0)' "$ADV_PATCH"; then
    pass "Drive #6: kernel patch 0012 sets exact Stock Mazda BT.656-4 (0x04=0xD5, 0x31=0x02 NEWAVMODE=0, 0xE5=0x25, 0xE6=0x4F), black free-run, 0xF4=0x00, adi,default-input diff-CVBS & IRQ page-0 restore"
else
    fail "Drive #6: kernel patch 0012 missing Stock BT.656-4 (0x04=0xD5, 0x31=0x02, 0xE5=0x25, 0xE6=0x4F) / diff-CVBS / page-0 restore hunks or still contains 0x85 NEWAVMODE"
fi

if grep -Fq 'adi,force-bt656-4;' "$DTS_FILE" \
    && grep -Fq 'adi,default-input = <0x0e>;' "$DTS_FILE"; then
    pass "Drive #5/#6: imx6q-mazda-cmu.dts declares adi,force-bt656-4 & adi,default-input = <0x0e> (diff CVBS AIN1/AIN2)"
else
    fail "Drive #5/#6: imx6q-mazda-cmu.dts missing adi,force-bt656-4 or adi,default-input = <0x0e>"
fi

p12_hits="$(cat "${BUILD_ALL[@]}" | grep -Fc '0012-media-adv7180-adv7182-bt656-4-diff-cvbs.patch' || true)"
if [ "$p12_hits" -ge 2 ] \
    && grep -Fq 'ADV7182_EXTENDED_OUTPUT_CONTROL_BT656_4' "${BUILD_ALL[@]}" \
    && grep -Fq 'ADV7182_VSYNC_FIELD_CTL_1_BT656_4' "${BUILD_ALL[@]}" \
    && grep -Fq 'ADV7182_NTSC_V_BIT_BEGIN_DEFAULT' "${BUILD_ALL[@]}" \
    && grep -Fq '! grep -Fq "ADV7182_NTSC_V_BIT_END_IMX_VSC2"' "${BUILD_ALL[@]}"; then
    pass "Drive #6: build-cmu-image.sh preflights, applies (--fuzz=0), and fail-closed gates Stock BT.656-4 kernel patch 0012"
else
    fail "Drive #6: build-cmu-image.sh missing Stock BT.656-4 patch 0012 wiring or PATCH_GATE_VIOLATION markers (hits=${p12_hits})"
fi

if grep -Fq 'cam_shm_rgb565.h' "$CAM_SRC" \
    && grep -Fq 'cam_shm_publish_slot' "$CAM_SRC" \
    && grep -Fq 'cam_convert_yuv422_row_to_rgb565' "$CAM_SRC" \
    && grep -Fq 'CAM_SHM_TOTAL_BYTES' "$CAM_SRC" \
    && grep -Fq 'MZD_V4L2_CID_IMX_FIM_TOL_MAX, 2500' "$CAM_SRC" \
    && grep -Fq 'fps_x10=%u' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_reapply_regs' "$CAM_SRC" \
    && ! grep -Fq 'adv7182_write_reg' "$CAM_SRC"; then
    pass "Drive #5/#6: mzd_cam.c publishes 2-slot 720x480 RGB565 ping-pong SHM with FIM TOL_MAX=2500, fps_x10 telemetry & ZERO raw I2C writes"
else
    fail "Drive #5/#6: mzd_cam.c missing RGB565 ping-pong SHM, FIM TOL_MAX=2500, fps_x10 telemetry, or still performs raw I2C writes"
fi

if command -v cc >/dev/null 2>&1; then
    if cc -std=c11 -Wall -Wextra -Werror -O2 \
        "${REPO_DIR}/bsp/daemons/mzd-cam/test_cam_shm_rgb565.c" \
        -o "${TMP_ROOT}/test_cam_shm_rgb565" >/dev/null 2>&1 \
        && "${TMP_ROOT}/test_cam_shm_rgb565" >/dev/null 2>&1; then
        pass "Drive #5/#6: bsp/daemons/mzd-cam/test_cam_shm_rgb565.c host unit tests PASS (RGB565 LUT, 64B header, 2-slot ping-pong isolation)"
    else
        fail "Drive #5/#6: bsp/daemons/mzd-cam/test_cam_shm_rgb565.c failed to compile or pass"
    fi
fi

# ---------------------------------------------------------------------------
# 17. Drive #6 /dev/video6 (CSI1->IC_PRP->IC_PRPVF), CKO2 12MHz Pin, Stock Mic Gain & Audio/Clock Diag
# ---------------------------------------------------------------------------
echo "[15/18] Drive #6 /dev/video6 unconditional zero-roll pipeline, CKO2 12MHz pin, Stock mic gain & audio/clock diag"

if grep -Fq '[ -c /dev/video6 ]' "${INIT_ALL[@]}" \
    && grep -Fq 'configure_camera_media_pipeline auto /usr/bin/media-ctl "$cam_mode_out"' "${INIT_ALL[@]}" \
    && grep -Fq "'ipu2_csi1':2->'ipu2_csi1 capture':0[0]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_csi1':1->'ipu2_vdic':0[1]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_vdic':2->'ipu2_ic_prp':0[1]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_csi1':1->'ipu2_ic_prp':0[1]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_ic_prp':2->'ipu2_ic_prpvf':0[1]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_ic_prpvf':1->'ipu2_ic_prpvf capture':0[1]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_csi1':1[fmt:AYUV8_1X32/720x480@1001/30000 field:seq-bt]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_ic_prp':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_ic_prpvf':0[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${FAST_ALL[@]}" \
    && grep -Fq "'ipu2_ic_prpvf':1[fmt:AYUV8_1X32/720x480 field:seq-bt]" "${FAST_ALL[@]}" \
    && grep -Fq '/usr/bin/mzd-cam --camera-sock /run/mzd/camera.sock /dev/video6' "${INIT_ALL[@]}" \
    && ! grep -Fq '/dev/video7' "${INIT_ALL[@]}"; then
    pass "Drive #6/#68: /init wires /dev/video6 via configure_camera_media_pipeline in lib-boot-fast.sh (VDIC 60p + weave 30i fallback), explicitly disables /dev/video7 & launches /usr/bin/mzd-cam /dev/video6"
else
    fail "Drive #6/#68: /init or lib-boot-fast.sh missing /dev/video6 VDIC/weave media-ctl pipeline, /dev/video7 disable, or /dev/video6 launch"
fi

if grep -Fq '#define DEFAULT_DEV "/dev/video6"' "$CAM_SRC" \
    && grep -Fq 'V4L2_FIELD_INTERLACED_BT' "$CAM_SRC" \
    && grep -Fq 'open_v4l_subdev_by_names' "$CAM_SRC" \
    && grep -Fq 'is_v4l_subdev_entry' "$CAM_SRC" \
    && grep -Fq '"ipu2_csi1"' "$CAM_SRC" \
    && grep -Fq '"adv7182 1-0020"' "$CAM_SRC" \
    && grep -Fq 'V4L2_CAM_FIM: standby via=csi_ic' "$CAM_SRC"; then
    pass "Drive #6: mzd_cam.c defaults to /dev/video6 (INTERLACED_BT) with quiet subdev FIM/Fast-Switch fallback & zero warning spam"
else
    fail "Drive #6: mzd_cam.c missing /dev/video6 default, INTERLACED_BT, or subdev FIM/Fast-Switch fallback"
fi

if grep -Fq 'IMX6QDL_CLK_CKO1_SEL' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO>,' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO1>,' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO2_SEL' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_CKO2>;' "$DTS_FILE" \
    && grep -Fq 'IMX6QDL_CLK_OSC>;' "$DTS_FILE" \
    && grep -Fq '<12000000>;' "$DTS_FILE" \
    && grep -Fq 'clocks = <&clks IMX6QDL_CLK_CKO2>;' "$DTS_FILE" \
    && grep -Fq 'system-clock-fixed;' "$DTS_FILE" \
    && grep -Fq '*" 57 "*" 201 "*" 198 "*" 200 "*' "${BUILD_ALL[@]}" \
    && grep -Fq 'must NEVER reparent CKO to CKO2(200)' "${BUILD_ALL[@]}"; then
    pass "Drive #6: DTS pins CKO2_SEL->OSC @ 12 MHz + binds sound_codec CKO2 (keeping CKO->CKO1->CKIL 32.768 kHz untouched) with DTB gate"
else
    fail "Drive #6: DTS or build-cmu-image.sh missing CKO2 12 MHz pin, sound_codec CKO2 binding, or CKO->CKO1->CKIL safety guard"
fi

if grep -Fq "cset \"name='PGA Capture Volume'\" 0,0" "${INIT_ALL[@]}" \
    && grep -Fq "cset \"name='PGA Capture Switch'\" on,on" "${INIT_ALL[@]}" \
    && grep -Fq "cset \"name='Left PGA Mixer Line1L Switch'\" on" "${INIT_ALL[@]}" \
    && grep -Fq "cset \"name='Right PGA Mixer Line1R Switch'\" on" "${INIT_ALL[@]}"; then
    pass "Drive #6: /init sets exact Stock Mazda mic capture gain (PGA 0,0 = 0 dB, PGA Switch on,on, Line1L/1R on)"
else
    fail "Drive #6: /init missing exact Stock Mazda mic capture amixer cset controls"
fi

D6_USB="${TMP_ROOT}/d6-diag-usb"
D6_LOGS="${TMP_ROOT}/d6-diag-logs"
D6_STAGE="${TMP_ROOT}/d6-diag-stage"
D6_ADV="${TMP_ROOT}/d6-diag-adv.log"
D6_LOCK="${TMP_ROOT}/d6-diag.lock"
D6_CLK="${TMP_ROOT}/d6-clk-summary"
mkdir -p "$D6_USB" "$D6_LOGS"
: > "${D6_USB}/MZD_DRIVE_DIAG"
cat > "${TMP_ROOT}/mock-codec-i2cdump.sh" << 'EOF'
#!/bin/sh
echo "     0  1  2  3  4  5  6  7  8  9  a  b  c  d  e  f"
echo "00: 00 00 00 10 04 00 00 00 00 00 00 01 00 00 00 00"
EOF
cat > "${TMP_ROOT}/mock-ccosr.sh" << 'EOF'
#!/bin/sh
echo "0x012E008E"
EOF
cat > "$D6_CLK" << 'EOF'
   clock                          enable_cnt  prepare_cnt        rate
   osc                                     5            5    24000000
      cko2_sel                             1            1    24000000
         cko2_podf                         1            1    12000000
            cko2                           1            1    12000000
   ckil                                    1            1       32768
      cko1_sel                             1            1       32768
         cko1                              1            1       32768
            cko                            1            1       32768
   pll4_audio                              1            1   663552000
      ssi1                                 1            1    60322909
   unrelated_gpu_clk                       0            0   528000000
EOF
chmod +x "${TMP_ROOT}/mock-codec-i2cdump.sh" "${TMP_ROOT}/mock-ccosr.sh"

MZD_CMUBOOT_LOCK_DIR="$D6_LOCK" \
MZD_DIAG_STAGE_DIR="$D6_STAGE" \
MZD_DIAG_ADV_LOG="$D6_ADV" \
MZD_DIAG_REVERSE_FILE="${TMP_ROOT}/no-rev-d6" \
MZD_DIAG_GPIO43_FILE="${TMP_ROOT}/no-g43-d6" \
MZD_DIAG_SHM_CAM="${TMP_ROOT}/no-shm-d6" \
MZD_DIAG_LOG_SRC_DIR="$D6_LOGS" \
MZD_DIAG_I2CDUMP_CMD="${TMP_ROOT}/mock-i2cdump.sh" \
MZD_DIAG_CODEC_I2CDUMP_CMD="${TMP_ROOT}/mock-codec-i2cdump.sh" \
MZD_DIAG_CCOSR_CMD="${TMP_ROOT}/mock-ccosr.sh" \
MZD_DIAG_CLK_SUMMARY="$D6_CLK" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "$D6_USB" --once >/dev/null 2>&1

D6_OUT="${D6_USB}/mzd-drive-logs/latest"
if grep -Fq '=== TLV320AIC310x I2C dump (i2cdump -y -f 0 0x18 b) ===' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '00: 00 00 00 10 04' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '=== CCM_CCOSR (devmem 0x020c4060) ===' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '0x012E008E' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq '=== clk_summary (cko|ssi1|pll4) ===' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'cko2' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'pll4_audio' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'ssi1' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && ! grep -Fq 'unrelated_gpu_clk' "${D6_OUT}/bt-wifi-alsa.txt" 2>/dev/null \
    && grep -Fq 'active camera node (/dev/video6:' "${D6_OUT}/camera-pipe.txt" 2>/dev/null; then
    pass "Drive #6: drive-diag.sh logs TLV320 0x18 dump, CCM_CCOSR, filtered cko|ssi1|pll4 clk_summary & /dev/video6 camera pipe"
else
    fail "Drive #6: drive-diag.sh missing TLV320 0x18, CCM_CCOSR, clk_summary, or /dev/video6 camera-pipe diagnostics"
fi

