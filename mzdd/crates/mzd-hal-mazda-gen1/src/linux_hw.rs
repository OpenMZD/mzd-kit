// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux hardware workers for Mazda Connect Gen-1:
//! - [`LinuxReverseGpio`]: pre-opened `GPIO43` (`DI_VIP_SHIFTR`) `pread` poller (0 heap allocs/tick)
//! - [`LinuxAccGpio`]: pre-opened `GPIO106` (`DI_ACC_SENSE`, active-low) `pread` edge poller
//! - [`AsyncAlsaWorker`]: non-blocking coalescing TI TLV320AIC310x card 0 ALSA worker
//! - [`Rs485RdsPort`]: receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) + `GPIO102` RS-485 RDS port
//! - [`GnssUartPort`]: receive-only UART3 (`/dev/ttymxc2`, 115200 8N1) ST Teseo II `STA8088` GNSS port

mod alsa;
mod bt_mgmt;
mod gpio;
mod serial_rtc;
mod wifi_coex;

#[cfg(test)]
mod tests;

pub use alsa::{
    AlsaControlDevice, AsyncAlsaWorker, ALSA_CONTROL_DEV, ALSA_CTL_LINE_PLAYBACK_SWITCH,
    ALSA_CTL_PCM_PLAYBACK_VOLUME,
};
pub use bt_mgmt::{
    decode_bt_mgmt_event, encode_bt_mgmt_cmd, encode_mgmt_add_uuid_params,
    encode_mgmt_remove_uuid_params, ensure_bt_audio_service_class,
    ensure_bt_audio_service_class_with, hci_index_from_adapter_path, BtMgmtEventFrame,
    BtMgmtTransport, BT_AF_BLUETOOTH, BT_COD_SVC_HINT_AUDIO, BT_HCI_CHANNEL_CONTROL,
    BT_HCI_DEV_NONE, BT_MGMT_EV_CMD_COMPLETE, BT_MGMT_EV_CMD_STATUS, BT_MGMT_HDR_SIZE,
    BT_MGMT_OP_ADD_UUID, BT_MGMT_OP_REMOVE_UUID, BT_MGMT_STATUS_INVALID_PARAMS,
    BT_MGMT_STATUS_SUCCESS, BT_PROTO_HCI, BT_UUID_PNP_INFO_LE,
};
pub use gpio::{detect_boot1_bytes, LinuxAccGpio, LinuxReverseGpio};
pub use serial_rtc::{
    read_rtc0_observation, read_rtc_observation, GnssUartPort, Rs485RdsPort, RTC0_DEV_PATH,
    UART3_GNSS_DEV, UART5_RDS_DEV,
};
pub use wifi_coex::{
    evict_idle_wifi_stas, hostapd_deauth_sta, is_valid_wifi_sta_mac, parse_iw_station_dump,
    select_idle_wifi_stas_to_evict, write_bt_coex_to_path, write_wl12xx_bt_coex,
    write_wl12xx_bt_coex_cached, AsyncWifiStaCleaner, WifiStationInfo, ACTIVE_STA_CEILING_MS,
    HOSTAPD_WLAN0_CTRL_SOCK, IDLE_STA_EVICT_THRESHOLD_MS, WIFI_AP_IFACE,
    WL12XX_BT_COEX_DEFAULT_PATH,
};
