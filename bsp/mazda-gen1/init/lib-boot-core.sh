#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Hot-Boot Core Validation, Cmdline, Scheduling & System Discovery Helpers.

# Emit CLOCK_MONOTONIC microsecond milestone aligned with greenlight-boot-prof (#3).
boot_stage() {
    stage_name="$1"
    if [ -r /proc/uptime ]; then
        us=$(awk '{printf "%.0f", $1 * 1000000}' /proc/uptime 2>/dev/null || echo 0)
    else
        us=0
    fi
    _bs_line="BOOT_STAGE ${stage_name} ${us}"
    echo "$_bs_line"
    if [ -n "${MZD_INIT_LOG:-}" ] && [ ! -L "$MZD_INIT_LOG" ]; then
        printf '%s\n' "$_bs_line" >> "$MZD_INIT_LOG" 2>/dev/null || true
    fi
}

validate_posix_tz() {
    tz="$1"
    [ -n "$tz" ] || return 1
    [ "${#tz}" -le 64 ] || return 1
    case "$tz" in
        /*|-*|*..*|*[!A-Za-z0-9_+,.:/-]*)
            return 1
            ;;
    esac
    return 0
}

validate_ipv4() {
    ip_part="$1"
    old_ifs="$IFS"
    IFS="."
    # shellcheck disable=SC2086
    set -- $ip_part
    IFS="$old_ifs"
    [ "$#" -eq 4 ] || return 1
    for oct in "$1" "$2" "$3" "$4"; do
        case "$oct" in
            ""|*[!0-9]*) return 1 ;;
        esac
        [ "$oct" -ge 0 ] && [ "$oct" -le 255 ] || return 1
    done
    return 0
}

validate_ipv4_cidr() {
    cidr="$1"
    case "$cidr" in
        */*)
            ip_part="${cidr%%/*}"
            pfx="${cidr#*/}"
            ;;
        *)
            return 1
            ;;
    esac
    case "$pfx" in
        ""|*[!0-9]*) return 1 ;;
    esac
    [ "$pfx" -ge 1 ] && [ "$pfx" -le 32 ] || return 1
    validate_ipv4 "$ip_part"
}

# Parse kernel cmdline with strict fail-closed production defaults.
# Usage: parse_cmdline [/proc/cmdline]
parse_cmdline() {
    cmdline_file="${1:-/proc/cmdline}"
    MZD_BENCH=0
    MZD_TELNET=0
    MZD_VERBOSE=0
    MZD_TZ_CMDLINE=""
    MZD_BENCH_IP=""
    MZD_BENCH_GW=""
    MZD_WIFI_CHANNEL="11"
    MZD_WIFI_CHANNEL_EXPLICIT=0
    MZD_WIFI_AUTO_CHANNEL=0
    MZD_CAM_VDIC=0
    MZD_CAM_VDIC_EXPLICIT=0
    MZD_CAM_VDIC_REASON=""
    MZD_CAMERA_DIAGNOSTICS=0
    MZD_ENABLE_MZDD=1
    MZD_CMDLINE_MZDD=""
    MZD_SKIP_BOOT_MENU=0
    MZD_BOOT_MENU_PROBE_MS=0
    MZD_LIVE_USB_BOOT=0
    MZD_SKIP_P3_BOOT=0
    MZD_CONFIRM_INSTALL=0
    MZD_STAGE1_VER=""
    MZD_STAGE1_TARGET=""

    [ -r "$cmdline_file" ] || return 0
    raw_cmd=$(cat "$cmdline_file" 2>/dev/null || true)

    for tok in $raw_cmd; do
        case "$tok" in
            mzd.bench=1|greenlight.bench=1)
                MZD_BENCH=1
                ;;
            mzd.telnet=1|greenlight.telnet=1)
                MZD_TELNET=1
                ;;
            mzd.verbose=1|greenlight.verbose=1)
                MZD_VERBOSE=1
                ;;
            mzd.wifi_auto_channel=1|greenlight.wifi_auto_channel=1|MZD_WIFI_AUTO_CHANNEL=1)
                MZD_WIFI_AUTO_CHANNEL=1
                ;;
            mzd.wifi_auto_channel=0|greenlight.wifi_auto_channel=0|MZD_WIFI_AUTO_CHANNEL=0)
                MZD_WIFI_AUTO_CHANNEL=0
                ;;
            mzd.wifi_channel=*|greenlight.wifi_channel=*|MZD_WIFI_CHANNEL=*)
                val="${tok#*=}"
                case "$val" in
                    1|6|11)
                        MZD_WIFI_CHANNEL="$val"
                        MZD_WIFI_CHANNEL_EXPLICIT=1
                        ;;
                esac
                ;;
            mzd.cam_vdic=0|greenlight.cam_vdic=0|MZD_CAM_VDIC=0)
                MZD_CAM_VDIC=0
                MZD_CAM_VDIC_EXPLICIT=1
                ;;
            mzd.cam_vdic=1|greenlight.cam_vdic=1|MZD_CAM_VDIC=1)
                MZD_CAM_VDIC=1
                MZD_CAM_VDIC_EXPLICIT=1
                ;;
            mzd.cam_diag=0|greenlight.cam_diag=0|MZD_CAMERA_DIAGNOSTICS=0)
                MZD_CAMERA_DIAGNOSTICS=0
                ;;
            mzd.cam_diag=1|greenlight.cam_diag=1|MZD_CAMERA_DIAGNOSTICS=1)
                MZD_CAMERA_DIAGNOSTICS=1
                ;;
            mzd.mzdd=0|MZD_MZDD=0)
                MZD_ENABLE_MZDD=0
                MZD_CMDLINE_MZDD="0"
                ;;
            mzd.mzdd=1|MZD_MZDD=1)
                MZD_ENABLE_MZDD=1
                MZD_CMDLINE_MZDD="1"
                ;;
            mzd_boot.skip_menu=1)
                MZD_SKIP_BOOT_MENU=1
                ;;
            mzd_boot.live_usb=1)
                MZD_LIVE_USB_BOOT=1
                ;;
            mzd_boot.stage1_ver=*)
                val="${tok#*=}"
                if [ -n "$val" ] && [ "${#val}" -le 32 ]; then
                    cleaned=$(printf '%s' "$val" | tr -cd '0-9A-Za-z._+-')
                    [ "$cleaned" = "$val" ] && MZD_STAGE1_VER="$val"
                fi
                ;;
            mzd_boot.target=os|mzd_boot.target=stage2|mzd_boot.target=bench)
                MZD_STAGE1_TARGET="${tok#*=}"
                ;;
            mzd_boot.skip_p3=1)
                MZD_SKIP_P3_BOOT=1
                ;;
            mzd_boot.confirm_install=1)
                MZD_CONFIRM_INSTALL=1
                ;;
            mzd_boot.menu_probe_ms=*)
                val="${tok#*=}"
                case "$val" in
                    ''|*[!0-9]*) ;;
                    *)
                        if [ "$val" -le 5000 ]; then
                            MZD_BOOT_MENU_PROBE_MS="$val"
                        fi
                        ;;
                esac
                ;;
            mzd.tz=*|greenlight.tz=*)
                val="${tok#*=}"
                if validate_posix_tz "$val"; then
                    MZD_TZ_CMDLINE="$val"
                fi
                ;;
            mzd.bench_ip=*|greenlight.bench_ip=*)
                val="${tok#*=}"
                if validate_ipv4_cidr "$val"; then
                    MZD_BENCH_IP="$val"
                fi
                ;;
            mzd.bench_gw=*|greenlight.bench_gw=*)
                val="${tok#*=}"
                if validate_ipv4 "$val"; then
                    MZD_BENCH_GW="$val"
                fi
                ;;
        esac
    done
}

# Decide whether optional Layer-1 `mzdd` should be launched at boot.
# Precedence:
#   1. Explicit kernel cmdline `mzd.mzdd=0` -> disabled (return 1)
#   2. Explicit kernel cmdline `mzd.mzdd=1` -> enabled  (return 0, overrides marker)
#   3. Regular non-symlink marker `/etc/mzd/mzdd-disabled` (staged by `[runtime] mzdd = false`) -> disabled (return 1)
#   4. Default -> enabled (return 0)
should_launch_mzdd() {
    mzdd_marker="${1:-/etc/mzd/mzdd-disabled}"
    if [ "$MZD_CMDLINE_MZDD" = "0" ]; then
        return 1
    fi
    if [ "$MZD_CMDLINE_MZDD" = "1" ]; then
        return 0
    fi
    if [ -f "$mzdd_marker" ] && [ ! -L "$mzdd_marker" ]; then
        return 1
    fi
    return 0
}

# Check whether a mountpoint path is already mounted in /proc/mounts.
# Usage: mount_is_mounted <mountpoint> [proc_mounts_file]
mount_is_mounted() {
    mim_mp="$1"
    mim_file="${2:-/proc/mounts}"
    [ -r "$mim_file" ] || return 1
    awk -v mp="$mim_mp" '$2 == mp { found = 1; exit } END { exit(found ? 0 : 1) }' "$mim_file" 2>/dev/null
}

# Resolve Stock 3.0.35 0..=7,783 backup image across both RAM initramfs and post-switch_root boots.
# Usage: resolve_stock_toob_path [primary] [fallback]
resolve_stock_toob_path() {
    rst_pri="${1:-/lib/stock/ffx00-stock.bin}"
    rst_fb="${2:-/run/mzd-boot/ffx00-stock.bin}"
    if [ -f "$rst_pri" ] && [ ! -L "$rst_pri" ]; then
        printf '%s\n' "$rst_pri"
        return 0
    fi
    if [ -f "$rst_fb" ] && [ ! -L "$rst_fb" ]; then
        printf '%s\n' "$rst_fb"
        return 0
    fi
    printf '%s\n' "$rst_pri"
    return 1
}

# Run a background bring-up command at reduced CPU scheduling priority (+10 nice) whenever a
# working `nice` or `renice` binary is available, falling back cleanly to direct execution if
# absent so minimal initramfs builds never crash-loop.
# Run a command at a specified positive nice level (`0..19`, e.g. `+5` for early parallel radio
# bring-up while `mzd-guest` runs at `nice -5`, or `+10` for batch jobs via `run_low_prio`).
# Handles BusyBox `renice`-only builds (no `nice` applet) cleanly by spawning a child shell so
# `$$` is strictly the child PID (NEVER mutating `/init`'s own nice=0) and `exec`s `"$@"`.
# Usage: run_at_nice <nice_0_to_19> <cmd> [args...]
run_at_nice() {
    _ran_n="$1"
    shift
    case "$_ran_n" in
        0)
            "$@"
            return $?
            ;;
        ''|*[!0-9]*)
            _ran_n=10
            ;;
    esac
    if [ "$_ran_n" -gt 19 ]; then
        _ran_n=19
    fi
    if [ -x /usr/bin/nice ] && [ ! -L /usr/bin/nice ]; then
        /usr/bin/nice -n "$_ran_n" "$@"
    elif [ -x /bin/nice ] && /bin/nice -n "$_ran_n" true 2>/dev/null; then
        /bin/nice -n "$_ran_n" "$@"
    elif [ -x /bin/renice ] && [ -x /bin/sh ]; then
        /bin/sh -c '_n="$1"; shift; /bin/renice "$_n" "$$" >/dev/null 2>&1 || true; exec "$@"' _ "$_ran_n" "$@"
    elif command -v nice >/dev/null 2>&1 && nice -n "$_ran_n" true 2>/dev/null; then
        nice -n "$_ran_n" "$@"
    elif command -v renice >/dev/null 2>&1 && command -v sh >/dev/null 2>&1; then
        sh -c '_n="$1"; shift; renice "$_n" "$$" >/dev/null 2>&1 || true; exec "$@"' _ "$_ran_n" "$@"
    else
        "$@"
    fi
}

# Run a background bring-up command at reduced CPU scheduling priority (+10 nice).
run_low_prio() {
    run_at_nice 10 "$@"
}

# Promote early-boot `nice +5` radio daemons back to normal `nice 0` immediately on `guest_warmed`.
# Accepts pidfile paths (starting with `/`, symlinks rejected) or numeric PIDs; refuses PID 1.
# On Linux, expands `/proc/<pid>/task/*` so every worker thread of multi-threaded daemons (e.g.
# `cprxd`) is promoted to `nice 0` (Linux `setpriority(PRIO_PROCESS)` is per-thread!).
# Usage: promote_pids_nice0 [pidfile_or_pid...]
promote_pids_nice0() {
    _p0_pids=""
    for _p0_arg in "$@"; do
        _p0_val=""
        case "$_p0_arg" in
            /*)
                if [ -f "$_p0_arg" ] && [ ! -L "$_p0_arg" ] && [ -r "$_p0_arg" ]; then
                    IFS= read -r _p0_val < "$_p0_arg" 2>/dev/null || _p0_val=""
                    _p0_val="${_p0_val%%[!0-9]*}"
                fi
                ;;
            *)
                _p0_val="$_p0_arg"
                ;;
        esac
        case "$_p0_val" in
            ''|0|1|*[!0-9]*) continue ;;
        esac
        if [ -d "/proc/${_p0_val}/task" ] && [ ! -L "/proc/${_p0_val}/task" ]; then
            _p0_added_tid=0
            for _p0_td in "/proc/${_p0_val}/task"/*; do
                _p0_tid="${_p0_td##*/}"
                case "$_p0_tid" in
                    ''|0|1|*[!0-9]*) continue ;;
                esac
                _p0_pids="${_p0_pids} ${_p0_tid}"
                _p0_added_tid=1
            done
            if [ "$_p0_added_tid" -eq 0 ]; then
                _p0_pids="${_p0_pids} ${_p0_val}"
            fi
        else
            _p0_pids="${_p0_pids} ${_p0_val}"
        fi
    done
    [ -n "$_p0_pids" ] || return 0
    # IMPORTANT: pass absolute priority `0` WITHOUT `-n`! In BusyBox & BSD `renice`, `-n 0`
    # means relative increment `+0` (leaving `nice +5` daemons stuck at +5!), whereas `renice 0`
    # sets absolute priority 0 across BusyBox, GNU util-linux, and BSD.
    if [ -n "${MZD_RENICE_BIN:-}" ] && [ -x "$MZD_RENICE_BIN" ] && [ ! -L "$MZD_RENICE_BIN" ]; then
        # shellcheck disable=SC2086
        "$MZD_RENICE_BIN" 0 $_p0_pids >/dev/null 2>&1 || true
    elif [ -x /bin/renice ]; then
        # shellcheck disable=SC2086
        /bin/renice 0 $_p0_pids >/dev/null 2>&1 || true
    elif command -v renice >/dev/null 2>&1; then
        # shellcheck disable=SC2086
        renice 0 $_p0_pids >/dev/null 2>&1 || true
    fi
    return 0
}

# Lower scheduling priority of the CURRENT shell/subshell process (+10 nice) without ever
# touching PID 1 (`$$` inside a POSIX subshell expands to the parent shell's PID!).
# On Linux, pure-shell `read -r _pid _ < /proc/self/stat` obtains the subshell's own kernel PID
# with ZERO forks; falls back cleanly to `sh -c 'echo "$PPID"'` when `/proc/self/stat` is absent.
renice_self_low_prio() {
    _r_pid=""
    if [ -r /proc/self/stat ]; then
        read -r _r_pid _ < /proc/self/stat 2>/dev/null || _r_pid=""
    fi
    if [ -z "$_r_pid" ]; then
        _r_pid=$(sh -c 'echo "$PPID"' 2>/dev/null || echo "")
    fi
    case "$_r_pid" in
        ''|1|*[!0-9]*) return 0 ;;
    esac
    if [ -x /bin/renice ]; then
        /bin/renice -n 10 "$_r_pid" >/dev/null 2>&1 || /bin/renice 10 "$_r_pid" >/dev/null 2>&1 || true
    elif command -v renice >/dev/null 2>&1; then
        renice -n 10 "$_r_pid" >/dev/null 2>&1 || renice 10 "$_r_pid" >/dev/null 2>&1 || true
    fi
    return 0
}

# Resolve POSIX TZ cleanly: cmdline -> persisted data_dir file -> UTC0.
# NEVER hardcodes Madison / CST6CDT.
resolve_timezone() {
    cmdline_tz="$1"
    data_dir="$2"

    if validate_posix_tz "$cmdline_tz"; then
        printf '%s\n' "$cmdline_tz"
        return 0
    fi

    if [ -n "$data_dir" ]; then
        for cand in "$data_dir/greenlight-data/timezone" "$data_dir/etc/TZ"; do
            if [ -f "$cand" ] && [ ! -L "$cand" ] && [ -r "$cand" ]; then
                val=$(head -n 1 "$cand" 2>/dev/null | tr -d '\r\n ')
                if validate_posix_tz "$val"; then
                    printf '%s\n' "$val"
                    return 0
                fi
            fi
        done
    fi

    printf 'UTC0\n'
}

# Read per-car CSPRNG WPA2 PSK from /run/mzd-init/wifi-psk or optional data_dir, falling back
# to a fresh BusyBox-universal CSPRNG passphrase (NEVER a hardcoded static passphrase!).
read_wifi_psk() {
    data_dir="$1"
    for cand in "/run/mzd-init/wifi-psk" "/run/mzd-init/wifi.psk" "$data_dir/greenlight-data/wifi_psk"; do
        if [ -f "$cand" ] && [ ! -L "$cand" ] && [ -r "$cand" ]; then
            val=$(head -n 1 "$cand" 2>/dev/null | tr -d '\r\n')
            if validate_wifi_psk "$val"; then
                printf '%s\n' "$val"
                return 0
            fi
        fi
    done
    # BusyBox + POSIX-universal CSPRNG fallback (zero hardcoded PSK, works without GNU/DESKTOP od)
    fallback=$(LC_ALL=C tr -dc 'A-Za-z0-9' < /dev/urandom 2>/dev/null | head -c 20 || true)
    if validate_wifi_psk "$fallback"; then
        printf '%s\n' "$fallback"
        return 0
    fi
    return 1
}

# Dynamically discover the authoritative `imx-drm` KMS device node via sysfs (never hardcodes
# a card index; skips renderD* and etnaviv GPU-only nodes).
# Usage: discover_imx_drm_node [sys_drm_root] [dev_dri_root]
discover_imx_drm_node() {
    drm_sys="${1:-/sys/class/drm}"
    drm_dev="${2:-/dev/dri}"
    [ -d "$drm_sys" ] || return 1
    for card_dir in "$drm_sys"/card[0-9]*; do
        [ -d "$card_dir" ] || continue
        card_name="${card_dir##*/}"
        case "$card_name" in
            *-*) continue ;;
        esac
        uevent="$card_dir/device/uevent"
        [ -r "$uevent" ] || continue
        while IFS= read -r _drm_line || [ -n "$_drm_line" ]; do
            case "$_drm_line" in
                DRIVER=imx-drm|OF_COMPATIBLE_0=fsl,imx-drm)
                    printf '%s/%s\n' "$drm_dev" "$card_name"
                    return 0
                    ;;
            esac
        done < "$uevent"
    done
    return 1
}
