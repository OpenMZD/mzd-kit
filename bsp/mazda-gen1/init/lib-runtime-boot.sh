#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Early Boot Menu, Path A switch_root Handoff & MZB1 Settle Helpers.

# Bounded wait for the Two-Stage `/dev/mmcblk0p4` eMMC data partition on Stage 1 (`#38`) cold boots.
# Stage 1 quiesces uSDHC3 (`CMD0 + RSTA`), so Linux 7's `sdhci-esdhc-imx` probes eMMC
# asynchronously while a compact `slot_initramfs` runs `/init` immediately:
# - Strictly 0 ms fast-path when `MZD_P3_DEV` is set or `/dev/mmcblk0p4` is already present.
# - Never falls back to `/dev/mmcblk0p3` (16 MiB kernel-RO Stage 2 partition).
# - Emits an explicit `PATH_A_DISPATCH_FAIL` log and returns 1 on timeout (fail loud!).
# Usage: wait_for_stage1_data_dev [p4_dev] [max_ticks] [tick_us] [test_allow_nonblock]
wait_for_stage1_data_dev() {
    w_p4="${1:-/dev/mmcblk0p4}"
    w_max_ticks="${2:-${MZD_STAGE1_DEV_WAIT_TICKS:-150}}"
    w_tick_us="${3:-${MZD_STAGE1_DEV_WAIT_US:-20000}}"
    w_allow_nb="${4:-0}"

    if [ -n "${MZD_P3_DEV:-}" ]; then
        printf '%s\n' "$MZD_P3_DEV"
        return 0
    fi
    # 0 ms fast-path when p4 is already enumerated.
    if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
        if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
            printf '%s\n' "$w_p4"
            return 0
        fi
    fi

    w_tick=0
    while [ "$w_tick" -lt "$w_max_ticks" ]; do
        if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
            if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
                printf '%s\n' "$w_p4"
                return 0
            fi
        fi

        w_step=1
        if command -v usleep >/dev/null 2>&1; then
            usleep "$w_tick_us" 2>/dev/null || { sleep 1; w_step=50; }
        elif sleep 0.02 2>/dev/null; then
            w_step=1
        else
            sleep 1
            w_step=50
        fi
        w_tick=$((w_tick + w_step))
    done

    if [ -n "$w_p4" ] && [ ! -L "$w_p4" ]; then
        if [ -b "$w_p4" ] || { [ "$w_allow_nb" = "1" ] && [ -e "$w_p4" ]; }; then
            printf '%s\n' "$w_p4"
            return 0
        fi
    fi

    echo "PATH_A_DISPATCH_FAIL: stage1 timed out waiting for eMMC data partition (${w_p4})" >&2
    return 1
}

# Decide whether background legacy Split-TOOB Live-USB Dev Override (`mzd-boot live-usb-boot --scan-dev`)
# should launch. Strictly disabled on Path A `mmcblk0p3` boots (`p3-booted` present) and on
# `mzd_boot.live_usb=1` boots so leaving an install USB stick plugged in after `path-a-install` /
# `path-a-swap` never hijacks internal boot into Live-USB Try mode!
# Usage: should_run_legacy_live_usb_override [cmdline_file] [run_boot_dir]
should_run_legacy_live_usb_override() {
    sl_cmd="${1:-/proc/cmdline}"
    sl_run="${2:-/run/mzd-boot}"
    if is_path_a_p3_booted "$sl_run"; then
        return 1
    fi
    [ -r "$sl_cmd" ] && [ ! -L "$sl_cmd" ] || return 1
    sl_raw=$(tr '\t\r\n' '   ' < "$sl_cmd" 2>/dev/null || true)
    case " ${sl_raw} " in
        *" mzd.direct_ibc=1 "*|*" greenlight.direct_ibc=1 "*)
            case " ${sl_raw} " in
                *" mzd_boot.live_usb=1 "*) return 1 ;;
                *) return 0 ;;
            esac
            ;;
        *) return 1 ;;
    esac
}

# Preserve embedded Stock 3.0.35 image and stamp post-switch_root guard + booted OS identity
# (`target`, `OS_ID`, `OS_VERSION`, `ROOTFS_TAR_SHA256`) onto writable `/run` BEFORE
# `exec switch_root` wipes the initramfs (P0-1 / P1-2).
# Usage: prepare_p3_switch_root_handoff <stock_toob> <run_boot_dir> <target_name> [os_id] [os_version] [rootfs_tar_sha256]
prepare_p3_switch_root_handoff() {
    psh_stock="$1"
    psh_dir="$2"
    psh_target="$3"
    psh_os_id="${4:-}"
    psh_os_ver="${5:-}"
    psh_rf_sha="${6:-}"
    mkdir -p "$psh_dir" 2>/dev/null || return 1
    if [ -n "$psh_stock" ] && [ -f "$psh_stock" ] && [ ! -L "$psh_stock" ] \
        && [ ! -e "${psh_dir}/ffx00-stock.bin" ]; then
        cp -f "$psh_stock" "${psh_dir}/ffx00-stock.bin.tmp" 2>/dev/null \
            && chmod 444 "${psh_dir}/ffx00-stock.bin.tmp" 2>/dev/null \
            && mv -f "${psh_dir}/ffx00-stock.bin.tmp" "${psh_dir}/ffx00-stock.bin" 2>/dev/null || true
    fi
    {
        printf 'target=%s\n' "$psh_target" || return 1
        if [ -n "$psh_os_id" ]; then
            printf 'OS_ID=%s\n' "$psh_os_id" || return 1
        fi
        if [ -n "$psh_os_ver" ]; then
            printf 'OS_VERSION=%s\n' "$psh_os_ver" || return 1
        fi
        if [ -n "$psh_rf_sha" ]; then
            printf 'ROOTFS_TAR_SHA256=%s\n' "$psh_rf_sha" || return 1
        fi
    } > "${psh_dir}/p3-booted.tmp" 2>/dev/null \
        && mv -f "${psh_dir}/p3-booted.tmp" "${psh_dir}/p3-booted" 2>/dev/null || return 1
    return 0
}

# Normalize a target `/dev/ffx00` `type=2` internal Fast-Boot cmdline (P1-2 Trap B):
# strips transient Live-USB/PID-1 flags and guarantees `mzd.direct_ibc=1` or `greenlight.direct_ibc=1`.
ensure_direct_ibc_cmdline() {
    edc_out=""
    edc_has_ibc=0
    for edc_tok in $1; do
        case "$edc_tok" in
            mzd_boot.live_usb=1|mzd_boot.stock_pid1=1|mzd_boot.skip_p3=1|mzd_boot.confirm_install=1) continue ;;
            mzd.direct_ibc=1|greenlight.direct_ibc=1) edc_has_ibc=1 ;;
        esac
        if [ -n "$edc_out" ]; then
            edc_out="${edc_out} ${edc_tok}"
        else
            edc_out="$edc_tok"
        fi
    done
    if [ "$edc_has_ibc" -eq 0 ]; then
        if [ -n "$edc_out" ]; then
            edc_out="${edc_out} mzd.direct_ibc=1"
        else
            edc_out="mzd.direct_ibc=1"
        fi
    fi
    printf '%s\n' "$edc_out"
}

# Fail-closed check whether kernel cmdline explicitly contains the exact token `mzd.bench=1`.
# Strictly rejects partial/prefixed tokens, `greenlight.bench=1`, symlinks, and unreadable files.
# Used ONLY to gate opt-in HIL/bench `--bench-stdin` on `mzd-boot menu` (always OFF on car boots).
# Usage: cmdline_has_mzd_bench [/proc/cmdline]
cmdline_has_mzd_bench() {
    cb_file="${1:-/proc/cmdline}"
    [ -r "$cb_file" ] && [ ! -L "$cb_file" ] || return 1
    cb_raw=$(tr '\t\r\n' '   ' < "$cb_file" 2>/dev/null || true)
    case " ${cb_raw} " in
        *" mzd.bench=1 "*) return 0 ;;
        *) return 1 ;;
    esac
}

# Early-boot Commander-only `mzd-boot menu` hook (0 ms DRM overhead on normal Fast-Boot).
# Runs strictly BEFORE `mzdd` starts so there is zero SPI/WDI/LVDS/DRM contention.
# Supports three explicit triggers in priority order:
#   1. `/proc/cmdline` `mzd_boot.confirm_install=1` (Stock Mazda Connect 1-screen Install handoff)
#   2. One-shot `mmcblk0p3:/mzd-boot/next-action` (`boot-stock` | `menu` | `confirm-install` |
#      `confirm-restore`, immediately unlinked + synced BEFORE acting so power cuts never boot-loop!)
#   3. Normal early-boot `--check-trigger` (Commander `Back` held or Live-USB bundle)
# Usage: maybe_run_early_boot_menu [mzd_boot_bin] [stock_img] [drm_node] [marker_dir] [p3_dev] [p3_mnt] [cmdline_file]
maybe_run_early_boot_menu() {
    mb_bin="${1:-/bin/mzd-boot}"
    mb_stock="${2:-/lib/stock/ffx00-stock.bin}"
    mb_drm="${3:-}"
    mb_run_dir="${4:-/run/mzd-boot}"
    mb_p3_dev="${5:-}"
    if [ -z "$mb_p3_dev" ]; then
        mb_p3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    mb_p3_mnt_cfg="${6:-/mnt/p3}"
    mb_cmdline="${7:-/proc/cmdline}"
    mb_p3_dir_mode="${MZD_P3_DIR_MODE:-0}"

    if [ "$MZD_SKIP_BOOT_MENU" = "1" ]; then
        return 0
    fi
    # Stage 1 (#38) already handled Back-key & MZB1 next_action before jumping directly into Linux 7.
    if [ -n "${MZD_STAGE1_VER:-}" ] && [ "${MZD_STAGE1_TARGET:-}" = "os" ]; then
        return 0
    fi
    if [ -f "${mb_run_dir}/p3-booted" ] && [ ! -L "${mb_run_dir}/p3-booted" ]; then
        return 0
    fi
    if [ ! -x "$mb_bin" ] || [ -L "$mb_bin" ]; then
        return 0
    fi

    mb_initial_screen=""
    mb_p3_mnt=""
    mb_p3_mounted=0
    mb_p3_avail=0
    mb_bs_arg=""

    if [ "$MZD_CONFIRM_INSTALL" = "1" ]; then
        mb_initial_screen="confirm-install"
    fi

    if [ "$mb_p3_dir_mode" = "1" ]; then
        if [ -d "$mb_p3_mnt_cfg" ] && [ ! -L "$mb_p3_mnt_cfg" ]; then
            mb_p3_mnt="$mb_p3_mnt_cfg"
            mb_p3_avail=1
        fi
    elif [ -b "$mb_p3_dev" ] && [ ! -L "$mb_p3_dev" ]; then
        mkdir -p "$mb_p3_mnt_cfg" 2>/dev/null || true
        if mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev "$mb_p3_dev" "$mb_p3_mnt_cfg" 2>/dev/null; then
            mb_p3_mnt="$mb_p3_mnt_cfg"
            mb_p3_mounted=1
            mb_p3_avail=1
        fi
    fi

    if [ "$mb_p3_avail" -eq 1 ]; then
        mb_next_file="${mb_p3_mnt}/mzd-boot/next-action"
        if [ -e "$mb_next_file" ] || [ -L "$mb_next_file" ]; then
            mb_next_val=""
            if [ -f "$mb_next_file" ] && [ ! -L "$mb_next_file" ]; then
                IFS= read -r mb_next_raw < "$mb_next_file" 2>/dev/null || mb_next_raw=""
                mb_next_val=$(printf '%s' "$mb_next_raw" | tr -d ' \t\r\n')
            fi
            # Consume one-shot intent file IMMEDIATELY before launching mzd-boot (crash-loop proof).
            if [ "$mb_p3_mounted" -eq 1 ]; then
                if mount -o remount,rw,noatime,nodiratime,sync "$mb_p3_mnt" 2>/dev/null; then
                    rm -f "$mb_next_file" 2>/dev/null || true
                    sync 2>/dev/null || true
                    mount -o remount,ro "$mb_p3_mnt" 2>/dev/null || true
                fi
            else
                rm -f "$mb_next_file" 2>/dev/null || true
            fi
            if [ -z "$mb_initial_screen" ]; then
                case "$mb_next_val" in
                    boot-stock)
                        echo "MZD_BOOT_NEXT_ACTION: boot-stock"
                        [ "$mb_p3_mounted" -eq 1 ] && umount "$mb_p3_mnt" 2>/dev/null || true
                        if [ -f "$mb_stock" ] && [ ! -L "$mb_stock" ]; then
                            if ! "$mb_bin" reboot-stock --stock-toob "$mb_stock"; then
                                if [ -x /bin/mzd-carrier ] && [ ! -L /bin/mzd-carrier ]; then
                                    /bin/mzd-carrier kexec-stock --ffx00-image "$mb_stock" || true
                                fi
                            fi
                        else
                            echo "MZD_BOOT_NEXT_ACTION_FAIL: boot-stock missing stock backup ($mb_stock)" >&2
                        fi
                        return 0
                        ;;
                    menu|confirm-install|confirm-restore)
                        mb_initial_screen="$mb_next_val"
                        ;;
                esac
            fi
        fi
        if [ -f "${mb_p3_mnt}/mzd-boot/os/meta.toml" ] && [ ! -L "${mb_p3_mnt}/mzd-boot/os/meta.toml" ]; then
            mb_bs_arg="${mb_p3_mnt}/mzd-boot/os/meta.toml"
        fi
    fi

    if [ -z "$mb_initial_screen" ]; then
        mb_trig_ok=0
        if [ "$MZD_BOOT_MENU_PROBE_MS" -gt 0 ] 2>/dev/null; then
            if "$mb_bin" menu --check-trigger --probe-ms "$MZD_BOOT_MENU_PROBE_MS" >/dev/null 2>&1; then
                mb_trig_ok=1
            fi
        else
            if "$mb_bin" menu --check-trigger >/dev/null 2>&1; then
                mb_trig_ok=1
            fi
        fi
        if [ "$mb_trig_ok" -ne 1 ]; then
            [ "$mb_p3_mounted" -eq 1 ] && umount "$mb_p3_mnt" 2>/dev/null || true
            return 0
        fi
    fi

    mkdir -p "$mb_run_dir" 2>/dev/null || true
    set -- "$mb_bin" menu
    [ -n "$mb_initial_screen" ] && set -- "$@" --initial-screen "$mb_initial_screen"
    [ -n "$mb_bs_arg" ] && set -- "$@" --os-meta "$mb_bs_arg"
    set -- "$@" --stock-toob "$mb_stock"
    [ -n "$mb_drm" ] && set -- "$@" --drm-device "$mb_drm"
    if cmdline_has_mzd_bench "$mb_cmdline"; then
        set -- "$@" --bench-stdin
    fi
    mb_rc=0
    "$@" || mb_rc=$?
    if [ "$mb_p3_mounted" -eq 1 ]; then
        umount "$mb_p3_mnt" 2>/dev/null || true
    fi
    if [ "$mb_rc" -eq 0 ]; then
        : > "${mb_run_dir}/menu-ran" 2>/dev/null || true
        if [ "$MZD_CONFIRM_INSTALL" = "1" ] && [ "$mb_p3_avail" -eq 1 ]; then
            MZD_LIVE_USB_BOOT=0
        fi
    fi
    return 0
}

# Two-Stage internal `mmcblk0p4` (`ext4`) single-slot OS boot dispatcher (used when running
# full `/init` rather than the slim `slot-init` fast-path).
#
# Safety & performance invariants:
# - Strictly 0 ms no-op when not booted by Stage 1 (`mzd_boot.stage1_ver=...` +
#   `mzd_boot.target=os`), when `mzd_boot.live_usb=1` / `mzd_boot.skip_p3=1` is set, or when
#   `/run/mzd-boot/p3-booted` is already present.
# - Mounts `mmcblk0p4` strictly READ-ONLY (zero ext4 writes during boot — mutable boot-control
#   state lives exclusively in `MZB1 v2` on `/dev/mmcblk0boot1`).
# - Supports offline host test mode via `MZD_P3_DIR_MODE=1` (skips mount/switch_root and prints
#   exact dispatch decision `PATH_A_DISPATCH: ...` for deterministic unit testing).
# Usage: try_path_a_mmcblk0p3_boot [p3_dev] [p3_mnt] [mzd_boot_bin] [stock_toob] [drm_node] [menu_run_dir] [cmdline_file]
try_path_a_mmcblk0p3_boot() {
    p3_dev="${1:-}"
    if [ -z "$p3_dev" ]; then
        p3_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    p3_mnt="${2:-/mnt/p3}"
    p3_bin="${3:-/bin/mzd-boot}"
    p3_stock="${4:-/lib/stock/ffx00-stock.bin}"
    p3_drm="${5:-}"
    p3_menu_run_dir="${6:-/run/mzd-boot}"
    p3_proc_cmdline="${7:-/proc/cmdline}"
    p3_dir_mode="${MZD_P3_DIR_MODE:-0}"

    if [ "$MZD_LIVE_USB_BOOT" = "1" ] || [ "$MZD_SKIP_P3_BOOT" = "1" ]; then
        return 1
    fi
    if [ -f "${p3_menu_run_dir}/p3-booted" ] && [ ! -L "${p3_menu_run_dir}/p3-booted" ]; then
        return 1
    fi

    # Stage 1 (#38) single-slot fast-path: Stage 1 ALREADY validated `MZB1 v2` and incremented
    # `boot_attempts` (when `trial_pending=1`) in `/dev/mmcblk0boot1` -> mount `p4` strictly
    # READ-ONLY (zero ext4 writes on boot!), read immutable OS identity from `os/meta.toml`,
    # stamp `p3-booted`, and `exec switch_root` straight into `p4:/mzd-boot/os/rootfs`!
    if [ -n "${MZD_STAGE1_VER:-}" ] && [ "${MZD_STAGE1_TARGET:-}" = "os" ]; then
        s1_mounted=0
        if [ "$p3_dir_mode" != "1" ]; then
            if { [ -z "$p3_dev" ] || [ ! -b "$p3_dev" ] || [ -L "$p3_dev" ]; } \
                && [ "${MZD_STAGE1_DEV_WAITED:-0}" != "1" ] && [ -z "${MZD_P3_DEV:-}" ]; then
                s1_waited=$(wait_for_stage1_data_dev /dev/mmcblk0p4 || true)
                [ -n "$s1_waited" ] && p3_dev="$s1_waited"
            fi
            if [ -z "$p3_dev" ] || [ ! -b "$p3_dev" ] || [ -L "$p3_dev" ]; then
                echo "PATH_A_DISPATCH_FAIL: stage1 eMMC data device unavailable (${p3_dev:-<empty>})" >&2
                return 1
            fi
            mkdir -p "$p3_mnt" 2>/dev/null || return 1
            if ! mount -t ext4 -o ro,noatime,nodiratime,nosuid,nodev "$p3_dev" "$p3_mnt" 2>/dev/null; then
                echo "PATH_A_DISPATCH_FAIL: stage1 mount RO $p3_dev failed" >&2
                return 1
            fi
            s1_mounted=1
        fi
        s1_rootfs="${p3_mnt}/mzd-boot/os/rootfs"
        if [ -L "$s1_rootfs" ] || [ ! -d "$s1_rootfs" ]; then
            echo "PATH_A_DISPATCH_FAIL: stage1 missing OS rootfs ${s1_rootfs}" >&2
            [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
        fi
        s1_init=""
        for cand in /sbin/init /init; do
            if [ -x "${s1_rootfs}${cand}" ] && [ ! -L "${s1_rootfs}${cand}" ]; then
                s1_init="$cand"
                break
            fi
        done
        if [ -z "$s1_init" ]; then
            echo "PATH_A_DISPATCH_FAIL: stage1 missing executable init under ${s1_rootfs}" >&2
            [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
        fi
        s1_os_id=""
        s1_os_version=""
        s1_rf_sha=""
        s1_os_label=""
        s1_meta_file="${p3_mnt}/mzd-boot/os/meta.toml"
        if [ -f "$s1_meta_file" ] && [ ! -L "$s1_meta_file" ] && [ -r "$s1_meta_file" ]; then
            while IFS= read -r _ml || [ -n "$_ml" ]; do
                _ml="${_ml%%#*}"
                _ml="${_ml#"${_ml%%[! 	]*}"}"
                _ml="${_ml%"${_ml##*[! 	]}"}"
                case "$_ml" in
                    ""|\[*\]) continue ;;
                    *=*)
                        _mk="${_ml%%=*}"
                        _mv="${_ml#*=}"
                        _mk="${_mk%"${_mk##*[! 	]}"}"
                        _mv="${_mv#"${_mv%%[! 	]*}"}"
                        case "$_mv" in
                            \"*\") _mv="${_mv#\"}"; _mv="${_mv%\"}" ;;
                        esac
                        case "$_mk" in
                            id) s1_os_id="$_mv" ;;
                            version) s1_os_version="$_mv" ;;
                            rootfs_tar_sha256) s1_rf_sha="$_mv" ;;
                            name) s1_os_label="$_mv" ;;
                        esac
                        ;;
                esac
            done < "$s1_meta_file"
        fi
        echo "PATH_A_DISPATCH: action=stage1_boot_os target=${MZD_STAGE1_TARGET} stage1_ver=${MZD_STAGE1_VER} mode=switch_root rootfs=${s1_rootfs} init=${s1_init} os=${s1_os_label}"
        if [ "$p3_dir_mode" = "1" ]; then
            prepare_p3_switch_root_handoff \
                "$p3_stock" "$p3_menu_run_dir" "$MZD_STAGE1_TARGET" \
                "$s1_os_id" "$s1_os_version" "$s1_rf_sha" || true
            return 0
        fi
        mkdir -p /newroot 2>/dev/null || {
            [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
            return 1
        }
        if mount --bind "$s1_rootfs" /newroot 2>/dev/null \
            && mount -o remount,ro,bind /newroot 2>/dev/null; then
            if [ ! -x /bin/busybox ] && ! command -v switch_root >/dev/null 2>&1; then
                echo "PATH_A_DISPATCH_FAIL: switch_root unavailable (no /bin/busybox or switch_root in PATH)" >&2
                umount /newroot 2>/dev/null || umount -l /newroot 2>/dev/null || true
                [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
                return 1
            fi
            prepare_p3_switch_root_handoff \
                "$p3_stock" "$p3_menu_run_dir" "$MZD_STAGE1_TARGET" \
                "$s1_os_id" "$s1_os_version" "$s1_rf_sha" || true
            if [ "$s1_mounted" -eq 1 ]; then
                umount "$p3_mnt" 2>/dev/null || umount -l "$p3_mnt" 2>/dev/null || true
                s1_mounted=0
            fi
            mkdir -p /newroot/proc /newroot/sys /newroot/dev /newroot/run 2>/dev/null || true
            mount --move /proc /newroot/proc 2>/dev/null || umount /proc 2>/dev/null || true
            mount --move /sys /newroot/sys 2>/dev/null || umount /sys 2>/dev/null || true
            mount --move /run /newroot/run 2>/dev/null || true
            mount --move /dev /newroot/dev 2>/dev/null || umount /dev 2>/dev/null || true
            if [ -x /bin/busybox ]; then
                exec /bin/busybox switch_root /newroot "$s1_init"
            fi
            exec switch_root /newroot "$s1_init"
        fi
        [ "$s1_mounted" -eq 1 ] && umount "$p3_mnt" 2>/dev/null || true
        return 1
    fi

    # Legacy `boot-state.toml` A/B dispatcher is retired (`MZB1 v2` Stage 1 is mandatory).
    return 1
}


# Atomically settle `#38` Stage 1 `MZB1 v2` boot-control state in `/dev/mmcblk0boot1` (sectors 1/5):
# clears `trial_pending` and resets `boot_attempts = 0` (0 writes when already settled).
# Returns:
#   0 = MZB1 v2 was present and settled cleanly
#   2 = MZB1 v2 not present (e.g. legacy CMUBOOT test; caller falls through cleanly)
#   1 = MZB1 v2 present but settle failed loudly
# Usage: settle_mzb1_boot_state [mzd_boot_bin] [boot1_dev] [allow_regular_file]
settle_mzb1_boot_state() {
    sm_bin="${1:-/bin/mzd-boot}"
    sm_boot1="${2:-/dev/mmcblk0boot1}"
    sm_allow_reg="${3:-0}"

    [ -x "$sm_bin" ] && [ ! -L "$sm_bin" ] || return 2
    if [ "$sm_allow_reg" = "1" ]; then
        [ -f "$sm_boot1" ] && [ ! -L "$sm_boot1" ] || return 2
    else
        [ -b "$sm_boot1" ] && [ ! -L "$sm_boot1" ] || return 2
    fi

    if [ "$sm_allow_reg" = "1" ]; then
        if ! "$sm_bin" mzb1 read --boot1 "$sm_boot1" --allow-regular-file >/dev/null 2>&1; then
            return 2
        fi
        sm_err=""
        if sm_err=$("$sm_bin" mzb1 settle --boot1 "$sm_boot1" --allow-regular-file 2>&1 >/dev/null); then
            sync
            echo "MZB1_BOOT_SETTLE_OK: boot1=$sm_boot1"
            return 0
        fi
    else
        if ! "$sm_bin" mzb1 read --boot1 "$sm_boot1" >/dev/null 2>&1; then
            return 2
        fi
        sm_err=""
        if sm_err=$("$sm_bin" mzb1 settle --boot1 "$sm_boot1" 2>&1 >/dev/null); then
            sync
            echo "MZB1_BOOT_SETTLE_OK: boot1=$sm_boot1"
            return 0
        fi
    fi

    echo "MZB1_BOOT_SETTLE_FAIL: mzb1 settle failed on $sm_boot1 (${sm_err:-no stderr})" >&2
    return 1
}
