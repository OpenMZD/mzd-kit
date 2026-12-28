// SPDX-License-Identifier: GPL-3.0-or-later
//! Event-driven background SHM watcher waking `iced` only on real counter/lifecycle/timer edges.
#![forbid(unsafe_code)]

use super::Message;
use crate::{GuestController, GuestProcessState};
use iced::Subscription;
use iced::futures::Stream;
use mzd_protocol::{
    DISPLAY_SHM_FILE, DisplayShmHost, STATE_SHM_FILE, StateShmReader, endpoint_path,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const SHM_POLL_INTERVAL: Duration = Duration::from_millis(4);

pub(super) fn check_healthy_file(run_dir: &Path) -> bool {
    fs::symlink_metadata(run_dir.join("healthy"))
        .map(|m| !m.file_type().is_symlink() && m.is_file())
        .unwrap_or(false)
}

struct ShmWatchConfig {
    run_dir: PathBuf,
    boot_at: Instant,
    next_wake_ms: Arc<AtomicU64>,
    guest_controller: Option<Arc<Mutex<GuestController>>>,
}

impl std::hash::Hash for ShmWatchConfig {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.run_dir.hash(state);
    }
}

pub(super) fn shm_watch_subscription(
    run_dir: PathBuf,
    boot_at: Instant,
    next_wake_ms: Arc<AtomicU64>,
    guest_controller: Option<Arc<Mutex<GuestController>>>,
) -> Subscription<Message> {
    Subscription::run_with(
        ShmWatchConfig {
            run_dir,
            boot_at,
            next_wake_ms,
            guest_controller,
        },
        shm_watch_stream,
    )
}

/// Event-driven SHM watcher: checks lock-free `state.shm` / `display.shm` sequence counters
/// every 4 ms and ONLY wakes `iced` when SHM state, guest framebuffer, guest process lifecycle,
/// `healthy` status, or a scheduled toast/HUD/FPS-decay deadline fires.
fn shm_watch_stream(cfg: &ShmWatchConfig) -> impl Stream<Item = Message> + use<> {
    let run_dir = cfg.run_dir.clone();
    let boot_at = cfg.boot_at;
    let next_wake_ms = Arc::clone(&cfg.next_wake_ms);
    let guest_controller = cfg.guest_controller.clone();
    iced::stream::channel(
        2,
        move |mut tx: iced::futures::channel::mpsc::Sender<Message>| async move {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_bg = Arc::clone(&stop);
            let (done_tx, done_rx) = iced::futures::channel::oneshot::channel::<()>();
            let join = std::thread::Builder::new()
                .name("mzd-vm-gui-shm-watch".to_string())
                .spawn(move || {
                    let state_path = endpoint_path(&run_dir, STATE_SHM_FILE);
                    let disp_path = endpoint_path(&run_dir, DISPLAY_SHM_FILE);
                    let mut state_reader = StateShmReader::open(&state_path).ok();
                    let mut display_reader = DisplayShmHost::open_readonly(&disp_path).ok();
                    let mut last_state_seq: Option<u32> = None;
                    let mut last_disp_seq: Option<u32> = None;
                    let mut last_healthy = check_healthy_file(&run_dir);
                    let mut last_guest_state = guest_controller
                        .as_ref()
                        .and_then(|c| c.try_lock().ok().map(|mut g| g.poll_state()))
                        .unwrap_or(GuestProcessState::Standalone);
                    let mut poll_count: u8 = 0;

                    while !stop_bg.load(Ordering::Acquire) {
                        std::thread::sleep(SHM_POLL_INTERVAL);
                        if tx.is_closed() {
                            break;
                        }
                        if state_reader.is_none() {
                            state_reader = StateShmReader::open(&state_path).ok();
                        }
                        if display_reader.is_none() {
                            display_reader = DisplayShmHost::open_readonly(&disp_path).ok();
                        }
                        let s_seq = state_reader
                            .as_ref()
                            .and_then(StateShmReader::try_read)
                            .map(|s| s.seq);
                        let d_seq = display_reader.as_ref().map(DisplayShmHost::current_seq);

                        poll_count = poll_count.wrapping_add(1);
                        let healthy = if !last_healthy || poll_count.is_multiple_of(60) {
                            check_healthy_file(&run_dir)
                        } else {
                            last_healthy
                        };
                        let guest_state = if poll_count.is_multiple_of(25) {
                            guest_controller
                                .as_ref()
                                .and_then(|c| c.try_lock().ok().map(|mut g| g.poll_state()))
                                .unwrap_or(last_guest_state)
                        } else {
                            last_guest_state
                        };

                        let changed = s_seq != last_state_seq
                            || d_seq != last_disp_seq
                            || healthy != last_healthy
                            || guest_state != last_guest_state;
                        let wake_at = next_wake_ms.load(Ordering::Acquire);
                        let timer_due = wake_at != 0 && {
                            let now_ms = Instant::now()
                                .saturating_duration_since(boot_at)
                                .as_millis() as u64;
                            now_ms >= wake_at
                        };

                        if changed || timer_due {
                            if timer_due {
                                next_wake_ms.store(0, Ordering::Release);
                            }
                            last_state_seq = s_seq;
                            last_disp_seq = d_seq;
                            last_healthy = healthy;
                            last_guest_state = guest_state;
                            let _ = tx.try_send(Message::Tick);
                        }
                    }
                    let _ = done_tx.send(());
                });
            let _ = done_rx.await;
            stop.store(true, Ordering::Release);
            if let Ok(handle) = join {
                let _ = handle.join();
            }
        },
    )
}
