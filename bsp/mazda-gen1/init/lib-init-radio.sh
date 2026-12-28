#!/bin/sh
# SPDX-License-Identifier: GPL-3.0-or-later
# mzd-kit — PID-1 Wi-Fi AP (`hostapd`/`udhcpd`) & BlueZ Stack Bring-Up Helpers.

# Idempotent Wi-Fi AP + udhcpd bring-up (default persisted/Ch 11 off Apple 2.4 GHz AWDL social Ch 6:
# Ch 11 + interworking=1 + mmc1=CPU0, single WL1285Q firmware upload, opt-in
# quiet-channel scan via `mzd.wifi_auto_channel=1`, IPv6 nodad before UP/hostapd, static_lease +
# notify_file lease-sync hook, and 30 s inactivity eviction).
# Optional arg `$1`: nice level (`0` normal, `5` early parallel).
start_wifi_ap_stack() {
    _wap_nice="${1:-0}"
    mkdir /run/mzd-init/wifi-ap.lock 2>/dev/null || return 0
    # Resolve & publish AP SSID immediately (depends only on RO `/etc/mzd/{wifi-ssid,guest.toml}`,
    # zero `wlan0`/`persist-ready` dependency) so parallel `cprxd.sh` reads `/tmp/mzd-wifi-ssid`
    # directly with zero `guest.toml` re-parse!
    WIFI_SSID=$(resolve_wifi_ssid /etc/mzd)
    [ -n "$WIFI_SSID" ] || WIFI_SSID="Mazda Connect"
    if [ ! -L /tmp/mzd-wifi-ssid ] && [ ! -L /tmp/mzd-wifi-ssid.tmp ]; then
        printf '%s\n' "$WIFI_SSID" > /tmp/mzd-wifi-ssid.tmp 2>/dev/null \
            && mv -f /tmp/mzd-wifi-ssid.tmp /tmp/mzd-wifi-ssid 2>/dev/null || true
    fi
    i=0
    while [ "$i" -lt 500 ]; do
        [ -d /sys/class/net/wlan0 ] && break
        usleep 10000
        i=$((i + 1))
    done
    if [ -d /sys/class/net/wlan0 ]; then
        # Warm Fast-Connect (#3 / #26 AC #4): disable IPv6 DAD (`dad_transmits=0` et al.) strictly
        # on isolated local CarPlay AP wlan0 BEFORE bringing the link UP so fe80:: transitions
        # non-tentative in <1 ms (instant IPv6 mDNS at t+0 ms!).
        configure_wlan0_ipv6_nodad /proc/sys/net/ipv6/conf/wlan0

        WIFI_CH="11"
        case "${MZD_WIFI_CHANNEL:-11}" in
            1|6|11) WIFI_CH="$MZD_WIFI_CHANNEL" ;;
        esac
        WIFI_AUTO_LINE="WIFI_AUTO_CHANNEL: selected=${WIFI_CH} mode=${MZD_WIFI_CHANNEL_MODE:-fixed_default} elapsed_ms=0"
        if [ "$MZD_WIFI_AUTO_CHANNEL" = "1" ]; then
            ensure_full_runtime_lib
            # Opt-in 2.4 GHz pre-hostapd quiet-channel scan (overlaps persist-ready wait, prefers 11 -> 1 -> 6).
            scan_t0=$(awk '{printf "%.0f", $1 * 1000}' /proc/uptime 2>/dev/null || echo 0)
            if [ -x /usr/bin/iw ]; then
                /usr/bin/iw dev wlan0 set type managed 2>/dev/null || true
                configure_wlan0_ipv6_nodad /proc/sys/net/ipv6/conf/wlan0
                ip link set wlan0 up 2>/dev/null || true
                scan_out=/tmp/wifi-scan.tmp
                rm -f "$scan_out" 2>/dev/null || true
                scan_rc=1
                if command -v timeout >/dev/null 2>&1; then
                    run_low_prio timeout 3 /usr/bin/iw dev wlan0 scan > "$scan_out" 2>/dev/null && scan_rc=0 || scan_rc=$?
                else
                    run_low_prio /usr/bin/iw dev wlan0 scan > "$scan_out" 2>/dev/null && scan_rc=0 || scan_rc=$?
                fi
                if [ "$scan_rc" -ne 0 ]; then
                    usleep 100000 2>/dev/null || true
                    if command -v timeout >/dev/null 2>&1; then
                        run_low_prio timeout 3 /usr/bin/iw dev wlan0 scan > "$scan_out" 2>/dev/null && scan_rc=0 || scan_rc=$?
                    else
                        run_low_prio /usr/bin/iw dev wlan0 scan > "$scan_out" 2>/dev/null && scan_rc=0 || scan_rc=$?
                    fi
                fi
                ip link set wlan0 down 2>/dev/null || true
                scan_t1=$(awk '{printf "%.0f", $1 * 1000}' /proc/uptime 2>/dev/null || echo "$scan_t0")
                scan_ms=$((scan_t1 - scan_t0))
                [ "$scan_ms" -lt 0 ] && scan_ms=0
                if [ "$scan_rc" -eq 0 ]; then
                    sel_summary=$(select_quiet_wifi_channel "$scan_out")
                    cand_ch=$(printf '%s\n' "$sel_summary" | awk '{ for (k = 1; k <= NF; k++) if ($k ~ /^selected=/) { sub(/^selected=/, "", $k); print $k; exit } }')
                    case "$cand_ch" in
                        1|6|11) WIFI_CH="$cand_ch" ;;
                        *) WIFI_CH="11" ;;
                    esac
                    WIFI_AUTO_LINE="WIFI_AUTO_CHANNEL: ${sel_summary} elapsed_ms=${scan_ms}"
                else
                    WIFI_CH="11"
                    WIFI_AUTO_LINE="WIFI_AUTO_CHANNEL: selected=11 ch1=err/none ch6=err/none ch11=err/none elapsed_ms=${scan_ms} fallback=scan_rc_${scan_rc}"
                fi
                rm -f "$scan_out" 2>/dev/null || true
            else
                WIFI_CH="11"
                WIFI_AUTO_LINE="WIFI_AUTO_CHANNEL: selected=11 ch1=err/none ch6=err/none ch11=err/none elapsed_ms=0 fallback=no_iw"
            fi
        fi
        printf '%s\n' "$WIFI_CH" > /run/mzd-init/wifi-channel.tmp 2>/dev/null \
            && mv -f /run/mzd-init/wifi-channel.tmp /run/mzd-init/wifi-channel 2>/dev/null || true
        printf '%s\n' "$WIFI_AUTO_LINE" > /run/mzd-init/wifi-auto-channel.tmp 2>/dev/null \
            && mv -f /run/mzd-init/wifi-auto-channel.tmp /run/mzd-init/wifi-auto-channel 2>/dev/null || true
        init_log "$WIFI_AUTO_LINE"

        # Switch to AP interface type, re-assert IPv6 nodad & assign IPv4 while DOWN before hostapd
        [ -x /usr/bin/iw ] && /usr/bin/iw dev wlan0 set type __ap 2>/dev/null || true
        configure_wlan0_ipv6_nodad /proc/sys/net/ipv6/conf/wlan0
        ip addr replace 192.168.100.1/24 dev wlan0 2>/dev/null || ip addr add 192.168.100.1/24 dev wlan0 2>/dev/null || true

        # Wait for persistent Wi-Fi PSK, BlueZ MAC & DHCP static_lease cache before starting hostapd.
        if [ "$MZD_VAULT_PRESTAGED" -eq 0 ]; then
            # Bounded 8.0 s wait (> 5.0 s USB discovery window) so boots never race persist-ready.
            i=0
            while [ "$i" -lt 800 ]; do
                [ -f /run/mzd-init/persist-ready ] && break
                usleep 10000
                i=$((i + 1))
            done
        fi

        if [ -x /usr/sbin/hostapd ]; then
            init_log "WIFI_SSID_RESOLVED: ssid=${WIFI_SSID}"
            WIFI_PSK=$(ensure_shared_wifi_psk || true)

            # Prepare runtime udhcpd.conf with persisted static_lease entries + notify_file lease
            # persistence hook BEFORE hostapd starts (INIT-REBOOT -> ~30 ms DHCP ACK!).
            UDHCPD_CONF="/etc/udhcpd.conf"
            if generate_udhcpd_conf /tmp/udhcpd.conf /var/lib/greenlight/carplay/dhcp-leases.txt /etc/udhcpd.conf 8 "$INIT_DIR/udhcpd-lease-sync.sh"; then
                UDHCPD_CONF="/tmp/udhcpd.conf"
            fi

            WMAC=$(cat /sys/class/net/wlan0/address 2>/dev/null | tr -d ":" | tr "A-F" "a-f")
            OUI=$(printf '%s' "$WMAC" | cut -c1-6)
            EXP_BMAC=$(find_expected_bt_adapter_mac /var/lib/bluetooth /sys/class/net/wlan0/address 2>/dev/null || true)
            if [ -n "$EXP_BMAC" ] && validate_bt_mac "$EXP_BMAC"; then
                BMAC=$(printf '%s' "$EXP_BMAC" | tr -d ":" | tr "A-F" "a-f")
            else
                # Match hci0 deterministic locally-administered unicast BD_ADDR (0c -> 0e) on fresh boots.
                FIRST_HEX=$(printf '%s' "$WMAC" | cut -c1-2)
                BT_FIRST=$(printf "%02x" $(( (0x$FIRST_HEX | 0x02) & 0xfe )) 2>/dev/null || echo "$FIRST_HEX")
                LAST_HEX=$(printf '%s' "$WMAC" | cut -c11-12)
                BT_LAST=$(printf "%02x" $(( (0x$LAST_HEX - 1) & 0xff )) 2>/dev/null || echo "$LAST_HEX")
                BMAC="${BT_FIRST}$(printf '%s' "$WMAC" | cut -c3-10)${BT_LAST}"
            fi
            VENDOR_IE=""
            if [ -f /etc/mzd/services.d/cprxd.sh ] && [ ! -L /etc/mzd/services.d/cprxd.sh ]; then
                VENDOR_IE="dd4400a0400000020022010b477265656e6c6967687400020b477265656e6c6967687400030b477265656e6c69676874000403${OUI}0606${BMAC}0706${WMAC}"
            fi
            if validate_wifi_psk "$WIFI_PSK"; then
                rm -f /tmp/hostapd.conf.tmp 2>/dev/null || true
                (
                    umask 077
                    cat > /tmp/hostapd.conf.tmp << HEOF
interface=wlan0
driver=nl80211
ssid=${WIFI_SSID}
country_code=US
ieee80211d=1
auth_algs=3
ignore_broadcast_ssid=0
hw_mode=g
channel=${WIFI_CH}
wpa=2
wpa_passphrase=${WIFI_PSK}
wpa_key_mgmt=WPA-PSK
rsn_pairwise=CCMP
wpa_pairwise=CCMP
wpa_group_rekey=86400
max_num_sta=7
ap_max_inactivity=120
disassoc_low_ack=0
dtim_period=1
interworking=1
internet=0
asra=0
esr=0
uesa=0
venue_group=10
venue_type=1
access_network_type=4
beacon_int=40
uapsd_advertisement_enabled=0
rts_threshold=2347
fragm_threshold=2346
supported_rates=60 90 120 180 240 360 480 540
basic_rates=60 120 240
tx_queue_data3_aifs=7
tx_queue_data3_cwmin=15
tx_queue_data3_cwmax=1023
tx_queue_data3_burst=0
tx_queue_data2_aifs=3
tx_queue_data2_cwmin=15
tx_queue_data2_cwmax=63
tx_queue_data2_burst=0
tx_queue_data1_aifs=1
tx_queue_data1_cwmin=7
tx_queue_data1_cwmax=15
tx_queue_data1_burst=3.0
tx_queue_data0_aifs=1
tx_queue_data0_cwmin=3
tx_queue_data0_cwmax=7
tx_queue_data0_burst=1.5
wmm_enabled=1
wmm_ac_bk_cwmin=4
wmm_ac_bk_cwmax=10
wmm_ac_bk_aifs=7
wmm_ac_bk_txop_limit=0
wmm_ac_be_cwmin=4
wmm_ac_be_cwmax=10
wmm_ac_be_aifs=3
wmm_ac_be_txop_limit=0
wmm_ac_vi_cwmin=3
wmm_ac_vi_cwmax=4
wmm_ac_vi_aifs=2
wmm_ac_vi_txop_limit=94
wmm_ac_vo_cwmin=2
wmm_ac_vo_cwmax=3
wmm_ac_vo_aifs=2
wmm_ac_vo_txop_limit=47
ieee80211n=1
ht_capab=[SHORT-GI-20][RX-STBC1]
ctrl_interface=/var/run/hostapd
HEOF
                    if [ -n "$VENDOR_IE" ]; then
                        printf 'vendor_elements=%s\nassocresp_elements=%s\n' "$VENDOR_IE" "$VENDOR_IE" >> /tmp/hostapd.conf.tmp
                    fi
                )
                mv -f /tmp/hostapd.conf.tmp /tmp/hostapd.conf
                for p in /sys/kernel/debug/ieee80211/phy*/wlcore/sleep_auth; do
                    [ -w "$p" ] && echo 0 > "$p" 2>/dev/null || true
                done
                # Re-assert wlan0 IPv6 nodad (`dad_transmits=0`) strictly before hostapd raises wlan0 IFF_UP!
                configure_wlan0_ipv6_nodad /proc/sys/net/ipv6/conf/wlan0
                # Launch hostapd (`nice +5` during early parallel boot -> promoted to `nice 0` at `guest_warmed`,
                # or `nice 0` directly once `/run/mzd-init/guest-warmed-done` exists so late-starting daemons
                # on cold Reverse / slow SDIO can NEVER stay stranded at `nice +5`!).
                if [ "$_wap_nice" != "0" ] && [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; then
                    _wap_nice=0
                fi
                set -- /usr/sbin/hostapd -B -P /run/mzd-init/hostapd.pid
                if [ "$MZD_VERBOSE" = "1" ]; then
                    set -- "$@" -t
                fi
                run_at_nice "$_wap_nice" "$@" /tmp/hostapd.conf >/tmp/hostapd.log 2>&1 || {
                    init_log "WIFI_AP_FAILED: hostapd exit=$? (see /tmp/hostapd.log)"
                    return 1
                }
                if [ "$_wap_nice" != "0" ] && [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; then
                    _wap_nice=0
                    promote_early_radio_nice0
                fi
            else
                init_log "WIFI_AP_FAILED: invalid shared PSK"
                return 1
            fi
            ip addr replace 192.168.100.1/24 dev wlan0 2>/dev/null || ip addr add 192.168.100.1/24 dev wlan0 2>/dev/null || true
            if [ "$_wap_nice" != "0" ] && [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; then
                _wap_nice=0
            fi
            UDHCPD_ARP_OPT=$(udhcpd_fast_args /bin/udhcpd 2>/dev/null || true)
            if [ -n "$UDHCPD_ARP_OPT" ]; then
                # shellcheck disable=SC2086
                run_at_nice "$_wap_nice" /bin/udhcpd $UDHCPD_ARP_OPT "$UDHCPD_CONF" >/tmp/udhcpd.log 2>&1 || true
            else
                run_at_nice "$_wap_nice" /bin/udhcpd "$UDHCPD_CONF" >/tmp/udhcpd.log 2>&1 || true
            fi
            if [ "$_wap_nice" != "0" ] && [ -f /run/mzd-init/guest-warmed-done ] && [ ! -L /run/mzd-init/guest-warmed-done ]; then
                _wap_nice=0
                promote_early_radio_nice0
            fi
            [ -x /usr/bin/iw ] && /usr/bin/iw dev wlan0 set power_save off 2>/dev/null || true
            for p in /sys/kernel/debug/ieee80211/phy*/wlcore/sleep_auth; do
                [ -w "$p" ] && echo 0 > "$p" 2>/dev/null || true
            done
            write_sysctl /proc/sys/net/ipv4/tcp_low_latency 1
            write_sysctl /proc/sys/net/ipv4/tcp_ecn 0
            write_sysctl /proc/sys/net/ipv4/tcp_slow_start_after_idle 0
            write_sysctl /proc/sys/net/ipv4/tcp_autocorking 0
            write_sysctl /proc/sys/net/ipv4/tcp_thin_linear_timeouts 1
            write_sysctl /proc/sys/net/ipv4/tcp_no_metrics_save 1
            # Open Connect TCP buffer bounds over 2.4 GHz half-duplex wl1285q (prevent 4 MiB wireless
            # bufferbloat while keeping net.core.{r,w}mem_max=4 MiB for local Unix VPU/recorder IPC).
            write_sysctl /proc/sys/net/ipv4/tcp_rmem "4096 262144 1048576"
            write_sysctl /proc/sys/net/ipv4/tcp_wmem "4096 65536 770048"
            write_sysctl /proc/sys/net/core/rmem_max 4194304
            write_sysctl /proc/sys/net/core/wmem_max 4194304
            apply_irq_affinity
            # mac80211 raises carrier when beaconing starts. An address or AP
            # interface type alone can survive a failed wlcore firmware boot.
            i=0
            while [ "$i" -lt 100 ]; do
                if read -r _wap_carrier 2>/dev/null < /sys/class/net/wlan0/carrier && [ "$_wap_carrier" = 1 ]; then
                    boot_stage "wifi_ap_ready"
                    return 0
                fi
                usleep 10000
                i=$((i + 1))
            done
            init_log "WIFI_AP_FAILED: no wlan0 carrier after hostapd startup (see /tmp/hostapd.log)"
            return 1
        fi
    fi
}

# Idempotent BlueZ + post-`p4-rw-ready` lease-sync / unpaired-sidecar bring-up subshell.
# Launched strictly AFTER `wait_for_guest_first_frame` alongside `launch_p4_rw_promotion` (with
# RO `dbus-daemon` already pre-warmed at `guest-ready` on paired `MZD_EARLY_RADIO=1` boots!).
launch_bluetooth_stack_async() {
    mkdir /run/mzd-init/bt-stack.lock 2>/dev/null || return 0
    (
        if [ "$MZD_EARLY_RADIO" -eq 0 ]; then
            if [ "$MZD_VAULT_PRESTAGED" -eq 0 ]; then
                i=0
                while [ "$i" -lt 800 ]; do
                    [ -f /run/mzd-init/persist-ready ] && break
                    usleep 10000
                    i=$((i + 1))
                done
            fi
            launch_dbus
            # Cold-boot / Option A2 deterministic BD_ADDR (#41 / #42 P0 / #47 / #50):
            # Runs RO before staggered `p4 remount,rw` so TI UART4 `.bts` upload overlaps with eMMC FTL!
            sync_bt_public_addr /var/lib/bluetooth /sys/class/net/wlan0/address
        fi

        # Ensure Path A ext4 persistence (`/var/lib/bluetooth` + `/var/lib/greenlight/carplay`) is
        # RW before launching `bluetoothd` (and `cprxd` on unpaired Boot #1) and before persisting leases!
        if [ "$MZD_P3_PERSIST_ACTIVE" -eq 1 ]; then
            wait_for_p4_rw_ready /run/mzd-init/p4-rw-ready 800 || true
        fi

        # Flush any DHCP lease granted while `p4` was RO into `/var/lib/greenlight/carplay/dhcp-leases.txt`
        # (0 eMMC writes on steady-state boots where `dhcp-leases.txt` is already identical!).
        trigger_udhcpd_lease_sync /run/mzd-init/udhcpd.pid /var/lib/misc/udhcpd.leases "$INIT_DIR/udhcpd-lease-sync.sh" /var/lib/greenlight/carplay/dhcp-leases.txt

        if [ "$MZD_EARLY_RADIO" -eq 1 ]; then
            launch_dbus
            # Bounded wait for early `sync_bt_public_addr` (0 ms in steady state; eliminates cold
            # Reverse + older-Stage-1 race between `mzd-carrier bt-addr` and `bluetoothd`!).
            _bt_w=0
            while [ "$_bt_w" -lt 300 ]; do
                [ -f /run/mzd-init/bt-addr-ready ] && [ ! -L /run/mzd-init/bt-addr-ready ] && break
                usleep 10000
                _bt_w=$((_bt_w + 1))
            done
        fi

        if [ -x /usr/libexec/bluetooth/bluetoothd ]; then
            if [ ! -S /run/dbus/system_bus_socket ] && [ -x /usr/bin/dbus-daemon ]; then
                i=0
                while [ "$i" -lt 300 ]; do
                    [ -S /run/dbus/system_bus_socket ] && break
                    usleep 10000
                    i=$((i + 1))
                done
            fi
            # Run bluetoothd at normal nice 0 (matching cprxd; mzd-guest stays nice -5) so BT pairing,
            # Settings UI, and Profile1 fallback never starve behind nice +10 batch jobs.
            /usr/libexec/bluetooth/bluetoothd -n >/tmp/bluetoothd.log 2>&1 &
            boot_stage "bt_ready"
        fi

        # Launch declarative opt-in sidecar services (idempotent lock: no-op if already launched early!)
        launch_mzd_services

        # Follow-up lease flush 10 s after `p4-rw-ready` so first-boot iPhone DHCP leases persist cleanly.
        if [ "$MZD_P3_PERSIST_ACTIVE" -eq 1 ] && [ "$MZD_LIVE_USB_BOOT" != "1" ]; then
            (
                sleep 10
                trigger_udhcpd_lease_sync /run/mzd-init/udhcpd.pid /var/lib/misc/udhcpd.leases "$INIT_DIR/udhcpd-lease-sync.sh" /var/lib/greenlight/carplay/dhcp-leases.txt
            ) &
        fi
    ) &
}
