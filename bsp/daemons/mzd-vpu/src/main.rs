// SPDX-License-Identifier: GPL-3.0-or-later
//! Standalone `mzd-vpu` hardware CODA960 H.264 decoder daemon entrypoint.

use mzd_vpu::coda::{Coda960AsyncDecoder, SubmitOutcome};
use mzd_vpu::ipc::{StreamFrameReader, StreamListener, VideoIpcServer};
use mzd_vpu::mmap::{H264RingWriter, ShmSurface};
use mzd_vpu::telemetry::FlightVpuEmitter;
use mzd_vpu::{
    DEFAULT_SHM_PATH, DST_H, DST_W, STOP_REQUESTED, STREAM_SOCK_PATH, VIDEO_SOCK_PATH, now_us,
    stop_requested, vpu_log,
};
use std::io;
use std::os::fd::{AsRawFd, OwnedFd};
use std::process::ExitCode;
use std::sync::atomic::Ordering;

extern "C" fn handle_stop_signal(_: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::Relaxed);
}

struct CliConfig {
    shm_path: String,
    stream_sock_path: String,
    video_sock_path: String,
    eager_drm_register: bool,
    do_prewarm: bool,
}

fn print_usage(argv0: &str) {
    eprintln!(
        "Usage: {argv0} [options] [shm_path]\n\
         \x20 --daemon               Run persistent pre-warmed CODA960 VPU daemon (default)\n\
         \x20 --eager-drm-register   Send CMD_REGISTER_BUFFERS at boot pre-warm (requires Present-gated UI)\n\
         \x20 --no-prewarm           Skip boot synthetic 800x480 IDR pre-warm\n\
         \x20 --stream-sock <path>   Unix stream socket path (default: {STREAM_SOCK_PATH})\n\
         \x20 --video-sock <path>    DRM video IPC socket path (default: {VIDEO_SOCK_PATH})\n\
         \x20 -h, --help             Show this help"
    );
}

enum ParseOutcome {
    Run(CliConfig),
    Help,
    Error,
}

fn env_or(key: &str, default: &str) -> String {
    std::env::var(key)
        .ok()
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| default.to_string())
}

fn parse_cli() -> ParseOutcome {
    let args: Vec<String> = std::env::args().collect();
    let argv0 = args.first().map_or("mzd-vpu", String::as_str);
    let mut cfg = CliConfig {
        shm_path: DEFAULT_SHM_PATH.to_string(),
        stream_sock_path: env_or("MZD_VPU_STREAM_SOCK", STREAM_SOCK_PATH),
        video_sock_path: env_or("MZD_VPU_VIDEO_SOCK", VIDEO_SOCK_PATH),
        eager_drm_register: false,
        do_prewarm: true,
    };

    let mut i = 1usize;
    while i < args.len() {
        match args[i].as_str() {
            "--daemon" => {}
            "--eager-drm-register" => cfg.eager_drm_register = true,
            "--no-prewarm" => cfg.do_prewarm = false,
            flag @ ("--stream-sock" | "--video-sock") => {
                let Some(val) = args.get(i + 1).filter(|s| !s.is_empty()) else {
                    eprintln!("Missing value for {flag}");
                    print_usage(argv0);
                    return ParseOutcome::Error;
                };
                if flag == "--stream-sock" {
                    cfg.stream_sock_path = val.clone();
                } else {
                    cfg.video_sock_path = val.clone();
                }
                i += 1;
            }
            "-h" | "--help" => {
                print_usage(argv0);
                return ParseOutcome::Help;
            }
            arg if !arg.starts_with('-') => cfg.shm_path = arg.to_string(),
            other => {
                eprintln!("Unknown option: {other}");
                print_usage(argv0);
                return ParseOutcome::Error;
            }
        }
        i += 1;
    }
    ParseOutcome::Run(cfg)
}

fn set_process_nice(prio: libc::c_int) {
    // SAFETY: Standard POSIX `setpriority` on current process (`who = 0`).
    unsafe {
        let _ = libc::setpriority(libc::PRIO_PROCESS, 0, prio);
    }
}

struct DaemonState {
    shm: ShmSurface,
    ipc: VideoIpcServer,
    flight_rec: FlightVpuEmitter,
    h264_ring: H264RingWriter,
    vpu: Coda960AsyncDecoder,
    listener: StreamListener,
    stream_fd: Option<OwnedFd>,
    reader: StreamFrameReader,
    use_vpu: bool,
    session_vpu_retried: bool,
}

impl DaemonState {
    fn disconnect_client(&mut self) {
        self.stream_fd = None;
        self.reader.reset();
        self.session_vpu_retried = false;
        if self.use_vpu {
            self.vpu.on_stream_disconnect(&mut self.ipc);
        } else {
            let _ = self.ipc.send_stop();
        }
        self.shm.set_inactive();
        set_process_nice(0);
        vpu_log!("MZD_VPU_CLIENT_DISCONNECTED");
    }

    fn accept_stream_client(&mut self) {
        let Ok(cfd) = self.listener.accept_client() else {
            return;
        };
        if self.stream_fd.is_some() {
            self.disconnect_client();
        }
        if !self.use_vpu && std::env::var_os("MZD_DISABLE_VPU").is_none() && self.vpu.init() {
            self.use_vpu = true;
            vpu_log!("CODA960_VPU_RECOVERED_FOR_NEW_SESSION");
        }
        set_process_nice(-15);
        let raw = cfd.as_raw_fd();
        self.stream_fd = Some(cfd);
        self.reader.reset();
        self.vpu
            .metrics
            .reset_session(self.vpu.in_seq().wrapping_add(1));
        self.session_vpu_retried = false;

        let t_attach = now_us();
        let prewarmed = usize::from(self.vpu.is_prewarmed());
        vpu_log!("MZD_VPU_CLIENT_CONNECTED: prewarmed={prewarmed} fd={raw}");
        eprintln!(
            "BOOT_STAGE stage=vpu_client_attach ts_us={t_attach} mode=daemon prewarmed={prewarmed}"
        );
        self.flight_rec.emit_boot_stage(
            "vpu_client_attach",
            t_attach,
            None,
            Some(if prewarmed == 1 {
                "daemon_prewarmed"
            } else {
                "daemon_cold"
            }),
        );
        if self.use_vpu && self.vpu.should_register_on_attach() && self.ipc.has_client() {
            let _ = self.vpu.register_dmabufs_with_ipc(&mut self.ipc);
        }
    }

    fn submit_ready_frames(&mut self) {
        while let Some(pkt) = self.reader.front() {
            if !self.use_vpu {
                self.reader.pop_and_recycle();
                continue;
            }
            match self
                .vpu
                .try_submit(pkt, &mut self.ipc, &self.flight_rec, &mut self.h264_ring)
            {
                SubmitOutcome::Busy => break,
                SubmitOutcome::Queued
                | SubmitOutcome::HeaderBuffered
                | SubmitOutcome::DroppedOversized => self.reader.pop_and_recycle(),
                SubmitOutcome::HardwareError => {
                    if !self.session_vpu_retried {
                        self.session_vpu_retried = true;
                        vpu_log!("CODA960_VPU_RESET_AND_RETRY");
                        if self.vpu.reconfigure_preserve_headers(&mut self.ipc) {
                            continue;
                        }
                    }
                    vpu_log!("CODA960_VPU_ERR_FALLBACK_TO_SW");
                    self.use_vpu = false;
                    self.ipc.close_client();
                    self.vpu.close_dev();
                    vpu_log!("SW_FALLBACK_INIT_FAILED: dropping frame");
                    self.reader.pop_and_recycle();
                }
            }
        }
    }

    fn run_event_loop(&mut self) {
        while !stop_requested() {
            if self.use_vpu {
                self.vpu.poll_events();
                self.vpu.reclaim_released_buffers(&mut self.ipc);
                self.vpu.drain_output();
                self.vpu.drain_captures(
                    &mut self.ipc,
                    &mut self.shm,
                    &self.flight_rec,
                    self.stream_fd.is_some(),
                );
            }
            self.submit_ready_frames();
            if self.stream_fd.is_some() && self.reader.is_eof() && self.reader.is_empty() {
                self.disconnect_client();
            }
            if !self.poll_once() {
                break;
            }
        }
    }

    fn poll_once(&mut self) -> bool {
        let stream_fd = self
            .stream_fd
            .as_ref()
            .filter(|_| {
                !self.reader.is_eof() && self.reader.ready_len() < StreamFrameReader::MAX_QUEUED
            })
            .map_or(-1, AsRawFd::as_raw_fd);
        let vpu_fd = self
            .use_vpu
            .then(|| self.vpu.raw_fd())
            .flatten()
            .unwrap_or(-1);
        let vpu_events = libc::POLLIN
            | libc::POLLPRI
            | if self.reader.is_empty() {
                0
            } else {
                libc::POLLOUT
            };
        let ipc_listen_fd = self.ipc.listen_raw_fd().unwrap_or(-1);
        let ipc_client_fd = self
            .use_vpu
            .then(|| self.ipc.client_raw_fd())
            .flatten()
            .unwrap_or(-1);

        let mut pfds = [
            libc::pollfd {
                fd: self.listener.raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: stream_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: vpu_fd,
                events: vpu_events,
                revents: 0,
            },
            libc::pollfd {
                fd: ipc_listen_fd,
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: ipc_client_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let timeout_ms = if self.stream_fd.is_none() { 250 } else { 50 };
        let pr = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, timeout_ms) };
        if pr < 0 {
            return io::Error::last_os_error().raw_os_error() == Some(libc::EINTR);
        }

        if (pfds[0].revents & libc::POLLIN) != 0 {
            self.accept_stream_client();
        }
        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0
            && let Some(ref sfd) = self.stream_fd
        {
            self.reader.poll_read(sfd.as_raw_fd());
        }
        if (pfds[4].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            self.vpu.reclaim_released_buffers(&mut self.ipc);
        }
        if (pfds[3].revents & libc::POLLIN) != 0 {
            let use_vpu = self.use_vpu;
            let vpu = &mut self.vpu;
            let accepted = self.ipc.accept_pending(|ipc_ref| {
                if use_vpu {
                    vpu.reclaim_released_buffers(ipc_ref);
                }
            });
            if accepted && self.use_vpu {
                self.vpu.clear_dmabuf_registered();
                if self.vpu.can_eager_register() {
                    self.vpu.register_dmabufs_with_ipc(&mut self.ipc);
                }
            }
        }
        if (pfds[2].revents & (libc::POLLIN | libc::POLLOUT | libc::POLLPRI)) != 0 {
            if (pfds[2].revents & libc::POLLPRI) != 0 {
                self.vpu.poll_events();
            }
            self.vpu.drain_output();
            self.vpu.drain_captures(
                &mut self.ipc,
                &mut self.shm,
                &self.flight_rec,
                self.stream_fd.is_some(),
            );
        }
        true
    }
}

fn main() -> ExitCode {
    mzd_media_sys::install_stop_signals(handle_stop_signal);
    let cfg = match parse_cli() {
        ParseOutcome::Run(c) => c,
        ParseOutcome::Help => return ExitCode::SUCCESS,
        ParseOutcome::Error => return ExitCode::from(64),
    };

    let shm = match ShmSurface::open(&cfg.shm_path) {
        Ok(s) => s,
        Err(e) => {
            vpu_log!("open shm failed: {e}");
            return ExitCode::from(1);
        }
    };

    let mut ipc = VideoIpcServer::new(cfg.video_sock_path.clone());
    if !ipc.bind_listener() {
        vpu_log!(
            "CODA960_VPU_IPC_WARN: failed to bind {}; SHM fallback only",
            cfg.video_sock_path
        );
    }

    let flight_rec = FlightVpuEmitter::new();
    let mut h264_ring = H264RingWriter::new();
    h264_ring.open_from_env();

    let mut vpu = Coda960AsyncDecoder::new();
    let use_vpu = std::env::var_os("MZD_DISABLE_VPU").is_none() && vpu.init();
    if !use_vpu {
        vpu_log!("Failed to initialize CODA960 VPU");
        return ExitCode::from(2);
    }

    if cfg.do_prewarm && !vpu.prewarm(&mut ipc, &flight_rec, cfg.eager_drm_register, 250) {
        vpu_log!("CODA960_VPU_PREWARM_WARN: falling back to lazy init");
        vpu.close_dev();
        if !vpu.init() {
            vpu_log!("Failed to recover CODA960 VPU after pre-warm failure");
            return ExitCode::from(2);
        }
    }

    let listener = match StreamListener::bind(cfg.stream_sock_path.clone()) {
        Ok(l) => l,
        Err(e) => {
            vpu_log!("bind stream listener failed: {e}");
            return ExitCode::from(3);
        }
    };

    vpu_log!(
        "MZD_VPU_DAEMON_READY: sock={} shm={} ipc={} dst={DST_W}x{DST_H} backend=CODA960_ASYNC_DMABUF prewarmed={}",
        cfg.stream_sock_path,
        cfg.shm_path,
        cfg.video_sock_path,
        usize::from(vpu.is_prewarmed())
    );

    let mut state = DaemonState {
        shm,
        ipc,
        flight_rec,
        h264_ring,
        vpu,
        listener,
        stream_fd: None,
        reader: StreamFrameReader::new(),
        use_vpu,
        session_vpu_retried: false,
    };
    state.run_event_loop();
    ExitCode::SUCCESS
}
