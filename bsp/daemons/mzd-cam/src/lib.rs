// SPDX-License-Identifier: GPL-3.0-or-later
//! Layer-1 backup camera capture daemon (`mzd-cam`) for i.MX6Q Mazda Connect Gen-1.
//!
//! Captures interlaced BT.656 UYVY frames from `ipu2_csi1 capture` and deinterlaces/scales them
//! via the IPU mem2mem VDIC (`MED_MOTION`, 1:1 progressive) into zero-copy `800x480` `RGB565`
//! DMA-BUF / SHM frames.
//!
//! Policy, wire encoding, ring ownership, resync, stream-gating, and pixel/SHM modules are
//! platform-neutral so `cargo test --workspace` verifies them on both macOS and Linux hosts.
//! Linux V4L2, I2C, `SOCK_SEQPACKET` DMA-BUF IPC, and the capture runtime live behind
//! `#[cfg(target_os = "linux")]`.

pub mod cli;
pub mod dmabuf_ipc;
pub mod pixel;
pub mod resync;
pub mod shm;
pub mod stream_gate;

#[cfg(target_os = "linux")]
pub mod ipc_server;
#[cfg(target_os = "linux")]
pub mod runtime;
#[cfg(target_os = "linux")]
pub mod v4l2;
