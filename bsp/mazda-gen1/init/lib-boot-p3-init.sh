#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Path A ext4 Persistence Initialization (`init_path_a_p3_persistence`).

# Initialize Two-Stage direct `mmcblk0p4:/mzd-boot/persist/` ext4 bind-mount persistence.
# Strictly activates ONLY on internal Two-Stage boots (`MZD_LIVE_USB_BOOT != 1`, valid non-symlink
# `/run/mzd-boot/p3-booted`, and valid non-symlink `/dev/mmcblk0p4` block device — or
# `MZD_P3_DIR_MODE=1` for unprivileged offline host tests).
# Preserves `/` strictly `MNT_READONLY` while bind-mounting:
#   - `p4:/mzd-boot/persist/bluetooth` -> `/var/lib/bluetooth`
#   - `p4:/mzd-boot/persist/carplay`   -> `/var/lib/greenlight/carplay`
#   - `p4:/mzd-boot/persist/mzd`       -> `/var/lib/mzd` (covers `system/hw-prefs.cfg` & `guest/`)
#   - `p4:/mzd-boot/persist/shaders`   -> `/var/cache/mesa-shader-cache`
# Pins a stable per-car CSPRNG Wi-Fi PSK + timezone under `p4:/mzd-boot/persist/init/`.
# Usage: init_path_a_p3_persistence [p4_dev] [p3_mnt] [run_boot_dir] [run_init_dir] [bt_dir] [cp_dir] [mzd_dir] [shader_dir]
init_path_a_p3_persistence() {
    p3p_dev="${1:-}"
    if [ -z "$p3p_dev" ]; then
        p3p_dev=$(resolve_path_a_data_dev /dev/mmcblk0p4 2>/dev/null || printf '/dev/mmcblk0p4')
    fi
    p3p_mnt="${2:-/mnt/p3-persist}"
    p3p_run_boot="${3:-/run/mzd-boot}"
    p3p_run_init="${4:-/run/mzd-init}"
    p3p_bt_dst="${5:-/var/lib/bluetooth}"
    p3p_cp_dst="${6:-/var/lib/greenlight/carplay}"
    p3p_mzd_dst="${7:-/var/lib/mzd}"
    p3p_sh_dst="${8:-/var/cache/mesa-shader-cache}"
    p3p_dir_mode="${MZD_P3_DIR_MODE:-0}"
    p3p_proc_mounts="${MZD_PROC_MOUNTS:-/proc/mounts}"

    # Hard fail-closed gate: NEVER touch mmcblk0p3 during Live-USB Try or non-Path-A boots!
    if [ "${MZD_LIVE_USB_BOOT:-0}" = "1" ]; then
        return 1
    fi
    if ! is_path_a_p3_booted "$p3p_run_boot"; then
        return 1
    fi

    # Reject symlinked mountpoint or runtime destinations before touching anything.
    for p3p_chk in "$p3p_mnt" "$p3p_run_init" "$p3p_bt_dst" "$p3p_cp_dst" "$p3p_mzd_dst" "$p3p_sh_dst"; do
        if [ -L "$p3p_chk" ]; then
            echo "MZD_P3_PERSIST_FAIL: refusing symlink path $p3p_chk" >&2
            return 1
        fi
    done

    p3p_mounted=0
    p3p_dirty=0
    p3p_bm_bt=0
    p3p_bm_cp=0
    p3p_bm_mzd=0
    p3p_bm_sh=0
    p3p_is_rw=0
    MZD_P3_PERSIST_DEFERRED_RW=0

    if [ "$p3p_dir_mode" != "1" ]; then
        if [ ! -b "$p3p_dev" ] || [ -L "$p3p_dev" ]; then
            echo "MZD_P3_PERSIST_FAIL: invalid block device $p3p_dev" >&2
            return 1
        fi
        if ! _p3_ensure_dir "$p3p_mnt" 0700; then
            return 1
        fi
        if is_p3_persist_mounted_rw "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
            p3p_is_rw=1
        elif is_p3_persist_mounted "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
            p3p_is_rw=0
        else
            # Fast-path: adopt `/run/mzd-boot/p4-root` pre-mounted by `slot-init` (< 1 ms,
            # zero duplicate ext4 mount / `-EBUSY` retries!), applying `noexec` while preserving
            # `noatime,nodiratime` (and cleanly unmounting `$p3p_mnt` if remount fails!).
            p3p_handoff="${p3p_run_boot}/p4-root"
            p3p_adopted=0
            if is_p3_persist_mounted_rw "$p3p_handoff" "$p3p_proc_mounts" "$p3p_dev"; then
                if mount --bind "$p3p_handoff" "$p3p_mnt" 2>/dev/null; then
                    if mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt" 2>/dev/null; then
                        umount "$p3p_handoff" 2>/dev/null || umount -l "$p3p_handoff" 2>/dev/null || true
                        rmdir "$p3p_handoff" 2>/dev/null || true
                        p3p_mounted=1
                        p3p_is_rw=1
                        p3p_adopted=1
                    else
                        umount "$p3p_mnt" 2>/dev/null || umount -l "$p3p_mnt" 2>/dev/null || true
                    fi
                fi
            elif is_p3_persist_mounted "$p3p_handoff" "$p3p_proc_mounts" "$p3p_dev"; then
                # IMPORTANT (BusyBox `mount` + Linux VFS): MUST pass explicit `rw` alongside `bind`!
                # BusyBox `mount` reads existing `/proc/mounts` options (which show `ro` whenever
                # `SB_RDONLY=1`) and prepends them before `-o`. Omitting `rw` causes BusyBox to
                # re-inject `MS_RDONLY=1` into `mount(2)`, setting per-vfsmount `MNT_READONLY=1`
                # on `$p3p_mnt` and breaking subsequent non-bind `remount,rw`! Passing explicit
                # `remount,rw,bind,...` sends `MS_REMOUNT|MS_BIND` with `MS_RDONLY=0`, which
                # routes strictly to Linux `do_reconfigure_mnt()` — preventing `MNT_READONLY=1`
                # while leaving `SB_RDONLY=1` completely untouched (0 eMMC writes, still EROFS!).
                if mount --bind "$p3p_handoff" "$p3p_mnt" 2>/dev/null; then
                    if mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt" 2>/dev/null; then
                        umount "$p3p_handoff" 2>/dev/null || umount -l "$p3p_handoff" 2>/dev/null || true
                        rmdir "$p3p_handoff" 2>/dev/null || true
                        p3p_mounted=1
                        p3p_is_rw=0
                        p3p_adopted=1
                    else
                        umount "$p3p_mnt" 2>/dev/null || umount -l "$p3p_mnt" 2>/dev/null || true
                    fi
                fi
            fi

            if [ "$p3p_adopted" -eq 0 ]; then
                if [ -d "$p3p_handoff" ] && [ ! -L "$p3p_handoff" ]; then
                    umount "$p3p_handoff" 2>/dev/null || umount -l "$p3p_handoff" 2>/dev/null || true
                fi
                if mount_ext4_p3_ro_persist "$p3p_dev" "$p3p_mnt"; then
                    p3p_mounted=1
                    p3p_is_rw=0
                elif mount_ext4_p3_rw_persist "$p3p_dev" "$p3p_mnt"; then
                    p3p_mounted=1
                    p3p_is_rw=1
                else
                    echo "MZD_P3_PERSIST_FAIL: mount failed for $p3p_dev on $p3p_mnt" >&2
                    return 1
                fi
            fi
        fi
    else
        if [ ! -d "$p3p_mnt" ]; then
            echo "MZD_P3_PERSIST_FAIL: missing dir-mode root $p3p_mnt" >&2
            return 1
        fi
        p3p_is_rw=1
    fi

    # Verify genuine Two-Stage partition (`/mzd-boot/os/meta.toml` must exist as regular non-symlink).
    p3p_mb="${p3p_mnt}/mzd-boot"
    p3p_os_dir="${p3p_mb}/os"
    p3p_meta="${p3p_os_dir}/meta.toml"
    if [ -L "$p3p_mb" ] || [ ! -d "$p3p_mb" ] \
        || [ -L "$p3p_os_dir" ] || [ ! -d "$p3p_os_dir" ] \
        || [ -L "$p3p_meta" ] || [ ! -f "$p3p_meta" ]; then
        echo "MZD_P3_PERSIST_FAIL: missing valid Two-Stage os/meta.toml under $p3p_mnt" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi

    p3p_root="${p3p_mb}/persist"
    p3p_bt_src="${p3p_root}/bluetooth"
    p3p_cp_src="${p3p_root}/carplay"
    p3p_mzd_src="${p3p_root}/mzd"
    p3p_mzd_sys="${p3p_mzd_src}/system"
    p3p_mzd_guest="${p3p_mzd_src}/guest"
    p3p_sh_src="${p3p_root}/shaders"
    p3p_init_src="${p3p_root}/init"
    p3p_psk_persist="${p3p_init_src}/wifi-psk"
    p3p_tz_persist="${p3p_init_src}/timezone"
    p3p_wch_persist="${p3p_init_src}/wifi-channel"

    # Pre-check symlink/type safety and determine whether early RW writes are required (e.g.
    # Boot #1 creating persist dirs or generating permanent Wi-Fi PSK).
    # Steady-state Boot #2+ needs ZERO writes on `p4` before `mzdd` + `mzd-guest` spawn!
    p3p_need_early_rw=0
    for _p3p_d in "$p3p_root" "$p3p_bt_src" "$p3p_cp_src" "$p3p_mzd_src" "$p3p_mzd_sys" "$p3p_mzd_guest" "$p3p_sh_src" "$p3p_init_src"; do
        if [ -L "$_p3p_d" ] || { [ -e "$_p3p_d" ] && [ ! -d "$_p3p_d" ]; }; then
            echo "MZD_P3_PERSIST_FAIL: refusing symlink or non-directory $_p3p_d" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if [ ! -d "$_p3p_d" ]; then
            p3p_need_early_rw=1
        fi
    done
    if [ -L "$p3p_psk_persist" ] || [ -d "$p3p_psk_persist" ] \
        || [ -L "$p3p_tz_persist" ] || [ -d "$p3p_tz_persist" ] \
        || [ -L "$p3p_wch_persist" ] || [ -d "$p3p_wch_persist" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing symlink or directory metadata under $p3p_root" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi
    p3p_psk_val=""
    if [ -f "$p3p_psk_persist" ] && [ -r "$p3p_psk_persist" ]; then
        p3p_cand_psk=$(head -n 1 "$p3p_psk_persist" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$p3p_cand_psk"; then
            p3p_psk_val="$p3p_cand_psk"
        fi
    fi
    if [ -z "$p3p_psk_val" ]; then
        p3p_need_early_rw=1
    fi

    # Boot #1 (or missing persist metadata): synchronously promote RW before creating dirs /
    # migrating boot1 / pinning Wi-Fi PSK so bind mounts inherit RW immediately.
    if [ "$p3p_dir_mode" != "1" ] && [ "$p3p_is_rw" -eq 0 ] && [ "$p3p_need_early_rw" -eq 1 ]; then
        if ! remount_ext4_p3_persist_rw "$p3p_mnt"; then
            echo "MZD_P3_PERSIST_FAIL: early remount RW failed for $p3p_dev on $p3p_mnt" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        # Defense-in-depth: also clear any pre-existing per-vfsmount `MNT_READONLY=1` on `$p3p_mnt`.
        if ! is_p3_persist_mounted_rw "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
            if ! mount -o remount,rw,bind,noatime,nodiratime,nosuid,nodev,noexec "$p3p_mnt" 2>/dev/null \
                || ! is_p3_persist_mounted_rw "$p3p_mnt" "$p3p_proc_mounts" "$p3p_dev"; then
                echo "MZD_P3_PERSIST_FAIL: early bind remount RW failed for $p3p_dev on $p3p_mnt" >&2
                _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
                return 1
            fi
        fi
        p3p_is_rw=1
    fi

    if [ "$p3p_is_rw" -eq 1 ]; then
        for _p3p_d in "$p3p_root" "$p3p_bt_src" "$p3p_cp_src" "$p3p_mzd_src" "$p3p_mzd_sys" "$p3p_mzd_guest" "$p3p_sh_src" "$p3p_init_src"; do
            if ! _p3_ensure_dir "$_p3p_d" 0700; then
                _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
                return 1
            fi
            [ "$P3_ENSURE_DIR_CREATED" -eq 1 ] && p3p_dirty=1
        done
    fi

    if ! mkdir -p "$p3p_run_init" "$p3p_bt_dst" "$p3p_cp_dst" "$p3p_mzd_dst" "$p3p_sh_dst" 2>/dev/null; then
        echo "MZD_P3_PERSIST_FAIL: failed creating runtime mount destinations" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
        return 1
    fi

    # Bind-mount persistent ext4 subtrees directly onto volatile /var runtime targets.
    if [ "$p3p_dir_mode" != "1" ]; then
        if mount --bind "$p3p_bt_src" "$p3p_bt_dst" 2>/dev/null; then
            p3p_bm_bt=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_bt_src -> $p3p_bt_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" 0 "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if mount --bind "$p3p_cp_src" "$p3p_cp_dst" 2>/dev/null; then
            p3p_bm_cp=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_cp_src -> $p3p_cp_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" 0 "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if mount --bind "$p3p_mzd_src" "$p3p_mzd_dst" 2>/dev/null; then
            p3p_bm_mzd=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_mzd_src -> $p3p_mzd_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" 0 "$p3p_sh_dst" 0
            return 1
        fi
        if mount --bind "$p3p_sh_src" "$p3p_sh_dst" 2>/dev/null; then
            p3p_bm_sh=1
        else
            echo "MZD_P3_PERSIST_FAIL: bind-mount $p3p_sh_src -> $p3p_sh_dst failed" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" 0
            return 1
        fi
    fi

    # Restore or permanently pin per-car CSPRNG Wi-Fi WPA2-PSK on p4 (never log the PSK value!).
    p3p_psk_mode="generated"
    if [ -z "$p3p_psk_val" ] && [ -f "$p3p_psk_persist" ] && [ ! -L "$p3p_psk_persist" ] && [ -r "$p3p_psk_persist" ]; then
        p3p_cand_psk=$(head -n 1 "$p3p_psk_persist" 2>/dev/null | tr -d '\r\n')
        if validate_wifi_psk "$p3p_cand_psk"; then
            p3p_psk_val="$p3p_cand_psk"
        fi
    fi
    if [ -n "$p3p_psk_val" ]; then
        p3p_psk_mode="restored"
        if ! _p3_write_file_atomic "${p3p_run_init}/wifi-psk" "$p3p_psk_val" 077; then
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
            return 1
        fi
    else
        p3p_psk_val=$(ensure_atomic_wifi_psk "${p3p_run_init}/wifi-psk" "" "${p3p_run_init}/wifi-psk.lock" || true)
        if validate_wifi_psk "$p3p_psk_val"; then
            if ! _p3_write_file_atomic "$p3p_psk_persist" "$p3p_psk_val" 077; then
                _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
                return 1
            fi
            p3p_dirty=1
        else
            echo "MZD_P3_PERSIST_FAIL: failed generating per-car CSPRNG Wi-Fi PSK" >&2
            _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
            return 1
        fi
    fi

    # Restore persisted POSIX timezone if present and valid.
    if [ -f "$p3p_tz_persist" ] && [ ! -L "$p3p_tz_persist" ] && [ -r "$p3p_tz_persist" ]; then
        p3p_tz_val=$(head -n 1 "$p3p_tz_persist" 2>/dev/null | tr -d '\r\n ')
        if validate_posix_tz "$p3p_tz_val"; then
            _p3_write_file_atomic "${p3p_run_init}/timezone" "$p3p_tz_val" 022 || true
        fi
    fi

    # Restore persisted 2.4 GHz Wi-Fi AP channel (`1`/`6`/`11`, RO read, 0 eMMC writes) if present,
    # unless an explicit cmdline channel override or opt-in auto-scan (`mzd.wifi_auto_channel=1`)
    # is active. Avoids cold-boot `iw dev wlan0 scan` double-firmware-boot (~2.3 s) while preserving
    # explicit per-car channel preference (default Ch 11 off Apple AWDL Ch 6).
    if [ "${MZD_WIFI_AUTO_CHANNEL:-0}" != "1" ] && [ "${MZD_WIFI_CHANNEL_EXPLICIT:-0}" != "1" ] \
        && [ -f "$p3p_wch_persist" ] && [ ! -L "$p3p_wch_persist" ] && [ -r "$p3p_wch_persist" ]; then
        p3p_wch_val=$(head -n 1 "$p3p_wch_persist" 2>/dev/null | tr -d '\r\n ')
        case "$p3p_wch_val" in
            1|6|11)
                _p3_write_file_atomic "${p3p_run_init}/wifi-channel" "$p3p_wch_val" 022 || true
                ;;
        esac
    fi

    # Skip blocking whole-FS `sync` on clean steady-state boots (`migrated=0`, `wifi_psk=restored`,
    # all persist directories already present — saves ~110 ms before `mzdd` + `mzd-guest`!).
    if [ "$p3p_dir_mode" != "1" ] && [ "$p3p_dirty" -eq 1 ]; then
        sync
    fi

    # Publish active marker atomically for mzdd, settle-boot.sh, and diagnostics.
    p3p_marker="${p3p_run_init}/p3-persist-active"
    p3p_marker_tmp="${p3p_marker}.tmp.$$"
    rm -f "$p3p_marker_tmp" 2>/dev/null || true
    if [ -L "$p3p_marker" ] || [ -d "$p3p_marker" ]; then
        echo "MZD_P3_PERSIST_FAIL: refusing non-regular marker $p3p_marker" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
        return 1
    fi
    if ! (
        umask 022
        printf 'mnt=%s\npersist_dir=%s\ndev=%s\n' "$p3p_mnt" "$p3p_root" "$p3p_dev" > "$p3p_marker_tmp"
    ) 2>/dev/null || ! mv -f "$p3p_marker_tmp" "$p3p_marker" 2>/dev/null; then
        rm -f "$p3p_marker_tmp" 2>/dev/null || true
        echo "MZD_P3_PERSIST_FAIL: failed stamping $p3p_marker" >&2
        _p3_persist_unwind "$p3p_mnt" "$p3p_mounted" "$p3p_bt_dst" "$p3p_bm_bt" "$p3p_cp_dst" "$p3p_bm_cp" "$p3p_mzd_dst" "$p3p_bm_mzd" "$p3p_sh_dst" "$p3p_bm_sh"
        return 1
    fi

    if [ "$p3p_is_rw" -eq 1 ]; then
        _p3_write_file_atomic "${p3p_run_init}/p4-rw-ready" "dev=${p3p_dev} mnt=${p3p_mnt}" 022 || true
        MZD_P3_PERSIST_DEFERRED_RW=0
        p3p_mode_lbl="rw"
    else
        MZD_P3_PERSIST_DEFERRED_RW=1
        p3p_mode_lbl="ro_deferred_rw"
    fi

    echo "MZD_P3_PERSIST_OK: dev=${p3p_dev} mnt=${p3p_mnt} mode=${p3p_mode_lbl} wifi_psk=${p3p_psk_mode}"
    return 0
}
