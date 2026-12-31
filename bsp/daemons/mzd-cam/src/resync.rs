// SPDX-License-Identifier: GPL-3.0-or-later
//! Bounded V4L2/FIM and ADV7182 `IN_LOCK` resync policy state machine.
//!
//! Pure platform-neutral logic preventing multi-second double stalls during camera cold warmup,
//! infinite FIM resync loops on off-spec analog camera crystals, and blocking `VIDIOC_DQEVENT`
//! calls when the event queue is empty.

pub const CAM_RESYNC_COOLDOWN_MS: u64 = 3_000;
pub const CAM_MAX_FIM_RESYNCS_PER_REVERSE: u32 = 2;
pub const CAM_FIM_DRAIN_MAX_EVENTS: u32 = 64;
pub const CAM_I2C_BG_POLL_UNLOCKED_MS: u64 = 150;
pub const CAM_I2C_BG_POLL_LOCKED_MS: u64 = 500;

const RESYNC_PREV_DEMAND: u8 = 1 << 0;
const RESYNC_SNAP_DONE: u8 = 1 << 1;
const RESYNC_BG_LOCKED_SNAPPED: u8 = 1 << 2;
const RESYNC_FIM_CAP_LOGGED: u8 = 1 << 3;

/// Resync state tracked across Reverse engagements and background pre-warm lock polling.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CamResyncState {
    flags: u8,
    pub fim_resyncs_this_reverse: u32,
    pub last_resync_ms: u64,
}

impl CamResyncState {
    pub const fn new() -> Self {
        Self {
            flags: 0,
            fim_resyncs_this_reverse: 0,
            last_resync_ms: 0,
        }
    }

    const fn has_flag(&self, bit: u8) -> bool {
        (self.flags & bit) != 0
    }

    fn set_flag(&mut self, bit: u8, value: bool) {
        if value {
            self.flags |= bit;
        } else {
            self.flags &= !bit;
        }
    }

    pub const fn prev_demand(&self) -> bool {
        self.has_flag(RESYNC_PREV_DEMAND)
    }

    pub fn set_prev_demand(&mut self, value: bool) {
        self.set_flag(RESYNC_PREV_DEMAND, value);
    }

    pub const fn snap_done(&self) -> bool {
        self.has_flag(RESYNC_SNAP_DONE)
    }

    pub const fn bg_locked_snapped(&self) -> bool {
        self.has_flag(RESYNC_BG_LOCKED_SNAPPED)
    }

    pub const fn fim_cap_logged(&self) -> bool {
        self.has_flag(RESYNC_FIM_CAP_LOGGED)
    }

    pub fn mark_fim_cap_logged(&mut self) {
        self.set_flag(RESYNC_FIM_CAP_LOGGED, true);
    }

    /// Update Reverse demand state without background lock preservation.
    /// Returns `true` on the `0 -> 1` rising edge so caller drains stale FIM events.
    pub fn on_demand(&mut self, demand: bool) -> bool {
        let rising = demand && !self.prev_demand();
        if !demand {
            self.set_flag(RESYNC_SNAP_DONE, false);
            self.fim_resyncs_this_reverse = 0;
            self.set_flag(RESYNC_FIM_CAP_LOGGED, false);
        }
        self.set_flag(RESYNC_PREV_DEMAND, demand);
        rising
    }

    /// Update Reverse demand while preserving `snap_done` when background pre-lock already snapped.
    /// Returns `true` on the `0 -> 1` rising edge so caller drains stale FIM events.
    pub fn on_demand_preserve_bg_lock(&mut self, demand: bool, hw_locked: Option<bool>) -> bool {
        let rising = demand && !self.prev_demand();
        if !demand {
            self.fim_resyncs_this_reverse = 0;
            self.set_flag(RESYNC_FIM_CAP_LOGGED, false);
            if !(hw_locked == Some(true) && self.bg_locked_snapped()) {
                self.set_flag(RESYNC_SNAP_DONE, false);
            }
        } else if rising && hw_locked == Some(true) && self.bg_locked_snapped() {
            self.set_flag(RESYNC_SNAP_DONE, true);
        }
        self.set_flag(RESYNC_PREV_DEMAND, demand);
        rising
    }

    /// Feed a read-only ADV7182 lock sample (`Some(true)` = locked, `Some(false)` = unlocked).
    /// Returns `true` on the first lock since power-on / signal loss to trigger a 1-shot V-sync snap.
    pub fn on_bg_lock_sample(&mut self, hw_locked: Option<bool>) -> bool {
        match hw_locked {
            Some(true) => !self.bg_locked_snapped(),
            Some(false) => {
                self.set_flag(RESYNC_BG_LOCKED_SNAPPED, false);
                self.set_flag(RESYNC_SNAP_DONE, false);
                false
            }
            None => false,
        }
    }

    pub fn record_bg_in_lock_snap(&mut self, now_ms: u64) {
        self.set_flag(RESYNC_BG_LOCKED_SNAPPED, true);
        self.set_flag(RESYNC_SNAP_DONE, true);
        self.last_resync_ms = now_ms;
    }

    pub const fn should_in_lock_snap(&self, demand: bool, hw_locked: Option<bool>) -> bool {
        demand && matches!(hw_locked, Some(true)) && !self.snap_done()
    }

    pub fn record_in_lock_snap(&mut self, now_ms: u64) {
        self.set_flag(RESYNC_SNAP_DONE, true);
        self.last_resync_ms = now_ms;
    }

    pub const fn cooldown_elapsed(&self, now_ms: u64) -> bool {
        self.last_resync_ms == 0
            || (now_ms >= self.last_resync_ms
                && (now_ms - self.last_resync_ms) >= CAM_RESYNC_COOLDOWN_MS)
    }

    /// Decide whether a `V4L2_EVENT_IMX_FRAME_INTERVAL_ERROR` event should trigger a stream restart.
    pub const fn should_fim(
        &self,
        demand: bool,
        i2c_ok: bool,
        hw_locked: Option<bool>,
        now_ms: u64,
    ) -> bool {
        if !demand || self.fim_resyncs_this_reverse >= CAM_MAX_FIM_RESYNCS_PER_REVERSE {
            return false;
        }
        if i2c_ok && (!matches!(hw_locked, Some(true)) || !self.snap_done()) {
            return false;
        }
        self.cooldown_elapsed(now_ms)
    }

    pub fn record_fim(&mut self, now_ms: u64) {
        self.fim_resyncs_this_reverse = self.fim_resyncs_this_reverse.saturating_add(1);
        self.last_resync_ms = now_ms;
    }

    pub const fn fim_cap_reached(&self) -> bool {
        self.fim_resyncs_this_reverse >= CAM_MAX_FIM_RESYNCS_PER_REVERSE
    }

    pub const fn should_buf_err(&self, demand: bool, now_ms: u64) -> bool {
        demand && self.cooldown_elapsed(now_ms)
    }

    pub fn record_buf_err(&mut self, now_ms: u64) {
        self.last_resync_ms = now_ms;
    }
}

/// Cadence check for read-only ADV7182 I2C lock polling (`150 ms` unlocked, `500 ms` locked,
/// every frame while `demand == true`).
pub const fn should_poll_i2c_now(
    demand: bool,
    hw_locked: Option<bool>,
    bg_locked_snapped: bool,
    now_ms: u64,
    last_poll_ms: u64,
) -> bool {
    if demand || last_poll_ms == 0 {
        return true;
    }
    let period = if matches!(hw_locked, Some(true)) && bg_locked_snapped {
        CAM_I2C_BG_POLL_LOCKED_MS
    } else {
        CAM_I2C_BG_POLL_UNLOCKED_MS
    };
    now_ms >= last_poll_ms && (now_ms - last_poll_ms) >= period
}

/// Strictly non-blocking, storm-bounded V4L2 event queue drain.
///
/// Always checks `poll_pri()` BEFORE invoking `dqevent()` so an empty queue makes zero
/// `VIDIOC_DQEVENT` ioctls (preventing blocking waits on blocking V4L2 file descriptors).
pub fn drain_events_nonblocking<F, G>(
    mut poll_pri: F,
    mut dqevent: G,
    target_event_type: u32,
) -> bool
where
    F: FnMut() -> bool,
    G: FnMut() -> Option<(u32, u32)>,
{
    let mut hit = false;
    for _ in 0..CAM_FIM_DRAIN_MAX_EVENTS {
        if !poll_pri() {
            break;
        }
        let Some((ev_type, pending)) = dqevent() else {
            break;
        };
        if ev_type == target_event_type {
            hit = true;
        }
        if pending == 0 {
            break;
        }
    }
    hit
}
