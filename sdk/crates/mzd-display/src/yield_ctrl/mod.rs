// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-allocation cooperative DRM master yield & reclaim state machine for `CAP_REVERSE_RENDER = 0`
//! Guests (`EvtYieldDrmMaster` -> `CmdDrmYielded` -> `CmdClaimDrmMaster` -> `reclaim_master()`).

use crate::error::DisplayError;
use mzd_protocol::{AckStatus, HalAck, HalClient, HalCommand, MzdStateShm};
use std::time::{Duration, Instant};

#[cfg(test)]
mod tests;

/// Grace period after `CmdDrmYielded` ACK before reclaiming when `MzdFlags::DRM_FAILOVER` has
/// not yet flipped in `state.shm` (prevents racing Layer 1 during Reverse / boot-prompt handoff).
const FAILOVER_ARM_GRACE: Duration = Duration::from_millis(250);

/// Timeout after which an unacked `CmdDrmYielded` or `CmdClaimDrmMaster` transitions back to
/// `Yielded` so the Guest never deadlocks on a dropped ACK.
const ACK_TIMEOUT: Duration = Duration::from_millis(500);

/// Common DRM master handover interface implemented by both [`crate::Display`] and
/// [`crate::GlDisplay`].
pub trait DrmMasterControl {
    /// Returns `true` while this display surface currently holds DRM master.
    fn is_master(&self) -> bool;
    /// Relinquish DRM master cleanly upon `EvtYieldDrmMaster` (idempotent if already dropped).
    fn drop_master(&mut self) -> Result<(), DisplayError>;
    /// Reclaim DRM master after Layer 1 ACKs `CmdClaimDrmMaster` `Ok` (idempotent if already held).
    fn reclaim_master(&mut self) -> Result<(), DisplayError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum YieldPhase {
    Holding,
    WaitingYieldAck {
        ack_id: u32,
        yielded_at: Instant,
    },
    Yielded {
        acked_at: Instant,
        saw_failover: bool,
        /// True ONLY when constructed via [`CooperativeDrmYield::for_startup`] outside Reverse so
        /// startup `BootPrompt` / `CrashLoopBanner` failover is claimed immediately via
        /// `CmdClaimDrmMaster`, while mid-run cooperative `EvtYieldDrmMaster(BootPrompt)` yields
        /// wait cleanly until Layer 1 clears `DRM_FAILOVER`.
        claim_through_non_reverse_failover: bool,
    },
    WaitingClaimAck {
        ack_id: u32,
        sent_at: Instant,
        claim_through_non_reverse_failover: bool,
    },
    Reclaiming {
        since: Instant,
        claim_through_non_reverse_failover: bool,
    },
}

/// Reusable, zero-allocation cooperative DRM yield/reclaim state machine for `CAP_REVERSE_RENDER = 0`
/// Guests using either [`crate::Display`] or [`crate::GlDisplay`].
///
/// # Typical Main-Loop Usage
///
/// ```no_run
/// use mzd_display::{CooperativeDrmYield, Display};
/// use mzd_protocol::{HalClient, HalEvent, HalFrame, StateShmReader};
///
/// # fn example(
/// #     display: &mut Display,
/// #     hal: &mut HalClient,
/// #     shm: &StateShmReader,
/// # ) -> Result<(), mzd_display::DisplayError> {
/// let mut drm_yield = CooperativeDrmYield::new();
/// let mut next_cmd_id = 1u32;
///
/// if let Some(frame) = hal.try_recv()? {
///     match frame {
///         HalFrame::Event(HalEvent::YieldDrmMaster { .. }) => {
///             let id = next_cmd_id;
///             next_cmd_id = next_cmd_id.wrapping_add(1).max(1);
///             drm_yield.on_yield_requested(display, hal, id)?;
///         }
///         HalFrame::Ack { id, ack } => {
///             let _reclaimed = drm_yield.on_ack(id, &ack, display)?;
///         }
///         _ => {}
///     }
/// }
/// if let Some(snap) = shm.try_read() {
///     let id = next_cmd_id;
///     if drm_yield.poll_reclaim(&snap, display, hal, id)? {
///         next_cmd_id = next_cmd_id.wrapping_add(1).max(1);
///     }
/// }
/// if !drm_yield.is_yielded() {
///     // Safe to render & present!
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone, Copy)]
pub struct CooperativeDrmYield {
    phase: YieldPhase,
}

impl Default for CooperativeDrmYield {
    fn default() -> Self {
        Self::new()
    }
}

impl CooperativeDrmYield {
    /// Create a new controller starting in the DRM-master-held state (`is_yielded() == false`).
    #[inline]
    pub const fn new() -> Self {
        Self {
            phase: YieldPhase::Holding,
        }
    }

    /// Create a controller starting in the already-yielded state (`is_yielded() == true`),
    /// waiting for Layer 1 to clear `MzdFlags::DRM_FAILOVER` and `MzdFlags::REVERSE_ACTIVE`
    /// before sending `CmdClaimDrmMaster` and calling `reclaim_master()`.
    ///
    /// Prefer [`Self::for_startup`] to automatically handle normal startup, cold-boot Reverse
    /// failover, and non-Reverse `BootPrompt` / `CrashLoopBanner` takeover alike.
    #[inline]
    pub fn new_yielded() -> Self {
        Self {
            phase: YieldPhase::Yielded {
                acked_at: Instant::now(),
                saw_failover: true,
                claim_through_non_reverse_failover: false,
            },
        }
    }

    /// Create a controller initialized from startup `state.shm` and `display.is_master()`.
    ///
    /// - If `snap.is_drm_failover() || !display.is_master()`: starts yielded (`is_yielded() == true`):
    ///   - In Reverse (`snap.is_reverse()`): waits for Layer 1 to clear both `REVERSE_ACTIVE` and
    ///     `DRM_FAILOVER`, then sends `CmdClaimDrmMaster` and invokes `display.reclaim_master()`.
    ///   - Outside Reverse (`BootPrompt`, `CrashLoopBanner`, or non-master startup): claims DRM
    ///     master immediately on the first [`Self::poll_reclaim`] tick via `CmdClaimDrmMaster`
    ///     followed by `display.reclaim_master()`.
    /// - Otherwise: starts holding (`is_yielded() == false`).
    #[inline]
    pub fn for_startup<D: DrmMasterControl>(snap: &MzdStateShm, display: &D) -> Self {
        if snap.is_drm_failover() || !display.is_master() {
            Self {
                phase: YieldPhase::Yielded {
                    acked_at: Instant::now(),
                    saw_failover: true,
                    claim_through_non_reverse_failover: !snap.is_reverse(),
                },
            }
        } else {
            Self::new()
        }
    }

    /// Returns `true` while DRM master is yielded or reclaim is still in flight.
    ///
    /// Skip display presentation (`present_*` / `begin_flip` / `swap_buffers`) whenever this
    /// returns `true`.
    #[inline]
    pub const fn is_yielded(&self) -> bool {
        !matches!(self.phase, YieldPhase::Holding)
    }

    /// Handle an incoming `HalEvent::YieldDrmMaster`: drops DRM master on `display` and sends
    /// `HalCommand::DrmYielded` with `want_ack = true` using `cmd_id`.
    ///
    /// Safe to invoke repeatedly if Layer 1 re-issues `EvtYieldDrmMaster` while already yielded.
    pub fn on_yield_requested<D: DrmMasterControl>(
        &mut self,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
    ) -> Result<(), DisplayError> {
        self.on_yield_requested_at(display, hal, cmd_id, Instant::now())
    }

    /// Poll `state.shm` to request `HalCommand::ClaimDrmMaster` once Layer 1 clears both
    /// `MzdFlags::DRM_FAILOVER` and `MzdFlags::REVERSE_ACTIVE`, and retry transient
    /// `reclaim_master()` errors cleanly.
    ///
    /// Returns `Ok(true)` iff `HalCommand::ClaimDrmMaster` was sent using `cmd_id` on this call
    /// (indicating the caller should advance its command ID counter).
    pub fn poll_reclaim<D: DrmMasterControl>(
        &mut self,
        snap: &MzdStateShm,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
    ) -> Result<bool, DisplayError> {
        self.poll_reclaim_at(snap, display, hal, cmd_id, Instant::now())
    }

    /// Process an incoming `HalFrame::Ack { id, ack }`.
    ///
    /// When the ACK matches an in-flight `CmdClaimDrmMaster` and `ack.status == AckStatus::Ok`,
    /// immediately calls `display.reclaim_master()`. Returns `Ok(true)` when DRM master has been
    /// reclaimed (signaling the caller to redraw/restore CRTC scanout). If `reclaim_master()`
    /// fails transiently, stays yielded so subsequent [`Self::poll_reclaim`] ticks retry cleanly.
    pub fn on_ack<D: DrmMasterControl>(
        &mut self,
        id: u32,
        ack: &HalAck,
        display: &mut D,
    ) -> Result<bool, DisplayError> {
        self.on_ack_at(id, ack, display, Instant::now())
    }

    fn on_yield_requested_at<D: DrmMasterControl>(
        &mut self,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
        now: Instant,
    ) -> Result<(), DisplayError> {
        display.drop_master()?;
        // Transition out of `Holding` immediately after `drop_master()` succeeds so `is_yielded()`
        // stays accurate even if `hal.send_cmd` fails.
        self.phase = YieldPhase::Yielded {
            acked_at: now,
            saw_failover: false,
            claim_through_non_reverse_failover: false,
        };
        hal.send_cmd(cmd_id, true, HalCommand::DrmYielded)?;
        self.phase = YieldPhase::WaitingYieldAck {
            ack_id: cmd_id,
            yielded_at: now,
        };
        Ok(())
    }

    fn poll_reclaim_at<D: DrmMasterControl>(
        &mut self,
        snap: &MzdStateShm,
        display: &mut D,
        hal: &HalClient,
        cmd_id: u32,
        now: Instant,
    ) -> Result<bool, DisplayError> {
        match self.phase {
            YieldPhase::Holding => Ok(false),
            YieldPhase::WaitingYieldAck { yielded_at, .. } => {
                if snap.is_drm_failover() {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: true,
                        claim_through_non_reverse_failover: false,
                    };
                } else if now.saturating_duration_since(yielded_at) >= ACK_TIMEOUT {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: false,
                        claim_through_non_reverse_failover: false,
                    };
                }
                Ok(false)
            }
            YieldPhase::WaitingClaimAck {
                sent_at,
                claim_through_non_reverse_failover,
                ..
            } => {
                if now.saturating_duration_since(sent_at) >= ACK_TIMEOUT {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: snap.is_drm_failover(),
                        claim_through_non_reverse_failover: claim_through_non_reverse_failover
                            && !snap.is_reverse(),
                    };
                }
                Ok(false)
            }
            YieldPhase::Reclaiming {
                since,
                claim_through_non_reverse_failover,
            } => {
                if snap.is_reverse()
                    || (snap.is_drm_failover() && !claim_through_non_reverse_failover)
                {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: snap.is_drm_failover(),
                        claim_through_non_reverse_failover: false,
                    };
                    return Ok(false);
                }
                match display.reclaim_master() {
                    Ok(()) => {
                        self.phase = YieldPhase::Holding;
                        Ok(false)
                    }
                    Err(err) => {
                        if now.saturating_duration_since(since) >= ACK_TIMEOUT {
                            self.phase = YieldPhase::Yielded {
                                acked_at: now,
                                saw_failover: false,
                                claim_through_non_reverse_failover:
                                    claim_through_non_reverse_failover && !snap.is_reverse(),
                            };
                        }
                        Err(err)
                    }
                }
            }
            YieldPhase::Yielded {
                acked_at,
                ref mut saw_failover,
                ref mut claim_through_non_reverse_failover,
            } => {
                if snap.is_reverse() {
                    *claim_through_non_reverse_failover = false;
                    if snap.is_drm_failover() {
                        *saw_failover = true;
                    }
                    return Ok(false);
                }
                if snap.is_drm_failover() {
                    *saw_failover = true;
                    if !*claim_through_non_reverse_failover {
                        return Ok(false);
                    }
                }
                if !*saw_failover && now.saturating_duration_since(acked_at) < FAILOVER_ARM_GRACE {
                    return Ok(false);
                }
                let startup_claim = *claim_through_non_reverse_failover;
                hal.send_cmd(cmd_id, true, HalCommand::ClaimDrmMaster)?;
                self.phase = YieldPhase::WaitingClaimAck {
                    ack_id: cmd_id,
                    sent_at: now,
                    claim_through_non_reverse_failover: startup_claim,
                };
                Ok(true)
            }
        }
    }

    fn on_ack_at<D: DrmMasterControl>(
        &mut self,
        id: u32,
        ack: &HalAck,
        display: &mut D,
        now: Instant,
    ) -> Result<bool, DisplayError> {
        match self.phase {
            YieldPhase::WaitingYieldAck { ack_id, .. } if id == ack_id => {
                self.phase = YieldPhase::Yielded {
                    acked_at: now,
                    saw_failover: false,
                    claim_through_non_reverse_failover: false,
                };
                Ok(false)
            }
            YieldPhase::WaitingClaimAck {
                ack_id,
                claim_through_non_reverse_failover,
                ..
            } if id == ack_id => {
                if ack.status == AckStatus::Ok {
                    match display.reclaim_master() {
                        Ok(()) => {
                            self.phase = YieldPhase::Holding;
                            Ok(true)
                        }
                        Err(err) => {
                            self.phase = YieldPhase::Reclaiming {
                                since: now,
                                claim_through_non_reverse_failover,
                            };
                            Err(err)
                        }
                    }
                } else {
                    self.phase = YieldPhase::Yielded {
                        acked_at: now,
                        saw_failover: false,
                        claim_through_non_reverse_failover: claim_through_non_reverse_failover
                            && ack.status != AckStatus::InhibitedByReverse,
                    };
                    Ok(false)
                }
            }
            _ => Ok(false),
        }
    }
}
