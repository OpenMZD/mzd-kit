// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation Linux hardware workers for Mazda Connect Gen-1:
//! - [`LinuxReverseGpio`]: pre-opened `GPIO43` (`DI_VIP_SHIFTR`) `pread` poller (0 heap allocs/tick)
//! - [`LinuxAccGpio`]: pre-opened `GPIO106` (`DI_ACC_SENSE`, active-low) `pread` edge poller
//! - [`AsyncAlsaWorker`]: non-blocking coalescing TI TLV320AIC310x card 0 ALSA worker
//! - [`Rs485RdsPort`]: receive-only UART5 (`/dev/ttymxc4`, 500 kbps 8N1) + `GPIO102` RS-485 RDS port
//! - [`GnssUartPort`]: receive-only UART3 (`/dev/ttymxc2`, 115200 8N1) ST Teseo II `STA8088` GNSS port
//! - [`write_wl12xx_bt_coex`] & [`AsyncWifiStaCleaner`]: WL1285Q BT/Wi-Fi coex & `wlan0` STA eviction
//! - [`ensure_bt_audio_service_class`]: Linux BT MGMT Audio CoD (`0x200408`) enforcement

mod alsa;
mod bt_mgmt;
mod gpio;
mod serial_rtc;
mod wifi_coex;
mod wifi_sta_net;
mod wifi_sta_worker;

#[cfg(test)]
mod tests;
#[cfg(test)]
mod wifi_sta_tests;

pub use alsa::{
    AlsaControlDevice, AsyncAlsaWorker, ALSA_CONTROL_DEV, ALSA_CTL_LINE_PLAYBACK_SWITCH,
    ALSA_CTL_PCM_PLAYBACK_VOLUME,
};
pub use bt_mgmt::{ensure_bt_audio_service_class, hci_index_from_adapter_path};
pub use gpio::{detect_boot1_bytes, LinuxAccGpio, LinuxReverseGpio};
pub use serial_rtc::{
    read_rtc0_observation, read_rtc_observation, GnssUartPort, Rs485RdsPort, RTC0_DEV_PATH,
    UART3_GNSS_DEV, UART5_RDS_DEV,
};
pub use wifi_coex::{write_wl12xx_bt_coex, WIFI_AP_IFACE};
pub use wifi_sta_worker::{AsyncWifiStaCleaner, WifiStaEvictReason, WifiStaEvicted};
