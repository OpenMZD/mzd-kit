// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone Wi-Fi SoftAP (`mzd-wifi-ap`), DHCP lease sync (`mzd-lease-sync`),
//! and BT/Wi-Fi radio identity bring-up (`mzd-net`).

pub mod ap;
pub mod boot;
pub mod dhcp;
pub mod identity;
