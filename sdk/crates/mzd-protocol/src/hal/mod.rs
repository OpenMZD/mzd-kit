// SPDX-License-Identifier: GPL-3.0-or-later
//! `/run/mzd/hal.sock` — Zero-dependency binary C-ABI + TLV control & metadata protocol (`v1`).
//!
//! Wire format (`sdk/include/mzd.h` `struct mzd_hal_hdr`):
//! - 16-byte fixed little-endian header: `[magic_ver: u16 = 0x4D01][op: u16][flags: u16][status: u16][id: u32][payload_len: u32]`
//! - Fixed little-endian C-ABI payload (multiple of 4 bytes, zero implicit padding)
//! - Optional 4-byte-aligned Netlink-style TLVs (`[tag: u16][len: u16][val][0..3 pad]`) for strings,
//!   descriptor lists, and additive v1 fields (unknown TLV tags are skipped cleanly).
//!
//! Transport: `AF_UNIX` `SOCK_SEQPACKET` on Linux (CMU + `mzd-vm`) and length-framed `AF_UNIX`
//! `SOCK_STREAM` on macOS dev/sim (`mzd-vm`) carrying the exact same `[hdr(16) || payload]` bytes.
//! 100 Hz touch / rotary / buttons NEVER travel over `hal.sock` — use [`crate::input`] instead.

use crate::disc::{self, DiscCommand, DiscList, DiscNames, DiscState, SimDisc};
use crate::hd_radio::{self, HdRadioCommand, HdRadioState};
use crate::radio_search::{self, RadioSearchCommand, RadioSearchState};
mod body_clock;
mod capabilities;
mod chassis;
mod codec_cmd_dec;
mod codec_cmd_enc;
mod codec_events_dec;
mod codec_events_enc;
mod codec_extended;
mod codec_fixed;
mod codec_frame;
mod codec_sim;
mod eco;
mod header;
mod hello;
mod hud_warnings;
mod maintenance;
mod messages;
mod safety_caps;
mod settings_key;
mod time_usb;
mod transport;

#[cfg(test)]
mod tests;

pub use body_clock::*;
pub use capabilities::*;
pub use chassis::*;
pub use eco::*;
pub use header::*;
pub use hello::*;
pub use hud_warnings::*;
pub use maintenance::*;
pub use messages::*;
pub use safety_caps::*;
pub use time_usb::*;
pub use transport::*;
