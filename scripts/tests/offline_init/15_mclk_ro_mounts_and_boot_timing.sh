#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Offline init verification module: Codec MCLK recovery, RO-mount dmesg-spam fix, golden IRQ affinity & boot timing.

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
    echo "ERROR: run scripts/test-offline-init.sh directly (do not execute individual modules)" >&2
    exit 2
fi

# 21o-1 (Wave 18A): Live codec MCLK (CCM_CLKO2 on NANDF_CS2) verification & gated /1->/2 recovery
# preserving CLKO1 bits [15:0] (32.768 kHz WL1285Q SLOW_CLK) and restoring NANDF_CS2 MUX.
W18_MCLK_DIR="${TMP_ROOT}/w18-mclk"
mkdir -p "$W18_MCLK_DIR"
awk '/^ensure_codec_mclk_oscillating\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh" > "${W18_MCLK_DIR}/fn.sh"
cat > "${W18_MCLK_DIR}/mock-devmem" <<'W18_DM_EOF'
#!/bin/sh
state="$W18_MOCK_STATE"
log="$W18_MOCK_LOG"
addr="$1"; width="$2"; val="${3:-}"
if [ -n "$val" ]; then
    printf 'W %s %s\n' "$addr" "$val" >> "$log"
    case "$addr" in
        0x020e02ec) printf '%s\n' "$val" > "${state}.mux" ;;
        0x020c4060)
            printf '%s\n' "$val" > "${state}.ccosr"
            # Mark divider unstuck once gated /1 (0x010e____) -> /2 (0x012e____) runs
            case "$val" in
                0x010e*) printf '1\n' > "${state}.saw_div1" ;;
                0x012e*)
                    [ -f "${state}.saw_div1" ] && printf '1\n' > "${state}.osc"
                    ;;
            esac
            ;;
    esac
    exit 0
fi
case "$addr" in
    0x020e02ec) cat "${state}.mux" ;;
    0x020c4060) cat "${state}.ccosr" ;;
    0x020b0008)
        n=0; [ -f "${state}.cnt" ] && n=$(cat "${state}.cnt")
        n=$((n + 1)); printf '%s\n' "$n" > "${state}.cnt"
        if [ -f "${state}.osc" ]; then
            if [ $((n % 2)) -eq 0 ]; then echo "0x1001c030"; else echo "0x10014030"; fi
        else
            echo "0x1001c030"
        fi
        ;;
esac
W18_DM_EOF
chmod +x "${W18_MCLK_DIR}/mock-devmem"

# Case A: Already oscillating -> logs MCLK_CLKO2_OK, zero CCM_CCOSR writes, restores 0x00000004
printf '0x00000004\n' > "${W18_MCLK_DIR}/sA.mux"
printf '0x012e008e\n' > "${W18_MCLK_DIR}/sA.ccosr"
printf '1\n' > "${W18_MCLK_DIR}/sA.osc"
: > "${W18_MCLK_DIR}/sA.log"
W18_OUT_A=$(W18_MOCK_STATE="${W18_MCLK_DIR}/sA" W18_MOCK_LOG="${W18_MCLK_DIR}/sA.log" \
    MZD_MCLK_DEVMEM_CMD="${W18_MCLK_DIR}/mock-devmem" \
    sh -c 'init_log() { printf "%s\n" "$*"; }; . "'"${W18_MCLK_DIR}/fn.sh"'"; ensure_codec_mclk_oscillating')

# Case B: Flatlined HIGH with custom low16 (0x008e) -> runs gated /1->/2 preserving 0x008e, logs RECOVERED, restores 0x00000004
printf '0x00000004\n' > "${W18_MCLK_DIR}/sB.mux"
printf '0x012e008e\n' > "${W18_MCLK_DIR}/sB.ccosr"
: > "${W18_MCLK_DIR}/sB.log"
W18_OUT_B=$(W18_MOCK_STATE="${W18_MCLK_DIR}/sB" W18_MOCK_LOG="${W18_MCLK_DIR}/sB.log" \
    MZD_MCLK_DEVMEM_CMD="${W18_MCLK_DIR}/mock-devmem" \
    sh -c 'init_log() { printf "%s\n" "$*"; }; . "'"${W18_MCLK_DIR}/fn.sh"'"; ensure_codec_mclk_oscillating')

# Case C: Non-ALT4 MUX (e.g. 0x00000005 GPIO) -> strictly no-op (zero writes)
printf '0x00000005\n' > "${W18_MCLK_DIR}/sC.mux"
printf '0x012e008e\n' > "${W18_MCLK_DIR}/sC.ccosr"
: > "${W18_MCLK_DIR}/sC.log"
W18_OUT_C=$(W18_MOCK_STATE="${W18_MCLK_DIR}/sC" W18_MOCK_LOG="${W18_MCLK_DIR}/sC.log" \
    MZD_MCLK_DEVMEM_CMD="${W18_MCLK_DIR}/mock-devmem" \
    sh -c 'init_log() { printf "%s\n" "$*"; }; . "'"${W18_MCLK_DIR}/fn.sh"'"; ensure_codec_mclk_oscillating')

if printf '%s\n' "$W18_OUT_A" | grep -Fq 'MCLK_CLKO2_OK: m0=8 m1=8 recovered=0' \
    && ! grep -Fq '0x020c4060' "${W18_MCLK_DIR}/sA.log" \
    && [ "$(cat "${W18_MCLK_DIR}/sA.mux")" = "0x00000004" ] \
    && printf '%s\n' "$W18_OUT_B" | grep -Fq 'MCLK_CLKO2_RECOVERED: m0=8 m1=8 attempt=1' \
    && grep -Fq 'W 0x020c4060 0x000e008e' "${W18_MCLK_DIR}/sB.log" \
    && grep -Fq 'W 0x020c4060 0x010e008e' "${W18_MCLK_DIR}/sB.log" \
    && grep -Fq 'W 0x020c4060 0x002e008e' "${W18_MCLK_DIR}/sB.log" \
    && grep -Fq 'W 0x020c4060 0x012e008e' "${W18_MCLK_DIR}/sB.log" \
    && [ "$(cat "${W18_MCLK_DIR}/sB.mux")" = "0x00000004" ] \
    && [ -z "$W18_OUT_C" ] \
    && [ ! -s "${W18_MCLK_DIR}/sC.log" ] \
    && grep -Fq 'ensure_codec_mclk_oscillating' "${INIT_ALL[@]}" \
    && grep -Fq 'clk_set_rate(cko2_podf, 24000000);' "${REPO_DIR}/bsp/mazda-gen1/patches/0024-clk-imx6q-mazda-cko2-div-reset.patch"; then
    pass "Wave 18A codec MCLK CLKO2_DIV lockup fix (21o-1): kernel 0024 + /init live SION check & gated /1->/2 recovery preserving CLKO1 verified"
else
    fail "Wave 18A codec MCLK CLKO2_DIV lockup fix (21o-1): failed (outA='${W18_OUT_A}' outB='${W18_OUT_B}' outC='${W18_OUT_C}' muxB='$(cat "${W18_MCLK_DIR}/sB.mux")')"
fi

P0025="${REPO_DIR}/bsp/mazda-gen1/patches/0025-media-imx-csi-adv7180-fast-bt656-streamon.patch"
p25_hits="$(cat "${BUILD_ALL[@]}" | grep -Fc '0025-media-imx-csi-adv7180-fast-bt656-streamon.patch' || true)"
if [ -f "$P0025" ] \
    && [ "$p25_hits" -ge 3 ] \
    && grep -Fq 'v4l2_subdev_call(remote_sd, sensor, g_skip_frames,' "$P0025" \
    && grep -Fq 'adv7180_keep_warm_bt656(state)' "$P0025" \
    && grep -Fq 'PATCH_GATE_VIOLATION: 0025' "${BUILD_ALL[@]}" \
    && grep -Fq 'ioctl_ms=%u' "${REPO_DIR}/bsp/daemons/mzd-cam/mzd_cam.c" \
    && grep -Fq '#define CAM_IDLE_POLL_MS              10' "${REPO_DIR}/bsp/daemons/mzd-cam/cam_stream_gate.h"; then
    pass "Wave 20A fast BT.656 VIDIOC_STREAMON (21p-1): kernel 0025 registered in build-base-image.sh + mzd-cam ioctl_ms telemetry & 10 ms idle poll verified"
else
    fail "Wave 20A fast BT.656 VIDIOC_STREAMON (21p-1): patch 0025 (${p25_hits} refs) or mzd-cam markers missing!"
fi

# ---------------------------------------------------------------------------
# 21q (Wave 21A): drive-diag.sh RO-mount dmesg-spam elimination, single ms
#                 timebase derivation, dead read_reverse_state removal, and
#                 rev_exit_heavy_countdown off-by-1 fix
# ---------------------------------------------------------------------------
W21_DIR="${TMP_ROOT}/w21a"
mkdir -p "${W21_DIR}/bin" "${W21_DIR}/usb" "${W21_DIR}/logs" "${W21_DIR}/run" "${W21_DIR}/stage"
: > "${W21_DIR}/usb/MZD_DRIVE_DIAG"
printf '25.00 50.00\n' > "${W21_DIR}/proc-uptime"
printf '0\n' > "${W21_DIR}/rev"
printf '0\n' > "${W21_DIR}/gpio43"

# 21q-1: Zero-fork `is_dev_mounted_ro` + `mount_diag_dev_rw` + `cleanup_mount`
#        skips doomed `mount -o rw` when USB is already mounted RO (e.g. /run/mzd/usb-bundle/sda1),
#        does not false-positive on `errors=remount-ro`, and runs `remount,ro` strictly BEFORE `umount`!
cat > "${W21_DIR}/proc-mounts" << 'W21_PM_EOF'
/dev/root / ext4 ro,noatime 0 0
/dev/sda1 /run/mzd/usb-bundle/sda1 vfat ro,nosuid,nodev,noexec,relatime 0 0
/dev/sdb1 /mnt/other ext4 rw,errors=remount-ro,noatime 0 0
W21_PM_EOF

awk '
    /^is_mountpoint_active\(\)/ { p = 1 }
    p { print }
    p && /^    if \[ "\$LOCK_HELD" -eq 1 \]; then/ { print "        :"; print "    fi"; print "}"; exit }
' "${INIT_DIR}/lib-diag-mount.sh" > "${W21_DIR}/mount-fns.sh"

cat > "${W21_DIR}/bin/mount" << 'W21_MNT_EOF'
#!/bin/sh
printf 'MOUNT %s\n' "$*" >> "$W21_MNT_LOG"
case "${W21_FAIL_PATTERN:-}" in
    '') exit 0 ;;
    *)
        case "$*" in
            *$W21_FAIL_PATTERN*) exit 32 ;;
        esac
        exit 0
        ;;
esac
W21_MNT_EOF
cat > "${W21_DIR}/bin/umount" << 'W21_UMNT_EOF'
#!/bin/sh
printf 'UMOUNT %s\n' "$*" >> "$W21_MNT_LOG"
exit 0
W21_UMNT_EOF
cat > "${W21_DIR}/bin/sync" << 'W21_SYNC_EOF'
#!/bin/sh
printf 'SYNC\n' >> "$W21_MNT_LOG"
exit 0
W21_SYNC_EOF
chmod +x "${W21_DIR}/bin/mount" "${W21_DIR}/bin/umount" "${W21_DIR}/bin/sync"

# Case A: /dev/sda1 already mounted RO at /run/mzd/usb-bundle/sda1 -> ZERO `mount -t vfat -o rw` calls!
W21_LOG_A="${W21_DIR}/mnt-a.log"
: > "$W21_LOG_A"
W21_CASE_A_RC=0
PATH="${W21_DIR}/bin:${PATH}" W21_MNT_LOG="$W21_LOG_A" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w21-mnt"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    LOCK_HELD=0
    . "'"${W21_DIR}/mount-fns.sh"'"
    is_dev_mounted_ro /dev/sda1 || exit 10
    ! is_dev_mounted_ro /dev/sdb1 || exit 11
    ! is_dev_mounted_ro /dev/sdc1 || exit 12
    is_mountpoint_active /run/mzd/usb-bundle/sda1 || exit 13
    ! is_mountpoint_active /tmp/w21-mnt || exit 14
    mount_diag_dev_rw /dev/sda1 || exit 15
    [ "$MOUNTED_BY_US" -eq 1 ] && [ "$MOUNTED_RW" -eq 1 ] || exit 16
    cleanup_mount
    [ "$MOUNTED_BY_US" -eq 0 ] && [ "$MOUNTED_RW" -eq 0 ] || exit 17
' || W21_CASE_A_RC=$?
W21_A_REMOUNT_RO_LN=$(grep -n '^MOUNT -o remount,ro,' "$W21_LOG_A" | head -n 1 | cut -d: -f1)
W21_A_UMOUNT_LN=$(grep -n '^UMOUNT /tmp/w21-mnt' "$W21_LOG_A" | head -n 1 | cut -d: -f1)

# Case B: /dev/sdc1 NOT mounted elsewhere -> direct `mount -t vfat -o rw` then `remount,ro` before `umount`
W21_LOG_B="${W21_DIR}/mnt-b.log"
: > "$W21_LOG_B"
W21_CASE_B_RC=0
PATH="${W21_DIR}/bin:${PATH}" W21_MNT_LOG="$W21_LOG_B" sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w21-mnt"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    LOCK_HELD=0
    . "'"${W21_DIR}/mount-fns.sh"'"
    mount_diag_dev_rw /dev/sdc1 || exit 20
    cleanup_mount
' || W21_CASE_B_RC=$?

# Case C: Concurrent RO mount race (`/dev/sdd1` absent from proc-mounts, `mount -o rw` fails) ->
#         clean fallback to `mount -o ro` -> `remount,rw` -> `remount,ro` -> `umount`!
W21_LOG_C="${W21_DIR}/mnt-c.log"
: > "$W21_LOG_C"
W21_CASE_C_RC=0
PATH="${W21_DIR}/bin:${PATH}" W21_MNT_LOG="$W21_LOG_C" W21_FAIL_PATTERN="-o rw," sh -c '
    PROC_MOUNTS_FILE="'"${W21_DIR}/proc-mounts"'"
    MNT_DIR="/tmp/w21-mnt"
    MOUNTED_BY_US=0
    MOUNTED_RW=0
    LOCK_HELD=0
    . "'"${W21_DIR}/mount-fns.sh"'"
    mount_diag_dev_rw /dev/sdd1 || exit 30
    cleanup_mount
' || W21_CASE_C_RC=$?

if [ "$W21_CASE_A_RC" -eq 0 ] \
    && [ "$W21_CASE_B_RC" -eq 0 ] \
    && [ "$W21_CASE_C_RC" -eq 0 ] \
    && ! grep -Fq 'MOUNT -t vfat -o rw,' "$W21_LOG_A" \
    && grep -Fq 'MOUNT -t vfat -o ro,noatime,nosuid,nodev,noexec /dev/sda1 /tmp/w21-mnt' "$W21_LOG_A" \
    && grep -Fq 'MOUNT -o remount,rw,noatime,sync,nosuid,nodev,noexec /tmp/w21-mnt' "$W21_LOG_A" \
    && [ -n "$W21_A_REMOUNT_RO_LN" ] && [ -n "$W21_A_UMOUNT_LN" ] && [ "$W21_A_REMOUNT_RO_LN" -lt "$W21_A_UMOUNT_LN" ] \
    && grep -Fq 'MOUNT -t vfat -o rw,noatime,sync,nosuid,nodev,noexec /dev/sdc1 /tmp/w21-mnt' "$W21_LOG_B" \
    && grep -Fq 'MOUNT -t vfat -o ro,noatime,nosuid,nodev,noexec /dev/sdd1 /tmp/w21-mnt' "$W21_LOG_C" \
    && grep -Fq 'MOUNT -o remount,rw,noatime,sync,nosuid,nodev,noexec /tmp/w21-mnt' "$W21_LOG_C" \
    && grep -Fq 'if mount_diag_dev_rw "$BOOT_DEV"; then' "${DIAG_ALL[@]}"; then
    pass "Wave 21A RO-mount dmesg-spam fix (21q-1): zero-fork /proc/mounts RO detection skips doomed mount -o rw, ignores errors=remount-ro, and restores remount,ro strictly before umount"
else
    fail "Wave 21A RO-mount dmesg-spam fix (21q-1): failed (rcA=${W21_CASE_A_RC} rcB=${W21_CASE_B_RC} rcC=${W21_CASE_C_RC} ro_ln=${W21_A_REMOUNT_RO_LN:-?} umnt_ln=${W21_A_UMOUNT_LN:-?})"
fi

# 21q-2: Single integer ms/s timebase derivation across POLL_INTERVAL_US + explicit override
#        preservation + dead read_reverse_state() removed!
_w21_armed_line() {
    MZD_CMUBOOT_LOCK_DIR="${W21_DIR}/lock" \
    MZD_USB_FAT32_LOCK="${W21_DIR}/usb.lock" \
    MZD_DIAG_STAGE_DIR="${W21_DIR}/stage" \
    MZD_DIAG_RUN_DIR="${W21_DIR}/run" \
    MZD_DIAG_LOG_SRC_DIR="${W21_DIR}/logs" \
    MZD_DIAG_ADV_LOG="${W21_DIR}/adv.log" \
    MZD_DIAG_HEAVY_CAM="${W21_DIR}/hcam.txt" \
    MZD_DIAG_HEAVY_HW="${W21_DIR}/hhw.txt" \
    MZD_DIAG_TELEM_LOG="${W21_DIR}/telem.jsonl" \
    MZD_DIAG_REVERSE_FILE="${W21_DIR}/rev" \
    MZD_DIAG_GPIO43_FILE="${W21_DIR}/gpio43" \
    MZD_DIAG_SHM_CAM="${W21_DIR}/no-shm" \
    MZD_DIAG_PROC_UPTIME="${W21_DIR}/proc-uptime" \
    sh "${INIT_DIR}/drive-diag.sh" --dir "${W21_DIR}/usb" --once 2>&1 | grep 'DRIVE_DIAG_ARMED:' | head -n 1
}
W21_T_DEF=$(_w21_armed_line)
W21_T_250=$(MZD_DIAG_POLL_US=250000 _w21_armed_line)
W21_T_1000=$(MZD_DIAG_POLL_US=1000000 _w21_armed_line)
W21_T_FMS=$(MZD_DIAG_POLL_US=500000 MZD_DIAG_FLUSH_MS=5000 _w21_armed_line)
W21_T_BAD_FMS=$(MZD_DIAG_POLL_US=500000 MZD_DIAG_FLUSH_MS=bogus _w21_armed_line)
W21_T_OVR=$(MZD_DIAG_POLL_US=500000 MZD_DIAG_TELEM_TICKS=3 MZD_DIAG_FLUSH_TICKS=7 MZD_DIAG_CPRXD_CHECK_TICKS=5 MZD_DIAG_REV_EXIT_DELAY_TICKS=6 _w21_armed_line)

if printf '%s\n' "$W21_T_DEF" | grep -Fq 'poll_us=500000 telem_ticks=20 flush_ticks=60 active_flush_ticks=60 cprxd_check_ticks=2 rev_exit_delay_ticks=4' \
    && printf '%s\n' "$W21_T_250" | grep -Fq 'poll_us=250000 telem_ticks=40 flush_ticks=120 active_flush_ticks=120 cprxd_check_ticks=4 rev_exit_delay_ticks=8' \
    && printf '%s\n' "$W21_T_1000" | grep -Fq 'poll_us=1000000 telem_ticks=10 flush_ticks=30 active_flush_ticks=30 cprxd_check_ticks=1 rev_exit_delay_ticks=2' \
    && printf '%s\n' "$W21_T_FMS" | grep -Fq 'poll_us=500000 telem_ticks=20 flush_ticks=10 active_flush_ticks=10 cprxd_check_ticks=2 rev_exit_delay_ticks=4' \
    && printf '%s\n' "$W21_T_BAD_FMS" | grep -Fq 'poll_us=500000 telem_ticks=20 flush_ticks=60 active_flush_ticks=60 cprxd_check_ticks=2 rev_exit_delay_ticks=4' \
    && printf '%s\n' "$W21_T_OVR" | grep -Fq 'poll_us=500000 telem_ticks=3 flush_ticks=7 active_flush_ticks=7 cprxd_check_ticks=5 rev_exit_delay_ticks=6' \
    && ! grep -Fq 'read_reverse_state()' "${DIAG_ALL[@]}"; then
    pass "Wave 21A/25 single timebase & 30s flush cadence (21q-2): all tick cadences scale cleanly from POLL_INTERVAL_US, MZD_DIAG_FLUSH_MS + tick overrides work (fail-closed on bogus), and dead read_reverse_state() removed"
else
    fail "Wave 21A/25 single timebase & 30s flush cadence (21q-2): failed (def='${W21_T_DEF}' 250='${W21_T_250}' 1000='${W21_T_1000}' fms='${W21_T_FMS}' bad='${W21_T_BAD_FMS}' ovr='${W21_T_OVR}')"
fi

# 21q-3: `rev_exit_heavy_countdown` off-by-1 fix — exact production block extracted from
#        `drive-diag.sh` MUST NOT decrement/fire on the Reverse-exit tick itself!
awk '
    /^    if \[ "\$cur_rev" != "\$prev_rev" \]; then$/ { p = 1 }
    p { print }
    p && /^    fi$/ { exit }
' "${INIT_DIR}/drive-diag.sh" > "${W21_DIR}/rev-block.sh"

W21_REV_OUT=$(sh -c '
    step_rev() {
        cur_rev="$1"
        force_flush=0
        . "'"${W21_DIR}/rev-block.sh"'"
    }
    capture_heavy_snapshot() { fired=$((fired + 1)); }
    _reset_wifi_1hz_prev() { :; }

    # Sub-case 1: DELAY=1 -> exit tick arms countdown=1 (fired=0); next calm tick fires (fired=1)!
    REV_EXIT_HEAVY_DELAY_TICKS=1
    prev_rev=1; rev_exit_heavy_done=0; rev_exit_heavy_countdown=0; fired=0
    step_rev 0; c1_t0="$rev_exit_heavy_countdown:$fired"
    step_rev 0; c1_t1="$rev_exit_heavy_countdown:$fired"
    # Second Reverse cycle must stay strictly 1-shot (fired stays 1)
    step_rev 1; step_rev 0; step_rev 0; c1_t2="$rev_exit_heavy_countdown:$fired"

    # Sub-case 2: DELAY=2 -> exit tick=2/0, +1 tick=1/0, +2 ticks=0/1
    REV_EXIT_HEAVY_DELAY_TICKS=2
    prev_rev=1; rev_exit_heavy_done=0; rev_exit_heavy_countdown=0; fired=0
    step_rev 0; c2_t0="$rev_exit_heavy_countdown:$fired"
    step_rev 0; c2_t1="$rev_exit_heavy_countdown:$fired"
    step_rev 0; c2_t2="$rev_exit_heavy_countdown:$fired"

    # Sub-case 3: Re-entering Reverse mid-countdown cancels cleanly without firing
    REV_EXIT_HEAVY_DELAY_TICKS=2
    prev_rev=1; rev_exit_heavy_done=0; rev_exit_heavy_countdown=0; fired=0
    step_rev 0; step_rev 0; step_rev 1; c3="$rev_exit_heavy_countdown:$fired"

    printf "%s %s %s | %s %s %s | %s\n" "$c1_t0" "$c1_t1" "$c1_t2" "$c2_t0" "$c2_t1" "$c2_t2" "$c3"
')
if [ "$W21_REV_OUT" = "1:0 0:1 0:1 | 2:0 1:0 0:1 | 0:0" ] \
    && grep -Fq 'elif [ "$cur_rev" -eq 0 ] && [ "$rev_exit_heavy_countdown" -gt 0 ]; then' "${DIAG_ALL[@]}"; then
    pass "Wave 21A rev_exit_heavy_countdown off-by-1 fix (21q-3): DELAY=1/2 waits full ticks after exit, cancels on Reverse re-entry, and stays 1-shot"
else
    fail "Wave 21A rev_exit_heavy_countdown off-by-1 fix (21q-3): unexpected sequence '${W21_REV_OUT}'"
fi

# ---------------------------------------------------------------------------
# 21r (Wave 23D): Golden IRQ Affinity (`mmc1` co-located with `wl12xx` on CPU0,
#                 `coda`/`vdoa`/`gpu`/`imx_drm` on CPU1) + Zero-Fork `wl12xx`
#                 kworker `renice -n -20` Behavioral & Static Invariant Gate
# WARNING: NEVER alter IRQ affinity or Wi-Fi kworker scheduling without a
# single-variable live Mazda i.MX6Q + WL1285Q silicon A/B proof receipt!
# ---------------------------------------------------------------------------
W23_DIR="${TMP_ROOT}/w23d-irq"
W23_PROC="${W23_DIR}/proc"
mkdir -p "${W23_DIR}/bin" \
    "${W23_PROC}/irq/156" "${W23_PROC}/irq/281" "${W23_PROC}/irq/282" \
    "${W23_PROC}/irq/283" "${W23_PROC}/irq/285" "${W23_PROC}/irq/291" \
    "${W23_PROC}/irq/300" "${W23_PROC}/irq/301" \
    "${W23_PROC}/42" "${W23_PROC}/77" "${W23_PROC}/88" "${W23_PROC}/156" "${W23_PROC}/999"

cat > "${W23_PROC}/interrupts" << 'W23_IRQ_EOF'
           CPU0       CPU1
156:       4608          0  gpio-mxc   1 Level     wl12xx
281:          0       1988  GIC-0  44 Level     coda-video
282:          0       1988  GIC-0  50 Level     vdoa
283:          0       3581  GIC-0  41 Level     130000.gpu
285:      95000          0  GIC-0  55 Level     mmc1
291:       4196          0  GIC-0  38 Level     imx_drm
300:        910          0  GIC-0  58 Level     2020000.serial
301:       2200          0  GIC-0  63 Level     200c000.spi
W23_IRQ_EOF
for _n in 156 281 282 283 285 291 300 301; do
    printf '0\n' > "${W23_PROC}/irq/${_n}/smp_affinity"
done
printf 'kworker/R-wl12xx_wq\n' > "${W23_PROC}/42/comm"
printf 'wl12xx_helper\n' > "${W23_PROC}/77/comm"
printf 'mzd-guest\n' > "${W23_PROC}/88/comm"
printf 'irq/156-wl12xx\n' > "${W23_PROC}/156/comm"
printf 'wl12xx_symlink_decoy\n' > "${W23_DIR}/decoy-comm"
ln -s "${W23_DIR}/decoy-comm" "${W23_PROC}/999/comm"

cat > "${W23_DIR}/bin/renice" << 'W23_RENICE_EOF'
#!/bin/sh
printf 'RENICE %s\n' "$*" >> "$W23_RENICE_LOG"
exit 0
W23_RENICE_EOF
chmod +x "${W23_DIR}/bin/renice"

W23_IRQ_FN="${W23_DIR}/apply_irq_affinity.sh"
awk '/^apply_irq_affinity\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh" > "$W23_IRQ_FN"

W23_RENICE_LOG="${W23_DIR}/renice.log"
: > "$W23_RENICE_LOG"
PATH="${W23_DIR}/bin:${PATH}" W23_RENICE_LOG="$W23_RENICE_LOG" \
    sh -c ". '${W23_IRQ_FN}'; apply_irq_affinity '${W23_PROC}'"

W23_CPU1_LINE=$(grep 'echo 2 >' "$W23_IRQ_FN" | head -n 1 || true)
W23_CPU0_LINE=$(grep 'echo 1 >' "$W23_IRQ_FN" | head -n 1 || true)

if printf '%s\n' "$W23_CPU1_LINE" | grep -Fq '*coda*|*vdoa*|*2040000*|*etnaviv*|*gpu*|*imx_drm*' \
    && ! printf '%s\n' "$W23_CPU1_LINE" | grep -Eq '\*mmc1\*|\*wl12\*' \
    && printf '%s\n' "$W23_CPU0_LINE" | grep -Fq '*mmc1*|*2020000*|*200c000*' \
    && [ "$(cat "${W23_PROC}/irq/156/smp_affinity")" = "0" ] \
    && [ "$(cat "${W23_PROC}/irq/285/smp_affinity")" = "1" ] \
    && [ "$(cat "${W23_PROC}/irq/300/smp_affinity")" = "1" ] \
    && [ "$(cat "${W23_PROC}/irq/301/smp_affinity")" = "1" ] \
    && [ "$(cat "${W23_PROC}/irq/281/smp_affinity")" = "2" ] \
    && [ "$(cat "${W23_PROC}/irq/282/smp_affinity")" = "2" ] \
    && [ "$(cat "${W23_PROC}/irq/283/smp_affinity")" = "2" ] \
    && [ "$(cat "${W23_PROC}/irq/291/smp_affinity")" = "2" ] \
    && grep -Fqx 'RENICE -n -20 42' "$W23_RENICE_LOG" \
    && grep -Fqx 'RENICE -n -20 77' "$W23_RENICE_LOG" \
    && ! grep -Fq '88' "$W23_RENICE_LOG" \
    && ! grep -Fq '156' "$W23_RENICE_LOG" \
    && ! grep -Fq '999' "$W23_RENICE_LOG" \
    && ! grep -Eq '\bps\b|\bawk\b' "$W23_IRQ_FN"; then
    pass "Wave 23D Golden IRQ Invariant (21r): mmc1 co-located on CPU0 (echo 1) with 2020000/200c000 (never CPU1), coda/vdoa/gpu/imx_drm on CPU1 (echo 2), and zero-fork wl12xx*/wl12xx_wq renice -n -20 verified"
else
    fail "Wave 23D Golden IRQ Invariant (21r): failed (irq156=$(cat "${W23_PROC}/irq/156/smp_affinity") irq285=$(cat "${W23_PROC}/irq/285/smp_affinity") irq281=$(cat "${W23_PROC}/irq/281/smp_affinity") renice='$(tr '\n' ';' < "$W23_RENICE_LOG")')"
fi

# ---------------------------------------------------------------------------
# 21s (Wave 25/25B): T=0 Instant Backup Camera Startup (`launch_camera` decoupled
#                    from `launch_alsa`, spawned in Step 1a at `nice +10` BEFORE
#                    `guest_warmed`, uses `lib-boot-fast.sh` ONLY — ZERO
#                    `ensure_full_runtime_lib`, ZERO `amixer`/`i2cdump`/`media-ctl -p`)
# ---------------------------------------------------------------------------
W25_CAM_FN="${TMP_ROOT}/w25-launch-camera.sh"
W25_ALSA_FN="${TMP_ROOT}/w25-launch-alsa.sh"
awk '/^launch_camera\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh" > "$W25_CAM_FN"
awk '/^launch_alsa\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh" > "$W25_ALSA_FN"
W25_FIRST_CAM_CALL=$(grep -n '^launch_camera 10 &$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25_FIRST_ALSA_CALL=$(grep -n '^launch_alsa &$' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25_GUEST_GATE_LN=$(grep -n '^[[:space:]]*wait_for_guest_first_frame ' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)

W25_CAM_CODE=$(grep -Ev '^[[:space:]]*#' "$W25_CAM_FN" || true)
W25_ALSA_CODE=$(grep -Ev '^[[:space:]]*#' "$W25_ALSA_FN" || true)

if [ -s "$W25_CAM_FN" ] && [ -s "$W25_ALSA_FN" ] \
    && [ -n "$W25_FIRST_CAM_CALL" ] && [ -n "$W25_FIRST_ALSA_CALL" ] && [ -n "$W25_GUEST_GATE_LN" ] \
    && [ "$W25_FIRST_CAM_CALL" -lt "$W25_GUEST_GATE_LN" ] \
    && [ "$W25_FIRST_ALSA_CALL" -gt "$W25_GUEST_GATE_LN" ] \
    && ! printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'ensure_full_runtime_lib' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'renice_self_low_prio' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'run_at_nice "$_cam_nice"' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq '/run/mzd/reverse-early' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'configure_camera_media_pipeline auto /usr/bin/media-ctl "$cam_mode_out"' \
    && printf '%s\n' "$W25_CAM_CODE" | grep -Fq 'boot_stage "mzd_cam_spawned"' \
    && ! printf '%s\n' "$W25_CAM_CODE" | grep -Eq 'amixer|ensure_codec_mclk_oscillating|i2cdump|media-ctl -p|usleep 1000000' \
    && printf '%s\n' "$W25_ALSA_CODE" | grep -Fq 'ensure_codec_mclk_oscillating' \
    && ! printf '%s\n' "$W25_ALSA_CODE" | grep -Fq 'mzd-cam'; then
    pass "Wave 25/25B T=0 backup camera launch (21s): launch_camera decoupled from ALSA, zero lib-runtime parse, nice +10 non-Reverse (nice 0 on reverse-early), pre-guest-warmed (line ${W25_FIRST_CAM_CALL} < ${W25_GUEST_GATE_LN} < alsa ${W25_FIRST_ALSA_CALL})"
else
    fail "Wave 25/25B T=0 backup camera launch (21s): failed (cam_ln=${W25_FIRST_CAM_CALL:-?} gate_ln=${W25_GUEST_GATE_LN:-?} alsa_ln=${W25_FIRST_ALSA_CALL:-?})"
fi

# ---------------------------------------------------------------------------
# 21t (Wave 25B): Boot Timing Recovery (A1 standalone lib-boot-fast camera +
#                 nice 0 promotion, A2 early radio nice 0, A3 behavioral
#                 wait_for_guest_first_frame on_ready_hook overlapping p4 RW +
#                 dbus + bluetoothd with guest-ready -> guest-warmed!)
# ---------------------------------------------------------------------------
W25B_DIR="${TMP_ROOT}/w25b"
mkdir -p "${W25B_DIR}/cam" "${W25B_DIR}/hook-gr" "${W25B_DIR}/hook-rev" "${W25B_DIR}/hook-mid" "${W25B_DIR}/hook-sym"

# 21t-1 (A1): Standalone lib-boot-fast.sh (NO lib-runtime.sh!) runs configure_camera_media_pipeline,
#             and promote_camera_nice0 promotes mzd-cam on BOTH Reverse & guest_warmed (all boot modes).
cat > "${W25B_DIR}/cam/mock-media-ctl.sh" << 'W25B_MCTL'
#!/bin/sh
if [ "$1" = "-p" ]; then
    echo "- entity 1: adv7182 1-0020 (1 pad)"
fi
exit 0
W25B_MCTL
chmod +x "${W25B_DIR}/cam/mock-media-ctl.sh"
W25B_CAM_FAST_OUT=$(sh -c ". '${INIT_DIR}/lib-boot-fast.sh'; configure_camera_media_pipeline auto '${W25B_DIR}/cam/mock-media-ctl.sh' '${W25B_DIR}/cam/mode'" 2>&1)
W25B_CAM_FAST_RC=$?
W25B_CAM_FAST_MODE=$(cat "${W25B_DIR}/cam/mode" 2>/dev/null || true)
W25B_PROM_CAM_FN=$(awk '/^promote_camera_nice0\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh")
W25B_POST_GATE_PROM_CAM=$(awk -v min="${W25_GUEST_GATE_LN:-0}" 'NR > min && /^promote_camera_nice0$/ { print NR; exit }' "${INIT_DIR}/init")
if [ "$W25B_CAM_FAST_RC" -eq 0 ] \
    && [ "$W25B_CAM_FAST_MODE" = "weave_30i" ] \
    && printf '%s\n' "$W25B_CAM_FAST_OUT" | grep -Fq 'CAMERA_PIPELINE_MODE: mode=weave_30i' \
    && printf '%s\n' "$W25B_PROM_CAM_FN" | grep -Fq '/run/mzd-init/mzd-cam.pid' \
    && printf '%s\n' "$W25B_PROM_CAM_FN" | grep -Fq '/run/mzd-init/supervise-mzd-cam.pid' \
    && [ -n "$W25B_POST_GATE_PROM_CAM" ]; then
    pass "Wave 25B A1 camera fast-path (21t-1): configure_camera_media_pipeline runs standalone from lib-boot-fast.sh (0 lib-runtime parse) and promote_camera_nice0 runs unconditionally post-gate"
else
    fail "Wave 25B A1 camera fast-path (21t-1): failed (rc=${W25B_CAM_FAST_RC} mode='${W25B_CAM_FAST_MODE}' out='${W25B_CAM_FAST_OUT}' prom_ln=${W25B_POST_GATE_PROM_CAM:-?})"
fi

# 21t-2 (A2): Step 1a early radio (`MZD_EARLY_RADIO=1`) spawns Wi-Fi AP & cprxd at `nice 0`
#             (zero `nice +5` calls left in Step 1a), while `mzd-vpu` and non-Reverse `launch_camera` stay `nice +10`.
W25B_STEP1A=$(awk '/^launch_vpu$/{p=1} p{print} /^stage_mesa_shader_cache_tmpfs/{exit}' "${INIT_DIR}/init")
if printf '%s\n' "$W25B_STEP1A" | grep -Fq 'start_wifi_ap_stack 0 &' \
    && printf '%s\n' "$W25B_STEP1A" | grep -Fq 'launch_mzd_services 0' \
    && ! printf '%s\n' "$W25B_STEP1A" | grep -Fq 'start_wifi_ap_stack 5' \
    && ! printf '%s\n' "$W25B_STEP1A" | grep -Fq 'launch_mzd_services 5' \
    && printf '%s\n' "$W25B_STEP1A" | grep -Fq 'launch_camera 10 &'; then
    pass "Wave 25B A2 early radio nice 0 (21t-2): Step 1a spawns hostapd/udhcpd & cprxd at nice 0 (0 nice +5 starvation) while keeping launch_camera at nice +10"
else
    fail "Wave 25B A2 early radio nice 0 (21t-2): Step 1a nice levels mismatch"
fi

# 21t-3 (A3/Wave 25C): Behavioral `wait_for_guest_first_frame` `on_ready_hook` test (standalone `lib-boot-fast.sh`):
#             (a) guest-ready fires hook IMMEDIATELY BEFORE guest-warmed while continuing to hold until guest-warmed,
#             (b) reverse-early fires hook immediately with reveal_hold_ms=0,
#             (c) mid-reveal reverse fires guest_ready then reverse_during_reveal <= 25 ms,
#             (d) symlinked guest-ready / timeout NEVER fires hook,
#             (e) /init wires `on_guest_first_frame_ready` (ONLY RO `launch_dbus` + Reverse camera promotion;
#                 ZERO `p4 remount,rw` during `guest-ready -> guest-warmed`!), while `launch_p4_rw_promotion 0`
#                 (early radio) / `150000` (unpaired), `launch_bluetooth_stack_async`, `hwclock`, `settle-boot`,
#                 `launch_alsa`, and `drive-diag.sh` remain strictly post-guest-warmed!
: > "${W25B_DIR}/hook-gr/ready"
( sleep 0.08; : > "${W25B_DIR}/hook-gr/warmed" ) &
W25B_GR_BG=$!
W25B_GR_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() {
        _w=0
        [ -f '${W25B_DIR}/hook-gr/warmed' ] && _w=1
        printf 'HOOK:%s:warmed=%d\n' \"\$1\" \"\$_w\"
    }
    wait_for_guest_first_frame '${W25B_DIR}/hook-gr/ready' '${W25B_DIR}/hook-gr/healthy' '${W25B_DIR}/hook-gr/rev' 4 400000 '${W25B_DIR}/hook-gr/warmed' _h
" 2>&1)
wait "$W25B_GR_BG" 2>/dev/null || true

: > "${W25B_DIR}/hook-rev/rev"
W25B_REV_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() { printf 'HOOK:%s\n' \"\$1\"; }
    wait_for_guest_first_frame '${W25B_DIR}/hook-rev/ready' '${W25B_DIR}/hook-rev/healthy' '${W25B_DIR}/hook-rev/rev' 4 400000 '${W25B_DIR}/hook-rev/warmed' _h
" 2>&1)

: > "${W25B_DIR}/hook-mid/ready"
( sleep 0.05; : > "${W25B_DIR}/hook-mid/rev" ) &
W25B_MID_BG=$!
W25B_MID_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() { printf 'HOOK:%s\n' \"\$1\"; }
    wait_for_guest_first_frame '${W25B_DIR}/hook-mid/ready' '${W25B_DIR}/hook-mid/healthy' '${W25B_DIR}/hook-mid/rev' 4 400000 '${W25B_DIR}/hook-mid/warmed' _h
" 2>&1)
wait "$W25B_MID_BG" 2>/dev/null || true

ln -s /dev/null "${W25B_DIR}/hook-sym/ready"
W25B_SYM_RC=0
W25B_SYM_OUT=$(sh -c "
    . '${INIT_DIR}/lib-boot-fast.sh'
    _h() { printf 'HOOK:%s\n' \"\$1\"; }
    wait_for_guest_first_frame '${W25B_DIR}/hook-sym/ready' '${W25B_DIR}/hook-sym/healthy' '${W25B_DIR}/hook-sym/rev' 1 50000 '${W25B_DIR}/hook-sym/warmed' _h
" 2>&1) || W25B_SYM_RC=$?

W25B_HOOK_FN=$(awk '/^on_guest_first_frame_ready\(\)/{p=1} p{print} p && /^\}$/{exit}' "${INIT_DIR}/lib-init-subsystems.sh")
W25B_HOOK_CODE=$(printf '%s\n' "$W25B_HOOK_FN" | grep -Ev '^[[:space:]]*#' || true)
W25B_HWCLOCK_LN=$(grep -n 'hwclock -s' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25B_SETTLE_LN=$(grep -n 'settle-boot\.sh' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
W25B_DIAG_LN=$(grep -n '"\$INIT_DIR/drive-diag\.sh"' "${INIT_DIR}/init" | head -n 1 | cut -d: -f1)
if printf '%s\n' "$W25B_GR_OUT" | grep -Fq 'HOOK:guest_ready:warmed=0' \
    && printf '%s\n' "$W25B_GR_OUT" | grep -Fq 'reason=guest_warmed' \
    && printf '%s\n' "$W25B_REV_OUT" | grep -Fq 'HOOK:reverse_early' \
    && printf '%s\n' "$W25B_REV_OUT" | grep -Fq 'reason=reverse_early wait_ms=0 reveal_hold_ms=0' \
    && printf '%s\n' "$W25B_MID_OUT" | grep -Fq 'HOOK:guest_ready' \
    && printf '%s\n' "$W25B_MID_OUT" | grep -Fq 'HOOK:reverse_during_reveal' \
    && printf '%s\n' "$W25B_MID_OUT" | grep -Fq 'reason=reverse_during_reveal' \
    && [ "$W25B_SYM_RC" -ne 0 ] && ! printf '%s\n' "$W25B_SYM_OUT" | grep -Fq 'HOOK:' \
    && grep -Fq 'wait_for_guest_first_frame /run/mzd/guest-ready /run/mzd/healthy /run/mzd/reverse-early 48 1100000 /run/mzd/guest-warmed on_guest_first_frame_ready' "${INIT_ALL[@]}" \
    && printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'promote_camera_nice0' \
    && printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'launch_dbus' \
    && ! printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'launch_p4_rw_promotion' \
    && ! printf '%s\n' "$W25B_HOOK_CODE" | grep -Fq 'launch_bluetooth_stack_async' \
    && [ -n "$W25B_HWCLOCK_LN" ] && [ "$W25B_HWCLOCK_LN" -gt "$W25_GUEST_GATE_LN" ] \
    && [ -n "$W25B_SETTLE_LN" ] && [ "$W25B_SETTLE_LN" -gt "$W25_GUEST_GATE_LN" ] \
    && [ -n "$W25B_DIAG_LN" ] && [ "$W25B_DIAG_LN" -gt "$W25_GUEST_GATE_LN" ]; then
    pass "Wave 25B/25C guest-ready RO dbus hook (21t-3): hook fires early RO dbus + Reverse nice-0 before guest-warmed, never triggers p4 remount,rw during reveal, rejects symlinks, and keeps Step 4c-5 strictly post-guest-warmed"
else
    fail "Wave 25B/25C guest-ready RO dbus hook (21t-3): failed (gr='${W25B_GR_OUT}' rev='${W25B_REV_OUT}' mid='${W25B_MID_OUT}' sym_rc=${W25B_SYM_RC} sym='${W25B_SYM_OUT}')"
fi

