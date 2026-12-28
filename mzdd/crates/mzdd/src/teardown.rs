// SPDX-License-Identifier: GPL-3.0-or-later
//! Symmetrical ACC-OFF teardown & recovery controller for `hostapd`/`wlan0`,
//! non-exiting `drive-diag.sh` `SIGUSR1` fast USB flush, and `p3` ext4 RO quiesce.

use crate::path_a::{
    bring_wlan0_down_ioctl, dump_flight_recorder_to_tmp, quiesce_p3_persist_ro_for_powerdown,
    read_pid_file_safe, resume_p3_persist_rw_after_cancelled_powerdown,
    signal_drive_diag_for_quiesce, spawn_wifi_ap_recovery_after_cancelled_acc_off,
    stop_hostapd_for_acc_off, wait_drive_diag_flushed, DRIVE_DIAG_FLUSHED_PATH,
    DRIVE_DIAG_PID_PATH, FLIGHT_RECORDER_TMP_PATH,
};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

/// System side-effect seam for [`PowerTeardownController`] so ACC-OFF teardown, final powerdown,
/// and cancelled-ACC-OFF / starter-crank-sag recovery symmetry are exhaustively unit-tested.
pub(crate) trait PowerTeardownOps {
    fn stop_hostapd(&mut self) -> Option<libc::pid_t>;
    fn bring_wlan0_down(&mut self) -> Result<bool, String>;
    fn recover_wifi_ap_async(
        &mut self,
        prev_hostapd_pid: Option<libc::pid_t>,
        recover_gen: Arc<AtomicU64>,
        expected_gen: u64,
    ) -> bool;
    fn has_drive_diag_pid(&mut self) -> bool;
    fn dump_flight_recorder(&mut self, flight: &mzdd_core::flight::FlightRecorder) -> bool;
    fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t>;
    fn drive_diag_flushed(&mut self, pid: libc::pid_t) -> bool;
    fn quiesce_p3_persist_ro(&mut self) -> bool;
    fn resume_p3_persist_rw(&mut self) -> bool;
}

pub(crate) struct RealPowerTeardownOps;

impl PowerTeardownOps for RealPowerTeardownOps {
    fn stop_hostapd(&mut self) -> Option<libc::pid_t> {
        stop_hostapd_for_acc_off()
    }

    fn bring_wlan0_down(&mut self) -> Result<bool, String> {
        bring_wlan0_down_ioctl()
    }

    fn recover_wifi_ap_async(
        &mut self,
        prev_hostapd_pid: Option<libc::pid_t>,
        recover_gen: Arc<AtomicU64>,
        expected_gen: u64,
    ) -> bool {
        spawn_wifi_ap_recovery_after_cancelled_acc_off(prev_hostapd_pid, recover_gen, expected_gen)
    }

    fn has_drive_diag_pid(&mut self) -> bool {
        read_pid_file_safe(Path::new(DRIVE_DIAG_PID_PATH)).is_some()
    }

    fn dump_flight_recorder(&mut self, flight: &mzdd_core::flight::FlightRecorder) -> bool {
        dump_flight_recorder_to_tmp(flight, Path::new(FLIGHT_RECORDER_TMP_PATH))
    }

    fn signal_drive_diag_quiesce(&mut self) -> Option<libc::pid_t> {
        signal_drive_diag_for_quiesce(
            Path::new(DRIVE_DIAG_PID_PATH),
            Path::new(DRIVE_DIAG_FLUSHED_PATH),
        )
    }

    fn drive_diag_flushed(&mut self, pid: libc::pid_t) -> bool {
        // One nonblocking check. Only explicit reboots can wait synchronously.
        wait_drive_diag_flushed(Some(pid), Path::new(DRIVE_DIAG_FLUSHED_PATH), 0)
    }

    fn quiesce_p3_persist_ro(&mut self) -> bool {
        quiesce_p3_persist_ro_for_powerdown()
    }

    fn resume_p3_persist_rw(&mut self) -> bool {
        resume_p3_persist_rw_after_cancelled_powerdown()
    }
}

/// Coordinates all stateful ACC-OFF teardown & recovery resources (`hostapd`/`wlan0`, `drive-diag.sh`
/// non-exiting `SIGUSR1` fast USB flush, and `p3` ext4 RO quiesce) through explicit, symmetrical
/// transitions so cancelled ACC-OFF / starter crank-sag (> 3 s) can NEVER leave Wi-Fi AP,
/// road-trip USB logging, or `p3` persistence stranded!
pub(crate) struct PowerTeardownController<O: PowerTeardownOps = RealPowerTeardownOps> {
    pub(crate) ops: O,
    quiesced: bool,
    ap_torn_down: bool,
    stopped_hostapd_pid: Option<libc::pid_t>,
    pending_diag_pid: Option<libc::pid_t>,
    next_diag_probe_ms: Option<u64>,
    p3_quiesced_ro: bool,
    ap_recover_gen: Arc<AtomicU64>,
}

impl PowerTeardownController<RealPowerTeardownOps> {
    pub(crate) fn new() -> Self {
        Self::with_ops(RealPowerTeardownOps)
    }
}

impl<O: PowerTeardownOps> PowerTeardownController<O> {
    pub(crate) fn with_ops(ops: O) -> Self {
        Self {
            ops,
            quiesced: false,
            ap_torn_down: false,
            stopped_hostapd_pid: None,
            pending_diag_pid: None,
            next_diag_probe_ms: None,
            p3_quiesced_ro: false,
            ap_recover_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Trigger immediate ACC-OFF AP teardown (`hostapd` SIGTERM + `wlan0` down) and non-exiting
    /// `drive-diag.sh` `SIGUSR1` fast flush (keeping `drive-diag.sh` alive for crank-sag recovery!).
    /// Returns `true` if quiesce freshly ran on this call (idempotent if already quiesced).
    pub(crate) fn enter_quiesce(
        &mut self,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) -> bool {
        self.next_diag_probe_ms = None;
        if self.quiesced {
            return false;
        }
        self.quiesced = true;
        // Invalidate any in-flight `mzd-ap-recover` thread from a prior OFF->ON bounce!
        self.ap_recover_gen.fetch_add(1, Ordering::AcqRel);

        let hostapd_pid = self.ops.stop_hostapd();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_hostapd_stop pid={hostapd_pid:?}"),
        );
        let wlan_res = self.ops.bring_wlan0_down();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_wlan0_down res={wlan_res:?}"),
        );
        self.stopped_hostapd_pid = hostapd_pid;
        self.ap_torn_down = hostapd_pid.is_some() || matches!(wlan_res, Ok(true));

        let has_diag_pid = self.ops.has_drive_diag_pid();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_diag_flush sigusr1 has_pid={has_diag_pid}"),
        );
        if has_diag_pid && !self.ops.dump_flight_recorder(flight) {
            eprintln!(
                "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} on ACC-OFF quiesce"
            );
        }
        self.pending_diag_pid = if has_diag_pid {
            self.ops.signal_drive_diag_quiesce()
        } else {
            None
        };
        true
    }

    /// Symmetrically restore Wi-Fi AP (`hostapd` + `wlan0`) and `p3` ext4 RW whenever ACC-OFF
    /// shutdown is cancelled (starter crank-sag > 3 s, ignition OFF->ON, or late ACC-ON after
    /// Stealth Pre-Wake). `drive-diag.sh` received `SIGUSR1` (not `SIGTERM`), so it stays alive!
    pub(crate) fn recover_on_acc_on(
        &mut self,
        acc_active: bool,
        should_resume_p3: bool,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) {
        if acc_active && self.quiesced {
            self.quiesced = false;
            self.pending_diag_pid = None;
            let prev_pid = self.stopped_hostapd_pid.take();
            let need_ap = self.ap_torn_down;
            self.ap_torn_down = false;
            if need_ap {
                let expected_gen = self.ap_recover_gen.fetch_add(1, Ordering::AcqRel) + 1;
                let spawned = self.ops.recover_wifi_ap_async(
                    prev_pid,
                    Arc::clone(&self.ap_recover_gen),
                    expected_gen,
                );
                flight.record(
                    now_ms,
                    "power",
                    &format!("acc_off_ap_recover spawned={spawned} gen={expected_gen}"),
                );
            }
        }
        if self.p3_quiesced_ro && should_resume_p3 && self.ops.resume_p3_persist_rw() {
            self.p3_quiesced_ro = false;
            flight.record(now_ms, "power", "acc_off_p3_rw_resumed");
        }
    }

    /// Request a final non-exiting flush after the guest ack, and probe its
    /// marker on later reactor ticks without sleeping through ACC or Reverse.
    pub(crate) fn prepare_powerdown_diag(
        &mut self,
        quiesced_this_tick: bool,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) -> bool {
        let just_quiesced =
            quiesced_this_tick || (!self.quiesced && self.enter_quiesce(flight, now_ms));
        if self.next_diag_probe_ms.is_none() && !just_quiesced && self.ops.has_drive_diag_pid() {
            // Re-dump flight recorder & send fresh SIGUSR1 to capture final Guest/cprxd shutdown
            // logs emitted between `T=500 ms` quiesce and `PowerdownReady`!
            if !self.ops.dump_flight_recorder(flight) {
                eprintln!(
                    "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} before powerdown"
                );
            }
            self.pending_diag_pid = self.ops.signal_drive_diag_quiesce();
        }
        let Some(pid) = self.pending_diag_pid else {
            return true;
        };
        if self.next_diag_probe_ms.is_some_and(|due| now_ms < due) {
            return false;
        }
        self.next_diag_probe_ms = Some(now_ms.saturating_add(5));
        if !self.ops.drive_diag_flushed(pid) {
            return false;
        }
        self.pending_diag_pid = None;
        true
    }

    /// Step 2 of final pre-powerdown durability barrier (strictly after `flush_persistence()` and
    /// strictly before VIP `PowerdownReady` / `PowerHold(false)`): remounts `p3` ext4 RO.
    pub(crate) fn quiesce_p3_for_powerdown(&mut self, live_usb: bool) {
        if !live_usb && !self.p3_quiesced_ro && self.ops.quiesce_p3_persist_ro() {
            self.p3_quiesced_ro = true;
        }
    }
}
