#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Removable USB/SD Storage Discovery & Boot-Stock Escape Scanner.

# Return parent disk basename for a removable USB-mass-storage partition path, strictly
# rejecting ALL internal flash / MMC controllers (Zero-Brick defense-in-depth: on Mazda Gen-1,
# internal eMMC usdhc3 IS mmcblk0 while removable SD & USB ports sit behind usbh1 as /dev/sd*).
# Examples: /dev/sda1 -> sda, /dev/sdb12 -> sdb
# Rejects:  mmcblk*, mtd*, ubi*, loop*, ram*, zram*
disk_name_of_part() {
    base="${1##*/}"
    case "$base" in
        mmcblk*|mtd*|ubi*|loop*|ram*|zram*)
            return 1
            ;;
        sd[a-z][0-9]*)
            # Strip trailing digits (sd[a-z] is 3 chars) using pure POSIX parameter expansion
            _dnp_suf="${base#???}"
            printf '%s\n' "${base%"$_dnp_suf"}"
            return 0
            ;;
        sd[a-z])
            printf '%s\n' "$base"
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# Pure-shell disk-name extraction into _DISK_NAME_OUT (ZERO subshell or external forks).
_sd_disk_name_into() {
    _sdi_base="${1##*/}"
    _DISK_NAME_OUT=""
    case "$_sdi_base" in
        sd[a-z][0-9]*)
            _sdi_suf="${_sdi_base#???}"
            _DISK_NAME_OUT="${_sdi_base%"$_sdi_suf"}"
            return 0
            ;;
        sd[a-z])
            _DISK_NAME_OUT="$_sdi_base"
            return 0
            ;;
        *)
            return 1
            ;;
    esac
}

# Pure-shell sysfs sector-count lookup into _DEV_SYSFS_SIZE ("0", "499744768", or "" if absent).
# Only reads default `/sys/block` for real block devices (`-b`) so offline unit tests on Linux CI
# hosts (which have a real `/sys/block/sda`) never mix host sysfs with mock files!
_dev_sysfs_size() {
    _dss_dev="$1"
    _dss_disk="$2"
    _dss_base="$3"
    _dss_sys="${4:-}"
    _DEV_SYSFS_SIZE=""
    if [ -z "$_dss_sys" ]; then
        [ -b "$_dss_dev" ] || return 0
        _dss_sys="/sys/block"
    fi
    if [ "$_dss_base" != "$_dss_disk" ] && [ -r "${_dss_sys}/${_dss_disk}/${_dss_base}/size" ]; then
        read -r _DEV_SYSFS_SIZE < "${_dss_sys}/${_dss_disk}/${_dss_base}/size" 2>/dev/null || _DEV_SYSFS_SIZE=""
    elif [ -r "${_dss_sys}/${_dss_disk}/size" ]; then
        read -r _DEV_SYSFS_SIZE < "${_dss_sys}/${_dss_disk}/size" 2>/dev/null || _DEV_SYSFS_SIZE=""
    fi
    case "$_DEV_SYSFS_SIZE" in
        *[!0-9]*) _DEV_SYSFS_SIZE="" ;;
    esac
    return 0
}

# Pure-shell lookup in a `|`-delimited `(dev, size[, kind])` probe cache file (ZERO forks).
_probe_cache_lookup() {
    _pcl_file="$1"
    _pcl_dev="$2"
    _pcl_sz="$3"
    _SEEN_CACHE_KIND=""
    [ -n "$_pcl_file" ] && [ -f "$_pcl_file" ] && [ ! -L "$_pcl_file" ] || return 1
    while IFS='|' read -r _pcl_d _pcl_s _pcl_k; do
        if [ "$_pcl_d" = "$_pcl_dev" ] && [ "$_pcl_s" = "$_pcl_sz" ]; then
            _SEEN_CACHE_KIND="${_pcl_k:-seen}"
            return 0
        fi
    done < "$_pcl_file"
    return 1
}

# Pure-shell prune of stale entries from a `|`-delimited `(dev, size[, extra])` probe cache.
# Evicts entries whose device disappeared, dropped to `size == 0`, or changed `size` (hot-swap!).
# Preserves surviving lines verbatim; steady-state polls perform ZERO writes and ZERO forks.
_probe_cache_prune() {
    _pcp_file="$1"
    _pcp_sys="${2:-}"
    [ -n "$_pcp_file" ] && [ -f "$_pcp_file" ] && [ ! -L "$_pcp_file" ] || return 0
    _pcp_dirty=0
    while IFS= read -r _pcp_line; do
        case "$_pcp_line" in
            *'|'*) ;;
            *) _pcp_dirty=1; break ;;
        esac
        _pcp_d="${_pcp_line%%|*}"
        _pcp_tail="${_pcp_line#*|}"
        _pcp_s="${_pcp_tail%%|*}"
        if [ -z "$_pcp_d" ] || [ -z "$_pcp_s" ] || [ ! -e "$_pcp_d" ] || [ -L "$_pcp_d" ]; then
            _pcp_dirty=1
            break
        fi
        if ! _sd_disk_name_into "$_pcp_d"; then
            _pcp_dirty=1
            break
        fi
        _dev_sysfs_size "$_pcp_d" "$_DISK_NAME_OUT" "${_pcp_d##*/}" "$_pcp_sys"
        _pcp_cur="${_DEV_SYSFS_SIZE:-unknown}"
        if [ "$_pcp_cur" = "0" ] || [ "$_pcp_cur" != "$_pcp_s" ]; then
            _pcp_dirty=1
            break
        fi
    done < "$_pcp_file"
    [ "$_pcp_dirty" -eq 0 ] && return 0

    _pcp_tmp="${_pcp_file}.tmp.$$"
    : > "$_pcp_tmp" 2>/dev/null || return 0
    while IFS= read -r _pcp_line; do
        case "$_pcp_line" in
            *'|'*) ;;
            *) continue ;;
        esac
        _pcp_d="${_pcp_line%%|*}"
        _pcp_tail="${_pcp_line#*|}"
        _pcp_s="${_pcp_tail%%|*}"
        [ -n "$_pcp_d" ] && [ -n "$_pcp_s" ] && [ -e "$_pcp_d" ] && [ ! -L "$_pcp_d" ] || continue
        _sd_disk_name_into "$_pcp_d" || continue
        _dev_sysfs_size "$_pcp_d" "$_DISK_NAME_OUT" "${_pcp_d##*/}" "$_pcp_sys"
        _pcp_cur="${_DEV_SYSFS_SIZE:-unknown}"
        [ "$_pcp_cur" = "0" ] && continue
        [ "$_pcp_cur" = "$_pcp_s" ] || continue
        printf '%s\n' "$_pcp_line" >> "$_pcp_tmp" 2>/dev/null || true
    done < "$_pcp_file"
    mv -f "$_pcp_tmp" "$_pcp_file" 2>/dev/null || rm -f "$_pcp_tmp" 2>/dev/null || true
    return 0
}

# Fail-closed check whether a disk basename is a removable, writable USB/SD mass-storage disk
# (`sd[a-z]` ONLY — strictly rejects internal `mmcblk*`/`ffx*`/`mtd*`, non-removable disks,
# and read-only Mazda OEM Nav SD cards via `/sys/block/<disk>/{removable,ro}`).
# Pure-shell `read -r` (ZERO external `head`/`tr` forks!).
# Usage: is_removable_writable_sd_disk <disk_name> [part_name] [sys_block_dir]
is_removable_writable_sd_disk() {
    rw_disk="$1"
    rw_part="${2:-}"
    rw_sys="${3:-/sys/block}"
    case "$rw_disk" in
        sd[a-z]) ;;
        *) return 1 ;;
    esac
    [ -d "${rw_sys}/${rw_disk}" ] || return 1
    if [ -r "${rw_sys}/${rw_disk}/removable" ]; then
        rw_rem=""
        read -r rw_rem < "${rw_sys}/${rw_disk}/removable" 2>/dev/null || rw_rem=""
        [ "$rw_rem" = "1" ] || return 1
    else
        return 1
    fi
    if [ -r "${rw_sys}/${rw_disk}/ro" ]; then
        rw_ro=""
        read -r rw_ro < "${rw_sys}/${rw_disk}/ro" 2>/dev/null || rw_ro=""
        [ "$rw_ro" = "1" ] && return 1
    fi
    if [ -n "$rw_part" ] && [ -r "${rw_sys}/${rw_disk}/${rw_part}/ro" ]; then
        rw_pro=""
        read -r rw_pro < "${rw_sys}/${rw_disk}/${rw_part}/ro" 2>/dev/null || rw_pro=""
        [ "$rw_pro" = "1" ] && return 1
    fi
    return 0
}

# Read ext4 volume label (s_volume_name[16]) using sector-aligned dd (zero blkid dependency).
# Stops at the first NUL byte so stale bytes after '\0' in s_volume_name[16] never corrupt matching.
# Prints label and returns 0 if ext4 superblock magic 0xEF53 (LE: 53 ef) matches; else returns 1.
read_ext4_label() {
    dev="$1"
    [ -r "$dev" ] || return 1
    magic=$(dd if="$dev" bs=512 skip=2 count=1 2>/dev/null | dd bs=1 skip=56 count=2 2>/dev/null | od -An -tx1 2>/dev/null | tr -d ' \t\n\r')
    [ "$magic" = "53ef" ] || return 1
    lbl=$(dd if="$dev" bs=512 skip=2 count=1 2>/dev/null | dd bs=1 skip=120 count=16 2>/dev/null | LC_ALL=C tr '\000' '\n' | head -n 1 | LC_ALL=C tr -cd '\040-\176' | sed 's/[[:space:]]*$//')
    printf '%s\n' "$lbl"
    return 0
}

# Read FAT32/FAT16 BPB volume label using sector-aligned dd (zero blkid dependency).
# Prints label (may be empty if unlabeled) and returns 0 if valid FAT boot sector; else returns 1.
read_fat_label() {
    dev="$1"
    [ -r "$dev" ] || return 1
    sig=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=510 count=2 2>/dev/null | od -An -tx1 2>/dev/null | tr -d ' \t\n\r')
    [ "$sig" = "55aa" ] || return 1
    fs32=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=82 count=5 2>/dev/null | LC_ALL=C tr -cd 'A-Z0-9')
    if [ "$fs32" = "FAT32" ]; then
        lbl=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=71 count=11 2>/dev/null | LC_ALL=C tr -cd '\040-\176' | sed 's/[[:space:]]*$//')
        printf '%s\n' "$lbl"
        return 0
    fi
    fs16=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=54 count=4 2>/dev/null | LC_ALL=C tr -cd 'A-Z0-9')
    if [ "$fs16" = "FAT1" ]; then
        lbl=$(dd if="$dev" bs=512 count=1 2>/dev/null | dd bs=1 skip=43 count=11 2>/dev/null | LC_ALL=C tr -cd '\040-\176' | sed 's/[[:space:]]*$//')
        printf '%s\n' "$lbl"
        return 0
    fi
    return 1
}

# Strictly read-only probe checking whether a FAT16/FAT32 removable partition holds a
# valid mzd-boot Live-CD / CMUBOOT root (regular non-symlink cmu-boot.toml AND mzd-carrier,
# or legacy greenlight-boot).
# Overridable via MZD_CMUBOOT_PROBE_CMD in offline unit tests (never mounts when non-block mock).
probe_fat_has_cmuboot() {
    pf_dev="$1"
    pf_mnt="${2:-/tmp/cmuboot-probe}"

    if [ -n "${MZD_CMUBOOT_PROBE_CMD:-}" ]; then
        "$MZD_CMUBOOT_PROBE_CMD" "$pf_dev"
        return $?
    fi

    [ -b "$pf_dev" ] || return 1
    mkdir -p "$pf_mnt" 2>/dev/null || return 1
    if ! mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$pf_dev" "$pf_mnt" 2>/dev/null; then
        return 1
    fi
    pf_ok=1
    if [ -f "$pf_mnt/cmu-boot.toml" ] && [ ! -L "$pf_mnt/cmu-boot.toml" ] \
        && { { [ -f "$pf_mnt/mzd-carrier" ] && [ ! -L "$pf_mnt/mzd-carrier" ]; } \
             || { [ -f "$pf_mnt/greenlight-boot" ] && [ ! -L "$pf_mnt/greenlight-boot" ]; }; }; then
        pf_ok=0
    fi
    umount "$pf_mnt" 2>/dev/null || umount -l "$pf_mnt" 2>/dev/null || true
    return "$pf_ok"
}

# Discover the 1-partition FAT32 mzd-boot Live USB (`CMUBOOT` label or unlabeled FAT16/FAT32
# containing regular non-symlink `cmu-boot.toml` + `mzd-carrier`) AND any separate removable
# USB media partition (strictly excluding MZD_BOOT_DISK so Live USB never collides with /mnt/usb,
# and strictly scanning USB /dev/sd* so internal eMMC /dev/mmcblk* is NEVER touched).
# Skips `size == 0` empty readers and caches `(dev, size, kind)` results (including unformatted /
# non-FAT / ext4 / non-boot FAT32 sticks) so repeated polls incur ZERO `dd` or `mount` calls
# until a device is unplugged or its `size` changes!
# Usage: discover_storage_partitions [/dev] [probe_seen_file] [sys_block_dir]
discover_storage_partitions() {
    dev_dir="${1:-/dev}"
    probe_seen="${2:-}"
    dsp_sys="${3:-${MZD_SYS_BLOCK_DIR:-}}"
    MZD_BOOT_DEV=""
    MZD_BOOT_DISK=""
    MZD_USB_MEDIA_DEV=""
    MZD_USB_MEDIA_FSTYPE=""

    _probe_cache_prune "$probe_seen" "$dsp_sys"

    # Per-call in-memory sets avoid re-running `dd` across Pass 1a -> 1b -> 2 even when
    # `probe_seen` is omitted.
    _dsp_fat_parts="|"
    _dsp_ext4_parts="|"
    _dsp_nonfs_parts="|"

    # Pass 1a: Lock onto a labeled FAT32 CMUBOOT Live USB partition first.
    for dev in "$dev_dir"/sd[a-z][0-9]*; do
        [ -e "$dev" ] && [ ! -L "$dev" ] || continue
        _sd_disk_name_into "$dev" || continue
        disk="$_DISK_NAME_OUT"
        base="${dev##*/}"
        _dev_sysfs_size "$dev" "$disk" "$base" "$dsp_sys"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        d_sz="${_DEV_SYSFS_SIZE:-unknown}"
        if _probe_cache_lookup "$probe_seen" "$dev" "$d_sz"; then
            continue
        fi
        if lbl=$(read_fat_label "$dev"); then
            if [ "$lbl" = "CMUBOOT" ]; then
                MZD_BOOT_DEV="$dev"
                MZD_BOOT_DISK="$disk"
                break
            fi
            _dsp_fat_parts="${_dsp_fat_parts}${dev}|"
        else
            if read_ext4_label "$dev" >/dev/null 2>&1; then
                _dsp_ext4_parts="${_dsp_ext4_parts}${dev}|"
                [ -n "$probe_seen" ] && printf '%s|%s|ext4\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
            else
                _dsp_nonfs_parts="${_dsp_nonfs_parts}${dev}|"
                [ -n "$probe_seen" ] && printf '%s|%s|non_fs\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
            fi
        fi
    done

    # Pass 1b (unlabeled Live-USB stick, e.g. "NO NAME"): probe removable /dev/sd* FAT partitions
    # strictly RO once (with `(dev, size)` negative cache so music sticks & unformatted SD cards
    # are never re-read or re-mounted) looking for regular non-symlink cmu-boot.toml + mzd-carrier.
    if [ -z "$MZD_BOOT_DEV" ]; then
        for dev in "$dev_dir"/sd[a-z][0-9]* "$dev_dir"/sd[a-z]; do
            [ -e "$dev" ] && [ ! -L "$dev" ] || continue
            base="${dev##*/}"
            case "$base" in
                sd[a-z])
                    [ -e "${dev}1" ] && continue
                    ;;
                sd[a-z][0-9]*)
                    ;;
                *)
                    continue
                    ;;
            esac
            _sd_disk_name_into "$dev" || continue
            disk="$_DISK_NAME_OUT"
            _dev_sysfs_size "$dev" "$disk" "$base" "$dsp_sys"
            [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
            d_sz="${_DEV_SYSFS_SIZE:-unknown}"
            if _probe_cache_lookup "$probe_seen" "$dev" "$d_sz"; then
                continue
            fi
            case "$_dsp_nonfs_parts" in *"|${dev}|"*) continue ;; esac
            case "$_dsp_ext4_parts" in *"|${dev}|"*) continue ;; esac
            p1b_lbl=""
            case "$_dsp_fat_parts" in
                *"|${dev}|"*) ;;
                *)
                    if p1b_lbl=$(read_fat_label "$dev"); then
                        if [ "$p1b_lbl" != "CMUBOOT" ]; then
                            _dsp_fat_parts="${_dsp_fat_parts}${dev}|"
                        fi
                    else
                        if read_ext4_label "$dev" >/dev/null 2>&1; then
                            _dsp_ext4_parts="${_dsp_ext4_parts}${dev}|"
                            [ -n "$probe_seen" ] && printf '%s|%s|ext4\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                        else
                            _dsp_nonfs_parts="${_dsp_nonfs_parts}${dev}|"
                            [ -n "$probe_seen" ] && printf '%s|%s|non_fs\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                        fi
                        continue
                    fi
                    ;;
            esac
            if probe_fat_has_cmuboot "$dev" "${MZD_CMUBOOT_PROBE_MNT:-/tmp/cmuboot-probe}"; then
                MZD_BOOT_DEV="$dev"
                MZD_BOOT_DISK="$disk"
                break
            elif [ -n "$probe_seen" ]; then
                if [ "$p1b_lbl" = "CMUBOOT" ]; then
                    printf '%s|%s|cmuboot_nonboot\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                else
                    printf '%s|%s|vfat_nonboot\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
                fi
            fi
        done
    fi

    # Pass 2: Pick first non-boot removable USB media partition (NEVER on MZD_BOOT_DISK!).
    for dev in "$dev_dir"/sd[a-z][0-9]* "$dev_dir"/sd[a-z]; do
        [ -e "$dev" ] && [ ! -L "$dev" ] || continue
        _sd_disk_name_into "$dev" || continue
        disk="$_DISK_NAME_OUT"

        # Skip the entire Live USB disk
        if [ -n "$MZD_BOOT_DISK" ] && [ "$disk" = "$MZD_BOOT_DISK" ]; then
            continue
        fi

        # If scanning a whole disk (/dev/sdb), skip it if partitioned (/dev/sdb1 exists)
        base="${dev##*/}"
        case "$base" in
            sd[a-z])
                [ -e "${dev}1" ] && continue
                ;;
        esac
        _dev_sysfs_size "$dev" "$disk" "$base" "$dsp_sys"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        d_sz="${_DEV_SYSFS_SIZE:-unknown}"

        if _probe_cache_lookup "$probe_seen" "$dev" "$d_sz"; then
            case "$_SEEN_CACHE_KIND" in
                non_fs|cmuboot_nonboot) continue ;;
                vfat_nonboot)
                    MZD_USB_MEDIA_DEV="$dev"
                    MZD_USB_MEDIA_FSTYPE="vfat"
                    break
                    ;;
                ext4)
                    MZD_USB_MEDIA_DEV="$dev"
                    MZD_USB_MEDIA_FSTYPE="ext4"
                    break
                    ;;
            esac
        fi
        case "$_dsp_nonfs_parts" in *"|${dev}|"*) continue ;; esac
        case "$_dsp_fat_parts" in
            *"|${dev}|"*)
                MZD_USB_MEDIA_DEV="$dev"
                MZD_USB_MEDIA_FSTYPE="vfat"
                break
                ;;
        esac
        case "$_dsp_ext4_parts" in
            *"|${dev}|"*)
                MZD_USB_MEDIA_DEV="$dev"
                MZD_USB_MEDIA_FSTYPE="ext4"
                break
                ;;
        esac

        if lbl=$(read_fat_label "$dev"); then
            case "$lbl" in
                CMUBOOT) continue ;;
            esac
            MZD_USB_MEDIA_DEV="$dev"
            MZD_USB_MEDIA_FSTYPE="vfat"
            break
        fi
        if read_ext4_label "$dev" >/dev/null 2>&1; then
            [ -n "$probe_seen" ] && printf '%s|%s|ext4\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
            MZD_USB_MEDIA_DEV="$dev"
            MZD_USB_MEDIA_FSTYPE="ext4"
            break
        fi
        [ -n "$probe_seen" ] && printf '%s|%s|non_fs\n' "$dev" "$d_sz" >> "$probe_seen" 2>/dev/null || true
    done
}

# Real-car headless USB escape-hatch lifeline (#52):
# Inspects a mounted read-only directory (or scans removable FAT32 /dev/sd* partitions
# mounted strictly RO `nosuid,nodev,noexec`, NEVER touching internal mmcblk*/mtd*!) for a
# regular non-symlink `boot-stock` or `greenlight-boot-stock` trigger file at root.
# When found and the Split-TOOB Stock image exists, invokes `mzd-carrier kexec-stock`.
# Strictly 0-ns no-op when stock_img is absent (e.g. default SD-only builds).
# Usage: check_usb_dir_boot_stock <mounted_dir> [stock_img] [boot_bin] [source_label]
check_usb_dir_boot_stock() {
    u_dir="$1"
    u_stock="${2:-/lib/stock/ffx00-stock.bin}"
    u_boot="${3:-${MZD_BOOT_BIN:-/bin/mzd-carrier}}"
    u_label="${4:-$u_dir}"

    [ -d "$u_dir" ] && [ ! -L "$u_dir" ] || return 1
    [ -f "$u_stock" ] && [ ! -L "$u_stock" ] || return 1
    [ -x "$u_boot" ] || return 1

    for u_trig in boot-stock greenlight-boot-stock; do
        u_path="${u_dir}/${u_trig}"
        if [ -f "$u_path" ] && [ ! -L "$u_path" ]; then
            echo "USB_ESCAPE_HATCH_TRIGGERED: src=${u_label} trigger=${u_trig} img=${u_stock} -> kexec-stock"
            return 0
        fi
    done
    return 1
}

# Scan removable FAT32 /dev/sd* partitions strictly RO (nosuid,nodev,noexec) for headless
# `boot-stock` / `greenlight-boot-stock` escape hatch and invoke `kexec-stock` if triggered.
# Uses a dedicated mountpoint (default /tmp/usb-escape, never colliding with /mnt/usb), skips
# `size == 0` empty readers, and caches `(dev, size)` on first probe (including non-FAT /
# unformatted SD cards and mount failures) so repeated polls incur ZERO `dd` or `mount` calls
# until unplugged or `size` changes!
# Usage: scan_usb_boot_stock_escape [dev_dir] [mount_dir] [stock_img] [boot_bin] [seen_file] [sys_block_dir]
scan_usb_boot_stock_escape() {
    e_dev_dir="${1:-/dev}"
    e_mnt="${2:-/tmp/usb-escape}"
    e_stock="${3:-/lib/stock/ffx00-stock.bin}"
    e_boot="${4:-${MZD_BOOT_BIN:-/bin/mzd-carrier}}"
    e_seen="${5:-}"
    e_sys="${6:-${MZD_SYS_BLOCK_DIR:-}}"

    [ -f "$e_stock" ] && [ ! -L "$e_stock" ] || return 1
    [ -x "$e_boot" ] || return 1
    mkdir -p "$e_mnt" 2>/dev/null || return 1

    _probe_cache_prune "$e_seen" "$e_sys"

    for e_dev in "$e_dev_dir"/sd[a-z][0-9]* "$e_dev_dir"/sd[a-z]; do
        if [ "${MZD_USB_ESCAPE_ALLOW_REGULAR:-0}" = "1" ]; then
            { [ -b "$e_dev" ] || [ -f "$e_dev" ]; } && [ ! -L "$e_dev" ] || continue
        else
            [ -b "$e_dev" ] && [ ! -L "$e_dev" ] || continue
        fi
        _sd_disk_name_into "$e_dev" || continue
        e_disk="$_DISK_NAME_OUT"
        e_base="${e_dev##*/}"
        case "$e_base" in
            sd[a-z]) [ -e "${e_dev}1" ] && continue ;;
        esac
        _dev_sysfs_size "$e_dev" "$e_disk" "$e_base" "$e_sys"
        [ "$_DEV_SYSFS_SIZE" = "0" ] && continue
        e_sz="${_DEV_SYSFS_SIZE:-unknown}"
        if _probe_cache_lookup "$e_seen" "$e_dev" "$e_sz"; then
            continue
        fi
        if ! read_fat_label "$e_dev" >/dev/null 2>&1; then
            [ -n "$e_seen" ] && printf '%s|%s\n' "$e_dev" "$e_sz" >> "$e_seen" 2>/dev/null || true
            continue
        fi
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$e_dev" "$e_mnt" 2>/dev/null; then
            if [ -n "$e_seen" ]; then
                printf '%s|%s\n' "$e_dev" "$e_sz" >> "$e_seen" 2>/dev/null || true
            fi
            e_hit=0
            if check_usb_dir_boot_stock "$e_mnt" "$e_stock" "$e_boot" "$e_dev"; then
                e_hit=1
            fi
            umount "$e_mnt" 2>/dev/null || umount -l "$e_mnt" 2>/dev/null || true
            if [ "$e_hit" -eq 1 ]; then
                "$e_boot" kexec-stock --ffx00-image "$e_stock" 2>/tmp/usb-escape-kexec.log || true
                return 0
            fi
        else
            [ -n "$e_seen" ] && printf '%s|%s\n' "$e_dev" "$e_sz" >> "$e_seen" 2>/dev/null || true
        fi
    done
    return 1
}
