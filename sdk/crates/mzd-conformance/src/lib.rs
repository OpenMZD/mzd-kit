// SPDX-License-Identifier: GPL-3.0-or-later
//! Executable `/run/mzd/*` Contract Conformance Suite (`mzd-kit#9`).
//!
//! All tests live in `tests/contract_conformance.rs` so `cargo test --workspace` verifies
//! 1:1 `PROTOCOL_V1` wire parity across both real trace-driven `mzdd-core` (VIP SPI frames +
//! GPIO43/GPIO106 edges) and `mzd-vm`'s unified `SimServerHandle` virtual CMU server.
