// SPDX-License-Identifier: GPL-3.0-or-later
//! Scenario action execution over `hal.sock`, Guest readiness polling, and `MZD_VM_OK` formatting.
#![forbid(unsafe_code)]

use super::SimAction;
use crate::render::capture_screenshot;
use mzd_protocol::{
    AckStatus, HAL_SOCK_FILE, HEALTHY_FILE, HalAck, HalClient, HalFrame, STATE_SHM_FILE,
    StateShmReader, endpoint_path,
};
use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

/// Wait until the Guest announces readiness (`MzdFlags::GUEST_READY` in `state.shm` or
/// regular non-symlink `<run_dir>/healthy` written by Layer 1 upon `CmdGuestReady`), or abort
/// promptly if `abort` is signaled (e.g. Guest process exited before becoming ready).
pub fn wait_for_guest_ready_until(
    run_dir: &Path,
    timeout_ms: u64,
    abort: Option<&AtomicBool>,
) -> Result<(), String> {
    let shm_path = endpoint_path(run_dir, STATE_SHM_FILE);
    let healthy_path = endpoint_path(run_dir, HEALTHY_FILE);
    let deadline = Instant::now() + Duration::from_millis(timeout_ms.max(1));
    let mut reader: Option<StateShmReader> = None;

    loop {
        if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
            return Err("aborted waiting for Guest CmdGuestReady (guest exited early)".to_string());
        }
        if reader.is_none() {
            reader = StateShmReader::open(&shm_path).ok();
        }
        let shm_ready = reader
            .as_ref()
            .and_then(StateShmReader::try_read)
            .is_some_and(|s| s.is_guest_ready());
        let file_ready = fs::symlink_metadata(&healthy_path)
            .map(|m| !m.file_type().is_symlink() && m.is_file())
            .unwrap_or(false);
        if shm_ready || file_ready {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err(format!(
                "timed out waiting for Guest CmdGuestReady / healthy after {timeout_ms} ms (run_dir={})",
                run_dir.display()
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Wait until the Guest announces readiness (`MzdFlags::GUEST_READY` in `state.shm` or
/// regular non-symlink `<run_dir>/healthy` written by Layer 1 upon `CmdGuestReady`).
pub fn wait_for_guest_ready(run_dir: &Path, timeout_ms: u64) -> Result<(), String> {
    wait_for_guest_ready_until(run_dir, timeout_ms, None)
}

/// Send a single `SimAction` to a running virtual CMU (`run_dir/hal.sock`).
pub fn send_action(run_dir: &Path, action: &SimAction, timeout_ms: i32) -> Result<(), String> {
    match action {
        SimAction::SleepMs(ms) => {
            thread::sleep(Duration::from_millis(*ms));
            return Ok(());
        }
        SimAction::Screenshot(out_path) => {
            let _ = capture_screenshot(run_dir, None, out_path)?;
            return Ok(());
        }
        SimAction::WaitReady { timeout_ms: wms } => {
            wait_for_guest_ready(run_dir, *wms)?;
            return Ok(());
        }
        _ => {}
    }
    let _ = run_actions(run_dir, std::slice::from_ref(action), timeout_ms)?;
    Ok(())
}

/// Execution summary returned by [`run_actions_cancelable_summary`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ScriptRunSummary {
    /// Elapsed milliseconds from scenario start until the first `wait-ready` action observed Guest
    /// readiness (`CmdGuestReady` / `<run_dir>/healthy`), or `None` if no `wait-ready` ran.
    pub ready_ms: Option<u64>,
    /// Total number of scenario actions executed.
    pub script_steps: usize,
    /// Number of in-script `screenshot` actions captured.
    pub screenshots: usize,
}

/// Format the canonical machine-parseable `MZD_VM_OK` completion line emitted on `stdout` by
/// headless `mzd-vm run --script ... --exit-after-script` when exiting `0`.
pub fn format_vm_ok_line(ready_ms: Option<u64>, script_steps: usize, screenshots: usize) -> String {
    match ready_ms {
        Some(ms) => format!(
            "MZD_VM_OK: ready_ms={ms} script_steps={script_steps} screenshots={screenshots}"
        ),
        None => {
            format!(
                "MZD_VM_OK: ready_ms=none script_steps={script_steps} screenshots={screenshots}"
            )
        }
    }
}

/// Execute a sequence of actions over a lazily opened persistent `hal.sock` connection.
pub fn run_actions(
    run_dir: &Path,
    actions: &[SimAction],
    timeout_ms: i32,
) -> Result<usize, String> {
    run_actions_cancelable(run_dir, actions, timeout_ms, None)
}

/// Execute a sequence of actions over a lazily opened persistent `hal.sock` connection,
/// aborting promptly between steps / during `wait-ready` / `sleep` if `abort` is signaled.
pub fn run_actions_cancelable(
    run_dir: &Path,
    actions: &[SimAction],
    timeout_ms: i32,
    abort: Option<&AtomicBool>,
) -> Result<usize, String> {
    Ok(run_actions_cancelable_summary(run_dir, actions, timeout_ms, abort, None)?.script_steps)
}

/// Execute a sequence of actions over a lazily opened persistent `hal.sock` connection,
/// returning structured readiness latency, executed step count, and in-script screenshot count.
pub fn run_actions_cancelable_summary(
    run_dir: &Path,
    actions: &[SimAction],
    timeout_ms: i32,
    abort: Option<&AtomicBool>,
    started_at: Option<Instant>,
) -> Result<ScriptRunSummary, String> {
    let mut summary = ScriptRunSummary::default();
    if actions.is_empty() {
        return Ok(summary);
    }
    let started = started_at.unwrap_or_else(Instant::now);
    let hal_path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let mut client: Option<HalClient> = None;
    let timeout = Duration::from_millis(timeout_ms.max(100) as u64);
    let mut req_id = 1000u32;

    for action in actions {
        if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
            return Ok(summary);
        }
        match action {
            SimAction::SleepMs(ms) => {
                let end = Instant::now() + Duration::from_millis(*ms);
                while Instant::now() < end {
                    if abort.is_some_and(|a| a.load(Ordering::Acquire)) {
                        return Ok(summary);
                    }
                    let rem = end.saturating_duration_since(Instant::now());
                    thread::sleep(rem.min(Duration::from_millis(10)));
                }
            }
            SimAction::Screenshot(out_path) => {
                let _ = capture_screenshot(run_dir, None, out_path)?;
                summary.screenshots += 1;
            }
            SimAction::WaitReady { timeout_ms: wms } => {
                wait_for_guest_ready_until(run_dir, *wms, abort)?;
                let elapsed_ms = started.elapsed().as_millis().min(u128::from(u64::MAX)) as u64;
                summary.ready_ms.get_or_insert(elapsed_ms);
            }
            _ => {
                if client.is_none() {
                    let c = HalClient::connect(&hal_path)
                        .map_err(|e| format!("connect {}: {e}", hal_path.display()))?;
                    c.set_nonblocking(true)
                        .map_err(|e| format!("set_nonblocking {}: {e}", hal_path.display()))?;
                    client = Some(c);
                }
                let cli = client.as_mut().expect("hal client initialized");
                for cmd in action.to_commands() {
                    cli.send_cmd(req_id, true, cmd)
                        .map_err(|e| format!("send CmdSimInject: {e}"))?;
                    let ack = recv_ack_with_timeout(cli, req_id, timeout)?;
                    if ack.status != AckStatus::Ok {
                        return Err(format!(
                            "CmdSimInject rejected by virtual CMU ({:?}: {})",
                            ack.status, ack.detail
                        ));
                    }
                    req_id = req_id.wrapping_add(1);
                }
            }
        }
        summary.script_steps += 1;
    }
    Ok(summary)
}

fn recv_ack_with_timeout(
    client: &mut HalClient,
    req_id: u32,
    timeout: Duration,
) -> Result<HalAck, String> {
    let deadline = Instant::now() + timeout;
    loop {
        match client.try_recv() {
            Ok(Some(HalFrame::Ack { id, ack })) if id == req_id => return Ok(ack),
            Ok(Some(_)) => continue,
            Ok(None) => {
                if Instant::now() >= deadline {
                    return Err(format!("timed out waiting for Ack id={req_id}"));
                }
                thread::sleep(Duration::from_millis(1));
            }
            Err(e) => return Err(format!("recv Ack frame: {e}")),
        }
    }
}
