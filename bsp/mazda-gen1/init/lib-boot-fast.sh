#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Hot-Boot POSIX Runtime Library (fast-path subset of lib-runtime.sh).
#
# Sourced at T=0 by `/init` (and auto-sourced by `lib-runtime.sh` with an idempotent guard)
# so cold Path A boots parse strictly the early-boot / RO-persist / Mesa-stage / early-radio
# modules instead of the full deferred USB/menu/diag library.

if [ "${_MZD_LIB_BOOT_FAST_LOADED:-0}" = "1" ]; then
    return 0 2>/dev/null || exit 0
fi
_MZD_LIB_BOOT_FAST_LOADED=1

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
MZD_LIVE_USB_BOOT="${MZD_LIVE_USB_BOOT:-0}"
MZD_SKIP_P3_BOOT=0
MZD_CONFIRM_INSTALL=0

MZD_BOOT_DEV=""
MZD_BOOT_DISK=""
MZD_USB_MEDIA_DEV=""
MZD_USB_MEDIA_FSTYPE=""

_mzd_fast_dir=""
if [ -n "${MZD_INIT_DIR:-}" ]; then
    _mzd_fast_dir="$MZD_INIT_DIR"
else
    for _mzd_fd_cand in \
        "${INIT_DIR:-}" \
        "${SCRIPT_DIR:-}" \
        "${0%/*}" \
        "./bsp/mazda-gen1/init" \
        "/etc/mzd/init"; do
        if [ -n "$_mzd_fd_cand" ] && [ -f "${_mzd_fd_cand}/lib-boot-core.sh" ] && [ -r "${_mzd_fd_cand}/lib-boot-core.sh" ] && [ ! -L "${_mzd_fd_cand}/lib-boot-core.sh" ]; then
            _mzd_fast_dir="$_mzd_fd_cand"
            break
        fi
    done
fi
_mzd_fast_rc=0
if [ -z "$_mzd_fast_dir" ]; then
    echo "MZD_INIT_ERR: lib-boot-fast.sh could not locate lib-boot-core.sh" >&2
    _mzd_fast_rc=1
else
    if [ -f "${_mzd_fast_dir}/lib-identity.sh" ] && [ -r "${_mzd_fast_dir}/lib-identity.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-identity.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-identity.sh
        . "${_mzd_fast_dir}/lib-identity.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-identity.sh" >&2
        _mzd_fast_rc=1
    fi
    if [ -f "${_mzd_fast_dir}/lib-boot-core.sh" ] && [ -r "${_mzd_fast_dir}/lib-boot-core.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-boot-core.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-core.sh
        . "${_mzd_fast_dir}/lib-boot-core.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-boot-core.sh" >&2
        _mzd_fast_rc=1
    fi
    if [ -f "${_mzd_fast_dir}/lib-boot-p3-mount.sh" ] && [ -r "${_mzd_fast_dir}/lib-boot-p3-mount.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-boot-p3-mount.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-p3-mount.sh
        . "${_mzd_fast_dir}/lib-boot-p3-mount.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-boot-p3-mount.sh" >&2
        _mzd_fast_rc=1
    fi
    if [ -f "${_mzd_fast_dir}/lib-boot-p3-init.sh" ] && [ -r "${_mzd_fast_dir}/lib-boot-p3-init.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-boot-p3-init.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-p3-init.sh
        . "${_mzd_fast_dir}/lib-boot-p3-init.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-boot-p3-init.sh" >&2
        _mzd_fast_rc=1
    fi
    if [ -f "${_mzd_fast_dir}/lib-boot-stage.sh" ] && [ -r "${_mzd_fast_dir}/lib-boot-stage.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-boot-stage.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-stage.sh
        . "${_mzd_fast_dir}/lib-boot-stage.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-boot-stage.sh" >&2
        _mzd_fast_rc=1
    fi
    if [ -f "${_mzd_fast_dir}/lib-boot-radio.sh" ] && [ -r "${_mzd_fast_dir}/lib-boot-radio.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-boot-radio.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-radio.sh
        . "${_mzd_fast_dir}/lib-boot-radio.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-boot-radio.sh" >&2
        _mzd_fast_rc=1
    fi
    if [ -f "${_mzd_fast_dir}/lib-boot-hw.sh" ] && [ -r "${_mzd_fast_dir}/lib-boot-hw.sh" ] && [ ! -L "${_mzd_fast_dir}/lib-boot-hw.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-hw.sh
        . "${_mzd_fast_dir}/lib-boot-hw.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_fast_dir}/lib-boot-hw.sh" >&2
        _mzd_fast_rc=1
    fi
fi
if [ "$_mzd_fast_rc" -ne 0 ]; then
    unset _MZD_LIB_BOOT_FAST_LOADED _mzd_fast_dir _mzd_fd_cand _mzd_fast_rc
    return 1 2>/dev/null || exit 1
fi
unset _mzd_fast_dir _mzd_fd_cand _mzd_fast_rc
