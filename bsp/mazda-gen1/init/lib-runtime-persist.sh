#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Mesa Shader Sync-Back, Live-USB FAT32 Lock/Bootstrap & Vault Unpack.

# Ensure a relative directory chain under a trusted root contains zero symlinks or non-dirs.
_mesa_cache_ensure_subpath() {
    _mc_root="$1"
    _mc_rel="$2"
    [ -n "$_mc_rel" ] && [ "$_mc_rel" != "." ] || return 0
    _mc_cur="$_mc_root"
    _mc_rest="$_mc_rel"
    while [ -n "$_mc_rest" ]; do
        _mc_part="${_mc_rest%%/*}"
        if [ "$_mc_part" = "$_mc_rest" ]; then
            _mc_rest=""
        else
            _mc_rest="${_mc_rest#*/}"
        fi
        case "$_mc_part" in
            ""|"."|"..")
                echo "MZD_MESA_CACHE_SYNC_FAIL: refusing unsafe relative path component '$_mc_part' in '$_mc_rel'" >&2
                return 1
                ;;
        esac
        _mc_cur="${_mc_cur}/${_mc_part}"
        if ! _p3_ensure_dir "$_mc_cur" 0700; then
            return 1
        fi
    done
    return 0
}

# Zero-write steady-state sync-back of RW tmpfs Mesa shader cache -> persisted `p4` shaders dir.
# Copies ONLY new/changed shader blobs (skipping already-persisted content-addressed blobs) and
# atomically updates `index` strictly when at least 1 new blob was written or `index` is missing /
# resized on `p4`. Steady-state Boot #2+ warm boots perform LITERALLY 0 eMMC writes!
# Usage: sync_mesa_shader_cache_to_persist <tmpfs_dir> <persist_dir> [max_bytes]
sync_mesa_shader_cache_to_persist() {
    ms_src="$1"
    ms_dst="$2"
    ms_max="${3:-33554432}"
    while [ "$ms_src" != "/" ] && [ "${ms_src%/}" != "$ms_src" ]; do ms_src="${ms_src%/}"; done
    while [ "$ms_dst" != "/" ] && [ "${ms_dst%/}" != "$ms_dst" ]; do ms_dst="${ms_dst%/}"; done

    if [ -L "$ms_src" ] || [ ! -d "$ms_src" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: invalid tmpfs source dir $ms_src" >&2
        return 1
    fi
    if [ -L "$ms_dst" ] || [ ! -d "$ms_dst" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: invalid persist destination dir $ms_dst" >&2
        return 1
    fi

    _ms_bad_dst=$(find "$ms_dst" ! -type d ! -type f 2>/dev/null | head -n 1)
    if [ -n "$_ms_bad_dst" ]; then
        echo "MZD_MESA_CACHE_SYNC_FAIL: refusing symlink or special entry in persist $_ms_bad_dst" >&2
        return 1
    fi

    _ms_list="${ms_src}/.sync-list.$$"
    _ms_idx_list="${ms_src}/.sync-idx.$$"
    rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
    if ! _mesa_cache_stat_files "$ms_src" "$_ms_list"; then
        rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
        echo "MZD_MESA_CACHE_SYNC_FAIL: failed enumerating $ms_src" >&2
        return 1
    fi

    _ms_total=0
    _ms_copied=0
    _ms_idx_updated=0

    while IFS= read -r _ms_line; do
        [ -n "$_ms_line" ] || continue
        case "$_ms_line" in
            d*' '*)
                continue
                ;;
            -*' '*)
                _ms_rest="${_ms_line#* }"
                case "$_ms_rest" in
                    *' '*)
                        _ms_sz="${_ms_rest%% *}"
                        _ms_f="${_ms_rest#* }"
                        ;;
                    *)
                        rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                        echo "MZD_MESA_CACHE_SYNC_FAIL: malformed stat line in $ms_src" >&2
                        return 1
                        ;;
                esac
                ;;
            *)
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: refusing symlink or special entry in source ${_ms_line}" >&2
                return 1
                ;;
        esac
        _ms_base="${_ms_f##*/}"
        case "$_ms_base" in
            .stage-list.*|.sync-list.*|.sync-idx.*|*.tmp|*.tmp.*) continue ;;
        esac
        case "$_ms_sz" in
            ''|*[!0-9]*)
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: failed reading size of $_ms_f" >&2
                return 1
                ;;
        esac
        _ms_total=$((_ms_total + _ms_sz))
        if [ "$_ms_total" -gt "$ms_max" ]; then
            rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_SYNC_FAIL: cache size ${_ms_total} exceeds cap ${ms_max} bytes" >&2
            return 1
        fi
        if [ "$_ms_base" = "index" ]; then
            printf '%s\n' "$_ms_f" >> "$_ms_idx_list"
            continue
        fi
        _ms_rel="${_ms_f#"$ms_src"/}"
        _ms_dst_f="${ms_dst}/${_ms_rel}"
        if [ -L "$_ms_dst_f" ] || [ -d "$_ms_dst_f" ]; then
            rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_SYNC_FAIL: refusing non-regular destination $_ms_dst_f" >&2
            return 1
        fi
        if [ -f "$_ms_dst_f" ]; then
            _ms_dst_sz=$(_file_size_bytes "$_ms_dst_f")
            if [ "$_ms_dst_sz" = "$_ms_sz" ]; then
                continue
            fi
        fi
        case "$_ms_rel" in
            */*) _ms_rel_dir="${_ms_rel%/*}" ;;
            *) _ms_rel_dir="." ;;
        esac
        if ! _mesa_cache_ensure_subpath "$ms_dst" "$_ms_rel_dir"; then
            rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            return 1
        fi
        _ms_tmp="${_ms_dst_f}.tmp.$$"
        rm -f "$_ms_tmp" 2>/dev/null || true
        if ! cp -f "$_ms_f" "$_ms_tmp" 2>/dev/null \
            || ! chmod 600 "$_ms_tmp" 2>/dev/null \
            || ! mv -f "$_ms_tmp" "$_ms_dst_f" 2>/dev/null; then
            rm -f "$_ms_tmp" "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
            echo "MZD_MESA_CACHE_SYNC_FAIL: atomic copy failed for $_ms_rel" >&2
            return 1
        fi
        _ms_copied=$((_ms_copied + 1))
    done < "$_ms_list"

    if [ -f "$_ms_idx_list" ]; then
        while IFS= read -r _ms_idx; do
            [ -n "$_ms_idx" ] || continue
            _ms_rel="${_ms_idx#"$ms_src"/}"
            _ms_dst_idx="${ms_dst}/${_ms_rel}"
            if [ -L "$_ms_dst_idx" ] || [ -d "$_ms_dst_idx" ]; then
                rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                echo "MZD_MESA_CACHE_SYNC_FAIL: refusing non-regular index destination $_ms_dst_idx" >&2
                return 1
            fi
            _ms_need_idx=0
            if [ "$_ms_copied" -gt 0 ] || [ ! -f "$_ms_dst_idx" ]; then
                _ms_need_idx=1
            else
                _ms_src_isz=$(_file_size_bytes "$_ms_idx")
                _ms_dst_isz=$(_file_size_bytes "$_ms_dst_idx")
                if [ "$_ms_src_isz" != "$_ms_dst_isz" ]; then
                    _ms_need_idx=1
                fi
            fi
            if [ "$_ms_need_idx" -eq 1 ]; then
                case "$_ms_rel" in
                    */*) _ms_rel_dir="${_ms_rel%/*}" ;;
                    *) _ms_rel_dir="." ;;
                esac
                if ! _mesa_cache_ensure_subpath "$ms_dst" "$_ms_rel_dir"; then
                    rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                    return 1
                fi
                _ms_tmp="${_ms_dst_idx}.tmp.$$"
                rm -f "$_ms_tmp" 2>/dev/null || true
                if ! cp -f "$_ms_idx" "$_ms_tmp" 2>/dev/null \
                    || ! chmod 600 "$_ms_tmp" 2>/dev/null \
                    || ! mv -f "$_ms_tmp" "$_ms_dst_idx" 2>/dev/null; then
                    rm -f "$_ms_tmp" "$_ms_list" "$_ms_idx_list" 2>/dev/null || true
                    echo "MZD_MESA_CACHE_SYNC_FAIL: atomic index copy failed for $_ms_rel" >&2
                    return 1
                fi
                _ms_idx_updated=$((_ms_idx_updated + 1))
            fi
        done < "$_ms_idx_list"
    fi
    rm -f "$_ms_list" "$_ms_idx_list" 2>/dev/null || true

    if [ "$_ms_copied" -eq 0 ] && [ "$_ms_idx_updated" -eq 0 ]; then
        echo "MZD_MESA_CACHE_SYNC_CLEAN: unchanged=1 dst=${ms_dst}"
        return 0
    fi
    sync
    echo "MZD_MESA_CACHE_SYNCED: copied=${_ms_copied} index_updated=${_ms_idx_updated} dst=${ms_dst}"
    return 0
}

# Locate executable non-symlink `mzd-persist` binary (RAM-resident in initramfs).
resolve_persist_bin() {
    if [ -n "${MZD_PERSIST_BIN:-}" ] && [ -f "$MZD_PERSIST_BIN" ] && [ -x "$MZD_PERSIST_BIN" ] && [ ! -L "$MZD_PERSIST_BIN" ]; then
        printf '%s\n' "$MZD_PERSIST_BIN"
        return 0
    fi
    for pbin in /bin/mzd-persist /usr/bin/mzd-persist; do
        if [ -f "$pbin" ] && [ -x "$pbin" ] && [ ! -L "$pbin" ]; then
            printf '%s\n' "$pbin"
            return 0
        fi
    done
    return 1
}

# Execute a command while holding the shared cross-process FAT32 USB kernel `flock(2)` lock
# (`/run/mzd-init/usb-fat32.lock`), serializing `/init`, `mzd-persist`, `settle-boot.sh`, and
# `drive-diag.sh` so NO two processes ever mount/unmount the FAT32 USB concurrently!
# Priority:
#   1. `mzd-persist usb-lock --lock-file <lock_file> --timeout-ms <ms> -- <cmd...>`
#      (always RAM-resident in CMU initramfs; bounded timeout, returns 75 on lock busy)
#   2. util-linux `flock -w <timeout_s> [-E 75] <lock_file> <cmd...>` (when `-w` is supported)
#   3. Atomic directory lock fallback (unprivileged macOS host unit tests only; returns 75 on busy)
# Usage: run_with_usb_fat32_lock <lock_file> <timeout_s> <cmd> [args...]
run_with_usb_fat32_lock() {
    ul_file="${1:-${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}}"
    ul_timeout_s="${2:-10}"
    shift 2
    [ "$#" -gt 0 ] || return 2
    case "$ul_timeout_s" in
        ''|*[!0-9]*) ul_timeout_s=10 ;;
    esac

    ul_parent=$(dirname "$ul_file")
    mkdir -p "$ul_parent" 2>/dev/null || true

    ul_pbin=$(resolve_persist_bin 2>/dev/null || true)
    if [ -n "$ul_pbin" ]; then
        ul_timeout_ms=$((ul_timeout_s * 1000))
        "$ul_pbin" usb-lock --lock-file "$ul_file" --timeout-ms "$ul_timeout_ms" -- "$@"
        return $?
    fi

    if command -v flock >/dev/null 2>&1; then
        ul_flock_help=$(flock --help 2>&1 || true)
        case "$ul_flock_help" in
            *-w*)
                case "$ul_flock_help" in
                    *-E*) flock -E 75 -w "$ul_timeout_s" "$ul_file" "$@" ;;
                    *) flock -w "$ul_timeout_s" "$ul_file" "$@" ;;
                esac
                return $?
                ;;
        esac
    fi

    ul_dir="${ul_file}.dir"
    ul_ds=$((ul_timeout_s * 10))
    [ "$ul_ds" -lt 1 ] && ul_ds=1
    if ! acquire_cmuboot_rw_lock "$ul_dir" "$ul_ds"; then
        return 75
    fi
    "$@"
    ul_rc=$?
    release_cmuboot_rw_lock "$ul_dir"
    return "$ul_rc"
}

# Boot-time on-demand FAT32 Live-USB persistence bootstrap (1-partition FAT32 Live USB):
#   1. Acquires shared `/run/mzd-init/usb-fat32.lock` inside `mzd-persist` and mounts
#      `boot_dev` strictly RO (<20 ms) to verify removable USB + `cmu-boot.toml` + `mzd-carrier`
#      and restore on-disk `greenlight-data/` (`wifi_psk`, `timezone`, `last_paired_iphone_mac`,
#      `vaults/bluez.vault`, `vaults/carplay-homekit.vault`) when Stage-1 RAM vault did not already
#      complete restore (`vault_complete == 0`).
#   2. On first boot ever (when `<run_dir>/wifi-psk` is still absent), performs ONE brief `rw,sync`
#      burst via `mzd-persist wifi-psk --live-usb` to pin CSPRNG WPA2-PSK + `mzd-vault.bin`
#      across restarts and immediately unmounts!
#   3. ONLY after verification & first-boot PSK pinning succeed, atomically publishes `boot_dev` to
#      `<run_dir>/live-usb-dev`.
# Usage: init_live_usb_persistence <boot_dev_or_dir> [run_dir] [bluez_dir] [carplay_dir] [mnt_dir] [lock_file] [vault_complete]
init_live_usb_persistence() {
    lu_target="$1"
    lu_run="${2:-/run/mzd-init}"
    lu_bluez="${3:-/var/lib/bluetooth}"
    lu_carplay="${4:-/var/lib/greenlight/carplay}"
    lu_mnt="${5:-/mnt/liveusb}"
    lu_lock="${6:-${MZD_USB_FAT32_LOCK:-/run/mzd-init/usb-fat32.lock}}"
    lu_vault_complete="${7:-0}"
    lu_log="${MZD_PERSIST_INIT_LOG:-/tmp/persist-init.log}"

    [ -n "$lu_target" ] || return 1
    lu_pbin=$(resolve_persist_bin 2>/dev/null || true)
    [ -n "$lu_pbin" ] || return 1

    lu_flag="--live-usb"
    if [ -d "$lu_target" ] && [ ! -L "$lu_target" ]; then
        lu_flag="--live-usb-dir"
    elif [ ! -b "$lu_target" ] || [ -L "$lu_target" ]; then
        return 1
    fi

    mkdir -p "$lu_run" "$lu_mnt" 2>/dev/null || true

    # Step 1: Strictly RO verification + restore (skip overwriting live /var/lib/bluetooth when
    # Stage-1 RAM vault already restored everything before Step 4 started bluetoothd!).
    if [ "$lu_vault_complete" = "1" ]; then
        if ! "$lu_pbin" status "$lu_flag" "$lu_target" \
            --live-usb-mount "$lu_mnt" \
            --usb-lock-file "$lu_lock" >>"$lu_log" 2>&1; then
            return 1
        fi
    else
        if ! "$lu_pbin" restore "$lu_flag" "$lu_target" \
            --live-usb-mount "$lu_mnt" \
            --usb-lock-file "$lu_lock" \
            --bluez-dir "$lu_bluez" \
            --carplay-dir "$lu_carplay" \
            --wifi-psk-out "$lu_run/wifi-psk" \
            --timezone-out "$lu_run/timezone" \
            --last-bt-mac-out "$lu_run/last-bt-mac" >>"$lu_log" 2>&1; then
            return 1
        fi
    fi

    # Step 2: First boot ever (no persisted Wi-Fi PSK yet) -> ONE brief rw,sync burst to pin
    # CSPRNG PSK + GLV1 BEFORE publishing live-usb-dev!
    if [ ! -s "$lu_run/wifi-psk" ] || [ -L "$lu_run/wifi-psk" ]; then
        "$lu_pbin" wifi-psk "$lu_flag" "$lu_target" \
            --live-usb-mount "$lu_mnt" \
            --usb-lock-file "$lu_lock" \
            --out "$lu_run/wifi-psk" >>"$lu_log" 2>&1 || true
    fi

    # Step 3: Publish verified removable Live-USB device atomically for on-demand persistence!
    lu_dev_file="$lu_run/live-usb-dev"
    lu_dev_tmp="${lu_dev_file}.tmp.$$"
    rm -f "$lu_dev_tmp" 2>/dev/null || true
    if ( umask 022 && printf '%s\n' "$lu_target" > "$lu_dev_tmp" ) 2>/dev/null; then
        mv -f "$lu_dev_tmp" "$lu_dev_file" 2>/dev/null || rm -f "$lu_dev_tmp" 2>/dev/null || true
    fi

    echo "MZD_LIVE_USB_PERSIST_OK: target=$lu_target vault_complete=$lu_vault_complete"
    return 0
}

# Discover the most recently paired iPhone Bluetooth MAC for Warm Fast-Connect (#3 / #41).
# Sources (highest priority first):
#   1. ${MZD_INIT_RUN_DIR:-/run/mzd-init}/last-bt-mac (pre-staged RAM vault from mzd-carrier)
#   2. ${CPRX_STATE_DIR:-/var/lib/greenlight/carplay}/bt-last.txt
#   3. <data_dir>/greenlight-data/last_paired_iphone_mac (plain single MAC)
#   4. <data_dir>/greenlight-data/carplay_pairings.glp (highest last_seen_epoch_s with bt_mac)
#   5. <bluez_dir>/*/*/info (restored BlueZ bonded device with [LinkKey] or Paired=true)
find_last_paired_bt_mac() {
    data_dir="$1"
    bluez_dir="${2:-/var/lib/bluetooth}"
    run_dir="${MZD_INIT_RUN_DIR:-/run/mzd-init}"
    carplay_dir="${CPRX_STATE_DIR:-/var/lib/greenlight/carplay}"

    for mac_file in "$run_dir/last-bt-mac" "$carplay_dir/bt-last.txt" "/var/lib/greenlight/carplay/bt-last.txt"; do
        if [ -f "$mac_file" ] && [ ! -L "$mac_file" ] && [ -r "$mac_file" ]; then
            cand=$(head -n 1 "$mac_file" 2>/dev/null | tr -d '\r\n ')
            if validate_bt_mac "$cand"; then
                printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
                return 0
            fi
        fi
    done

    mac_file="$data_dir/greenlight-data/last_paired_iphone_mac"
    if [ -n "$data_dir" ] && [ -f "$mac_file" ] && [ ! -L "$mac_file" ] && [ -r "$mac_file" ]; then
        cand=$(head -n 1 "$mac_file" 2>/dev/null | tr -d '\r\n ')
        if validate_bt_mac "$cand"; then
            printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
            return 0
        fi
    fi

    if [ -n "$data_dir" ]; then
        for glp_file in "$data_dir/greenlight-data/carplay_pairings.glp" "$data_dir/greenlight-data/carplay_pairings.glp.bak"; do
            [ -f "$glp_file" ] && [ ! -L "$glp_file" ] && [ -r "$glp_file" ] || continue
            # Strip binary GLP1 header bytes AND newlines (mzd-persist writes pretty-printed
            # multi-line JSON via serde_json::to_vec_pretty) so bt_mac and last_seen_epoch_s stay
            # inside the same '{' object chunk.
            cand=$( (LC_ALL=C tr -cd '\040-\176' < "$glp_file" 2>/dev/null; printf '\n') | awk '
                BEGIN { best_ts = -1; best_mac = "" }
                {
                    n = split($0, parts, "{")
                    for (i = 1; i <= n; i++) {
                        seg = parts[i]
                        mac = ""
                        ts = 0
                        if (match(seg, /"bt_mac"[[:space:]]*:[[:space:]]*"[0-9A-Fa-f:]+"/)) {
                            m = substr(seg, RSTART, RLENGTH)
                            sub(/.*"bt_mac"[[:space:]]*:[[:space:]]*"/, "", m)
                            sub(/".*/, "", m)
                            mac = m
                        }
                        if (match(seg, /"last_seen_epoch_s"[[:space:]]*:[[:space:]]*[0-9]+/)) {
                            t = substr(seg, RSTART, RLENGTH)
                            sub(/.*"last_seen_epoch_s"[[:space:]]*:[[:space:]]*/, "", t)
                            ts = t + 0
                        }
                        if (mac != "" && ts >= best_ts) {
                            best_ts = ts
                            best_mac = mac
                        }
                    }
                }
                END { if (best_mac != "") print best_mac }
            ' 2>/dev/null || true)
            if validate_bt_mac "$cand"; then
                printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
                return 0
            fi
        done
    fi

    if [ -d "$bluez_dir" ]; then
        for info in "$bluez_dir"/*/*/info; do
            [ -f "$info" ] && [ ! -L "$info" ] && [ -r "$info" ] || continue
            if grep -Eq '^(\[LinkKey\]|Paired=true)$' "$info" 2>/dev/null; then
                dev_dir=$(dirname "$info")
                cand=$(basename "$dev_dir")
                if validate_bt_mac "$cand"; then
                    printf '%s\n' "$(printf '%s' "$cand" | tr 'a-f' 'A-F')"
                    return 0
                fi
            fi
        done
    fi

    return 1
}

# Unpack a regular, non-symlink CMUBOOT/mzd-vault.bin (or legacy greenlight-vault.bin, <= 8192 B)
# under Direct-IBC where Stage-1 RAM vault handoff (0x37ff2000) did not run.
# Usage: unpack_cmuboot_vault_file <vault_file> [run_dir] [bluez_dir] [carplay_dir]
unpack_cmuboot_vault_file() {
    u_src="$1"
    u_run="${2:-/run/mzd-init}"
    u_bluez="${3:-/var/lib/bluetooth}"
    u_carplay="${4:-/var/lib/greenlight/carplay}"
    u_boot_bin="${MZD_BOOT_BIN:-/bin/mzd-carrier}"
    u_tmp="${TMPDIR:-/tmp}/.cmuboot-vault.$$.bin"

    [ -x "$u_boot_bin" ] || return 1
    [ -f "$u_src" ] && [ ! -L "$u_src" ] && [ -s "$u_src" ] || return 1

    u_sz=$(wc -c < "$u_src" 2>/dev/null | tr -d ' \t\r\n' || echo 0)
    case "$u_sz" in
        ""|*[!0-9]*) return 1 ;;
    esac
    if [ "$u_sz" -lt 16 ] || [ "$u_sz" -gt 8192 ]; then
        return 1
    fi

    rm -f "$u_tmp" 2>/dev/null || true
    if ! (
        umask 077
        dd if=/dev/zero bs=8192 count=1 of="$u_tmp" 2>/dev/null \
            && dd if="$u_src" of="$u_tmp" bs=8192 count=1 conv=notrunc 2>/dev/null
    ); then
        rm -f "$u_tmp" 2>/dev/null || true
        return 1
    fi

    u_out=$("$u_boot_bin" vault-unpack --dev "$u_tmp" --phys 0 --scrub \
        --run-dir "$u_run" --bluez-dir "$u_bluez" --carplay-dir "$u_carplay" \
        2>"${TMPDIR:-/tmp}/vault-cmuboot-unpack.log" || true)
    rm -f "$u_tmp" 2>/dev/null || true

    case "$u_out" in
        *VAULT_UNPACKED*)
            return 0
            ;;
    esac
    return 1
}
