// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit tests for [`CooperativeDrmYield`].

use super::*;
use mzd_protocol::{HalFrame, HalServer, MzdFlags};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static SEQ: AtomicU64 = AtomicU64::new(0);

struct MockDisplay {
    master: bool,
    drops: u32,
    reclaims: u32,
    fail_reclaims: u32,
}

impl MockDisplay {
    fn new() -> Self {
        Self {
            master: true,
            drops: 0,
            reclaims: 0,
            fail_reclaims: 0,
        }
    }
}

impl DrmMasterControl for MockDisplay {
    fn is_master(&self) -> bool {
        self.master
    }

    fn drop_master(&mut self) -> Result<(), DisplayError> {
        self.master = false;
        self.drops += 1;
        Ok(())
    }

    fn reclaim_master(&mut self) -> Result<(), DisplayError> {
        if self.fail_reclaims > 0 {
            self.fail_reclaims -= 1;
            return Err(DisplayError::Drm("transient EBUSY".to_owned()));
        }
        self.master = true;
        self.reclaims += 1;
        Ok(())
    }
}

struct LoopbackHal {
    dir: PathBuf,
    _srv: HalServer,
    peer: mzd_protocol::HalConn,
    cli: HalClient,
}

impl LoopbackHal {
    fn new(label: &str) -> Self {
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("mzd-yield-{label}-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("hal.sock");
        let srv = HalServer::bind(&sock).unwrap();
        let cli = HalClient::connect(&sock).unwrap();
        cli.set_nonblocking(true).unwrap();
        let peer = srv
            .accept_nonblocking()
            .unwrap()
            .expect("accepted hal peer");
        Self {
            dir,
            _srv: srv,
            peer,
            cli,
        }
    }
}

impl Drop for LoopbackHal {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn snap_with_flags(flags: u32) -> MzdStateShm {
    MzdStateShm {
        flags,
        ..MzdStateShm::default()
    }
}

#[test]
fn cooperative_yield_reverse_hold_and_reclaim_lifecycle() {
    let mut lb = LoopbackHal::new("lifecycle");
    let mut disp = MockDisplay::new();
    let mut ctrl = CooperativeDrmYield::new();
    let t0 = Instant::now();

    assert!(!ctrl.is_yielded());
    assert!(disp.is_master());

    // 1. EvtYieldDrmMaster -> drops master and sends CmdDrmYielded.
    ctrl.on_yield_requested_at(&mut disp, &lb.cli, 10, t0)
        .unwrap();
    assert!(ctrl.is_yielded());
    assert!(!disp.is_master());
    assert_eq!(disp.drops, 1);
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 10,
            want_ack: true,
            cmd: HalCommand::DrmYielded,
        }
    );

    // 2. ACK CmdDrmYielded.
    let ok = HalAck {
        status: AckStatus::Ok,
        detail: String::new(),
        persisted: false,
    };
    assert!(!ctrl
        .on_ack_at(10, &ok, &mut disp, t0 + Duration::from_millis(5))
        .unwrap());
    assert!(ctrl.is_yielded());

    // 3. While Reverse & DRM_FAILOVER are active, poll_reclaim holds off.
    let rev_failover = snap_with_flags(MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER);
    assert!(!ctrl
        .poll_reclaim_at(
            &rev_failover,
            &mut disp,
            &lb.cli,
            11,
            t0 + Duration::from_millis(20)
        )
        .unwrap());

    // Failover clears first while Reverse is still engaged -> must still wait!
    let rev_only = snap_with_flags(MzdFlags::REVERSE_ACTIVE);
    assert!(!ctrl
        .poll_reclaim_at(
            &rev_only,
            &mut disp,
            &lb.cli,
            11,
            t0 + Duration::from_millis(40)
        )
        .unwrap());

    // 4. Both clear after failover was observed -> immediately claims DRM master (no 250 ms wait!).
    let clear = snap_with_flags(0);
    assert!(ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            11,
            t0 + Duration::from_millis(50)
        )
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 11,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );
    // Duplicate poll while WaitingClaimAck does NOT re-send.
    assert!(!ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            12,
            t0 + Duration::from_millis(60)
        )
        .unwrap());
    assert_eq!(lb.peer.try_recv().unwrap(), None);

    // 5. ACK ClaimDrmMaster Ok -> reclaims master and returns Holding.
    assert!(ctrl
        .on_ack_at(11, &ok, &mut disp, t0 + Duration::from_millis(70))
        .unwrap());
    assert!(!ctrl.is_yielded());
    assert!(disp.is_master());
    assert_eq!(disp.reclaims, 1);
}

#[test]
fn duplicate_yield_and_ack_retry_and_transient_reclaim_recovery() {
    let mut lb = LoopbackHal::new("retry");
    let mut disp = MockDisplay::new();
    let mut ctrl = CooperativeDrmYield::new();
    let t0 = Instant::now();
    let ok = HalAck {
        status: AckStatus::Ok,
        detail: String::new(),
        persisted: false,
    };
    let busy = HalAck {
        status: AckStatus::InhibitedByReverse,
        detail: "reverse active".to_owned(),
        persisted: false,
    };

    // First yield + duplicate yield before ACK.
    ctrl.on_yield_requested_at(&mut disp, &lb.cli, 1, t0)
        .unwrap();
    let _ = lb.peer.recv().unwrap();
    ctrl.on_yield_requested_at(&mut disp, &lb.cli, 2, t0 + Duration::from_millis(10))
        .unwrap();
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 2,
            want_ack: true,
            cmd: HalCommand::DrmYielded,
        }
    );
    // Stale ACK id=1 ignored; ACK id=2 transitions to Yielded.
    assert!(!ctrl
        .on_ack_at(1, &ok, &mut disp, t0 + Duration::from_millis(15))
        .unwrap());
    assert!(!ctrl
        .on_ack_at(2, &ok, &mut disp, t0 + Duration::from_millis(20))
        .unwrap());

    // Never observed DRM_FAILOVER -> 250 ms grace holds off early claim.
    let clear = snap_with_flags(0);
    assert!(!ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            3,
            t0 + Duration::from_millis(100)
        )
        .unwrap());
    // After 250 ms grace -> claims!
    assert!(ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            3,
            t0 + Duration::from_millis(300)
        )
        .unwrap());
    let _ = lb.peer.recv().unwrap();

    // Busy ACK -> backs off 250 ms and retries ClaimDrmMaster with new cmd_id.
    assert!(!ctrl
        .on_ack_at(3, &busy, &mut disp, t0 + Duration::from_millis(310))
        .unwrap());
    assert!(ctrl.is_yielded());
    assert!(!ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            4,
            t0 + Duration::from_millis(400)
        )
        .unwrap());
    assert!(ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            4,
            t0 + Duration::from_millis(600)
        )
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 4,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );

    // Transient reclaim_master() error on ACK Ok -> stays yielded, next poll retries & succeeds!
    disp.fail_reclaims = 1;
    assert!(ctrl
        .on_ack_at(4, &ok, &mut disp, t0 + Duration::from_millis(610))
        .is_err());
    assert!(ctrl.is_yielded());
    assert!(!disp.is_master());

    assert!(!ctrl
        .poll_reclaim_at(
            &clear,
            &mut disp,
            &lb.cli,
            5,
            t0 + Duration::from_millis(620)
        )
        .unwrap());
    assert!(!ctrl.is_yielded());
    assert!(disp.is_master());
    assert_eq!(disp.reclaims, 1);
}

#[test]
fn cold_boot_yielded_waits_for_reverse_exit_then_claims() {
    let mut lb = LoopbackHal::new("cold-boot-yielded");
    let mut disp = MockDisplay::new();
    disp.master = false;
    let mut ctrl = CooperativeDrmYield::new_yielded();
    let t0 = Instant::now();
    assert!(ctrl.is_yielded());

    let rev = snap_with_flags(MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER);
    assert!(!ctrl
        .poll_reclaim_at(&rev, &mut disp, &lb.cli, 1, t0)
        .unwrap());

    let clear = snap_with_flags(0);
    assert!(ctrl
        .poll_reclaim_at(&clear, &mut disp, &lb.cli, 2, t0)
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 2,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );
    let ok = HalAck {
        status: AckStatus::Ok,
        detail: String::new(),
        persisted: false,
    };
    assert!(ctrl.on_ack_at(2, &ok, &mut disp, t0).unwrap());
    assert!(!ctrl.is_yielded());
    assert!(disp.is_master());
}

#[test]
fn for_startup_handles_normal_reverse_boot_prompt_and_non_master() {
    let mut lb = LoopbackHal::new("for-startup");
    let t0 = Instant::now();
    let ok = HalAck {
        status: AckStatus::Ok,
        detail: String::new(),
        persisted: false,
    };

    // 1. Normal startup (master held, no failover) -> Holding immediately.
    let mut disp = MockDisplay::new();
    let clear = snap_with_flags(0);
    let ctrl_ok = CooperativeDrmYield::for_startup(&clear, &disp);
    assert!(!ctrl_ok.is_yielded());

    // 2. Cold-boot Reverse (DRM_FAILOVER | REVERSE_ACTIVE, master=false) -> waits for BOTH to clear.
    disp.master = false;
    let rev_failover = snap_with_flags(MzdFlags::REVERSE_ACTIVE | MzdFlags::DRM_FAILOVER);
    let mut ctrl_rev = CooperativeDrmYield::for_startup(&rev_failover, &disp);
    assert!(ctrl_rev.is_yielded());
    assert!(!ctrl_rev
        .poll_reclaim_at(&rev_failover, &mut disp, &lb.cli, 10, t0)
        .unwrap());
    let failover_only = snap_with_flags(MzdFlags::DRM_FAILOVER);
    assert!(!ctrl_rev
        .poll_reclaim_at(&failover_only, &mut disp, &lb.cli, 10, t0)
        .unwrap());
    assert!(ctrl_rev
        .poll_reclaim_at(&clear, &mut disp, &lb.cli, 11, t0)
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 11,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );
    assert!(ctrl_rev.on_ack_at(11, &ok, &mut disp, t0).unwrap());
    assert!(!ctrl_rev.is_yielded());
    assert!(disp.is_master());

    // 3. Startup during non-Reverse BootPrompt / CrashLoopBanner (DRM_FAILOVER, !REVERSE, master=false)
    //    -> immediately claims master on first poll_reclaim tick and reclaims on ACK Ok!
    disp.master = false;
    let mut ctrl_bp = CooperativeDrmYield::for_startup(&failover_only, &disp);
    assert!(ctrl_bp.is_yielded());
    assert!(ctrl_bp
        .poll_reclaim_at(&failover_only, &mut disp, &lb.cli, 20, t0)
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 20,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );
    assert!(ctrl_bp.on_ack_at(20, &ok, &mut disp, t0).unwrap());
    assert!(!ctrl_bp.is_yielded());
    assert!(disp.is_master());

    // 4. Mid-run BootPrompt yield (on_yield_requested) must NOT steal active BootPrompt failover!
    ctrl_bp
        .on_yield_requested_at(&mut disp, &lb.cli, 30, t0)
        .unwrap();
    let _ = lb.peer.recv().unwrap();
    assert!(!ctrl_bp.on_ack_at(30, &ok, &mut disp, t0).unwrap());
    assert!(!ctrl_bp
        .poll_reclaim_at(
            &failover_only,
            &mut disp,
            &lb.cli,
            31,
            t0 + Duration::from_secs(1)
        )
        .unwrap());
    assert_eq!(lb.peer.try_recv().unwrap(), None);

    // 5. Startup where DRM master wasn't acquired (!is_master(), no failover) -> claims immediately.
    disp.master = false;
    let mut ctrl_nomaster = CooperativeDrmYield::for_startup(&clear, &disp);
    assert!(ctrl_nomaster.is_yielded());
    assert!(ctrl_nomaster
        .poll_reclaim_at(&clear, &mut disp, &lb.cli, 40, t0)
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 40,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );
    assert!(ctrl_nomaster.on_ack_at(40, &ok, &mut disp, t0).unwrap());
    assert!(!ctrl_nomaster.is_yielded());
    assert!(disp.is_master());
}

#[test]
fn for_startup_boot_prompt_claim_retries_after_non_reverse_ack_rejection() {
    let mut lb = LoopbackHal::new("for-startup-retry");
    let t0 = Instant::now();
    let failover_only = snap_with_flags(MzdFlags::DRM_FAILOVER);
    let mut disp = MockDisplay::new();
    disp.master = false;
    let mut ctrl_retry = CooperativeDrmYield::for_startup(&failover_only, &disp);
    assert!(ctrl_retry
        .poll_reclaim_at(&failover_only, &mut disp, &lb.cli, 50, t0)
        .unwrap());
    let _ = lb.peer.recv().unwrap();
    let transient_blocked = HalAck {
        status: AckStatus::BlockedByInterlock,
        detail: "retry".to_owned(),
        persisted: false,
    };
    assert!(!ctrl_retry
        .on_ack_at(
            50,
            &transient_blocked,
            &mut disp,
            t0 + Duration::from_millis(5)
        )
        .unwrap());
    assert!(ctrl_retry
        .poll_reclaim_at(
            &failover_only,
            &mut disp,
            &lb.cli,
            51,
            t0 + Duration::from_millis(300)
        )
        .unwrap());
    assert_eq!(
        lb.peer.recv().unwrap(),
        HalFrame::Command {
            id: 51,
            want_ack: true,
            cmd: HalCommand::ClaimDrmMaster,
        }
    );
}
