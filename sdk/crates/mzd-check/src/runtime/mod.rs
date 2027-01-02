// SPDX-License-Identifier: GPL-3.0-or-later
//! Live `PROTOCOL_V1` runtime conformance probe — runs identically against BOTH `mzd-vm`
//! and real Mazda Connect Gen-1 bench CMU (`/run/mzd` or `$MZD_RUN_DIR`).
//!
//! Speaks canonical `mzd-protocol` binary C-ABI + TLV codecs (`state.shm`, `hal.sock`, `input.sock`).

mod probes;
#[cfg(test)]
mod tests;

use mzd_protocol::{
    AckStatus, AudioEqParam, CAMERA_SOCK_FILE, HAL_SOCK_FILE, HEALTHY_FILE, HalAck, HalClient,
    HalCommand, HalFrame, INPUT_SOCK_FILE, InputClient, InputKind, MAX_PLAUSIBLE_BATTERY_MV,
    MzdFlags, MzdInputEvent, ReverseSource, RotaryId, STATE_SHM_FILE, SimInject, StateShmReader,
    VIDEO_SOCK_FILE, endpoint_path, runtime_dir,
};
use probes::{
    is_regular_non_symlink, is_unix_socket_non_symlink, probe_dmabuf_seqpacket_server,
    probe_unknown_opcode_fail_closed, recv_hal_with_timeout, recv_input_with_timeout,
    recv_until_ack,
};
use std::time::{Duration, Instant};

/// Architecture-calibrated default `state.shm` read-latency ceiling (`ns/read`).
///
/// 1 GHz 32-bit ARMv7 Cortex-A9 (with `opt-level = "z"` workspace release binaries) uses a
/// realistic `1500.0 ns` ceiling while 64-bit developer hosts enforce `250.0 ns`; callers can
/// always override via `--max-shm-ns <NS>` and exact measured `ns/read` is always reported.
#[cfg(target_arch = "arm")]
pub const DEFAULT_MAX_SHM_NS: f64 = 1500.0;
#[cfg(not(target_arch = "arm"))]
pub const DEFAULT_MAX_SHM_NS: f64 = 250.0;

#[derive(Debug, Clone)]
pub struct LiveCheckOptions {
    pub run_dir: std::path::PathBuf,
    pub max_shm_ns: f64,
    pub require_healthy: bool,
    pub test_sim_interlocks: bool,
    pub timeout_ms: i32,
}

impl Default for LiveCheckOptions {
    fn default() -> Self {
        Self {
            run_dir: runtime_dir(),
            max_shm_ns: DEFAULT_MAX_SHM_NS,
            require_healthy: false,
            test_sim_interlocks: false,
            timeout_ms: 2000,
        }
    }
}

#[derive(Debug, Clone)]
pub struct LiveCheckReport {
    pub shm_ns_per_read: f64,
    pub shm_seq: u32,
    pub shm_flags: u32,
    pub input_rtt_us: Option<u64>,
    pub healthy_present: bool,
    pub passed: Vec<String>,
    pub warnings: Vec<String>,
    pub failures: Vec<String>,
}

impl LiveCheckReport {
    pub fn is_ok(&self) -> bool {
        self.failures.is_empty()
    }
}

fn check_state_shm(opts: &LiveCheckOptions, rep: &mut LiveCheckReport) -> Option<StateShmReader> {
    let shm_path = endpoint_path(&opts.run_dir, STATE_SHM_FILE);
    let reader = match StateShmReader::open(&shm_path) {
        Ok(r) => r,
        Err(e) => {
            rep.failures.push(format!(
                "state.shm open failed ({}): {e}",
                shm_path.display()
            ));
            return None;
        }
    };

    match reader.try_read() {
        None => rep
            .failures
            .push("state.shm unreadable, invalid MZDS header, or torn seqlock".to_string()),
        Some(snap) => {
            rep.shm_seq = snap.seq;
            rep.shm_flags = snap.flags;
            if snap.battery_mv > MAX_PLAUSIBLE_BATTERY_MV || snap.backlight_pct > 100 {
                rep.failures.push(format!(
                    "state.shm implausible telemetry (battery_mv={} backlight_pct={})",
                    snap.battery_mv, snap.backlight_pct
                ));
            } else {
                let iters = 10_000u32;
                let t0 = Instant::now();
                let mut acc = 0u32;
                for _ in 0..iters {
                    let s = std::hint::black_box(reader.read());
                    acc = acc.wrapping_add(s.seq);
                }
                let elapsed = t0.elapsed();
                let _ = std::hint::black_box(acc);
                let ns_per_read = elapsed.as_nanos() as f64 / f64::from(iters);
                rep.shm_ns_per_read = ns_per_read;
                if ns_per_read <= opts.max_shm_ns {
                    rep.passed.push(format!(
                        "state.shm MZDS v1 valid (seq={}, {:.1} ns/read <= {:.1} ns)",
                        snap.seq, ns_per_read, opts.max_shm_ns
                    ));
                } else {
                    rep.failures.push(format!(
                        "state.shm read latency {:.1} ns exceeds ceiling {:.1} ns",
                        ns_per_read, opts.max_shm_ns
                    ));
                }
            }
        }
    }

    Some(reader)
}

fn check_hal_handshake(
    opts: &LiveCheckOptions,
    timeout: Duration,
    rep: &mut LiveCheckReport,
) -> Option<HalClient> {
    let hal_path = endpoint_path(&opts.run_dir, HAL_SOCK_FILE);
    let mut hal = match HalClient::connect(&hal_path) {
        Ok(c) => {
            if let Err(e) = c.set_nonblocking(true) {
                rep.failures
                    .push(format!("hal.sock set_nonblocking failed: {e}"));
                return None;
            }
            c
        }
        Err(e) => {
            rep.failures.push(format!(
                "hal.sock connect failed ({}): {e}",
                hal_path.display()
            ));
            return None;
        }
    };

    match recv_hal_with_timeout(&mut hal, timeout) {
        Ok(HalFrame::Hello(hello)) => {
            if hello.display == [800, 480] && !hello.board_id.is_empty() {
                rep.passed.push(format!(
                    "hal.sock EvtHello handshake verified (0x4D01, board={}, {}x{}, max_vol={})",
                    hello.board_id, hello.display[0], hello.display[1], hello.max_volume
                ));
            } else {
                rep.failures.push(format!(
                    "hal.sock EvtHello invalid display {:?} or empty board_id",
                    hello.display
                ));
            }
        }
        Ok(other) => rep.failures.push(format!(
            "hal.sock first frame was {other:?} (expected HalFrame::Hello)"
        )),
        Err(e) => rep
            .failures
            .push(format!("hal.sock EvtHello recv failed: {e}")),
    }

    match probe_unknown_opcode_fail_closed(&hal_path, timeout) {
        Ok(msg) => rep.passed.push(msg),
        Err(msg) => rep.failures.push(msg),
    }

    Some(hal)
}

fn check_sim_interlocks(
    hal: &mut HalClient,
    shm: &StateShmReader,
    inp: &mut InputClient,
    timeout: Duration,
    rep: &mut LiveCheckReport,
) {
    // 3a. Inject Reverse=ON -> verify state.shm REVERSE_ACTIVE=1 + CmdSetEq -> InhibitedByReverse(3)!
    let rev_on = HalCommand::SimInject(SimInject::Reverse {
        engaged: true,
        source: ReverseSource::Sim,
    });
    if hal.send_cmd(9010, true, rev_on).is_ok()
        && matches!(
            recv_until_ack(hal, 9010, timeout),
            Ok(HalAck {
                status: AckStatus::Ok,
                ..
            })
        )
    {
        let snap = shm.read();
        if snap.has_flag(MzdFlags::REVERSE_ACTIVE) {
            let eq_cmd = HalCommand::SetEq {
                param: AudioEqParam::Bass,
                value: 2,
            };
            match hal
                .send_cmd(9011, true, eq_cmd)
                .map_err(|e| format!("CmdSetEq send failed: {e}"))
                .and_then(|()| recv_until_ack(hal, 9011, timeout))
            {
                Ok(ack) if ack.status == AckStatus::InhibitedByReverse => {
                    rep.passed.push(
                        "FMVSS 111 Reverse interlock verified (state.shm REVERSE_ACTIVE=1, CmdSetEq -> InhibitedByReverse=3)"
                            .to_string(),
                    );
                }
                Ok(ack) => rep.failures.push(format!(
                    "CmdSetEq during Reverse returned status={:?} (expected InhibitedByReverse)",
                    ack.status
                )),
                Err(e) => rep
                    .failures
                    .push(format!("Reverse interlock check failed: {e}")),
            }
        } else {
            rep.failures
                .push("SimInject Reverse=ON did not set state.shm REVERSE_ACTIVE".to_string());
        }
        // Clear Reverse cleanly and fail loud if cleanup fails.
        let rev_off = HalCommand::SimInject(SimInject::Reverse {
            engaged: false,
            source: ReverseSource::Sim,
        });
        if let Err(e) = hal
            .send_cmd(9012, true, rev_off)
            .map_err(|e| format!("SimInject Reverse=OFF send failed: {e}"))
            .and_then(|()| recv_until_ack(hal, 9012, timeout))
        {
            rep.failures
                .push(format!("SimInject Reverse=OFF cleanup failed: {e}"));
        }
    } else {
        rep.failures
            .push("SimInject Reverse=ON rejected or timed out".to_string());
    }

    // 3b. Inject 16-byte Rotary input -> measure end-to-end input.sock round-trip latency
    let ev = MzdInputEvent::rotary(1234, RotaryId::Commander, 1, 42);
    let t_in = Instant::now();
    if let Err(e) = hal.send_cmd(9013, true, HalCommand::SimInject(SimInject::Input(ev))) {
        rep.failures
            .push(format!("SimInject Input send failed: {e}"));
        return;
    }
    match recv_input_with_timeout(inp, timeout) {
        Ok(got) if got.kind == InputKind::Rotary as u8 && got.x == 1 => {
            let rtt = t_in.elapsed();
            let rtt_us = rtt.as_micros() as u64;
            rep.input_rtt_us = Some(rtt_us);
            if rtt <= Duration::from_millis(50) {
                rep.passed.push(format!(
                    "input.sock 16-byte event round-trip verified ({rtt_us} us)"
                ));
            } else {
                rep.failures
                    .push(format!("input.sock latency too high: {rtt_us} us"));
            }
        }
        Ok(got) => rep
            .failures
            .push(format!("unexpected input event: {got:?}")),
        Err(e) => rep.failures.push(e),
    }
    if let Err(e) = recv_until_ack(hal, 9013, timeout) {
        rep.failures
            .push(format!("SimInject Input Ack failed: {e}"));
    }
}

/// Run the live 1:1 `PROTOCOL_V1` runtime conformance suite against `opts.run_dir`.
pub fn run_live_checks(opts: &LiveCheckOptions) -> LiveCheckReport {
    let mut rep = LiveCheckReport {
        shm_ns_per_read: 0.0,
        shm_seq: 0,
        shm_flags: 0,
        input_rtt_us: None,
        healthy_present: false,
        passed: Vec::new(),
        warnings: Vec::new(),
        failures: Vec::new(),
    };
    #[cfg(debug_assertions)]
    rep.warnings.push(
        "mzd-check was compiled in --debug mode; state.shm ns/read measurements are unoptimized (rebuild with --release for accurate latency benchmarks)"
            .to_string(),
    );
    let timeout = Duration::from_millis(opts.timeout_ms.max(100) as u64);

    // 1. state.shm 64 B MZDS seqlock sanity + read microbenchmark
    let shm_reader = check_state_shm(opts, &mut rep);

    // 2. hal.sock binary C-ABI + TLV handshake (canonical mzd-protocol EvtHello + fail-closed 0x01FE)
    let mut hal_client = check_hal_handshake(opts, timeout, &mut rep);

    // 3. input.sock connect (+ optional SimInject Reverse interlock & input RTT probe)
    let input_path = endpoint_path(&opts.run_dir, INPUT_SOCK_FILE);
    let mut input_client = match InputClient::connect(&input_path) {
        Ok(c) => {
            rep.passed
                .push("input.sock connected (16-byte binary C-ABI stream)".to_string());
            Some(c)
        }
        Err(e) => {
            rep.failures.push(format!(
                "input.sock connect failed ({}): {e}",
                input_path.display()
            ));
            None
        }
    };

    if opts.test_sim_interlocks
        && let (Some(hal), Some(shm), Some(inp)) = (&mut hal_client, &shm_reader, &mut input_client)
    {
        check_sim_interlocks(hal, shm, inp, timeout, &mut rep);
    }

    // 4. Probe L1 DMABUF SEQPACKET servers (`/run/mzd/camera.sock`, `/run/mzd/video.sock`) when present
    for (label, file_name) in [
        ("camera.sock", CAMERA_SOCK_FILE),
        ("video.sock", VIDEO_SOCK_FILE),
    ] {
        let sp = endpoint_path(&opts.run_dir, file_name);
        if is_unix_socket_non_symlink(&sp) {
            match probe_dmabuf_seqpacket_server(label, &sp, timeout) {
                Ok(msg) => rep.passed.push(msg),
                Err(msg) => rep.failures.push(msg),
            }
        }
    }

    // 5. /run/mzd/healthy readiness check
    let healthy_path = endpoint_path(&opts.run_dir, HEALTHY_FILE);
    if is_regular_non_symlink(&healthy_path) {
        rep.healthy_present = true;
        rep.passed.push(format!(
            "{} readiness sentinel present",
            healthy_path.display()
        ));
    } else if opts.require_healthy {
        rep.failures.push(format!(
            "required readiness sentinel missing or symlinked: {}",
            healthy_path.display()
        ));
    }

    rep
}
