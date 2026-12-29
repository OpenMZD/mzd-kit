// SPDX-License-Identifier: GPL-3.0-or-later
use super::*;
use crate::bus::HwBusCommand;
use mzd_protocol::{HalCommand, HalEvent, UsbBundleInfo};

mod audio_tau;
mod bluetooth;
mod camera_mode;
mod drm_usb;
mod hud_eco_maint;
mod radio;
mod telemetry_clock;
mod warnings_power;

pub(super) fn sample_usb_bundle() -> UsbBundleInfo {
    UsbBundleInfo {
        present: true,
        can_install: true,
        has_initramfs: true,
        schema: 1,
        kernel_bytes: 4_123_456,
        initramfs_bytes: 5_123_456,
        total_bytes: 9_292_590,
        name: "Greenlight OS 0.4.0".to_owned(),
        version: "0.4.0".to_owned(),
        board: "mazda-gen1-imx6q".to_owned(),
        sha256: "a".repeat(64),
        bundle_dir: "/run/mzd/usb-bundle/sda1".to_owned(),
    }
}

pub(super) fn dump_flight_log(eng: &mut MzdCoreEngine, now_ms: u64) -> String {
    let (_, dump) = eng.handle_command(HalCommand::DumpFlightRecorder, now_ms);
    dump.unicast_events
        .iter()
        .filter_map(|e| match e {
            HalEvent::FlightRecorder { text, .. } => Some(text.as_str()),
            _ => None,
        })
        .collect()
}

pub(super) fn has_tau_route_cmd(cmds: &[HwBusCommand]) -> bool {
    cmds.iter().any(|c| {
        matches!(
            c,
            HwBusCommand::TauSourceSelect { .. }
                | HwBusCommand::TauMute { .. }
                | HwBusCommand::TauSetLastMode { .. }
        )
    })
}
