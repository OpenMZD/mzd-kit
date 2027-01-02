// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared zero-polling-sleep binary IPC server reactor for `mzdd` and `mzd-vm`.
//!
//! Safety & performance invariants:
//! - Preserves exact `mzd-protocol` socket/SHM permissions (`state.shm` `0640` via `O_NOFOLLOW` +
//!   `fchmod`, `input.sock`/`hal.sock` `0660`) with zero symlink-following `chmod`.
//! - Persistent `epoll` + `eventfd` on Linux (1-syscall `epoll_wait`, zero allocs) and stack
//!   `poll(2)` on macOS, arming `EPOLLOUT`/`POLLOUT` strictly while any peer has queued writes.
//! - Bounded FIFO outbound queue (`MAX_PENDING_FRAMES = 256`) absorbs transient `WouldBlock`
//!   bursts on `accept()` and `broadcast` without dropping connected Guests, while evicting
//!   genuinely wedged or disconnected peers cleanly.
//! - Linearizable `state.shm` publish BEFORE sending `hal.sock` `Ack`.
//! - Single-dispatch guarantee: `poll_sockets()` drains and clears dispatched `hal_events`,
//!   `input_events`, and `sync_guest_storage` so callers NEVER double-broadcast or double-fsync.
//! - Dead clients evicted during `broadcast_event()` cleanly unregister from `epoll` and notify
//!   `engine.on_guest_count_changed(...)` so FMVSS 111 DRM failover NEVER misses a crashed Guest!

mod clients;
mod outbound;
mod persistence;
#[cfg(feature = "sim")]
mod sim_hook;
mod staged_ack;
mod wakeup;

#[cfg(test)]
mod tests;

pub use clients::{ClientSlot, MAX_HAL_CLIENTS, MAX_SIM_HAL_CLIENTS};
pub use outbound::{HAL_SOCK_BUF_BYTES, MAX_PENDING_FRAMES};
pub use persistence::{sync_guest_directory, GUEST_READY_FILE};
#[cfg(feature = "sim")]
pub use sim_hook::{PreInjectSnapshot, SimCommandHook};
pub use wakeup::{WakeupHandle, WakeupSignal};

use crate::engine::{EngineStepOutput, LifecycleRequest, MzdCoreEngine};
use crate::prefs::AsyncHwPrefsWriter;
use mzd_protocol::{
    HalServer, InputServer, MzdInputEvent, StateShmWriter, HAL_SOCK_FILE, HEALTHY_FILE,
    INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use outbound::configure_hal_sock_buffers;
use persistence::sync_runtime_sentinel;
use std::fs;
use std::io;
#[cfg(target_os = "linux")]
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;
#[cfg(target_os = "linux")]
use wakeup::epoll_add_fd;

/// Atomically create or unlink `$MZD_RUN_DIR/guest-ready` (symlink-safe `O_CREAT | O_EXCL | O_NOFOLLOW`
/// `0644` + `fsync` + `rename` + dir `fsync`).
pub fn sync_guest_ready_marker(run_dir: &Path, ready: bool) -> io::Result<()> {
    sync_runtime_sentinel(run_dir, GUEST_READY_FILE, b"1\n", ready)
}

/// Atomically create or unlink `$MZD_RUN_DIR/healthy` (Fork A: Layer-1-only writer;
/// uses `O_CREAT | O_EXCL | O_NOFOLLOW` `0644` + `fsync` + `rename` + dir `fsync`).
pub fn sync_healthy_sentinel(run_dir: &Path, healthy: bool) -> io::Result<()> {
    sync_runtime_sentinel(run_dir, HEALTHY_FILE, b"ready\n", healthy)
}

/// Complete binary `/run/mzd/{state.shm,input.sock,hal.sock}` server wrapping [`MzdCoreEngine`].
pub struct MzdRuntimeServer {
    pub engine: MzdCoreEngine,
    pub shm: StateShmWriter,
    pub input_server: InputServer,
    pub hal_server: HalServer,
    pub clients: Vec<ClientSlot>,
    pub(super) max_clients: usize,
    pub(super) next_client_id: u64,
    pub wakeup: WakeupSignal,
    wakeup_closed: Arc<AtomicBool>,
    #[cfg(target_os = "linux")]
    pub(super) epfd: RawFd,
    pub(super) run_dir: PathBuf,
    pub(super) guest_dir: PathBuf,
    pub(super) prefs_writer: AsyncHwPrefsWriter,
    defer_hw_prefs: bool,
    pub(super) defer_apply_staged_ack: bool,
    pub(super) pending_apply_staged_ack: Option<(u64, u32, bool)>,
    pub(super) pending_deferred_hw_prefs: bool,
    guest_ready_marker_written: bool,
    pub(super) hal_sock_buf_bytes: libc::c_int,
    started: Instant,
    clock_offset_ms: Arc<AtomicU64>,
}

impl MzdRuntimeServer {
    /// Bind all 3 runtime endpoints (`state.shm` `0640`, `input.sock` `0660`, `hal.sock` `0660`)
    /// immediately (`< 5 ms`, BEFORE any hardware bus settle).
    pub fn bind(run_dir: &Path, guest_dir: PathBuf, engine: MzdCoreEngine) -> io::Result<Self> {
        Self::bind_with_options(
            run_dir,
            guest_dir,
            engine,
            MAX_HAL_CLIENTS,
            Arc::new(AtomicU64::new(0)),
        )
    }

    /// Bind all 3 runtime endpoints with explicit client capacity (`1..=MAX_SIM_HAL_CLIENTS`) and
    /// injectable monotonic clock offset (used by `mzd-vm` and deterministic conformance harnesses).
    pub fn bind_with_options(
        run_dir: &Path,
        guest_dir: PathBuf,
        engine: MzdCoreEngine,
        max_clients: usize,
        clock_offset_ms: Arc<AtomicU64>,
    ) -> io::Result<Self> {
        let max_clients = max_clients.clamp(1, MAX_SIM_HAL_CLIENTS);
        match fs::symlink_metadata(run_dir) {
            Ok(meta) => {
                if !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "runtime directory {} must be a real directory (not a symlink or file)",
                            run_dir.display()
                        ),
                    ));
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                fs::create_dir_all(run_dir)?;
                let meta = fs::symlink_metadata(run_dir)?;
                if !meta.file_type().is_dir() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "runtime directory {} is not a real directory",
                            run_dir.display()
                        ),
                    ));
                }
            }
            Err(e) => return Err(e),
        }
        let _ = fs::create_dir_all(&guest_dir);
        // Clear any stale `/run/mzd/guest-ready` & `/run/mzd/healthy` from a previous boot/crash
        // before a Guest is ready.
        let _ = sync_guest_ready_marker(run_dir, false);
        let _ = sync_healthy_sentinel(run_dir, false);

        let shm_path = run_dir.join(STATE_SHM_FILE);
        let input_path = run_dir.join(INPUT_SOCK_FILE);
        let hal_path = run_dir.join(HAL_SOCK_FILE);

        let initial_snap = engine.snapshot(0);
        let shm = StateShmWriter::create(&shm_path, &initial_snap)?;
        let input_server = InputServer::bind(&input_path)?;
        let hal_server = HalServer::bind(&hal_path)?;
        configure_hal_sock_buffers(hal_server.raw_fd(), HAL_SOCK_BUF_BYTES);

        let wakeup = WakeupSignal::new()?;
        #[cfg(target_os = "linux")]
        let epfd = {
            let fd = unsafe { libc::epoll_create1(libc::EPOLL_CLOEXEC) };
            epoll_add_fd(fd, wakeup.read_fd());
            epoll_add_fd(fd, hal_server.raw_fd());
            fd
        };
        Ok(Self {
            engine,
            shm,
            input_server,
            hal_server,
            clients: Vec::with_capacity(max_clients),
            max_clients,
            next_client_id: 1,
            wakeup,
            wakeup_closed: Arc::new(AtomicBool::new(false)),
            #[cfg(target_os = "linux")]
            epfd,
            run_dir: run_dir.to_path_buf(),
            guest_dir,
            prefs_writer: AsyncHwPrefsWriter::new(),
            defer_hw_prefs: false,
            defer_apply_staged_ack: false,
            pending_apply_staged_ack: None,
            pending_deferred_hw_prefs: false,
            guest_ready_marker_written: false,
            hal_sock_buf_bytes: HAL_SOCK_BUF_BYTES,
            started: Instant::now(),
            clock_offset_ms,
        })
    }

    pub fn monotonic_ms(&self) -> u64 {
        (self.started.elapsed().as_millis() as u64)
            .saturating_add(self.clock_offset_ms.load(Ordering::Relaxed))
    }

    /// Return a handle to the monotonic clock offset (default `0`; used by trace/conformance
    /// harnesses to advance time deterministically without wall-clock sleeps).
    pub fn clock_offset_handle(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.clock_offset_ms)
    }

    pub fn wakeup_handle(&self) -> WakeupHandle {
        self.wakeup.handle(Arc::clone(&self.wakeup_closed))
    }

    pub fn publish_shm(&mut self) {
        let now_ms = self.monotonic_ms();
        self.publish_shm_at(now_ms);
    }

    pub fn publish_shm_at(&mut self, now_ms: u64) {
        let snap = self.engine.snapshot(now_ms);
        self.shm.publish(&snap);
    }

    pub fn sync_input_clients(&mut self) {
        let _ = self.input_server.accept_ready();
        self.engine
            .set_input_client_count(self.input_server.client_count());
    }

    pub fn broadcast_input(&mut self, ev: &MzdInputEvent) {
        let _ = self.input_server.accept_ready();
        self.input_server.broadcast(ev);
        self.engine
            .set_input_client_count(self.input_server.client_count());
    }

    /// Defer async `hw-prefs.cfg` disk writes in RAM while Path A `/mnt/p3-persist` is still
    /// mounted RO during early cold boot (covering BOTH HAL-socket commands dispatched inside
    /// `poll_sockets_with()` and hardware-bus updates!). Turning deferral off immediately enqueues
    /// one coalesced snapshot if any update arrived while deferred.
    pub fn set_defer_hw_prefs(&mut self, defer: bool) {
        self.defer_hw_prefs = defer;
        if !defer && self.pending_deferred_hw_prefs {
            self.pending_deferred_hw_prefs = false;
            self.submit_hw_prefs_now();
        }
    }

    /// True when at least one `hw-prefs.cfg` update was coalesced in RAM while deferral is active.
    pub fn has_deferred_hw_prefs(&self) -> bool {
        self.pending_deferred_hw_prefs
    }

    pub(super) fn submit_hw_prefs_now(&mut self) {
        if let Some(path) = self.engine.hw_prefs_path().map(Path::to_path_buf) {
            self.prefs_writer
                .submit(path, self.engine.export_hw_prefs());
        }
    }

    /// Submit any pending `hw-prefs.cfg` update to the non-blocking coalescing background writer
    /// (`mzd-prefs`), clearing `out.persistence.hw_prefs` with zero reactor stall. When
    /// `defer_hw_prefs` is enabled (Path A RO early boot), latches `pending_deferred_hw_prefs` in
    /// RAM instead of issuing an `EROFS` write.
    pub fn submit_hw_prefs_async(&mut self, out: &mut EngineStepOutput) {
        if out.persistence.hw_prefs {
            out.persistence.hw_prefs = false;
            if self.defer_hw_prefs {
                self.pending_deferred_hw_prefs = true;
            } else {
                self.submit_hw_prefs_now();
            }
        }
    }

    /// Block until any previously enqueued background `hw-prefs.cfg` write has completed on disk.
    pub fn flush_hw_prefs_blocking(&self) {
        self.prefs_writer.flush_blocking();
    }

    /// Synchronous durability barrier for ACC-OFF / powerdown / reboot / explicit storage sync:
    /// submits any pending (or deferred) `hw-prefs.cfg`, waits for the background `mzd-prefs`
    /// writer to finish, and runs `sync_guest_directory` (`fsync` + Linux `syncfs(2)`), logging any
    /// I/O error loudly.
    pub fn flush_persistence(&mut self, out: &mut EngineStepOutput) {
        let had_pending = out.persistence.hw_prefs || self.pending_deferred_hw_prefs;
        out.persistence.hw_prefs = false;
        self.pending_deferred_hw_prefs = false;
        if had_pending {
            self.submit_hw_prefs_now();
        }
        self.prefs_writer.flush_blocking();
        if out.persistence.guest_storage_sync {
            out.persistence.guest_storage_sync = false;
            if let Err(e) = sync_guest_directory(&self.guest_dir) {
                eprintln!(
                    "mzdd: failed to sync guest directory {}: {e}",
                    self.guest_dir.display()
                );
            }
        }
    }

    /// Dispatch and consume IPC-facing outputs (`input_events`, `hal_events`, `healthy_file_state`,
    /// `persistence`) exactly ONCE and publish updated `state.shm`.
    /// Normal `hw_prefs` updates are offloaded asynchronously (zero reactor stall);
    /// `guest_storage_sync` runs the synchronous durability barrier.
    pub fn dispatch_outputs(&mut self, out: &mut EngineStepOutput) {
        let now_ms = self.monotonic_ms();
        self.dispatch_outputs_at(out, now_ms);
    }

    pub(super) fn ensure_guest_ready_marker_before_healthy(&mut self) {
        if !self.guest_ready_marker_written && self.engine.is_guest_ready() {
            self.guest_ready_marker_written = true;
            if let Err(e) = sync_guest_ready_marker(&self.run_dir, true) {
                eprintln!(
                    "mzdd: failed to stamp {}/{GUEST_READY_FILE}: {e}",
                    self.run_dir.display()
                );
            }
        }
    }

    pub fn dispatch_outputs_at(&mut self, out: &mut EngineStepOutput, now_ms: u64) {
        if let Some(healthy) = out.healthy_file_state.take() {
            if healthy {
                self.ensure_guest_ready_marker_before_healthy();
            }
            if let Err(e) = sync_healthy_sentinel(&self.run_dir, healthy) {
                eprintln!(
                    "mzdd: failed to update healthy sentinel in {}: {e}",
                    self.run_dir.display()
                );
            }
        }
        if out.persistence.guest_storage_sync {
            self.flush_persistence(out);
        } else {
            self.submit_hw_prefs_async(out);
        }
        // Publish updated `state.shm` strictly BEFORE broadcasting events so any peer woken by
        // `EvtDisplay` / `EvtReverse` / `EvtPower` immediately observes the linearizable snapshot.
        // (`broadcast_frame` -> `evict_clients` re-publishes if a peer disconnects during send.)
        self.publish_shm_at(now_ms);
        for ev in out.input_events.drain(..) {
            self.broadcast_input(&ev);
        }
        if out.broadcast_hello {
            out.broadcast_hello = false;
            self.broadcast_hello();
        }
        for ev in out.hal_events.drain(..) {
            self.broadcast_event(&ev);
        }
    }

    /// Wait via persistent `epoll` + `eventfd` on Linux (1 syscall, zero allocs) or stack `poll(2)`,
    /// automatically monitoring `EPOLLOUT` / `POLLOUT` only on peers with queued outbound frames.
    pub fn wait_readable(&self, timeout_ms: i32) {
        #[cfg(target_os = "linux")]
        if self.epfd >= 0 {
            let mut events = [libc::epoll_event { events: 0, u64: 0 }; 8];
            unsafe {
                let _ = libc::epoll_wait(
                    self.epfd,
                    events.as_mut_ptr(),
                    events.len() as libc::c_int,
                    timeout_ms,
                );
            }
            self.wakeup.drain();
            return;
        }

        let mut fds = [libc::pollfd {
            fd: -1,
            events: 0,
            revents: 0,
        }; 2 + MAX_SIM_HAL_CLIENTS];
        fds[0] = libc::pollfd {
            fd: self.wakeup.read_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        fds[1] = libc::pollfd {
            fd: self.hal_server.raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let mut n = 2usize;
        for c in self.clients.iter().take(self.max_clients) {
            let events = if c.has_pending_writes() {
                libc::POLLIN | libc::POLLOUT
            } else {
                libc::POLLIN
            };
            fds[n] = libc::pollfd {
                fd: c.conn.raw_fd(),
                events,
                revents: 0,
            };
            n += 1;
        }
        unsafe {
            let _ = libc::poll(fds.as_mut_ptr(), n as libc::nfds_t, timeout_ms);
        }
        self.wakeup.drain();
    }

    /// Accept pending connections, flush queued outbound frames, drain incoming commands, dispatch
    /// their IPC outputs ONCE, and return remaining hardware-worker side effects.
    pub fn poll_sockets(&mut self) -> EngineStepOutput {
        self.poll_sockets_with(|| {})
    }

    /// Deterministic virtual-clock variant of [`Self::poll_sockets`] for hardware-level &
    /// trace-replay test harnesses asserting exact `/run/mzd/*` timing without sleeping.
    pub fn poll_sockets_at(&mut self, now_ms: u64) -> EngineStepOutput {
        #[cfg(feature = "sim")]
        {
            let mut noop = sim_hook::NoopSimHook;
            self.poll_sockets_with_sim_hook_at(now_ms, || {}, &mut noop)
        }
        #[cfg(not(feature = "sim"))]
        {
            self.poll_sockets_inner(now_ms, || {})
        }
    }

    pub fn poll_sockets_with(&mut self, on_yield_drm: impl FnMut()) -> EngineStepOutput {
        let now_ms = self.monotonic_ms();
        #[cfg(feature = "sim")]
        {
            let mut noop = sim_hook::NoopSimHook;
            self.poll_sockets_with_sim_hook_at(now_ms, on_yield_drm, &mut noop)
        }
        #[cfg(not(feature = "sim"))]
        {
            self.poll_sockets_inner(now_ms, on_yield_drm)
        }
    }

    /// Poll sockets with a [`SimCommandHook`] controlling virtual-CMU `SimInject` validation,
    /// post-inject updates, and pre/post-`state.shm` camera synchronization.
    #[cfg(feature = "sim")]
    pub fn poll_sockets_with_sim_hook(
        &mut self,
        on_yield_drm: impl FnMut(),
        sim_hook: &mut impl SimCommandHook,
    ) -> EngineStepOutput {
        let now_ms = self.monotonic_ms();
        self.poll_sockets_with_sim_hook_at(now_ms, on_yield_drm, sim_hook)
    }

    #[cfg(not(feature = "sim"))]
    fn poll_sockets_inner(
        &mut self,
        now_ms: u64,
        mut on_yield_drm: impl FnMut(),
    ) -> EngineStepOutput {
        let mut agg = EngineStepOutput::default();
        let clients_before = self.clients.len();
        let next_cid_before = self.next_client_id;
        let input_before = self.input_server.client_count();

        self.flush_pending_writes_at(now_ms, Some(&mut agg));
        self.drain_and_reap_clients(0, now_ms, &mut agg, &mut on_yield_drm);
        let first_new_idx = self.accept_new_clients(now_ms, &mut agg);
        if self.clients.len() > first_new_idx {
            self.drain_and_reap_clients(first_new_idx, now_ms, &mut agg, &mut on_yield_drm);
        }

        if agg.has_ipc_outputs()
            || self.clients.len() != clients_before
            || self.next_client_id != next_cid_before
            || self.input_server.client_count() != input_before
        {
            self.dispatch_outputs_at(&mut agg, now_ms);
        }
        agg
    }

    #[cfg(feature = "sim")]
    fn poll_sockets_with_sim_hook_at(
        &mut self,
        now_ms: u64,
        mut on_yield_drm: impl FnMut(),
        sim_hook: &mut impl SimCommandHook,
    ) -> EngineStepOutput {
        let mut agg = EngineStepOutput::default();
        let clients_before = self.clients.len();
        let next_cid_before = self.next_client_id;
        let input_before = self.input_server.client_count();

        // 0. Drain any backpressured outbound frames on POLLOUT / EPOLLOUT wakeup first, reaping
        //    broken peers before accepting newcomers at `max_clients`.
        self.flush_pending_writes_at(now_ms, Some(&mut agg));

        // 1. Poll & reap disconnected existing clients FIRST so freed slots at `max_clients`
        //    are immediately available to newcomers connecting in the same wakeup tick!
        self.drain_and_reap_clients(0, now_ms, &mut agg, &mut on_yield_drm, sim_hook);

        // 2. Accept newly arriving input & HAL connections (queuing initial burst on WouldBlock).
        let first_new_idx = self.accept_new_clients(now_ms, &mut agg);

        // 3. Immediately service any commands already queued on newly accepted clients.
        if self.clients.len() > first_new_idx {
            self.drain_and_reap_clients(
                first_new_idx,
                now_ms,
                &mut agg,
                &mut on_yield_drm,
                sim_hook,
            );
        }

        // Dispatch & consume hal_events / input_events / healthy / prefs / sync_guest_storage ONCE
        // whenever socket activity produced outputs or changed connected peer counts (avoiding
        // idle `state.shm` sequence churn on empty timeout wakeups).
        if agg.has_ipc_outputs()
            || self.clients.len() != clients_before
            || self.next_client_id != next_cid_before
            || self.input_server.client_count() != input_before
        {
            self.dispatch_outputs_at(&mut agg, now_ms);
        }
        agg
    }
}

impl Drop for MzdRuntimeServer {
    fn drop(&mut self) {
        self.wakeup_closed.store(true, Ordering::Release);
        let _ = sync_healthy_sentinel(&self.run_dir, false);
        #[cfg(target_os = "linux")]
        if self.epfd >= 0 {
            unsafe { libc::close(self.epfd) };
        }
    }
}

pub fn merge_step(dst: &mut EngineStepOutput, mut src: EngineStepOutput) {
    dst.broadcast_hello |= src.broadcast_hello;
    dst.hal_events.append(&mut src.hal_events);
    dst.unicast_events.append(&mut src.unicast_events);
    dst.input_events.append(&mut src.input_events);
    dst.bus_tx.append(&mut src.bus_tx);
    dst.bt_commands.append(&mut src.bt_commands);
    if src.audio_hw.is_some() {
        dst.audio_hw = src.audio_hw;
    }
    if src.desired_pwm.is_some() {
        dst.desired_pwm = src.desired_pwm;
    }
    dst.lvds_wake_requested |= src.lvds_wake_requested;
    dst.persistence.guest_storage_sync |= src.persistence.guest_storage_sync;
    dst.persistence.hw_prefs |= src.persistence.hw_prefs;
    if src.healthy_file_state.is_some() {
        dst.healthy_file_state = src.healthy_file_state;
    }
    if src.radio_coex_wifi_priority.is_some() {
        dst.radio_coex_wifi_priority = src.radio_coex_wifi_priority;
    }
    dst.wifi_sta_evicts.append(&mut src.wifi_sta_evicts);
    if src.evict_guest_pid.is_some() {
        dst.evict_guest_pid = src.evict_guest_pid;
    }
    LifecycleRequest::merge_into(&mut dst.lifecycle_request, src.lifecycle_request);
    dst.boot_prompt_keys.append(&mut src.boot_prompt_keys);
    if src.drm_failover_changed.is_some() {
        dst.drm_failover_changed = src.drm_failover_changed;
    }
    if src.drm_failover_mode.is_some() {
        dst.drm_failover_mode = src.drm_failover_mode;
    }
    dst.first_commander_rx = dst.first_commander_rx.or(src.first_commander_rx);
    dst.power_logs.append(&mut src.power_logs);
}
