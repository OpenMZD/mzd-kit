// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone Wi-Fi SoftAP (`mzd-wifi-ap`), DHCP lease sync (`mzd-lease-sync`),
//! `udhcpc` DHCPv4 client hook (`mzd-udhcpc-hook`), and BT/Wi-Fi radio identity bring-up (`mzd-net`).

pub mod ap;
pub mod boot;
pub mod bt_addr;
pub mod dhcp;
pub mod identity;
pub mod udhcpc;
