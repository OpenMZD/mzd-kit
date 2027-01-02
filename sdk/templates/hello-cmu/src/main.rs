// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-cmu` — Minimal copy-pasteable 2D Layer-2 Guest starter for `mzd-kit`.
//!
//! Demonstrates the core `/run/mzd/*` binary C-ABI contracts and `mzd-display::Display`:
//! 1. Unified 2D `800×480` framebuffer via `mzd_display::Display::open()` (renders identically
//!    in `mzd-vm` via `$MZD_SIM_DISPLAY_SHM` and on physical Mazda Connect Gen-1 7" LVDS glass
//!    via `$MZD_DRM_DEVICE`).
//! 2. Zero-alloc cooperative FMVSS 111 Reverse / BootPrompt DRM handover via
//!    `mzd_display::CooperativeDrmYield`.
//! 3. `< 50 ns` zero-syscall Reverse & telemetry polling via `/run/mzd/state.shm`.
//! 4. `< 5 us` 16-byte binary Commander rotary, button, & touch via `/run/mzd/input.sock`.
//! 5. Binary C-ABI + TLV control commands & ACK verification via `/run/mzd/hal.sock`, including
//!    `CmdGuestReady` (`caps = 0`) after Frame 0 and `< 250 ms` `CmdPowerdownReady` on ACC-OFF.
//!
//! The single-page ISO 15008 dashboard UI and embedded Inter renderer live in [`ui`] so this
//! entrypoint stays a concise reference for the Layer-2 runtime loop.

#[cfg(test)]
mod tests;
mod ui;

use mzd_display::CooperativeDrmYield;
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, AudioStream, HalClient, HalCommand, HalEvent, HalFrame,
    InputClient, MzdStateShm, ProtocolError, StateShmReader, HAL_SOCK_FILE, INPUT_SOCK_FILE,
    STATE_SHM_FILE,
};
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use ui::{
    handle_input, render_if_changed, DashboardState, GuestDisplay, OptionalDisplay,
    RenderFingerprint,
};

static STOP: AtomicBool = AtomicBool::new(false);

extern "C" fn on_signal(_sig: libc::c_int) {
    STOP.store(true, Ordering::SeqCst);
}

fn install_signals() {
    STOP.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = on_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0;
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// Send a HAL command (`want_ack = true`) and wait for the matching `Ack` within `timeout`,
/// buffering any interleaved connect-burst events so none are dropped during startup.
fn send_cmd_checked(
    hal: &mut HalClient,
    next_id: &mut u32,
    cmd: HalCommand,
    timeout: Duration,
    pending_events: &mut Vec<HalEvent>,
) -> Result<AckStatus, String> {
    let id = *next_id;
    *next_id = next_id.wrapping_add(1).max(1);
    hal.send_cmd(id, true, cmd)
        .map_err(|e| format!("send_cmd failed: {e}"))?;

    let deadline = Instant::now() + timeout;
    loop {
        while let Some(frame) = hal
            .try_recv()
            .map_err(|e| format!("hal recv failed: {e}"))?
        {
            match frame {
                HalFrame::Ack { id: ack_id, ack } if ack_id == id => return Ok(ack.status),
                HalFrame::Hello(h) => {
                    println!(
                        "[hello-cmu] hal hello: board={} {}x{} max_vol={}",
                        h.board_id, h.display[0], h.display[1], h.max_volume
                    );
                }
                HalFrame::Event(ev) => pending_events.push(ev),
                _ => {}
            }
        }
        let now = Instant::now();
        if now >= deadline {
            return Err(format!("timed out waiting for HAL ack id={id}"));
        }
        let mut pfd = libc::pollfd {
            fd: hal.as_raw_fd(),
            events: libc::POLLIN,
            revents: 0,
        };
        let rem_ms = (deadline - now).as_millis().min(100) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
            return Err(format!("poll failed: {}", io::Error::last_os_error()));
        }
    }
}

enum LoopFlow {
    Continue,
    Exit,
}

struct GuestSession {
    shm: StateShmReader,
    input: InputClient,
    hal: HalClient,
    display: OptionalDisplay,
    drm_yield: CooperativeDrmYield,
    ui: DashboardState,
    next_id: u32,
    brightness: u8,
    last_reverse: bool,
    last_snap: MzdStateShm,
    last_rendered: Option<RenderFingerprint>,
    pending_events: Vec<HalEvent>,
}

impl GuestSession {
    fn start(
        run_dir: &Path,
        explicit_display: Option<GuestDisplay>,
        auto_open_display: bool,
    ) -> Result<Self, String> {
        let shm = StateShmReader::open(&endpoint_path(run_dir, STATE_SHM_FILE))
            .map_err(|e| format!("open state.shm failed: {e}"))?;
        let snap = shm
            .try_read()
            .ok_or_else(|| "state.shm header invalid or uninitialized".to_string())?;
        let last_reverse = snap.is_reverse();
        let brightness = if snap.backlight_pct > 0 {
            snap.backlight_pct
        } else {
            70
        };
        println!(
            "[hello-cmu] state.shm seq={} reverse={} backlight={}% vol={}/{}",
            snap.seq, last_reverse, snap.backlight_pct, snap.volume, snap.max_volume
        );

        let input = InputClient::connect(&endpoint_path(run_dir, INPUT_SOCK_FILE))
            .map_err(|e| format!("connect input.sock failed: {e}"))?;
        let mut hal = HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE))
            .map_err(|e| format!("connect hal.sock failed: {e}"))?;
        hal.set_nonblocking(true)
            .map_err(|e| format!("hal nonblocking failed: {e}"))?;

        let mut display = OptionalDisplay {
            inner: explicit_display.or_else(|| {
                if auto_open_display && !snap.is_drm_failover() {
                    GuestDisplay::open()
                } else {
                    None
                }
            }),
            auto_open: auto_open_display,
        };
        let drm_yield = CooperativeDrmYield::for_startup(&snap, &display);

        let mut ui = DashboardState::default();
        let mut next_id: u32 = 1;
        let mut pending_events = Vec::new();
        let ack_timeout = Duration::from_secs(2);

        let _ = send_cmd_checked(
            &mut hal,
            &mut next_id,
            HalCommand::SetBrightness {
                percent: brightness,
            },
            ack_timeout,
            &mut pending_events,
        )?;
        let _ = send_cmd_checked(
            &mut hal,
            &mut next_id,
            HalCommand::SetVolume {
                level: snap.volume.min(snap.max_volume.max(1)),
                stream: Some(AudioStream::Media),
            },
            ack_timeout,
            &mut pending_events,
        )?;

        let mut last_rendered: Option<RenderFingerprint> = None;
        let cur = shm.try_read().unwrap_or(snap);
        if !drm_yield.is_yielded() {
            render_if_changed(&mut display, &cur, &mut ui, &mut last_rendered);
        }

        let ready_status = send_cmd_checked(
            &mut hal,
            &mut next_id,
            HalCommand::GuestReady { caps: 0 },
            ack_timeout,
            &mut pending_events,
        )?;
        if ready_status != AckStatus::Ok {
            return Err(format!("CmdGuestReady rejected: {ready_status:?}"));
        }
        println!("[hello-cmu] ready (CmdGuestReady acked; mzdd manages healthy)");

        Ok(Self {
            shm,
            input,
            hal,
            display,
            drm_yield,
            ui,
            next_id,
            brightness,
            last_reverse,
            last_snap: snap,
            last_rendered,
            pending_events,
        })
    }

    fn alloc_cmd_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn render_if_active(&mut self) {
        let cur = self.shm.try_read().unwrap_or(self.last_snap);
        if !self.drm_yield.is_yielded() {
            render_if_changed(
                &mut self.display,
                &cur,
                &mut self.ui,
                &mut self.last_rendered,
            );
        }
    }

    fn drain_input(&mut self) -> Result<LoopFlow, String> {
        loop {
            match self.input.try_recv() {
                Ok(Some(ev)) => {
                    handle_input(
                        &ev,
                        &self.last_snap,
                        &mut self.brightness,
                        &self.hal,
                        &mut self.next_id,
                        &mut self.ui,
                    );
                }
                Ok(None) => return Ok(LoopFlow::Continue),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(LoopFlow::Exit),
                Err(e) => return Err(format!("input.sock read failed: {e}")),
            }
        }
    }

    fn handle_hal_event(&mut self, ev: HalEvent) -> LoopFlow {
        match ev {
            HalEvent::ShutdownRequested {
                reason,
                deadline_ms,
            } => {
                println!(
                    "[hello-cmu] shutdown requested ({reason:?}, budget={deadline_ms} ms) — flushing"
                );
                self.render_if_active();
                let id = self.alloc_cmd_id();
                if let Err(e) = self.hal.send_cmd(id, true, HalCommand::PowerdownReady) {
                    eprintln!("[hello-cmu] warn: PowerdownReady failed: {e}");
                }
                return LoopFlow::Exit;
            }
            HalEvent::YieldDrmMaster {
                reason,
                deadline_ms,
            } => {
                println!(
                    "[hello-cmu] DRM yield requested ({reason:?}, budget={deadline_ms} ms) — dropping master"
                );
                self.last_rendered = None;
                let id = self.alloc_cmd_id();
                if let Err(e) = self
                    .drm_yield
                    .on_yield_requested(&mut self.display, &self.hal, id)
                {
                    eprintln!("[hello-cmu] warn: drm yield failed: {e}");
                }
            }
            HalEvent::Tuner {
                band,
                freq_khz,
                station,
                ..
            } => {
                self.ui.band = band;
                self.ui.freq_khz = freq_khz;
                self.ui.station = station.unwrap_or_default();
            }
            HalEvent::VolumeUi(vol) => {
                if vol.user_initiated {
                    self.ui.last_input = if vol.music_muted {
                        format!("Volume {}/{} (Muted)", vol.level, vol.max_level)
                    } else {
                        format!("Volume {}/{}", vol.level, vol.max_level)
                    };
                }
                println!("[hello-cmu] hal volume_ui: {vol:?}");
            }
            other => println!("[hello-cmu] hal event: {other:?}"),
        }
        LoopFlow::Continue
    }

    fn drain_hal(&mut self) -> Result<LoopFlow, String> {
        for ev in std::mem::take(&mut self.pending_events) {
            if matches!(self.handle_hal_event(ev), LoopFlow::Exit) {
                return Ok(LoopFlow::Exit);
            }
        }
        loop {
            match self.hal.try_recv() {
                Ok(Some(HalFrame::Ack { id, ack })) => {
                    match self.drm_yield.on_ack(id, &ack, &mut self.display) {
                        Ok(true) => {
                            self.last_rendered = None;
                            println!("[hello-cmu] DRM master reclaimed after failover");
                        }
                        Ok(false) => {}
                        Err(e) => eprintln!("[hello-cmu] warn: reclaim_master failed: {e}"),
                    }
                }
                Ok(Some(HalFrame::Event(ev))) => {
                    if matches!(self.handle_hal_event(ev), LoopFlow::Exit) {
                        return Ok(LoopFlow::Exit);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => return Ok(LoopFlow::Continue),
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(LoopFlow::Exit);
                }
                Err(e) => return Err(format!("hal.sock decode failed: {e}")),
            }
        }
    }

    fn run(mut self) -> Result<(), String> {
        while !STOP.load(Ordering::SeqCst) {
            if let Some(live) = self.shm.try_read() {
                self.last_snap = live;
                let rev = live.is_reverse();
                if rev != self.last_reverse {
                    self.last_reverse = rev;
                    println!(
                        "[hello-cmu] FMVSS 111 Reverse transition: active={rev} drm_failover={}",
                        live.is_drm_failover()
                    );
                }
            }

            match self.drm_yield.poll_reclaim(
                &self.last_snap,
                &mut self.display,
                &self.hal,
                self.next_id,
            ) {
                Ok(true) => self.next_id = self.next_id.wrapping_add(1).max(1),
                Ok(false) => {}
                Err(e) => eprintln!("[hello-cmu] warn: drm reclaim tick failed: {e}"),
            }

            if matches!(self.drain_input()?, LoopFlow::Exit) {
                return Ok(());
            }
            if matches!(self.drain_hal()?, LoopFlow::Exit) {
                return Ok(());
            }

            self.render_if_active();

            let mut pfds = [
                libc::pollfd {
                    fd: self.input.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
                libc::pollfd {
                    fd: self.hal.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                },
            ];
            let poll_ms = if self.drm_yield.is_yielded() { 16 } else { 100 };
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, poll_ms) };
            if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(format!("poll failed: {}", io::Error::last_os_error()));
            }
        }
        Ok(())
    }
}

fn run_guest_with_display(
    run_dir: &Path,
    explicit_display: Option<GuestDisplay>,
    auto_open_display: bool,
) -> Result<(), String> {
    GuestSession::start(run_dir, explicit_display, auto_open_display)?.run()
}

fn main() -> ExitCode {
    install_signals();
    let mut run_dir: Option<PathBuf> = None;
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--run-dir" => {
                if let Some(v) = args.get(i + 1) {
                    run_dir = Some(PathBuf::from(v));
                    i += 2;
                } else {
                    eprintln!("error: missing value for --run-dir");
                    return ExitCode::from(2);
                }
            }
            "-h" | "--help" => {
                println!("Usage: hello-cmu [--run-dir <DIR>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let dir = run_dir.unwrap_or_else(runtime_dir);
    match run_guest_with_display(&dir, None, true) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
