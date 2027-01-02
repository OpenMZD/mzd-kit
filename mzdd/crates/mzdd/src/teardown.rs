// SPDX-License-Identifier: GPL-3.0-or-later
//! Symmetrical ACC-OFF teardown & recovery controller for `hostapd`/`wlan0`,
//! non-exiting `mzd-diag` `SIGUSR1` fast USB flush, and `p4` ext4 RO quiesce.

use crate::path_a::{
    bring_wlan0_down_ioctl, dump_flight_recorder_to_tmp, quiesce_p3_persist_ro_for_powerdown,
    read_pid_file_safe, resume_p3_persist_rw_after_cancelled_powerdown,
    signal_drive_diag_for_quiesce, spawn_wifi_ap_recovery_after_cancelled_acc_off,
    stage_p4_shutdown_tail, stop_hostapd_for_acc_off, wait_drive_diag_flushed,
    DRIVE_DIAG_FLUSHED_PATH, DRIVE_DIAG_PID_PATH, FLIGHT_RECORDER_TMP_PATH,
};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecoveryPlan {
    recover_ap: Option<(Option<libc::pid_t>, u64)>,
    resume_p3: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiagPollStep {
    Done,
    Throttle,
    Probe(libc::pid_t),
    RefreshIfPresent,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StageTailPlan {
    Skip,
    SkipIdlePrewake,
    Stage,
}

/// Pure, zero-OS state machine for ACC-OFF teardown & cancelled-ACC-OFF / crank-sag recovery.
struct PowerTeardownState {
    quiesced: bool,
    ap_torn_down: bool,
    stopped_hostapd_pid: Option<libc::pid_t>,
    pending_diag_pid: Option<libc::pid_t>,
    next_diag_probe_ms: Option<u64>,
    shutdown_tail_staged: bool,
    p3_quiesced_ro: bool,
    ap_recover_gen: Arc<AtomicU64>,
}

impl PowerTeardownState {
    fn new() -> Self {
        Self {
            quiesced: false,
            ap_torn_down: false,
            stopped_hostapd_pid: None,
            pending_diag_pid: None,
            next_diag_probe_ms: None,
            shutdown_tail_staged: false,
            p3_quiesced_ro: false,
            ap_recover_gen: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Enter quiesce once (idempotent). Increments `ap_recover_gen` to cancel any in-flight
    /// `mzd-ap-recover` thread from a prior OFF->ON bounce.
    fn begin_quiesce(&mut self) -> bool {
        if self.quiesced {
            return false;
        }
        self.quiesced = true;
        self.next_diag_probe_ms = None;
        self.ap_recover_gen.fetch_add(1, Ordering::AcqRel);
        true
    }

    fn record_quiesce_outcomes(
        &mut self,
        hostapd_pid: Option<libc::pid_t>,
        wlan0_was_up: bool,
        diag_pid: Option<libc::pid_t>,
    ) {
        self.stopped_hostapd_pid = hostapd_pid;
        self.ap_torn_down = hostapd_pid.is_some() || wlan0_was_up;
        self.pending_diag_pid = diag_pid;
    }

    fn plan_recovery(&mut self, acc_active: bool, should_resume_p3: bool) -> RecoveryPlan {
        let mut recover_ap = None;
        if acc_active && self.quiesced {
            self.quiesced = false;
            self.pending_diag_pid = None;
            self.next_diag_probe_ms = None;
            self.shutdown_tail_staged = false;
            let prev_pid = self.stopped_hostapd_pid.take();
            let need_ap = self.ap_torn_down;
            self.ap_torn_down = false;
            if need_ap {
                let expected_gen = self.ap_recover_gen.fetch_add(1, Ordering::AcqRel) + 1;
                recover_ap = Some((prev_pid, expected_gen));
            }
        }
        let resume_p3 = self.p3_quiesced_ro && (acc_active || should_resume_p3);
        RecoveryPlan {
            recover_ap,
            resume_p3,
        }
    }

    fn mark_p3_resumed_rw(&mut self) {
        self.p3_quiesced_ro = false;
        self.shutdown_tail_staged = false;
    }

    fn reset_shutdown_tail_staged(&mut self) {
        self.shutdown_tail_staged = false;
    }

    fn plan_diag_poll(&mut self, just_quiesced: bool, now_ms: u64) -> DiagPollStep {
        if self.next_diag_probe_ms.is_none() && !just_quiesced {
            return DiagPollStep::RefreshIfPresent;
        }
        self.plan_diag_probe(now_ms)
    }

    fn set_pending_diag_pid(&mut self, pid: Option<libc::pid_t>) {
        self.pending_diag_pid = pid;
    }

    fn plan_diag_probe(&mut self, now_ms: u64) -> DiagPollStep {
        let Some(pid) = self.pending_diag_pid else {
            return DiagPollStep::Done;
        };
        if self.next_diag_probe_ms.is_some_and(|due| now_ms < due) {
            return DiagPollStep::Throttle;
        }
        self.next_diag_probe_ms = Some(now_ms.saturating_add(5));
        DiagPollStep::Probe(pid)
    }

    fn on_diag_flushed(&mut self) {
        self.pending_diag_pid = None;
    }

    fn pending_diag_pid(&self) -> Option<libc::pid_t> {
        self.pending_diag_pid
    }

    fn plan_stage_p4_tail(&mut self, live_usb: bool, acc_ever_on: bool) -> StageTailPlan {
        if live_usb || self.shutdown_tail_staged {
            return StageTailPlan::Skip;
        }
        if !acc_ever_on {
            return StageTailPlan::SkipIdlePrewake;
        }
        self.shutdown_tail_staged = true;
        StageTailPlan::Stage
    }

    fn should_quiesce_p3(&self, live_usb: bool) -> bool {
        !live_usb && !self.p3_quiesced_ro
    }

    fn mark_p3_quiesced_ro(&mut self) {
        self.p3_quiesced_ro = true;
    }
}

/// Coordinates all stateful ACC-OFF teardown & recovery resources (`hostapd`/`wlan0`, `mzd-diag`
/// non-exiting `SIGUSR1` fast USB flush, and `p4` ext4 RO quiesce) through explicit, symmetrical
/// transitions so cancelled ACC-OFF / starter crank-sag (> 3 s) can NEVER leave Wi-Fi AP,
/// road-trip USB logging, or `p4` persistence stranded.
pub(crate) struct PowerTeardownController {
    state: PowerTeardownState,
}

impl PowerTeardownController {
    pub(crate) fn new() -> Self {
        Self {
            state: PowerTeardownState::new(),
        }
    }

    /// Trigger immediate ACC-OFF AP teardown (`hostapd` SIGTERM + `wlan0` down) and non-exiting
    /// `mzd-diag` `SIGUSR1` fast flush (keeping `mzd-diag` alive for crank-sag recovery).
    /// Returns `true` if quiesce freshly ran on this call (idempotent if already quiesced).
    pub(crate) fn enter_quiesce(
        &mut self,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) -> bool {
        if !self.state.begin_quiesce() {
            return false;
        }

        let hostapd_pid = stop_hostapd_for_acc_off();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_hostapd_stop pid={hostapd_pid:?}"),
        );
        let wlan_res = bring_wlan0_down_ioctl();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_wlan0_down res={wlan_res:?}"),
        );

        let has_diag_pid = read_pid_file_safe(Path::new(DRIVE_DIAG_PID_PATH)).is_some();
        flight.record(
            now_ms,
            "power",
            &format!("acc_off_diag_flush sigusr1 has_pid={has_diag_pid}"),
        );
        if has_diag_pid && !dump_flight_recorder_to_tmp(flight, Path::new(FLIGHT_RECORDER_TMP_PATH))
        {
            eprintln!(
                "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} on ACC-OFF quiesce"
            );
        }
        let diag_pid = if has_diag_pid {
            signal_drive_diag_for_quiesce(
                Path::new(DRIVE_DIAG_PID_PATH),
                Path::new(DRIVE_DIAG_FLUSHED_PATH),
            )
        } else {
            None
        };
        self.state
            .record_quiesce_outcomes(hostapd_pid, matches!(wlan_res, Ok(true)), diag_pid);
        true
    }

    /// Symmetrically restore Wi-Fi AP (`hostapd` + `wlan0`) and `p4` ext4 RW whenever ACC-OFF
    /// shutdown is cancelled (starter crank-sag > 3 s, ignition OFF->ON, or late ACC-ON after
    /// Stealth Pre-Wake). `mzd-diag` received `SIGUSR1` (not `SIGTERM`), so it stays alive.
    pub(crate) fn recover_on_acc_on(
        &mut self,
        acc_active: bool,
        should_resume_p3: bool,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) {
        let plan = self.state.plan_recovery(acc_active, should_resume_p3);
        if let Some((prev_pid, expected_gen)) = plan.recover_ap {
            let spawned = spawn_wifi_ap_recovery_after_cancelled_acc_off(
                prev_pid,
                Arc::clone(&self.state.ap_recover_gen),
                expected_gen,
            );
            flight.record(
                now_ms,
                "power",
                &format!("acc_off_ap_recover spawned={spawned} gen={expected_gen}"),
            );
        }
        // Unconditionally resume `p4` RW whenever ACC is active and `p4` was quiesced RO (even
        // after a mid-barrier retraction where `power_hold_resumed` was false).
        if plan.resume_p3 && resume_p3_persist_rw_after_cancelled_powerdown() {
            self.state.mark_p3_resumed_rw();
            flight.record(now_ms, "power", "acc_off_p3_rw_resumed");
        }
    }

    /// Clear the one-shot shutdown-tail latch whenever a pending powerdown is retracted (e.g.
    /// Reverse engaged while `acc_on == false`) so the subsequent real shutdown stages cleanly.
    pub(crate) fn reset_shutdown_tail_staged(&mut self) {
        self.state.reset_shutdown_tail_staged();
    }

    /// Non-blocking guest-acked `ShutdownReason::AccOff` diagnostic flush poller.
    ///
    /// Re-dumps the flight recorder and sends one fresh non-exiting `SIGUSR1` on the first poll
    /// after `CmdPowerdownReady` to capture late guest shutdown logs, then probes the flushed
    /// marker every `5 ms` inside the existing `250 ms` guest budget without ever blocking ACC or
    /// Reverse edges.
    pub(crate) fn poll_powerdown_diag(
        &mut self,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) -> bool {
        let just_quiesced = self.enter_quiesce(flight, now_ms);
        let step = match self.state.plan_diag_poll(just_quiesced, now_ms) {
            DiagPollStep::RefreshIfPresent => {
                if read_pid_file_safe(Path::new(DRIVE_DIAG_PID_PATH)).is_some() {
                    if !dump_flight_recorder_to_tmp(flight, Path::new(FLIGHT_RECORDER_TMP_PATH)) {
                        eprintln!(
                            "mzdd: WARNING: failed to dump flight recorder to {FLIGHT_RECORDER_TMP_PATH} before powerdown"
                        );
                    }
                    let pid = signal_drive_diag_for_quiesce(
                        Path::new(DRIVE_DIAG_PID_PATH),
                        Path::new(DRIVE_DIAG_FLUSHED_PATH),
                    );
                    self.state.set_pending_diag_pid(pid);
                }
                self.state.plan_diag_probe(now_ms)
            }
            other => other,
        };
        match step {
            DiagPollStep::Done => true,
            DiagPollStep::Throttle => false,
            DiagPollStep::Probe(pid) => {
                // Strictly non-blocking check inside the reactor shutdown path; only explicit
                // reboot handoffs (`path_a/reboot.rs`) wait synchronously up to 800 ms.
                if !wait_drive_diag_flushed(Some(pid), Path::new(DRIVE_DIAG_FLUSHED_PATH), 0) {
                    return false;
                }
                self.state.on_diag_flushed();
                true
            }
            DiagPollStep::RefreshIfPresent => unreachable!(),
        }
    }

    /// Final pre-powerdown storage-barrier diagnostic flush check (strictly non-blocking).
    ///
    /// Ensures `enter_quiesce()` has run, NEVER sends a fresh unawaited `SIGUSR1` right before
    /// VIP 12 V / USB 5 V power cut (preventing mid-FAT32-write corruption on `!guest_acked`
    /// timeouts or `LowVoltage`), and bypasses the `5 ms` poll throttle so a flush completing
    /// right before the deadline is accurately observed.
    pub(crate) fn finish_powerdown_diag(
        &mut self,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
    ) -> bool {
        let _ = self.enter_quiesce(flight, now_ms);
        let Some(pid) = self.state.pending_diag_pid() else {
            return true;
        };
        if !wait_drive_diag_flushed(Some(pid), Path::new(DRIVE_DIAG_FLUSHED_PATH), 0) {
            return false;
        }
        self.state.on_diag_flushed();
        true
    }

    /// Stage bounded (`<= 256 KiB`) post-ACC-OFF diagnostic tail onto internal `mmcblk0p4`
    /// strictly AFTER critical user/guest persistence (`flush_persistence()`) and strictly BEFORE
    /// `quiesce_p3_for_powerdown()` remounts `/mnt/p3-persist` RO.
    ///
    /// Skips with 0 writes when `live_usb == true` OR when `!acc_ever_on` (idle Door-Open Stealth
    /// Pre-Wake where ACC never turned ON), preserving a prior real drive's `last-shutdown` tail.
    pub(crate) fn stage_p4_shutdown_tail_for_powerdown(
        &mut self,
        live_usb: bool,
        acc_ever_on: bool,
        flight: &mut mzdd_core::flight::FlightRecorder,
        now_ms: u64,
        reason: Option<mzd_protocol::ShutdownReason>,
        guest_acked: bool,
    ) {
        match self.state.plan_stage_p4_tail(live_usb, acc_ever_on) {
            StageTailPlan::Skip => {}
            StageTailPlan::SkipIdlePrewake => {
                eprintln!(
                    "mzdd: skipping p4 shutdown diagnostic tail (ACC never turned ON; preserving prior prev-shutdown)"
                );
                flight.record(
                    now_ms,
                    "power",
                    &format!(
                        "acc_off_p4_diag_tail skipped=prewake_acc_never_on reason={reason:?} ack={guest_acked}"
                    ),
                );
            }
            StageTailPlan::Stage => {
                let staged = stage_p4_shutdown_tail(
                    live_usb,
                    acc_ever_on,
                    flight,
                    now_ms,
                    reason,
                    guest_acked,
                );
                flight.record(
                    now_ms,
                    "power",
                    &format!(
                        "acc_off_p4_diag_tail staged={staged} reason={reason:?} ack={guest_acked}"
                    ),
                );
            }
        }
    }

    /// Step 2 of final pre-powerdown durability barrier (strictly after `flush_persistence()` and
    /// strictly before VIP `PowerdownReady` / `PowerHold(false)`): remounts `p4` ext4 RO.
    pub(crate) fn quiesce_p3_for_powerdown(&mut self, live_usb: bool) {
        if self.state.should_quiesce_p3(live_usb) && quiesce_p3_persist_ro_for_powerdown() {
            self.state.mark_p3_quiesced_ro();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teardown_state_recovers_wifi_ap_and_bumps_generation_on_double_bounce() {
        let mut st = PowerTeardownState::new();

        // 1. Starter crank-sag > 3 s enters quiesce once (idempotent).
        assert!(st.begin_quiesce());
        assert!(!st.begin_quiesce(), "begin_quiesce must be idempotent");
        st.record_quiesce_outcomes(Some(412), true, Some(508));

        // 2. ACC returns ON -> schedules AP recovery with gen=2 and preserves mzd-diag.
        let rec1 = st.plan_recovery(true, true);
        assert_eq!(rec1.recover_ap, Some((Some(412), 2)));
        assert!(!rec1.resume_p3);
        assert_eq!(st.ap_recover_gen.load(Ordering::Acquire), 2);

        // 3. Rapid double-bounce OFF -> bumps generation to 3, invalidating in-flight AP thread.
        assert!(st.begin_quiesce());
        assert_eq!(st.ap_recover_gen.load(Ordering::Acquire), 3);
        st.record_quiesce_outcomes(Some(412), true, Some(508));

        // 4. Quiesce p4 RO, then late ACC-ON restores BOTH Wi-Fi AP (gen=4) and p4 RW.
        assert!(st.should_quiesce_p3(false));
        st.mark_p3_quiesced_ro();
        assert!(!st.should_quiesce_p3(false));
        let rec2 = st.plan_recovery(true, false);
        assert_eq!(rec2.recover_ap, Some((Some(412), 4)));
        assert!(
            rec2.resume_p3,
            "ACC-ON must unconditionally resume p4 RW even when should_resume_p3=false"
        );
        st.mark_p3_resumed_rw();

        // 5. Never recovers AP if neither hostapd nor wlan0 was active during quiesce.
        assert!(st.begin_quiesce());
        st.record_quiesce_outcomes(None, false, None);
        assert_eq!(
            st.plan_recovery(true, false),
            RecoveryPlan {
                recover_ap: None,
                resume_p3: false,
            }
        );
    }

    #[test]
    fn teardown_state_diag_poll_throttles_5ms_and_finish_bypasses_without_resignaling() {
        let mut st = PowerTeardownState::new();
        assert!(st.begin_quiesce());
        st.record_quiesce_outcomes(Some(412), true, Some(508));

        // First guest-acked poll after quiesce refreshes SIGUSR1 once, then probes immediately.
        assert_eq!(
            st.plan_diag_poll(false, 1_040),
            DiagPollStep::RefreshIfPresent
        );
        st.set_pending_diag_pid(Some(508));
        assert_eq!(st.plan_diag_probe(1_040), DiagPollStep::Probe(508));
        // Sub-5ms poll is throttled; >= 5ms probes without re-signaling.
        assert_eq!(st.plan_diag_poll(false, 1_044), DiagPollStep::Throttle);
        assert_eq!(st.plan_diag_poll(false, 1_045), DiagPollStep::Probe(508));
        // Final barrier reads pending_diag_pid directly without waiting on the 5 ms throttle.
        assert_eq!(st.pending_diag_pid(), Some(508));
        st.on_diag_flushed();
        assert_eq!(st.pending_diag_pid(), None);
        assert_eq!(st.plan_diag_poll(false, 1_047), DiagPollStep::Done);
    }

    #[test]
    fn teardown_state_shutdown_tail_gates_live_usb_idle_prewake_and_retraction() {
        let mut st = PowerTeardownState::new();

        // Live-USB Try never stages or remounts p4 RO.
        assert_eq!(st.plan_stage_p4_tail(true, true), StageTailPlan::Skip);
        assert!(!st.should_quiesce_p3(true));

        // Idle Door-Open Stealth Pre-Wake (acc_ever_on == false) skips without latching,
        // while still allowing p4 RO quiesce.
        assert_eq!(
            st.plan_stage_p4_tail(false, false),
            StageTailPlan::SkipIdlePrewake
        );
        assert!(st.should_quiesce_p3(false));

        // Real drive stages once (idempotent until retracted or recovered).
        assert_eq!(st.plan_stage_p4_tail(false, true), StageTailPlan::Stage);
        assert_eq!(st.plan_stage_p4_tail(false, true), StageTailPlan::Skip);
        st.mark_p3_quiesced_ro();

        // Retraction while acc_on == false (e.g. Reverse wake during storage barrier) resets
        // shutdown_tail_staged and resumes p4 RW so the subsequent shutdown stages cleanly.
        st.reset_shutdown_tail_staged();
        assert!(st.plan_recovery(false, true).resume_p3);
        st.mark_p3_resumed_rw();
        assert_eq!(st.plan_stage_p4_tail(false, true), StageTailPlan::Stage);
        assert!(st.should_quiesce_p3(false));
    }
}
