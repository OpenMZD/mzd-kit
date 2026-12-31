// SPDX-License-Identifier: GPL-3.0-or-later
//! Minimal ARMv7 PID-1 init, declarative `services.d` loader, early mounts, and supervisor.

pub mod hardware;
pub mod mounts;
pub mod services;
pub mod supervisor;
pub mod util;
