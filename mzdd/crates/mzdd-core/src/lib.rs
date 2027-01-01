// SPDX-License-Identifier: GPL-3.0-or-later
//! Board-agnostic deterministic engine, normalized subsystems, and binary `/run/mzd/*`
//! server reactor shared 1:1 by `mzdd` (hardware), `mzd-vm` (virtual CMU simulator), and
//! direct-hardware `libmzd` consumers that compose `mzdd-core` with `mzd-hal-mazda-gen1` while
//! `mzdd` is disabled.
//!
//! Contains ZERO board-specific device paths (`/dev/spidev*`, `/dev/ttymxc*`, `/sys/class/gpio`)
//! so `mzdd-core`, `mzd-vm`, and `sdk/*` stay cleanly decoupled from board HAL crates under
//! Safety Gate `[12/20]`.

pub mod audio;
pub mod aux_jack;
pub mod backlight;
pub mod bus;
pub mod disc;
pub mod eco;
pub mod engine;
pub mod flight;
pub mod gnss;
pub mod hd_radio;
pub mod hud;
pub mod power;
pub mod prefs;
pub mod radio_search;
pub mod rds;
pub mod reverse;
pub mod server;
pub mod settings;
pub mod time;
pub mod tuner;
pub mod warning_gate;

use std::io;

/// Lightweight error type for Layer-1 operations.
#[derive(Debug, thiserror::Error)]
pub enum HalError {
    #[error("hardware I/O error: {0}")]
    Io(#[from] io::Error),
    #[error("hardware protocol error: {0}")]
    Protocol(&'static str),
    #[error("hardware unavailable: {0}")]
    Unavailable(&'static str),
}
