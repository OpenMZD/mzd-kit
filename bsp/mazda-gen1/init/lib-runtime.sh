#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Full Offline Init Runtime Library (lazy-loaded deferred/Step-5 helpers).
#
# Auto-sources `lib-boot-fast.sh` (hot-boot subset) idempotently so every legacy caller
# sourcing `lib-runtime.sh` continues to see the complete single-source helper library.

_mzd_rt_dir=""
if [ -n "${MZD_INIT_DIR:-}" ]; then
    _mzd_rt_dir="$MZD_INIT_DIR"
else
    for _mzd_rt_cand in \
        "${INIT_DIR:-}" \
        "${SCRIPT_DIR:-}" \
        "${0%/*}" \
        "./bsp/mazda-gen1/init" \
        "/etc/mzd/init"; do
        if [ -n "$_mzd_rt_cand" ] && [ -f "${_mzd_rt_cand}/lib-boot-fast.sh" ] && [ -r "${_mzd_rt_cand}/lib-boot-fast.sh" ] && [ ! -L "${_mzd_rt_cand}/lib-boot-fast.sh" ]; then
            _mzd_rt_dir="$_mzd_rt_cand"
            break
        fi
    done
fi

_mzd_rt_rc=0
if [ -z "$_mzd_rt_dir" ]; then
    echo "MZD_INIT_ERR: lib-runtime.sh could not locate lib-boot-fast.sh" >&2
    _mzd_rt_rc=1
elif [ "${_MZD_LIB_BOOT_FAST_LOADED:-0}" != "1" ]; then
    if [ -f "${_mzd_rt_dir}/lib-boot-fast.sh" ] && [ -r "${_mzd_rt_dir}/lib-boot-fast.sh" ] && [ ! -L "${_mzd_rt_dir}/lib-boot-fast.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-boot-fast.sh
        . "${_mzd_rt_dir}/lib-boot-fast.sh" || _mzd_rt_rc=1
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_rt_dir}/lib-boot-fast.sh" >&2
        _mzd_rt_rc=1
    fi
fi

if [ "${_MZD_LIB_RUNTIME_LOADED:-0}" = "1" ]; then
    unset _mzd_rt_dir _mzd_rt_cand
    if [ "$_mzd_rt_rc" -ne 0 ]; then
        unset _mzd_rt_rc
        return 1 2>/dev/null || exit 1
    fi
    unset _mzd_rt_rc
    return 0 2>/dev/null || exit 0
fi
_MZD_LIB_RUNTIME_LOADED=1

if [ -n "$_mzd_rt_dir" ]; then
    if [ -f "${_mzd_rt_dir}/lib-runtime-boot.sh" ] && [ -r "${_mzd_rt_dir}/lib-runtime-boot.sh" ] && [ ! -L "${_mzd_rt_dir}/lib-runtime-boot.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-runtime-boot.sh
        . "${_mzd_rt_dir}/lib-runtime-boot.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_rt_dir}/lib-runtime-boot.sh" >&2
        _mzd_rt_rc=1
    fi
    if [ -f "${_mzd_rt_dir}/lib-runtime-persist.sh" ] && [ -r "${_mzd_rt_dir}/lib-runtime-persist.sh" ] && [ ! -L "${_mzd_rt_dir}/lib-runtime-persist.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-runtime-persist.sh
        . "${_mzd_rt_dir}/lib-runtime-persist.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_rt_dir}/lib-runtime-persist.sh" >&2
        _mzd_rt_rc=1
    fi
    if [ -f "${_mzd_rt_dir}/lib-runtime-storage.sh" ] && [ -r "${_mzd_rt_dir}/lib-runtime-storage.sh" ] && [ ! -L "${_mzd_rt_dir}/lib-runtime-storage.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-runtime-storage.sh
        . "${_mzd_rt_dir}/lib-runtime-storage.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_rt_dir}/lib-runtime-storage.sh" >&2
        _mzd_rt_rc=1
    fi
    if [ -f "${_mzd_rt_dir}/lib-runtime-wifi.sh" ] && [ -r "${_mzd_rt_dir}/lib-runtime-wifi.sh" ] && [ ! -L "${_mzd_rt_dir}/lib-runtime-wifi.sh" ]; then
        # shellcheck source=bsp/mazda-gen1/init/lib-runtime-wifi.sh
        . "${_mzd_rt_dir}/lib-runtime-wifi.sh"
    else
        echo "MZD_INIT_ERR: missing or symlinked helper: ${_mzd_rt_dir}/lib-runtime-wifi.sh" >&2
        _mzd_rt_rc=1
    fi
fi
if [ "$_mzd_rt_rc" -ne 0 ]; then
    unset _MZD_LIB_RUNTIME_LOADED _mzd_rt_dir _mzd_rt_cand _mzd_rt_rc
    return 1 2>/dev/null || exit 1
fi
unset _mzd_rt_dir _mzd_rt_cand _mzd_rt_rc
