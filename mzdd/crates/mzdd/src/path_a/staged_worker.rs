// SPDX-License-Identifier: GPL-3.0-or-later
//! Single-flight cancellable background verification worker for `CmdUsbUpdate(ApplyStaged)`.
//!
//! Keeps single-threaded `mzdd-reactor` sub-millisecond responsive to FMVSS 111 Reverse,
//! vehicle motion, and ACC-OFF edges while `mzd-boot verify-bundle --bundle <FILE.mzd> --json`
//! hashes 30-64 MiB on eMMC.

use super::staged_update::{
    require_non_symlink_file, require_non_symlink_mzd_file, restore_staged_update_file_to_src,
    QuarantinedStagedUpdate, StagedUpdateError,
};
use super::MZD_BOOT_BIN;
use crate::usb_probe::{parse_verify_bundle_json, VerifiedUsbBundle};
use mzd_protocol::AckStatus;
use mzdd_core::server::WakeupHandle;
use std::ffi::OsStr;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

pub(crate) const STAGED_VERIFY_TIMEOUT_MS: u64 = 20_000;
const MAX_VERIFY_JSON_BYTES: usize = 64 * 1024;
const MAX_VERIFY_STDERR_BYTES: usize = 4 * 1024;
const CHILD_POLL_SLICE_MS: u64 = 20;

/// Race-free cancellation state shared between `mzdd-reactor` and `mzd-staged-vfy`.
///
/// The active child PID is mutated and polled (`try_wait`) strictly under `pid_lock`, so
/// `cancel_and_kill()` can only ever signal an unreaped child (zero PID-reuse race).
pub(crate) struct StagedCancelControl {
    cancelled: AtomicBool,
    pid_lock: Mutex<Option<u32>>,
    cvar: Condvar,
}

impl StagedCancelControl {
    pub(crate) fn new() -> Self {
        Self {
            cancelled: AtomicBool::new(false),
            pid_lock: Mutex::new(None),
            cvar: Condvar::new(),
        }
    }

    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn cancel_and_kill(&self) {
        self.cancelled.store(true, Ordering::Release);
        let guard = self.pid_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(pid) = *guard {
            if pid > 1 {
                unsafe {
                    let _ = libc::kill(pid as libc::pid_t, libc::SIGKILL);
                }
            }
        }
        self.cvar.notify_all();
    }
}

/// Completed outcome delivered from `mzd-staged-vfy` back to `mzdd-reactor`.
pub(crate) struct StagedVerifyOutcome {
    pub p4_root: PathBuf,
    pub verifying_file: PathBuf,
    pub result: Result<VerifiedUsbBundle, StagedUpdateError>,
}

struct ActiveStagedVerify {
    p4_root: PathBuf,
    verifying_file: PathBuf,
    cancel: Arc<StagedCancelControl>,
    outcome: Arc<Mutex<Option<StagedVerifyOutcome>>>,
    handle: Option<JoinHandle<()>>,
}

/// Single-flight background worker executing `mzd-boot mzb1 read` +
/// `mzd-boot verify-bundle --bundle <FILE.mzd> --json` strictly on root-only
/// `p4:/mzd-boot/staged-update.verifying.mzd`.
#[derive(Default)]
pub(crate) struct StagedUpdateWorker {
    active: Option<ActiveStagedVerify>,
}

impl StagedUpdateWorker {
    pub(crate) fn is_running(&self) -> bool {
        self.active.is_some()
    }

    pub(crate) fn start_linux(
        &mut self,
        quarantined: QuarantinedStagedUpdate,
        wake: WakeupHandle,
    ) -> Result<(), StagedUpdateError> {
        self.start_with(
            quarantined,
            PathBuf::from(MZD_BOOT_BIN),
            true,
            Duration::from_millis(STAGED_VERIFY_TIMEOUT_MS),
            wake,
        )
    }

    pub(crate) fn start_with(
        &mut self,
        quarantined: QuarantinedStagedUpdate,
        mzd_boot_bin: PathBuf,
        check_mzb1: bool,
        timeout: Duration,
        wake: WakeupHandle,
    ) -> Result<(), StagedUpdateError> {
        if self.active.is_some() {
            restore_staged_update_file_to_src(&quarantined.p4_root, &quarantined.verifying_file);
            return Err(StagedUpdateError::blocked(
                "staged update verification already in progress",
            ));
        }

        let cancel = Arc::new(StagedCancelControl::new());
        let outcome: Arc<Mutex<Option<StagedVerifyOutcome>>> = Arc::new(Mutex::new(None));
        let p4_root = quarantined.p4_root;
        let verifying_file = quarantined.verifying_file;

        let t_cancel = Arc::clone(&cancel);
        let t_outcome = Arc::clone(&outcome);
        let t_p4 = p4_root.clone();
        let t_verifying = verifying_file.clone();

        let handle = std::thread::Builder::new()
            .name("mzd-staged-vfy".to_owned())
            .spawn(move || {
                let res =
                    run_worker_verify(&mzd_boot_bin, &t_verifying, check_mzb1, &t_cancel, timeout);
                {
                    let mut guard = t_outcome.lock().unwrap_or_else(|e| e.into_inner());
                    *guard = Some(StagedVerifyOutcome {
                        p4_root: t_p4,
                        verifying_file: t_verifying,
                        result: res,
                    });
                }
                wake.wake();
            })
            .map_err(|e| {
                restore_staged_update_file_to_src(&p4_root, &verifying_file);
                StagedUpdateError::unsupported(format!(
                    "failed to spawn staged verification worker: {e}"
                ))
            })?;

        self.active = Some(ActiveStagedVerify {
            p4_root,
            verifying_file,
            cancel,
            outcome,
            handle: Some(handle),
        });
        Ok(())
    }

    /// Non-blocking completion poll called on every `mzdd-reactor` wakeup.
    pub(crate) fn poll_completed(&mut self) -> Option<StagedVerifyOutcome> {
        let ready = {
            let active = self.active.as_ref()?;
            active
                .outcome
                .lock()
                .ok()
                .is_some_and(|guard| guard.is_some())
        };
        if !ready {
            return None;
        }
        let mut active = self.active.take()?;
        if let Some(h) = active.handle.take() {
            let _ = h.join();
        }
        let mut guard = active.outcome.lock().unwrap_or_else(|e| e.into_inner());
        guard.take()
    }

    /// Immediately `SIGKILL` any running verification child, reap and join the worker thread, and
    /// atomically restore `p4:/mzd-boot/staged-update.verifying.mzd` back to `STAGED_UPDATE_SRC_REL`.
    pub(crate) fn cancel_and_restore(&mut self) -> bool {
        let Some(mut active) = self.active.take() else {
            return false;
        };
        active.cancel.cancel_and_kill();
        if let Some(h) = active.handle.take() {
            let _ = h.join();
        }
        restore_staged_update_file_to_src(&active.p4_root, &active.verifying_file);
        true
    }
}

impl Drop for StagedUpdateWorker {
    fn drop(&mut self) {
        let _ = self.cancel_and_restore();
    }
}

fn run_worker_verify(
    mzd_boot_bin: &Path,
    bundle_file: &Path,
    check_mzb1: bool,
    cancel: &StagedCancelControl,
    timeout: Duration,
) -> Result<VerifiedUsbBundle, StagedUpdateError> {
    if check_mzb1 {
        let mzb1_out = run_cancellable_command(
            mzd_boot_bin,
            &[OsStr::new("mzb1"), OsStr::new("read")],
            cancel,
            Duration::from_secs(5),
        )?;
        if !mzb1_out.status.success() {
            return Err(StagedUpdateError::unsupported(
                "MZB1 control block on /dev/mmcblk0boot1 is missing or invalid",
            ));
        }
    }
    verify_staged_bundle_file_cancellable(mzd_boot_bin, bundle_file, cancel, timeout)
}

fn read_bounded(mut r: impl Read, max_bytes: usize) -> Result<(Vec<u8>, bool), std::io::Error> {
    let mut out = Vec::new();
    let mut chunk = [0u8; 512];
    let mut truncated = false;
    loop {
        match r.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if out.len() < max_bytes {
                    let keep = n.min(max_bytes - out.len());
                    out.extend_from_slice(&chunk[..keep]);
                    if keep < n {
                        truncated = true;
                    }
                } else {
                    truncated = true;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok((out, truncated))
}

struct CancellableCmdOutput {
    status: ExitStatus,
    stdout: Vec<u8>,
    stdout_truncated: bool,
    stderr: Vec<u8>,
    stderr_truncated: bool,
}

fn run_cancellable_command(
    bin: &Path,
    args: &[&OsStr],
    cancel: &StagedCancelControl,
    timeout: Duration,
) -> Result<CancellableCmdOutput, StagedUpdateError> {
    if cancel.is_cancelled() {
        return Err(StagedUpdateError::blocked(
            "staged update preempted by safety interlock",
        ));
    }
    require_non_symlink_file(bin, "mzd-boot helper", AckStatus::Unsupported)?;

    let mut child = Command::new(bin)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            StagedUpdateError::unsupported(format!("failed to spawn {}: {e}", bin.display()))
        })?;

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();
    let started = Instant::now();

    let (wait_res, stdout_res, stderr_res) = std::thread::scope(|s| {
        let out_handle = s.spawn(move || match stdout_pipe {
            Some(pipe) => read_bounded(pipe, MAX_VERIFY_JSON_BYTES),
            None => Ok((Vec::new(), false)),
        });
        let err_handle = s.spawn(move || match stderr_pipe {
            Some(pipe) => read_bounded(pipe, MAX_VERIFY_STDERR_BYTES),
            None => Ok((Vec::new(), false)),
        });

        let wait_res = wait_child_cancellable(&mut child, cancel, started, timeout);
        let out_res = out_handle
            .join()
            .unwrap_or_else(|_| Ok((Vec::new(), false)));
        let err_res = err_handle
            .join()
            .unwrap_or_else(|_| Ok((Vec::new(), false)));
        (wait_res, out_res, err_res)
    });

    let status = wait_res?;
    let (stdout, stdout_truncated) = stdout_res
        .map_err(|e| StagedUpdateError::bad_request(format!("read helper stdout failed: {e}")))?;
    let (stderr, stderr_truncated) = stderr_res.unwrap_or((Vec::new(), false));
    Ok(CancellableCmdOutput {
        status,
        stdout,
        stdout_truncated,
        stderr,
        stderr_truncated,
    })
}

fn wait_child_cancellable(
    child: &mut Child,
    cancel: &StagedCancelControl,
    started: Instant,
    timeout: Duration,
) -> Result<ExitStatus, StagedUpdateError> {
    {
        let mut guard = cancel.pid_lock.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            drop(guard);
            let _ = child.kill();
            let _ = child.wait();
            return Err(StagedUpdateError::blocked(
                "staged update preempted by safety interlock",
            ));
        }
        *guard = Some(child.id());
    }

    loop {
        let mut guard = cancel.pid_lock.lock().unwrap_or_else(|e| e.into_inner());
        if cancel.is_cancelled() {
            *guard = None;
            drop(guard);
            let _ = child.kill();
            let _ = child.wait();
            return Err(StagedUpdateError::blocked(
                "staged update preempted by safety interlock",
            ));
        }
        if started.elapsed() >= timeout {
            *guard = None;
            drop(guard);
            let _ = child.kill();
            let _ = child.wait();
            return Err(StagedUpdateError::bad_request(format!(
                "staged bundle verification timed out after {} ms",
                timeout.as_millis()
            )));
        }
        match child.try_wait() {
            Ok(Some(status)) => {
                *guard = None;
                return Ok(status);
            }
            Ok(None) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                let slice = remaining.min(Duration::from_millis(CHILD_POLL_SLICE_MS));
                let _ = cancel.cvar.wait_timeout(guard, slice);
            }
            Err(e) => {
                *guard = None;
                drop(guard);
                let _ = child.kill();
                let _ = child.wait();
                return Err(StagedUpdateError::unsupported(format!(
                    "wait failed for staged helper: {e}"
                )));
            }
        }
    }
}

/// Run `<mzd_boot_bin> verify-bundle --bundle <bundle_file> --json` (cancellable + bounded) and
/// require an extractable permanent-install initramfs (`initramfs_install_error == None`).
pub(crate) fn verify_staged_bundle_file_cancellable(
    mzd_boot_bin: &Path,
    bundle_file: &Path,
    cancel: &StagedCancelControl,
    timeout: Duration,
) -> Result<VerifiedUsbBundle, StagedUpdateError> {
    require_non_symlink_mzd_file(bundle_file, "staged .mzd bundle", AckStatus::BadRequest)?;

    let out = run_cancellable_command(
        mzd_boot_bin,
        &[
            OsStr::new("verify-bundle"),
            OsStr::new("--bundle"),
            bundle_file.as_os_str(),
            OsStr::new("--json"),
        ],
        cancel,
        timeout,
    )?;

    if !out.status.success() {
        let raw = String::from_utf8_lossy(&out.stderr);
        let trimmed = raw.trim();
        let detail = if trimmed.is_empty() {
            "(no stderr)".to_owned()
        } else if out.stderr_truncated {
            format!("{trimmed} [truncated]")
        } else {
            trimmed.to_owned()
        };
        return Err(StagedUpdateError::bad_request(format!(
            "staged bundle verification failed (exit={}): {detail}",
            out.status
        )));
    }
    if out.stdout_truncated {
        return Err(StagedUpdateError::bad_request(
            "mzd-boot verify-bundle JSON output exceeded 64 KiB limit",
        ));
    }
    let json_text = std::str::from_utf8(&out.stdout).map_err(|_| {
        StagedUpdateError::bad_request("mzd-boot verify-bundle emitted non-UTF-8 JSON")
    })?;
    let verified = parse_verify_bundle_json(json_text, bundle_file, true).ok_or_else(|| {
        StagedUpdateError::bad_request("mzd-boot verify-bundle returned invalid or non-OK report")
    })?;
    if verified.initramfs_rel_path.is_none() {
        return Err(StagedUpdateError::bad_request(
            "staged .mzd bundle is missing required initramfs artifact",
        ));
    }
    if let Some(ref install_err) = verified.initramfs_install_error {
        return Err(StagedUpdateError::bad_request(format!(
            "staged .mzd bundle initramfs cannot be installed: {install_err}"
        )));
    }
    if cancel.is_cancelled() {
        return Err(StagedUpdateError::blocked(
            "staged update preempted by safety interlock",
        ));
    }
    Ok(verified)
}
