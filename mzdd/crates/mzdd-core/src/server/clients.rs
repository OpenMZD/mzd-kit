// SPDX-License-Identifier: GPL-3.0-or-later
//! Per-client `hal.sock` connection slots, backpressure-aware FIFO sending/flushing, command
//! dispatch, and clean peer eviction for [`MzdRuntimeServer`].

use super::outbound::{configure_hal_sock_buffers, OutboundQueue, SendOutcome, MAX_PENDING_FRAMES};
use super::persistence::sync_guest_directory;
use super::sim_hook::{PreInjectSnapshot, SimCommandHook};
#[cfg(target_os = "linux")]
use super::wakeup::{epoll_add_fd, epoll_del_fd};
use super::{merge_step, sync_healthy_sentinel, MzdRuntimeServer};
use crate::engine::EngineStepOutput;
use mzd_protocol::{
    AckStatus, CameraMode, HalAck, HalCommand, HalConn, HalEvent, HalFrame, ProtocolError,
};

/// Single outstanding camera save. Identify the caller by stable connection
/// ID, since a socket can close and its array slot can be reused before fsync.
pub(super) struct CameraWrite {
    pub(super) mode: CameraMode,
    generation: u64,
    request: Option<(u64, u32)>,
}

/// Maximum concurrent `/run/mzd/hal.sock` clients on hardware (bounded for the 1 GiB CMU).
pub const MAX_HAL_CLIENTS: usize = 4;
/// Maximum concurrent `/run/mzd/hal.sock` clients allowed in `mzd-vm` desktop simulator sessions.
pub const MAX_SIM_HAL_CLIENTS: usize = 16;

/// Per-connection metadata tracked by [`MzdRuntimeServer`] for Fork A/C Guest ownership.
pub struct ClientSlot {
    pub id: u64,
    pub conn: HalConn,
    pub peer_pid: Option<libc::pid_t>,
    pub sent_guest_lifecycle: bool,
    pub sent_utility_cmd: bool,
    /// Per-client capability opt-in bitmask declared via `CmdGuestReady { caps }`.
    /// Controls delivery of opt-in opcodes (`GUEST_CAP_EXTENDED_TELEMETRY`,
    /// `GUEST_CAP_BT_PAIRING_EVENTS`, etc.) via [`HalEvent::required_guest_cap`].
    pub guest_caps: u32,
    pub(super) outbound: OutboundQueue,
}

impl ClientSlot {
    fn new(id: u64, conn: HalConn, peer_pid: Option<libc::pid_t>) -> Self {
        Self {
            id,
            conn,
            peer_pid,
            sent_guest_lifecycle: false,
            sent_utility_cmd: false,
            guest_caps: 0,
            outbound: OutboundQueue::new(MAX_PENDING_FRAMES),
        }
    }

    /// Number of encoded outbound frames currently queued behind socket backpressure.
    pub fn pending_write_count(&self) -> usize {
        self.outbound.len()
    }

    /// True when at least one outbound frame is waiting for `POLLOUT` / `EPOLLOUT`.
    pub fn has_pending_writes(&self) -> bool {
        self.outbound.has_pending()
    }

    #[cfg(target_os = "linux")]
    fn sync_epoll(&mut self, epfd: std::os::unix::io::RawFd) {
        self.outbound.sync_epoll_interest(epfd, self.conn.raw_fd());
    }
}

struct IncomingCommand {
    id: u32,
    want_ack: bool,
    cmd: HalCommand,
}

#[inline]
fn is_guest_lifecycle_command(cmd: &HalCommand) -> bool {
    matches!(
        cmd,
        HalCommand::GuestReady { .. }
            | HalCommand::ClaimDrmMaster
            | HalCommand::GuestHeartbeat { .. }
            | HalCommand::DrmYielded
    )
}

impl MzdRuntimeServer {
    /// True when any connected `hal.sock` peer has queued outbound frames awaiting `POLLOUT`.
    pub fn has_pending_writes(&self) -> bool {
        self.clients.iter().any(ClientSlot::has_pending_writes)
    }

    /// Flush any queued outbound frames across connected `hal.sock` clients, disarming
    /// `EPOLLOUT` once drained and cleanly evicting any peer that reports a fatal socket error.
    pub fn flush_pending_writes(&mut self) -> EngineStepOutput {
        let now_ms = self.monotonic_ms();
        let mut agg = EngineStepOutput::default();
        let prev_clients = self.clients.len();
        self.flush_pending_writes_at(now_ms, Some(&mut agg));
        if self.clients.len() != prev_clients {
            self.dispatch_outputs_at(&mut agg, now_ms);
        }
        agg
    }

    /// Drop any open `hal.sock` connections belonging to an evicted PID (`SO_PEERCRED`).
    pub fn drop_clients_by_pid(&mut self, pid: libc::pid_t) {
        let mut idx = self.clients.len();
        while idx > 0 {
            idx -= 1;
            if self.clients[idx].peer_pid == Some(pid) {
                let slot = self.clients.remove(idx);
                #[cfg(target_os = "linux")]
                epoll_del_fd(self.epfd, slot.conn.raw_fd());
                drop(slot);
            }
        }
    }

    fn log_peer_overflow(
        &mut self,
        cid: u64,
        peer_pid: Option<libc::pid_t>,
        queued: usize,
        now_ms: u64,
    ) {
        eprintln!(
            "mzdd: hal_peer_tx_overflow cid={cid} pid={peer_pid:?} queued={queued} max={MAX_PENDING_FRAMES}; evicting wedged peer"
        );
        self.engine.flight.record(
            now_ms,
            "ipc",
            &format!("hal_peer_tx_overflow cid={cid} pid={peer_pid:?} queued={queued}"),
        );
    }

    fn send_encoded_to_slot(&mut self, idx: usize, raw: Vec<u8>, now_ms: u64) -> bool {
        let fd = self.clients[idx].conn.raw_fd();
        let outcome = self.clients[idx].outbound.send_or_enqueue(fd, raw);
        #[cfg(target_os = "linux")]
        self.clients[idx].sync_epoll(self.epfd);
        match outcome {
            SendOutcome::Sent | SendOutcome::Queued => true,
            SendOutcome::Overflow => {
                let cid = self.clients[idx].id;
                let peer_pid = self.clients[idx].peer_pid;
                let queued = self.clients[idx].outbound.len();
                self.log_peer_overflow(cid, peer_pid, queued, now_ms);
                false
            }
            SendOutcome::Fatal => false,
        }
    }

    fn send_frame_to_slot(&mut self, idx: usize, frame: &HalFrame, now_ms: u64) -> bool {
        match frame.encode() {
            Ok(raw) => self.send_encoded_to_slot(idx, raw, now_ms),
            Err(_) => false,
        }
    }

    pub(super) fn evict_clients(
        &mut self,
        mut dead_indices: Vec<usize>,
        now_ms: u64,
        mut agg: Option<&mut EngineStepOutput>,
    ) {
        if dead_indices.is_empty() {
            return;
        }
        dead_indices.sort_unstable();
        dead_indices.dedup();
        let mut removed = Vec::with_capacity(dead_indices.len());
        for idx in dead_indices.into_iter().rev() {
            let slot = self.clients.remove(idx);
            #[cfg(target_os = "linux")]
            epoll_del_fd(self.epfd, slot.conn.raw_fd());
            removed.push((slot.id, slot.sent_guest_lifecycle, slot.sent_utility_cmd));
            drop(slot);
        }
        let remaining = self.clients.len();
        for (cid, sent_lc, sent_util) in removed {
            let step = self
                .engine
                .on_peer_disconnected(cid, sent_lc, sent_util, remaining, now_ms);
            if let Some(dst) = agg.as_deref_mut() {
                merge_step(dst, step);
            } else if let Some(healthy) = step.healthy_file_state {
                let _ = sync_healthy_sentinel(&self.run_dir, healthy);
            }
        }
        if agg.is_none() {
            self.publish_shm_at(now_ms);
        }
    }

    pub(super) fn flush_pending_writes_at(
        &mut self,
        now_ms: u64,
        agg: Option<&mut EngineStepOutput>,
    ) {
        let mut dead = Vec::new();
        for idx in 0..self.clients.len() {
            if !self.clients[idx].has_pending_writes() {
                continue;
            }
            let fd = self.clients[idx].conn.raw_fd();
            let res = self.clients[idx].outbound.flush(fd);
            #[cfg(target_os = "linux")]
            self.clients[idx].sync_epoll(self.epfd);
            if res.is_err() {
                dead.push(idx);
            }
        }
        self.evict_clients(dead, now_ms, agg);
    }

    fn broadcast_frame(&mut self, frame: &HalFrame, required_cap: u32) {
        let Ok(raw) = frame.encode() else {
            return;
        };
        let now_ms = self.monotonic_ms();
        let mut dead = Vec::new();
        for idx in 0..self.clients.len() {
            if required_cap != 0 && (self.clients[idx].guest_caps & required_cap) != required_cap {
                continue;
            }
            if !self.send_encoded_to_slot(idx, raw.clone(), now_ms) {
                dead.push(idx);
            }
        }
        self.evict_clients(dead, now_ms, None);
    }

    /// Broadcast an updated `HalFrame::Hello` to all connected clients when runtime capabilities
    /// change (e.g. BCM/SSU/HEC/FSC2 vehicle settings or ADD HUD discovered after initial connect).
    pub fn broadcast_hello(&mut self) {
        let frame = HalFrame::Hello(Box::new(self.engine.build_hello()));
        self.broadcast_frame(&frame, 0);
    }

    /// Broadcast one HAL event, cleanly evicting any dead or overflowed peers (removing them from
    /// `epoll` and immediately notifying `engine.on_peer_disconnected` so DRM failover NEVER
    /// misses a crash!).
    ///
    /// Opt-in opcodes (`GUEST_CAP_EXTENDED_TELEMETRY`, `GUEST_CAP_BT_PAIRING_EVENTS`, etc.) are
    /// strictly filtered per client via [`HalEvent::required_guest_cap`] so older peers never
    /// receive unknown opcodes.
    pub fn broadcast_event(&mut self, ev: &HalEvent) {
        let required_cap = ev.required_guest_cap();
        let frame = HalFrame::Event(ev.clone());
        self.broadcast_frame(&frame, required_cap);
    }

    pub(super) fn accept_new_clients(&mut self, now_ms: u64, agg: &mut EngineStepOutput) -> usize {
        self.sync_input_clients();
        let first_new_idx = self.clients.len();
        let mut count_changed = false;
        while let Ok(Some(conn)) = self.hal_server.accept_nonblocking() {
            if self.clients.len() >= self.max_clients {
                drop(conn);
                continue;
            }
            configure_hal_sock_buffers(conn.raw_fd(), self.hal_sock_buf_bytes);
            let peer_pid = conn.peer_pid();
            let cid = self.next_client_id;
            let mut slot = ClientSlot::new(cid, conn, peer_pid);
            let hello = HalFrame::Hello(Box::new(self.engine.build_hello()));
            let mut ok = self.enqueue_accept_frame(&mut slot, &hello, now_ms);
            if ok {
                for ev in self.engine.initial_events(now_ms) {
                    let frame = HalFrame::Event(ev);
                    if !self.enqueue_accept_frame(&mut slot, &frame, now_ms) {
                        ok = false;
                        break;
                    }
                }
            }
            if ok {
                self.next_client_id = self.next_client_id.wrapping_add(1).max(1);
                #[cfg(target_os = "linux")]
                {
                    epoll_add_fd(self.epfd, slot.conn.raw_fd());
                    slot.sync_epoll(self.epfd);
                }
                self.clients.push(slot);
                count_changed = true;
            }
        }
        if count_changed {
            let out = self
                .engine
                .on_guest_count_changed(self.clients.len(), now_ms);
            merge_step(agg, out);
        }
        first_new_idx
    }

    fn enqueue_accept_frame(
        &mut self,
        slot: &mut ClientSlot,
        frame: &HalFrame,
        now_ms: u64,
    ) -> bool {
        let Ok(raw) = frame.encode() else {
            return false;
        };
        match slot.outbound.send_or_enqueue(slot.conn.raw_fd(), raw) {
            SendOutcome::Sent | SendOutcome::Queued => true,
            SendOutcome::Overflow => {
                self.log_peer_overflow(slot.id, slot.peer_pid, slot.outbound.len(), now_ms);
                false
            }
            SendOutcome::Fatal => false,
        }
    }

    pub(super) fn start_camera_write(
        &mut self,
        mode: CameraMode,
        request: Option<(u64, u32)>,
    ) -> Result<(), HalAck> {
        let fail = |detail: &str| HalAck {
            status: AckStatus::Unsupported,
            detail: detail.into(),
            persisted: false,
        };
        if self.pending_camera.is_some() || self.defer_hw_prefs {
            return Err(fail("camera preference storage busy"));
        }
        let path = self
            .engine
            .hw_prefs_path()
            .ok_or_else(|| fail("hardware preferences disabled"))?;
        let mut prefs = self.engine.export_hw_prefs();
        prefs.camera_mode = mode;
        let generation = self
            .prefs_writer
            .submit_tracked(path.to_path_buf(), prefs)
            .ok_or_else(|| fail("camera preference writer unavailable"))?;
        self.pending_camera = Some(CameraWrite {
            mode,
            generation,
            request,
        });
        Ok(())
    }

    pub(super) fn finish_camera_write(&mut self, now_ms: u64, agg: &mut EngineStepOutput) {
        let Some(pending) = &self.pending_camera else {
            return;
        };
        let Some(saved) = self.prefs_writer.completion(pending.generation) else {
            return;
        };
        let CameraWrite { mode, request, .. } =
            self.pending_camera.take().expect("pending camera write");
        let (status, detail) = if saved {
            agg.hal_events.push(self.engine.commit_camera_mode(mode));
            (AckStatus::Ok, "camera preference saved for next boot")
        } else {
            // Restore the last confirmed selection if a later concurrent volume
            // snapshot included an uncommitted mode, or directory sync failed.
            agg.persistence.hw_prefs = true;
            (AckStatus::Unsupported, "camera preference write failed")
        };
        if let Some((cid, id)) = request {
            if let Some(idx) = self.clients.iter().position(|c| c.id == cid) {
                let ack = HalAck {
                    status,
                    detail: detail.into(),
                    persisted: saved,
                };
                if !self.send_frame_to_slot(idx, &HalFrame::Ack { id, ack }, now_ms) {
                    self.evict_clients(vec![idx], now_ms, Some(agg));
                }
            }
        }
    }

    fn handle_client_command(
        &mut self,
        idx: usize,
        incoming: IncomingCommand,
        now_ms: u64,
        agg: &mut EngineStepOutput,
        on_yield_drm: &mut impl FnMut(),
        sim_hook: &mut impl SimCommandHook,
    ) -> bool {
        let IncomingCommand { id, want_ack, cmd } = incoming;
        let is_lifecycle = is_guest_lifecycle_command(&cmd);
        let is_sync_cmd = matches!(cmd, HalCommand::SyncGuestStorage);
        let guest_ready_caps = match cmd {
            HalCommand::GuestReady { caps } => Some(caps),
            _ => None,
        };
        let sim_meta = if self.engine.is_virtual_cmu() {
            if let HalCommand::SimInject(ref inj) = cmd {
                if let Err(err_ack) = sim_hook.pre_sim_inject(&self.engine, inj) {
                    return !want_ack
                        || self.send_frame_to_slot(
                            idx,
                            &HalFrame::Ack { id, ack: err_ack },
                            now_ms,
                        );
                }
                Some((PreInjectSnapshot::capture(&self.engine), inj.clone()))
            } else {
                None
            }
        } else {
            None
        };
        let cid = self.clients[idx].id;
        let peer_pid = self.clients[idx].peer_pid;
        let (mut ack, mut step) = self
            .engine
            .handle_command_from_peer(cmd, peer_pid, cid, now_ms);
        if let Some((pre, inj)) = sim_meta {
            if ack.status == AckStatus::Ok {
                sim_hook.post_sim_inject(&mut self.engine, &inj, &pre, now_ms, &mut step);
            }
        }
        if is_lifecycle && ack.status == AckStatus::Ok {
            self.clients[idx].sent_guest_lifecycle = true;
        } else if !self.clients[idx].sent_guest_lifecycle {
            self.clients[idx].sent_utility_cmd = true;
        }
        if let Some(caps) = guest_ready_caps {
            if ack.status == AckStatus::Ok {
                self.clients[idx].guest_caps = caps;
            }
        }
        if step.drm_failover_changed == Some(false) {
            on_yield_drm();
        }
        // Stamp `/run/mzd/guest-ready` STRICTLY BEFORE `/run/mzd/healthy` & `Ack::Ok`
        // so `/init`'s `wait_for_guest_first_frame` never observes `healthy` first!
        if self.engine.is_guest_ready() {
            self.ensure_guest_ready_marker_before_healthy();
        }
        if let Some(healthy) = step.healthy_file_state.take() {
            if let Err(e) = sync_healthy_sentinel(&self.run_dir, healthy) {
                eprintln!(
                    "mzdd: failed to update healthy sentinel in {}: {e}",
                    self.run_dir.display()
                );
            }
        }
        // Execute `sync_guest_directory` (+ pending `hw-prefs` barrier) strictly
        // BEFORE sending the client ACK so `CmdSyncGuestStorage` never falsely
        // confirms `AckStatus::Ok, persisted: true` before flush or on I/O error!
        if step.persistence.guest_storage_sync {
            self.flush_guest_storage_before_ack(&mut step, is_sync_cmd, &mut ack);
        }
        if let Some(mode) = step.persistence.camera_mode.take() {
            match self.start_camera_write(mode, want_ack.then_some((cid, id))) {
                Ok(()) => {
                    merge_step(agg, step);
                    return true;
                }
                Err(failure) => ack = failure,
            }
        }
        sim_hook.before_shm_publish(&self.engine, now_ms);
        self.publish_shm_at(now_ms);
        sim_hook.after_shm_publish(&self.engine, now_ms);
        let mut send_ok = true;
        for ev in step.unicast_events.drain(..) {
            if !self.send_frame_to_slot(idx, &HalFrame::Event(ev), now_ms) {
                send_ok = false;
                break;
            }
        }
        if send_ok && want_ack && !self.send_frame_to_slot(idx, &HalFrame::Ack { id, ack }, now_ms)
        {
            send_ok = false;
        }
        merge_step(agg, step);
        send_ok
    }

    fn flush_guest_storage_before_ack(
        &mut self,
        step: &mut EngineStepOutput,
        is_sync_cmd: bool,
        ack: &mut HalAck,
    ) {
        step.persistence.guest_storage_sync = false;
        let had_pending = step.persistence.hw_prefs || self.pending_deferred_hw_prefs;
        step.persistence.hw_prefs = false;
        self.pending_deferred_hw_prefs = false;
        if had_pending {
            self.submit_hw_prefs_now();
        }
        self.prefs_writer.flush_blocking();
        if let Err(e) = sync_guest_directory(&self.guest_dir) {
            let detail = format!("guest storage sync failed: {e}");
            eprintln!("mzdd: {detail} ({})", self.guest_dir.display());
            if is_sync_cmd {
                *ack = HalAck {
                    status: AckStatus::Unsupported,
                    detail,
                    persisted: false,
                };
            }
        }
    }

    /// Poll all client sockets, invoking `on_yield_drm` synchronously when a command yields
    /// DRM failover (`drm_failover_changed == Some(false)`) STRICTLY BEFORE clearing
    /// `STATE_FLAG_DRM_FAILOVER` in `state.shm` or sending `Ack::Ok`.
    pub(super) fn drain_and_reap_clients(
        &mut self,
        start_idx: usize,
        now_ms: u64,
        agg: &mut EngineStepOutput,
        on_yield_drm: &mut impl FnMut(),
        sim_hook: &mut impl SimCommandHook,
    ) {
        let mut dead_indices = Vec::new();
        for idx in start_idx..self.clients.len() {
            for _ in 0..32 {
                match self.clients[idx].conn.try_recv() {
                    Ok(Some(HalFrame::Command { id, want_ack, cmd })) => {
                        if !self.handle_client_command(
                            idx,
                            IncomingCommand { id, want_ack, cmd },
                            now_ms,
                            agg,
                            on_yield_drm,
                            sim_hook,
                        ) {
                            dead_indices.push(idx);
                            break;
                        }
                    }
                    Ok(Some(_other)) => {
                        let bad = HalAck {
                            status: AckStatus::BadRequest,
                            detail: "expected command frame".to_string(),
                            persisted: false,
                        };
                        if !self.send_frame_to_slot(idx, &HalFrame::Ack { id: 0, ack: bad }, now_ms)
                        {
                            dead_indices.push(idx);
                            break;
                        }
                    }
                    Ok(None) => break,
                    Err(ProtocolError::UnknownOpcode(_)) => {
                        let ack = HalAck {
                            status: AckStatus::UnknownOpcode,
                            detail: "unknown opcode".to_string(),
                            persisted: false,
                        };
                        if !self.send_frame_to_slot(idx, &HalFrame::Ack { id: 0, ack }, now_ms) {
                            dead_indices.push(idx);
                            break;
                        }
                    }
                    Err(_) => {
                        dead_indices.push(idx);
                        break;
                    }
                }
            }
        }
        self.evict_clients(dead_indices, now_ms, Some(agg));
    }
}
