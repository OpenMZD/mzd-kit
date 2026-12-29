#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — PID-1 Subsystem Launchers (IRQ Affinity, VPU, D-Bus, ALSA, Camera, Services, Frame-1).

# Dual-core IRQ affinity (empirically verified golden split):
# - CPU1 (mask 2): media/decode/display fast path (CODA960 VPU + VDOA + GPU + `imx_drm` VSync).
# - CPU0 (mask 1): Wi-Fi SDIO (`mmc1` IRQ 285 co-located with chained `gpio-mxc` `wl12xx` IRQ 156
#   to cut cross-CPU IPI2 -91% / IPI3 -70% / clump4 -56%) + HAL/LVDS/VIP (`2020000.serial`, `200c000.spi`).
# Also elevates `wl12xx*` / `*wl12xx_wq*` kernel workqueues (`renice -n -20`) via a zero-fork
# `/proc/[0-9]*/comm` scan (no `ps`/`awk` subprocesses).
# Usage: apply_irq_affinity [proc_root]
apply_irq_affinity() {
    _irq_proc="${1:-/proc}"
    if [ -r "${_irq_proc}/interrupts" ]; then
        while read -r irq_col rest; do
            irq_num="${irq_col%:}"
            case "$irq_num" in [0-9]*)
                case "$rest" in
                    *coda*|*vdoa*|*2040000*|*etnaviv*|*gpu*|*imx_drm*) echo 2 > "${_irq_proc}/irq/${irq_num}/smp_affinity" 2>/dev/null || true ;;
                    *mmc1*|*2020000*|*200c000*) echo 1 > "${_irq_proc}/irq/${irq_num}/smp_affinity" 2>/dev/null || true ;;
                esac
            ;; esac
        done < "${_irq_proc}/interrupts"
    fi
    if command -v renice >/dev/null 2>&1; then
        for _comm_path in "${_irq_proc}"/[0-9]*/comm; do
            [ -f "$_comm_path" ] && [ ! -L "$_comm_path" ] && [ -r "$_comm_path" ] || continue
            IFS= read -r _comm < "$_comm_path" 2>/dev/null || continue
            case "$_comm" in
                wl12xx*|*wl12xx_wq*)
                    _pid="${_comm_path#${_irq_proc}/}"
                    _pid="${_pid%/comm}"
                    renice -n -20 "$_pid" >/dev/null 2>&1 || true
                    ;;
            esac
        done
    fi
}

# Idempotent RAM-first VPU daemon launch: runs pre-reveal right alongside `mzdd` (~0.60 s)
# at reduced scheduling priority (+10 nice) so CODA960's ~409 ms CMA buffer prewarm finishes
# completely BEFORE `mzd-guest` opens DRM/EGL (~1.25 s) and reveals backlight (~2.18 s),
# eliminating post-reveal `cma_mutex` / DMABUF-import boot stutters (zero `p4` RW dependency!).
launch_vpu() {
    if [ -x /usr/bin/mzd-vpu ] && [ ! -L /usr/bin/mzd-vpu ] && mkdir /run/mzd-init/vpu.lock 2>/dev/null; then
        boot_stage "vpu_daemon_spawned"
        run_low_prio "$INIT_DIR/supervise.sh" mzd-vpu /tmp/vpu-daemon.log 1048576 -- \
            /usr/bin/mzd-vpu --video-sock /run/mzd/video.sock --stream-sock /run/mzd/vpu-stream.sock &
    fi
}

# Idempotent system D-Bus launch (RAM-resident at normal nice 0 so BlueZ/cprxd IPC never
# starves behind batch nice +10 jobs while mzd-guest stays strictly higher priority at nice -5).
launch_dbus() {
    if [ -x /usr/bin/dbus-daemon ] && mkdir /run/mzd-init/dbus.lock 2>/dev/null; then
        /usr/bin/dbus-daemon --system --nofork >/tmp/dbus.log 2>&1 &
    fi
}

# Belt-and-suspenders live hardware verification of TI TLV320AIC310x 12 MHz MCLK on NANDF_CS2
# (IOMUXC 0x020e02ec ALT4 = CCM_CLKO2, GPIO6_PSR 0x020b0008 bit 15).
# If i.MX6Q rev 1.2 CCM_CCOSR CLKO2_DIV=/2 ever latches flatline HIGH/LOW (e.g. older kernel or
# silicon glitch), performs the gated DIV=/1 (24 MHz) -> DIV=/2 (12 MHz) reset while preserving
# CCM_CCOSR bits [15:0] (CLKO1 = 32.768 kHz WL1285Q SLOW_CLK) untouched and restores NANDF_CS2 MUX.
ensure_codec_mclk_oscillating() {
    _dm="${MZD_MCLK_DEVMEM_CMD:-}"
    if [ -z "$_dm" ]; then
        [ -c /dev/mem ] && command -v devmem >/dev/null 2>&1 || return 0
        _dm="devmem"
    fi

    _orig_mux=$("$_dm" 0x020e02ec 32 2>/dev/null || true)
    case "$_orig_mux" in
        0x[0-9a-fA-F]*) ;;
        *) return 0 ;;
    esac
    # Only verify/recover when NANDF_CS2 is muxed to ALT4 (CCM_CLKO2).
    if [ $(( _orig_mux & 7 )) -ne 4 ]; then
        return 0
    fi

    _sion_mux=$(printf '0x%08x' $(( _orig_mux | 0x10 )))
    "$_dm" 0x020e02ec 32 "$_sion_mux" >/dev/null 2>&1 || return 0

    _mclk_attempt=0
    _m0=0
    _m1=0
    while [ "$_mclk_attempt" -le 2 ]; do
        _m0=0
        _m1=0
        _k=0
        while [ "$_k" -lt 16 ]; do
            _psr=$("$_dm" 0x020b0008 32 2>/dev/null || echo 0x0)
            case "$_psr" in
                0x[0-9a-fA-F]*)
                    if [ $(( _psr & 0x8000 )) -ne 0 ]; then
                        _m1=$(( _m1 + 1 ))
                    else
                        _m0=$(( _m0 + 1 ))
                    fi
                    ;;
            esac
            _k=$(( _k + 1 ))
        done

        if [ "$_m0" -gt 0 ] && [ "$_m1" -gt 0 ]; then
            "$_dm" 0x020e02ec 32 "$_orig_mux" >/dev/null 2>&1 || true
            if [ "$_mclk_attempt" -eq 0 ]; then
                init_log "MCLK_CLKO2_OK: m0=${_m0} m1=${_m1} recovered=0"
            else
                init_log "MCLK_CLKO2_RECOVERED: m0=${_m0} m1=${_m1} attempt=${_mclk_attempt}"
            fi
            return 0
        fi

        _mclk_attempt=$(( _mclk_attempt + 1 ))
        [ "$_mclk_attempt" -le 2 ] || break

        _ccosr=$("$_dm" 0x020c4060 32 2>/dev/null || true)
        case "$_ccosr" in
            0x[0-9a-fA-F]*)
                _low16=$(( _ccosr & 0xffff ))
                _c_div1_off=$(printf '0x%08x' $(( _low16 | 0x000e0000 )))
                _c_div1_on=$(printf '0x%08x' $(( _low16 | 0x010e0000 )))
                _c_div2_off=$(printf '0x%08x' $(( _low16 | 0x002e0000 )))
                _c_div2_on=$(printf '0x%08x' $(( _low16 | 0x012e0000 )))
                "$_dm" 0x020c4060 32 "$_c_div1_off" >/dev/null 2>&1 || true
                usleep 1000 2>/dev/null || true
                "$_dm" 0x020c4060 32 "$_c_div1_on" >/dev/null 2>&1 || true
                usleep 2000 2>/dev/null || true
                "$_dm" 0x020c4060 32 "$_c_div2_off" >/dev/null 2>&1 || true
                usleep 1000 2>/dev/null || true
                "$_dm" 0x020c4060 32 "$_c_div2_on" >/dev/null 2>&1 || true
                usleep 1000 2>/dev/null || true
                ;;
        esac
    done

    "$_dm" 0x020e02ec 32 "$_orig_mux" >/dev/null 2>&1 || true
    _final_ccosr=$("$_dm" 0x020c4060 32 2>/dev/null || echo unknown)
    init_log "MCLK_CLKO2_FAIL: m0=${_m0} m1=${_m1} ccosr=${_final_ccosr}"
    return 0
}

# Idempotent ALSA codec MCLK verify + mixer unmute (runs async post-warmed, NEVER blocks camera/Wi-Fi/BT!).
launch_alsa() {
    if [ -e /dev/snd/controlC0 ] && [ -x /usr/bin/amixer ] && mkdir /run/mzd-init/alsa.lock 2>/dev/null; then
        ensure_codec_mclk_oscillating
        /usr/bin/amixer -D hw:0 sset "PCM" 127 >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 sset "Left DAC Mux" "DAC_L1" >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 sset "Right DAC Mux" "DAC_R1" >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 sset "Left Line Mixer DACL1" on >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 sset "Right Line Mixer DACR1" on >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 sset "Line DAC" 118 unmute >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 sset "Line" 4 unmute >/dev/null 2>&1 || true
        # Stock Mazda 74.00.324A mic capture gain: 0 dB PGA (reg 0x0f/0x10=0x00, vs Linux default +16 dB)
        # with LINE1L/LINE1R capture path explicitly unmuted & routed for CarPlay Siri / voice calls.
        /usr/bin/amixer -D hw:0 cset "name='PGA Capture Volume'" 0,0 >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 cset "name='PGA Capture Switch'" on,on >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 cset "name='Left PGA Mixer Line1L Switch'" on >/dev/null 2>&1 || true
        /usr/bin/amixer -D hw:0 cset "name='Right PGA Mixer Line1R Switch'" on >/dev/null 2>&1 || true
    fi
}

# Promote early `nice +10` backup camera supervisor & daemon (`mzd-cam`) immediately to
# normal `nice 0` on `/run/mzd/reverse-early` (FMVSS 111) or `guest_warmed`.
promote_camera_nice0() {
    # shellcheck disable=SC2046
    promote_pids_nice0 \
        /run/mzd-init/mzd-cam.pid \
        /run/mzd-init/supervise-mzd-cam.pid \
        $(pidof mzd-cam 2>/dev/null || true)
}

# Idempotent FMVSS 111 backup camera pipeline + mzd-cam daemon (spawned early in
# Step 1a using `lib-boot-fast.sh` ONLY — ZERO `ensure_full_runtime_lib` parse at T=0! Runs at
# `nice +10` on non-Reverse boots so `media-ctl` never contends with `wlcore`/`hostapd`/`cprxd`
# or `mzd-guest`, runs at `nice 0` immediately if `/run/mzd/reverse-early` or `guest-warmed-done`
# already exists, and is promoted to `nice 0` within `<= 25 ms` on Reverse or `guest_warmed`).
# Optional arg `$1`: nice level (`0` normal default, or `10` for Step 1a non-Reverse launch).
launch_camera() {
    _cam_nice="${1:-0}"
    if [ -x /usr/bin/media-ctl ] && [ -x /usr/bin/mzd-cam ] && [ ! -L /usr/bin/mzd-cam ] && [ -c /dev/video6 ] \
        && mkdir /run/mzd-init/cam.lock 2>/dev/null; then
        if [ "$_cam_nice" != "0" ] \
            && { { [ -f /run/mzd/reverse-early ] && [ ! -L /run/mzd/reverse-early ]; } \
                || { [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; }; }; then
            _cam_nice=0
        fi
        # Configure IPU2 VDIC 60p hardware deinterlacer (CSI1 -> VDIC -> IC_PRP -> IC_PRPVF -> /dev/video6)
        # with 100% automatic fail-safe fallback to proven zero-roll CSI1 -> IC_PRP -> IC_PRPVF weave 30i
        # if MZD_CAM_VDIC=0, ipu2_vdic is absent, or any link/format/verification step fails.
        cam_mode_out=/run/mzd-init/camera-pipeline-mode
        if [ "$_cam_nice" != "0" ]; then
            cam_pipe_line=$(renice_self_low_prio; configure_camera_media_pipeline auto /usr/bin/media-ctl "$cam_mode_out" 2>&1 || true)
        else
            cam_pipe_line=$(configure_camera_media_pipeline auto /usr/bin/media-ctl "$cam_mode_out" 2>&1 || true)
        fi
        if [ -n "$cam_pipe_line" ]; then
            echo "$cam_pipe_line"
            printf '%s\n' "$cam_pipe_line" >> /tmp/v4l2_cam.log 2>&1
        fi
        # ADV7182 diff-CVBS (0x00=0x0E, 0x52..0x60=0xB0), exact Stock Mazda BT.656-4 (0x04=0xD5, 0x31=0x02, 0xE5=0x25, 0xE6=0x4F),
        # pure black free-run (0x0C=0x02, 0x0D=0x88), and 0xF4=0x00 are owned exclusively by the
        # kernel adv7180 driver (patch 0012 + DTS adi,force-bt656-4 & adi,default-input=<0x0e>);
        # ZERO raw userspace i2cset writes and ZERO competing i2cdump / media-ctl -p calls during lock.
        # Re-check Reverse / guest-warmed right before launching mzd-cam so a race where either
        # arrived mid-pipeline spawns mzd-cam directly at normal `nice 0`.
        if [ "$_cam_nice" != "0" ] \
            && { { [ -f /run/mzd/reverse-early ] && [ ! -L /run/mzd/reverse-early ]; } \
                || { [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; }; }; then
            _cam_nice=0
        fi
        if [ "$_cam_nice" = "0" ]; then
            MZD_CAM_MODE_FILE="$cam_mode_out" MZD_CAMERA_DIAGNOSTICS="${MZD_CAMERA_DIAGNOSTICS:-0}" "$INIT_DIR/supervise.sh" mzd-cam /tmp/v4l2_cam.log 1048576 -- \
                /usr/bin/mzd-cam --camera-sock /run/mzd/camera.sock /dev/video6 &
        else
            MZD_CAM_MODE_FILE="$cam_mode_out" MZD_CAMERA_DIAGNOSTICS="${MZD_CAMERA_DIAGNOSTICS:-0}" run_at_nice "$_cam_nice" "$INIT_DIR/supervise.sh" mzd-cam /tmp/v4l2_cam.log 1048576 -- \
                /usr/bin/mzd-cam --camera-sock /run/mzd/camera.sock /dev/video6 &
            if { [ -f /run/mzd/reverse-early ] && [ ! -L /run/mzd/reverse-early ]; } \
                || { [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; }; then
                promote_camera_nice0
            fi
        fi
        boot_stage "mzd_cam_spawned"
    fi
}

# Resolve and persist shared Wi-Fi WPA2-PSK atomically ONCE (zero hostapd <-> sidecar race).
ensure_shared_wifi_psk() {
    ensure_atomic_wifi_psk /run/mzd-init/wifi-psk "" /run/mzd-init/wifi-psk.lock
}

# Idempotent declarative sidecar runner for composable `mzd-pack` `[[layers]]`
# (e.g., opt-in `cprxd` layer installing `/etc/mzd/services.d/cprxd.sh`).
# Layer-1 `mzd-kit-base` ships `/etc/mzd/services.d` empty and 100% projection-free.
# Optional arg `$1`: nice level (`0` normal default, or `5` during early parallel radio boot
# before `guest_warmed`, promoted back to `0` by `promote_early_radio_nice0`).
launch_mzd_services() {
    _lms_nice="${1:-0}"
    [ -d /etc/mzd/services.d ] || return 0
    for svc_hook in /etc/mzd/services.d/*.sh; do
        [ -f "$svc_hook" ] && [ ! -L "$svc_hook" ] && [ -x "$svc_hook" ] || continue
        svc_name=$(basename "$svc_hook" .sh)
        if mkdir "/run/mzd-init/svc-${svc_name}.lock" 2>/dev/null; then
            _lms_cur_nice="$_lms_nice"
            if [ "$_lms_cur_nice" != "0" ] && [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; then
                _lms_cur_nice=0
            fi
            if [ "$_lms_cur_nice" = "0" ]; then
                # Keep declarative sidecars (e.g. cprxd 100 Hz touch HID/RTSP/BT) at normal priority.
                MZD_INIT_DIR="$INIT_DIR" MZD_RUN_DIR=/run/mzd "$svc_hook" &
            else
                (
                    MZD_INIT_DIR="$INIT_DIR" MZD_RUN_DIR=/run/mzd run_at_nice "$_lms_cur_nice" "$svc_hook" || true
                    if [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; then
                        promote_early_radio_nice0
                    fi
                ) &
            fi
            boot_stage "svc_${svc_name}_spawned"
        fi
    done
    return 0
}

# Promote early steady-state radio & camera daemons (`hostapd`, `udhcpd`, `cprxd`, `mzd-cam`)
# back to normal `nice 0` immediately on `guest_warmed`.
promote_early_radio_nice0() {
    # shellcheck disable=SC2046
    promote_pids_nice0 \
        /run/mzd-init/hostapd.pid \
        /run/mzd-init/udhcpd.pid \
        /run/mzd-init/cprxd.pid \
        /run/mzd-init/supervise-cprxd.pid \
        /run/mzd-init/mzd-cam.pid \
        /run/mzd-init/supervise-mzd-cam.pid \
        $(pidof hostapd udhcpd cprxd mzd-cam 2>/dev/null || true)
}

# Idempotent async `p4` RO -> RW promotion (`promote_p3_persist_rw_async` lives in `lib-boot-fast.sh`!).
# Called strictly AFTER `wait_for_guest_first_frame` (`guest-warmed` / `reverse-early`) so Toshiba
# eMMC's cold `remount,rw` first-write FTL freeze (~1.1 s) NEVER stalls `mzd-guest` asset reads or
# the 60 fps reveal window (`0 ms` delay on paired `MZD_EARLY_RADIO=1` where `hostapd` + `cprxd`
# are already faulted in RAM and RO `dbus` started at `guest-ready`; `150 ms` stagger on
# `MZD_EARLY_RADIO=0` so unpaired `hostapd`/`udhcpd`/`bt-addr` fault in RO first!).
launch_p4_rw_promotion() {
    _p4_delay_us="${1:-150000}"
    if [ "$MZD_P3_PERSIST_ACTIVE" -eq 1 ] && [ "${MZD_P3_PERSIST_DEFERRED_RW:-0}" -eq 1 ] \
        && mkdir /run/mzd-init/p4-rw-promote.lock 2>/dev/null; then
        promote_p3_persist_rw_async "$MZD_PATH_A_DEV" /mnt/p3-persist /run/mzd-init \
            /var/lib/bluetooth /var/lib/greenlight/carplay /var/lib/mzd /var/cache/mesa-shader-cache \
            /proc/mounts "$_p4_delay_us" &
    fi
}

# Callback invoked by `wait_for_guest_first_frame` the instant Frame 1 (`guest_ready`) or
# Reverse (`reverse_early` / `reverse_during_reveal`) fires:
# - Promotes `mzd-cam` to `nice 0` immediately on Reverse (FMVSS 111).
# - On paired `MZD_EARLY_RADIO=1` + `MZD_P3_PERSIST_ACTIVE=1`, starts ONLY 100% read-only
#   `dbus-daemon` at `guest_ready` / `reverse_early` — NEVER `p4 remount,rw`! Keeping `p4` RO
#   until strictly AFTER `guest-warmed` eliminates the ~744 ms eMMC freeze on `mzd-guest` asset
#   reads while keeping `/run/dbus/system_bus_socket` pre-warmed for BlueZ.
on_guest_first_frame_ready() {
    _gfr_reason="$1"
    case "$_gfr_reason" in
        reverse_early|reverse_during_reveal)
            promote_camera_nice0
            ;;
    esac
    if [ "$MZD_EARLY_RADIO" -eq 1 ] && [ "$MZD_P3_PERSIST_ACTIVE" -eq 1 ]; then
        case "$_gfr_reason" in
            guest_ready|reverse_early)
                launch_dbus
                ;;
        esac
    fi
}
