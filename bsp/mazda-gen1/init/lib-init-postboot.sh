#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — Step 5 Post-Boot Storage Discovery, Vault Fallback, USB Media & Opt-In Bench.

run_postboot_storage_and_bench() {
    # 5a-0. Legacy non-Path-A Fast USB Live-CD Dev Boot override (#65): strictly gated OFF
    #       on Path A `mmcblk0p3` boots (`/run/mzd-boot/p3-booted` present) so leaving an
    #       install USB stick plugged in after install/swap never hijacks internal boot into
    #       Live-USB Try mode (live `mzdd` + Guest USB prompt handle USB interactively instead!).
    if [ -x /bin/mzd-boot ] && [ ! -L /bin/mzd-boot ] \
        && [ ! -f /run/mzd-boot/p3-booted ] \
        && should_run_legacy_live_usb_override /proc/cmdline /run/mzd-boot; then
        if [ ! -L /tmp/mzd-boot-liveusb.log ] && [ ! -d /tmp/mzd-boot-liveusb.log ]; then
            run_low_prio /bin/mzd-boot live-usb-boot --scan-dev --poll-ms 4500 \
                --stock-toob "$MZD_STOCK_TOOB" >/tmp/mzd-boot-liveusb.log 2>&1 &
        else
            init_log "MZD_BOOT_LIVEUSB_WARN: refusing unsafe /tmp/mzd-boot-liveusb.log; inheriting init stderr"
            run_low_prio /bin/mzd-boot live-usb-boot --scan-dev --poll-ms 4500 \
                --stock-toob "$MZD_STOCK_TOOB" >&2 &
        fi
    fi

    # 5a. Discover removable 1-partition FAT32 Live USB + external USB media:
    #     - On installed Path A (`MZD_P3_PERSIST_ACTIVE=1`), persistence is already live on eMMC
    #       `p4`, so skip the 250 x 20 ms (50 Hz) CMUBOOT hunt and poll at a relaxed 500 ms
    #       cadence (10 ticks = 5 s max) strictly for `/mnt/usb` media & optional USB escape.
    #     - On Live-USB / legacy boots, poll at 20 ms (max 5 s) while skipping `size == 0` empty
    #       readers and `(dev, size)`-caching non-FAT / unformatted drives on first probe!
    boot_usb_ready=0
    usb_escape_seen=/tmp/usb-escape.seen
    cmuboot_probe_seen=/tmp/cmuboot-probe.seen
    : > "$usb_escape_seen" 2>/dev/null || true
    : > "$cmuboot_probe_seen" 2>/dev/null || true
    if [ "$MZD_P3_PERSIST_ACTIVE" -eq 1 ]; then
        s5a_max=10
        s5a_sleep_us=500000
    else
        s5a_max=250
        s5a_sleep_us=20000
    fi
    i=0
    while [ "$i" -lt "$s5a_max" ]; do
        discover_storage_partitions /dev "$cmuboot_probe_seen"
        if [ -f "$MZD_STOCK_TOOB" ] && [ ! -L "$MZD_STOCK_TOOB" ]; then
            scan_usb_boot_stock_escape /dev /tmp/usb-escape "$MZD_STOCK_TOOB" /bin/mzd-carrier "$usb_escape_seen" || true
        fi
        if [ -n "$MZD_BOOT_DEV" ]; then
            boot_usb_ready=1
            break
        fi
        if [ "$MZD_P3_PERSIST_ACTIVE" -eq 1 ] && [ -n "$MZD_USB_MEDIA_DEV" ] \
            && { [ ! -f "$MZD_STOCK_TOOB" ] || [ -L "$MZD_STOCK_TOOB" ]; }; then
            break
        fi
        usleep "$s5a_sleep_us"
        i=$((i + 1))
    done

    if [ "$boot_usb_ready" -eq 1 ]; then
        init_log "USB_BOOT_DISCOVERED: boot=${MZD_BOOT_DEV:-none} usb_media=${MZD_USB_MEDIA_DEV:-none}"
        # If Live USB enumerated early while Stock backup image exists, continue
        # non-blocking background USB escape-hatch scanning (~4s) for slower USB Port 2 drives!
        if [ -f "$MZD_STOCK_TOOB" ] && [ ! -L "$MZD_STOCK_TOOB" ]; then
            (
                renice_self_low_prio
                esc_i=0
                while [ "$esc_i" -lt 40 ]; do
                    scan_usb_boot_stock_escape /dev /tmp/usb-escape "$MZD_STOCK_TOOB" /bin/mzd-carrier "$usb_escape_seen" && exit 0
                    usleep 100000
                    esc_i=$((esc_i + 1))
                done
            ) &
        fi
    else
        init_log "USB_BOOT_DISCOVERED: none (elapsed 5s, usb_media=${MZD_USB_MEDIA_DEV:-none})"
    fi

    # 5a-2. Fast vault restore + MZD_DRIVE_DIAG marker probe: when Stage-1 RAM vault
    #       (0x37ff2000) and Phase 2B boot1 were absent, mount Live USB strictly RO for <20 ms
    #       and unpack mzd-vault.bin (or legacy greenlight-vault.bin) via carrier so Wi-Fi AP + BlueZ + sidecars unblock!
    if [ "$MZD_VAULT_PRESTAGED" -eq 0 ] && [ -n "$MZD_BOOT_DEV" ] && [ -b "$MZD_BOOT_DEV" ]; then
        if mount -t vfat -o ro,noatime,nosuid,nodev,noexec "$MZD_BOOT_DEV" /mnt/cmuboot 2>/dev/null; then
            if [ -f /mnt/cmuboot/MZD_DRIVE_DIAG ] && [ ! -L /mnt/cmuboot/MZD_DRIVE_DIAG ]; then
                : > /run/mzd-init/drive-diag-armed 2>/dev/null || true
            fi
            if unpack_cmuboot_vault_file /mnt/cmuboot/mzd-vault.bin /run/mzd-init /var/lib/bluetooth /var/lib/greenlight/carplay \
                || unpack_cmuboot_vault_file /mnt/cmuboot/greenlight-vault.bin /run/mzd-init /var/lib/bluetooth /var/lib/greenlight/carplay; then
                MZD_VAULT_PRESTAGED=1
                boot_stage "vault_unpacked_cmuboot"
                init_log "MZD_VAULT_CMUBOOT_OK: dev=$MZD_BOOT_DEV"
                if [ -z "$MZD_TZ_CMDLINE" ] && [ -f /run/mzd-init/timezone ] && [ ! -L /run/mzd-init/timezone ] && [ -r /run/mzd-init/timezone ]; then
                    vault_tz=$(head -n 1 /run/mzd-init/timezone 2>/dev/null | tr -d '\r\n ')
                    if validate_posix_tz "$vault_tz" && [ "$vault_tz" != "$TZ" ]; then
                        TZ="$vault_tz"
                        export TZ
                        printf '%s\n' "$TZ" > /etc/TZ 2>/dev/null || true
                        echo "TZ_UPDATED_FROM_VAULT: tz=$TZ"
                    fi
                fi
                # Unblock Step 4 wireless bring-up immediately ONLY when vault is complete
                # (partial vaults fall through to Step 5b init_live_usb_persistence restore).
                if [ -s /run/mzd-init/wifi-psk ] && [ -s /var/lib/greenlight/carplay/homekit.bin ] \
                    && find_expected_bt_adapter_mac /var/lib/bluetooth /dev/null >/dev/null 2>&1; then
                    : > /run/mzd-init/persist-ready 2>/dev/null || true
                fi
            fi
            umount /mnt/cmuboot 2>/dev/null || umount -l /mnt/cmuboot 2>/dev/null || true
        fi
    fi

    # 5b. On-demand 1-partition FAT32 Live-USB persistence bootstrap (strictly skipped on Path A
    #     p3 persistence, RAM-only Live-USB Try `mzd_boot.live_usb=1`, and Phase 2B boot1 builds).
    vault_complete=0
    if [ "$MZD_VAULT_PRESTAGED" -eq 1 ] && [ -s /var/lib/greenlight/carplay/homekit.bin ] \
        && find_expected_bt_adapter_mac /var/lib/bluetooth /dev/null >/dev/null 2>&1; then
        vault_complete=1
    fi
    if [ "$MZD_P3_PERSIST_ACTIVE" -eq 0 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ] \
        && [ ! -b /dev/mmcblk0boot1 ] && [ -n "$MZD_BOOT_DEV" ] && [ -b "$MZD_BOOT_DEV" ]; then
        if init_live_usb_persistence "$MZD_BOOT_DEV" /run/mzd-init /var/lib/bluetooth /var/lib/greenlight/carplay /mnt/liveusb /run/mzd-init/usb-fat32.lock "$vault_complete"; then
            if [ -z "$MZD_TZ_CMDLINE" ] && [ -f /run/mzd-init/timezone ] && [ ! -L /run/mzd-init/timezone ] && [ -r /run/mzd-init/timezone ]; then
                lu_tz=$(head -n 1 /run/mzd-init/timezone 2>/dev/null | tr -d '\r\n ')
                if validate_posix_tz "$lu_tz" && [ "$lu_tz" != "$TZ" ]; then
                    TZ="$lu_tz"
                    export TZ
                    printf '%s\n' "$TZ" > /etc/TZ 2>/dev/null || true
                    echo "TZ_UPDATED_FROM_LIVE_USB: tz=$TZ"
                fi
            fi
        fi
    fi
    # Guarantee /run/mzd-init/wifi-psk exists atomically BEFORE unblocking wireless bring-up!
    if ! ensure_shared_wifi_psk >/dev/null 2>&1; then
        init_log "WIFI_PSK_WARN: ensure_shared_wifi_psk failed before persist-ready"
    fi
    # Always signal persist-ready so non-vault wireless bring-up unblocks immediately!
    : > /run/mzd-init/persist-ready 2>/dev/null || true

    # 5d. Mount separate removable USB music stick RO at /mnt/usb (NEVER collides with CMUBOOT!)
    if [ -n "$MZD_USB_MEDIA_DEV" ] && [ -b "$MZD_USB_MEDIA_DEV" ]; then
        mount_ok=0
        if [ -n "$MZD_USB_MEDIA_FSTYPE" ]; then
            mount -t "$MZD_USB_MEDIA_FSTYPE" -o ro,noatime,nosuid,nodev,noexec "$MZD_USB_MEDIA_DEV" /mnt/usb 2>/dev/null && mount_ok=1
        else
            mount -o ro,noatime,nosuid,nodev,noexec "$MZD_USB_MEDIA_DEV" /mnt/usb 2>/dev/null && mount_ok=1
        fi
        if [ "$mount_ok" -eq 1 ]; then
            init_log "USB_MEDIA_MOUNTED_RO: dev=$MZD_USB_MEDIA_DEV fstype=${MZD_USB_MEDIA_FSTYPE:-auto}"
        fi
    fi

    # 5e. Strictly opt-in Bench/Dev Mode (ONLY when kernel cmdline passes mzd/greenlight bench/telnet=1!)
    if [ "$MZD_BENCH" = "1" ] || [ "$MZD_TELNET" = "1" ]; then
        for i in 1 2 3 4 5 6; do
            [ -d /sys/class/net/eth0 ] && break
            usleep 500000
        done
        if [ -d /sys/class/net/eth0 ] && [ -n "$MZD_BENCH_IP" ]; then
            ip addr add "$MZD_BENCH_IP" dev eth0 2>/dev/null || true
            ip link set eth0 up 2>/dev/null || true
            if [ -n "$MZD_BENCH_GW" ]; then
                ip route add default via "$MZD_BENCH_GW" 2>/dev/null || true
            fi
            echo "BENCH_ETH0_ONLINE: ip=$MZD_BENCH_IP"
        fi
    fi

    if [ "$MZD_TELNET" = "1" ] && [ -x /bin/telnetd ]; then
        # Fail-closed: bind telnetd strictly to bench eth0 IP ONLY (NEVER fall back to 0.0.0.0 / wlan0)
        BENCH_IP_ONLY="${MZD_BENCH_IP%%/*}"
        if [ -d /sys/class/net/eth0 ] && [ -n "$BENCH_IP_ONLY" ] && validate_ipv4_cidr "$MZD_BENCH_IP" \
            && /bin/telnetd --help 2>&1 | grep -Fq -- "-b"; then
            if [ ! -L /tmp/telnetd.log ] && [ ! -d /tmp/telnetd.log ]; then
                /bin/telnetd -b "$BENCH_IP_ONLY" -l /bin/sh -p 2323 >/tmp/telnetd.log 2>&1 &
            else
                init_log "BENCH_TELNETD_WARN: refusing unsafe /tmp/telnetd.log; inheriting init stderr"
                /bin/telnetd -b "$BENCH_IP_ONLY" -l /bin/sh -p 2323 >&2 &
            fi
            echo "BENCH_TELNETD_ONLINE: bind=${BENCH_IP_ONLY}:2323"
        else
            echo "BENCH_TELNETD_SKIPPED: refusing wildcard bind (eth0, valid bench_ip, or telnetd -b unavailable)"
        fi
    fi

    # 5f. Legacy non-Path-A CMUBOOT healthy-boot settle (skipped when Path A settle already
    #     launched in Step 1b or on zero-write Live-USB Try boots).
    if [ "$path_a_settle_spawned" -eq 0 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ] \
        && [ -x "$INIT_DIR/settle-boot.sh" ] && [ ! -L "$INIT_DIR/settle-boot.sh" ]; then
        run_low_prio "$INIT_DIR/settle-boot.sh" "$MZD_BOOT_DEV" >/tmp/boot-settle.log 2>&1 &
    fi
}
