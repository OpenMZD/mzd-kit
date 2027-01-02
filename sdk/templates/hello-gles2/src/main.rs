// SPDX-License-Identifier: GPL-3.0-or-later
//! `hello-gles2` — Minimal 60 fps OpenGL ES 2.0 + zero-copy DMABUF starter for `mzd-kit`.
//!
//! Demonstrates:
//! 1. `mzd_display::GlDisplay::open()` — same renderer on macOS CGL (`mzd-vm`), Linux surfaceless
//!    EGL (`mzd-vm`), and real Mazda Connect Gen-1 (`imx-drm` + GBM + Vivante GC2000 GLES 2.0)
//!    with zero external GL loader crates.
//! 2. Cross-platform `#ifdef GL_ES` GLSL ES 1.00 shaders compliant with `mzd-check glsl`.
//! 3. Zero-alloc cooperative FMVSS 111 Reverse / BootPrompt DRM master yield via
//!    `mzd_display::CooperativeDrmYield`.
//! 4. Linux zero-copy `/run/mzd/video.sock` binding (`mzd-dmabuf-egl` under
//!    `#[cfg(target_os = "linux")]`) with strict teardown ordering before dropping `GlDisplay`.

mod renderer;
#[cfg(test)]
mod tests;

use mzd_display::{CooperativeDrmYield, DisplayBackendKind, GlDisplay};
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, HalClient, HalCommand, HalEvent, HalFrame, InputClient,
    InputKind, MzdStateShm, ProtocolError, RotaryId, StateShmReader, HAL_SOCK_FILE,
    INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use renderer::GlRenderer;
use std::io;
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::ptr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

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
        let _ = libc::sigaction(libc::SIGINT, &sa, ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, ptr::null_mut());
    }
}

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
    Shutdown,
}

struct GuestLoop {
    shm: StateShmReader,
    input: InputClient,
    hal: HalClient,
    gl: GlRenderer,
    drm_yield: CooperativeDrmYield,
    next_id: u32,
    brightness: u8,
    last_snap: MzdStateShm,
    pending_events: Vec<HalEvent>,
    started: Instant,
}

impl GuestLoop {
    fn open(run_dir: &Path, display: GlDisplay) -> Result<Self, String> {
        let shm = StateShmReader::open(&endpoint_path(run_dir, STATE_SHM_FILE))
            .map_err(|e| format!("open state.shm failed: {e}"))?;
        let snap = shm
            .try_read()
            .ok_or_else(|| "state.shm header invalid or uninitialized".to_string())?;
        let input = InputClient::connect(&endpoint_path(run_dir, INPUT_SOCK_FILE))
            .map_err(|e| format!("connect input.sock failed: {e}"))?;
        let mut hal = HalClient::connect(&endpoint_path(run_dir, HAL_SOCK_FILE))
            .map_err(|e| format!("connect hal.sock failed: {e}"))?;
        hal.set_nonblocking(true)
            .map_err(|e| format!("hal nonblocking failed: {e}"))?;

        // `GlDisplay::open()` truthfully probes kernel DRM master (`is_master() == false` if `mzdd`
        // currently holds `DRM_FAILOVER`). `CooperativeDrmYield::for_startup()` automatically handles
        // normal boot, cold-boot Reverse, and startup `BootPrompt`/`CrashLoopBanner` takeover!
        let mut gl = GlRenderer::new(display)?;
        let drm_yield = CooperativeDrmYield::for_startup(&snap, &gl);
        let mut next_id = 1u32;
        let mut pending_events = Vec::new();
        let started = Instant::now();
        let brightness = if snap.backlight_pct > 0 {
            snap.backlight_pct
        } else {
            70
        };

        // Render Frame 0 (when DRM master is held) before announcing CmdGuestReady { caps: 0 }.
        if !drm_yield.is_yielded() {
            let cur = shm.try_read().unwrap_or(snap);
            gl.draw_frame(&cur, 0.0);
        }
        let ready = send_cmd_checked(
            &mut hal,
            &mut next_id,
            HalCommand::GuestReady { caps: 0 },
            Duration::from_secs(2),
            &mut pending_events,
        )?;
        if ready != AckStatus::Ok {
            return Err(format!("CmdGuestReady rejected: {ready:?}"));
        }

        Ok(Self {
            shm,
            input,
            hal,
            gl,
            drm_yield,
            next_id,
            brightness,
            last_snap: snap,
            pending_events,
            started,
        })
    }

    fn alloc_cmd_id(&mut self) -> u32 {
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        id
    }

    fn handle_hal_event(&mut self, ev: HalEvent) -> LoopFlow {
        match ev {
            HalEvent::YieldDrmMaster { .. } => {
                let id = self.alloc_cmd_id();
                if let Err(e) = self
                    .drm_yield
                    .on_yield_requested(&mut self.gl, &self.hal, id)
                {
                    eprintln!("[hello-gles2] warn: drm yield failed: {e}");
                }
            }
            HalEvent::ShutdownRequested { .. } => {
                let id = self.alloc_cmd_id();
                if let Err(e) = self.hal.send_cmd(id, true, HalCommand::PowerdownReady) {
                    eprintln!("[hello-gles2] warn: PowerdownReady failed: {e}");
                }
                return LoopFlow::Shutdown;
            }
            _ => {}
        }
        LoopFlow::Continue
    }

    fn drain_input_events(&mut self) -> Result<LoopFlow, String> {
        loop {
            match self.input.try_recv() {
                Ok(Some(ev)) => {
                    if InputKind::try_from(ev.kind) == Ok(InputKind::Rotary)
                        && RotaryId::try_from(ev.code) == Ok(RotaryId::Commander)
                        && !self.last_snap.is_reverse()
                    {
                        self.brightness =
                            (i32::from(self.brightness) + i32::from(ev.x) * 5).clamp(10, 100) as u8;
                        let id = self.alloc_cmd_id();
                        if let Err(e) = self.hal.send_cmd(
                            id,
                            false,
                            HalCommand::SetBrightness {
                                percent: self.brightness,
                            },
                        ) {
                            eprintln!("[hello-gles2] warn: SetBrightness failed: {e}");
                        }
                    }
                }
                Ok(None) => return Ok(LoopFlow::Continue),
                Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(LoopFlow::Shutdown)
                }
                Err(e) => return Err(format!("input.sock read failed: {e}")),
            }
        }
    }

    fn drain_hal_events(&mut self) -> Result<LoopFlow, String> {
        for ev in std::mem::take(&mut self.pending_events) {
            if matches!(self.handle_hal_event(ev), LoopFlow::Shutdown) {
                return Ok(LoopFlow::Shutdown);
            }
        }
        loop {
            match self.hal.try_recv() {
                Ok(Some(HalFrame::Ack { id, ack })) => {
                    if let Err(e) = self.drm_yield.on_ack(id, &ack, &mut self.gl) {
                        eprintln!("[hello-gles2] warn: reclaim_master failed: {e}");
                    }
                }
                Ok(Some(HalFrame::Event(ev))) => {
                    if matches!(self.handle_hal_event(ev), LoopFlow::Shutdown) {
                        return Ok(LoopFlow::Shutdown);
                    }
                }
                Ok(Some(_)) => {}
                Ok(None) => return Ok(LoopFlow::Continue),
                Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                    return Ok(LoopFlow::Shutdown);
                }
                Err(e) => return Err(format!("hal.sock decode failed: {e}")),
            }
        }
    }

    fn run(mut self) -> Result<(), String> {
        while !STOP.load(Ordering::SeqCst) {
            if let Some(live) = self.shm.try_read() {
                self.last_snap = live;
            }
            match self.drm_yield.poll_reclaim(
                &self.last_snap,
                &mut self.gl,
                &self.hal,
                self.next_id,
            ) {
                Ok(true) => self.next_id = self.next_id.wrapping_add(1).max(1),
                Ok(false) => {}
                Err(e) => eprintln!("[hello-gles2] warn: drm reclaim tick failed: {e}"),
            }

            if matches!(self.drain_input_events()?, LoopFlow::Shutdown) {
                return Ok(());
            }
            if matches!(self.drain_hal_events()?, LoopFlow::Shutdown) {
                return Ok(());
            }

            let active_render = !self.drm_yield.is_yielded() && !self.last_snap.is_drm_failover();
            if active_render {
                self.gl
                    .draw_frame(&self.last_snap, self.started.elapsed().as_secs_f32());
            }

            // On hardware DRM/KMS, `draw_frame()` already paced to VSync via `swap_buffers()`;
            // avoid sleeping another 16 ms (~30 fps half-rate bug) by polling non-blocking (`0`).
            let poll_ms = if active_render && self.gl.backend() == DisplayBackendKind::DrmKms {
                0
            } else {
                16
            };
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
            let rc = unsafe { libc::poll(pfds.as_mut_ptr(), 2, poll_ms) };
            if rc < 0 && io::Error::last_os_error().kind() != io::ErrorKind::Interrupted {
                return Err(format!("poll failed: {}", io::Error::last_os_error()));
            }
        }
        Ok(())
    }
}

fn run_guest_with_display(run_dir: &Path, display: GlDisplay) -> Result<(), String> {
    GuestLoop::open(run_dir, display)?.run()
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
                println!("Usage: hello-gles2 [--run-dir <DIR>]");
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("error: unknown argument: {other}");
                return ExitCode::from(2);
            }
        }
    }

    let display = match GlDisplay::open() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: GlDisplay::open failed: {e}");
            return ExitCode::FAILURE;
        }
    };
    let dir = run_dir.unwrap_or_else(runtime_dir);
    match run_guest_with_display(&dir, display) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
