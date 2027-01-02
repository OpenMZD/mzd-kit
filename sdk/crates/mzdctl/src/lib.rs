// SPDX-License-Identifier: GPL-3.0-or-later
//! `mzdctl` — Zero-bloat CLI for `/run/mzd/{state.shm,input.sock,hal.sock}`.

mod bt_info;
mod cli;
mod fmt;

use bt_info::run_bt_info;
use cli::{parse_args, usage_text, Action, ParsedCli};
use fmt::{
    ack_status_name, format_ack_json, format_ack_text, format_hal_frame_json,
    format_hal_frame_text, format_input_event_json, format_input_event_text, format_status_json,
    format_status_text, json_escape,
};
use mzd_protocol::{
    endpoint_path, runtime_dir, AckStatus, HalAck, HalClient, HalCommand, HalEvent, HalFrame,
    InputClient, ProtocolError, StateShmReader, HAL_SOCK_FILE, INPUT_SOCK_FILE, STATE_SHM_FILE,
};
use std::io::{self, Write};
use std::os::unix::io::RawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

static STOP_REQUESTED: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_stop_signal(_sig: libc::c_int) {
    STOP_REQUESTED.store(true, Ordering::SeqCst);
}

fn install_signal_handlers() {
    STOP_REQUESTED.store(false, Ordering::SeqCst);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_stop_signal as *const () as usize;
        libc::sigemptyset(&mut sa.sa_mask);
        sa.sa_flags = 0; // omit SA_RESTART so poll() returns EINTR promptly
        let _ = libc::sigaction(libc::SIGINT, &sa, std::ptr::null_mut());
        let _ = libc::sigaction(libc::SIGTERM, &sa, std::ptr::null_mut());
    }
}

/// Execute `mzdctl` for a CLI argument slice, returning a POSIX exit code (`0` = ok, `1` = runtime, `2` = usage).
pub fn run_from_args<W1: Write, W2: Write>(
    args: &[String],
    stdout: &mut W1,
    stderr: &mut W2,
) -> u8 {
    let parsed = match parse_args(args) {
        Ok(p) => p,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            return 2;
        }
    };
    match execute(&parsed, stdout, stderr) {
        Ok(()) => 0,
        Err(e) => {
            let _ = writeln!(stderr, "error: {e}");
            1
        }
    }
}

pub(crate) fn connect_hal_nonblocking(run_dir: &Path) -> Result<HalClient, String> {
    let path = endpoint_path(run_dir, HAL_SOCK_FILE);
    let client = HalClient::connect(&path)
        .map_err(|e| format!("failed to connect to {}: {e}", path.display()))?;
    client
        .set_nonblocking(true)
        .map_err(|e| format!("failed to set hal.sock non-blocking: {e}"))?;
    Ok(client)
}

pub(crate) fn poll_hal_readable(
    fd: RawFd,
    deadline: Instant,
    timeout: Duration,
    waiting_for: &str,
) -> Result<(), String> {
    loop {
        let rem = deadline.saturating_duration_since(Instant::now());
        if rem.is_zero() {
            return Err(format!(
                "timed out after {} ms waiting for {waiting_for}",
                timeout.as_millis()
            ));
        }
        let rem_ms = rem.as_millis().min(250) as libc::c_int;
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        // SAFETY: `pfd` references a valid stack `pollfd` with an open `hal.sock` descriptor.
        let rc = unsafe { libc::poll(&mut pfd, 1, rem_ms.max(1)) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll(hal.sock) failed: {err}"));
        }
        if rc == 0 {
            continue;
        }
        if (pfd.revents & libc::POLLIN) != 0 {
            return Ok(());
        }
        if (pfd.revents & (libc::POLLERR | libc::POLLHUP | libc::POLLNVAL)) != 0 {
            return Err(format!(
                "hal.sock closed before {waiting_for} arrived (revents=0x{:x})",
                pfd.revents
            ));
        }
    }
}

pub(crate) fn write_stdout_checked<W: Write>(
    stdout: &mut W,
    write_op: impl FnOnce(&mut W) -> io::Result<()>,
) -> Result<(), String> {
    match write_op(stdout) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        Err(e) => Err(format!("stdout write failed: {e}")),
    }
}

fn is_skippable_forward_compat(err: &ProtocolError) -> bool {
    matches!(
        err,
        ProtocolError::InvalidField(_) | ProtocolError::UnknownOpcode(_) | ProtocolError::Tlv(_)
    )
}

fn resolve_run_dir(cli: &ParsedCli) -> PathBuf {
    cli.run_dir.clone().unwrap_or_else(runtime_dir)
}

fn execute<W1: Write, W2: Write>(
    cli: &ParsedCli,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<(), String> {
    let run_dir = || resolve_run_dir(cli);
    let timeout = Duration::from_millis(cli.timeout_ms);
    match &cli.action {
        Action::Help => write_stdout_checked(stdout, |w| write!(w, "{}", usage_text())),
        Action::Version => write_stdout_checked(stdout, |w| {
            writeln!(w, "mzdctl {}", env!("CARGO_PKG_VERSION"))
        }),
        Action::Status => run_status(&run_dir(), cli.json, stdout),
        Action::Diag => run_diag(&run_dir(), timeout, cli.json, stdout),
        Action::BtInfo => run_bt_info(&run_dir(), timeout, cli.json, stdout),
        Action::Watch { hal, input, count } => {
            install_signal_handlers();
            run_watch(&run_dir(), *hal, *input, *count, cli.json, stdout, stderr)
        }
        Action::Command(cmd) => run_command(&run_dir(), cmd, timeout, cli.json, stdout),
    }
}

/// Read the 64-byte `state.shm` seqlock snapshot (`< 50 ns`) and format it.
fn run_status<W: Write>(run_dir: &Path, json: bool, stdout: &mut W) -> Result<(), String> {
    let path = endpoint_path(run_dir, STATE_SHM_FILE);
    let reader = StateShmReader::open(&path)
        .map_err(|e| format!("failed to open {}: {e}", path.display()))?;
    let snap = reader
        .try_read()
        .ok_or_else(|| format!("{} is uninitialized or invalid MZDS header", path.display()))?;
    write_stdout_checked(stdout, |w| {
        if json {
            writeln!(w, "{}", format_status_json(&snap))
        } else {
            write!(w, "{}", format_status_text(&snap))
        }
    })
}

/// Request and print `mzdd`'s bounded 64 KiB in-memory flight recorder (`CmdDumpFlightRecorder`).
fn run_diag<W: Write>(
    run_dir: &Path,
    timeout: Duration,
    json: bool,
    stdout: &mut W,
) -> Result<(), String> {
    let mut client = connect_hal_nonblocking(run_dir)?;
    let req_id: u32 = 1;
    client
        .send_cmd(req_id, true, HalCommand::DumpFlightRecorder)
        .map_err(|e| format!("failed to send DumpFlightRecorder: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut chunks: Vec<(u16, String)> = Vec::new();
    let mut total_entries = 0u32;
    let mut dropped_entries = 0u32;

    loop {
        loop {
            match client.try_recv() {
                Ok(Some(HalFrame::Event(HalEvent::FlightRecorder {
                    chunk_index,
                    total_entries: tot,
                    dropped_entries: drp,
                    text,
                    ..
                }))) => {
                    total_entries = tot;
                    dropped_entries = drp;
                    chunks.push((chunk_index, text));
                }
                Ok(Some(HalFrame::Ack { id, ack })) if id == req_id => {
                    if ack.status != AckStatus::Ok {
                        return Err(format!(
                            "diag rejected ({}: {})",
                            ack_status_name(ack.status),
                            ack.detail
                        ));
                    }
                    chunks.sort_by_key(|(idx, _)| *idx);
                    let full: String = chunks.into_iter().map(|(_, t)| t).collect();
                    return write_stdout_checked(stdout, |w| {
                        if json {
                            writeln!(
                                w,
                                "{{\"total_entries\":{total_entries},\"dropped_entries\":{dropped_entries},\"log\":{}}}",
                                json_escape(&full)
                            )
                        } else {
                            writeln!(
                                w,
                                "# mzdd flight recorder (total_entries={total_entries} dropped_entries={dropped_entries})"
                            )?;
                            write!(w, "{full}")
                        }
                    });
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ref e) if is_skippable_forward_compat(e) => continue,
                Err(e) => return Err(format!("hal.sock recv failed: {e}")),
            }
        }
        poll_hal_readable(client.raw_fd(), deadline, timeout, "flight recorder dump")?;
    }
}

/// Send one command over `hal.sock` (`want_ack = true`) and wait for its matching `Ack`.
fn run_command<W: Write>(
    run_dir: &Path,
    cmd: &HalCommand,
    timeout: Duration,
    json: bool,
    stdout: &mut W,
) -> Result<(), String> {
    let mut client = connect_hal_nonblocking(run_dir)?;
    let id = 1u32;
    let ack = send_and_wait_ack(&mut client, id, cmd.clone(), timeout)?;
    write_stdout_checked(stdout, |w| {
        if json {
            writeln!(w, "{}", format_ack_json(id, &ack))
        } else {
            writeln!(w, "{}", format_ack_text(id, &ack))
        }
    })?;
    if ack.status != AckStatus::Ok {
        let reason = if ack.detail.is_empty() {
            ack_status_name(ack.status).to_string()
        } else {
            format!("{}: {}", ack_status_name(ack.status), ack.detail)
        };
        return Err(format!("command rejected ({reason})"));
    }
    Ok(())
}

/// Send `cmd` with `want_ack = true` and poll until the matching `HalFrame::Ack { id, .. }` arrives,
/// skipping any connect-burst `Hello` / `Event` / forward-compat frames.
fn send_and_wait_ack(
    client: &mut HalClient,
    id: u32,
    cmd: HalCommand,
    timeout: Duration,
) -> Result<HalAck, String> {
    client
        .send_cmd(id, true, cmd)
        .map_err(|e| format!("failed to send HAL command: {e}"))?;

    let deadline = Instant::now() + timeout;
    let waiting_for = format!("HAL ack id={id}");
    loop {
        loop {
            match client.try_recv() {
                Ok(Some(HalFrame::Ack { id: ack_id, ack })) if ack_id == id => return Ok(ack),
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(ref e) if is_skippable_forward_compat(e) => continue,
                Err(e) => return Err(format!("hal.sock recv failed: {e}")),
            }
        }
        poll_hal_readable(client.raw_fd(), deadline, timeout, &waiting_for)?;
    }
}

/// Stream decoded frames from `hal.sock` and/or `input.sock` using zero-spin `poll()`.
fn run_watch<W1: Write, W2: Write>(
    run_dir: &Path,
    want_hal: bool,
    want_input: bool,
    limit: Option<usize>,
    json: bool,
    stdout: &mut W1,
    stderr: &mut W2,
) -> Result<(), String> {
    let mut hal_client = if want_hal {
        match connect_hal_nonblocking(run_dir) {
            Ok(cli) => {
                // Identify as a read-only utility peer so disconnecting `watch` with 0 Guests
                // connected never increments Guest crash-loop recovery (`want_ack = false` avoids
                // injecting an Ack line into watch stdout).
                cli.send_cmd(0, false, HalCommand::Ping)
                    .map_err(|e| format!("failed to send utility ping on hal.sock: {e}"))?;
                Some(cli)
            }
            Err(e) => {
                if !want_input {
                    return Err(e);
                }
                let _ = writeln!(stderr, "warn: skipping hal.sock ({e})");
                None
            }
        }
    } else {
        None
    };

    let mut input_client = if want_input {
        let path = endpoint_path(run_dir, INPUT_SOCK_FILE);
        match InputClient::connect(&path) {
            Ok(cli) => Some(cli),
            Err(e) => {
                if hal_client.is_none() {
                    return Err(format!("failed to connect to {}: {e}", path.display()));
                }
                let _ = writeln!(stderr, "warn: skipping {} ({e})", path.display());
                None
            }
        }
    } else {
        None
    };

    if hal_client.is_none() && input_client.is_none() {
        return Err(format!(
            "no watchable sockets available in {}",
            run_dir.display()
        ));
    }

    let mut emitted: usize = 0;

    while !STOP_REQUESTED.load(Ordering::SeqCst) {
        if limit.is_some_and(|max| emitted >= max) {
            break;
        }
        if let Some(hal) = hal_client.as_mut() {
            match drain_hal(hal, limit, &mut emitted, json, stdout)? {
                DrainOutcome::Continue => {}
                DrainOutcome::Eof => hal_client = None,
                DrainOutcome::BrokenPipe => return Ok(()),
            }
        }
        if limit.is_some_and(|max| emitted >= max) {
            break;
        }
        if let Some(inp) = input_client.as_mut() {
            match drain_input(inp, limit, &mut emitted, json, stdout)? {
                DrainOutcome::Continue => {}
                DrainOutcome::Eof => input_client = None,
                DrainOutcome::BrokenPipe => return Ok(()),
            }
        }
        if limit.is_some_and(|max| emitted >= max)
            || (hal_client.is_none() && input_client.is_none())
        {
            break;
        }

        let mut pfds = [make_pollfd(-1); 2];
        let mut nfds = 0usize;
        if let Some(hal) = hal_client.as_ref() {
            pfds[nfds] = make_pollfd(hal.raw_fd());
            nfds += 1;
        }
        if let Some(inp) = input_client.as_ref() {
            pfds[nfds] = make_pollfd(inp.raw_fd());
            nfds += 1;
        }

        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), nfds as libc::nfds_t, 250) };
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(format!("poll() failed: {err}"));
        }
        if pfds[..nfds]
            .iter()
            .any(|p| (p.revents & libc::POLLNVAL) != 0)
        {
            break;
        }
    }

    write_stdout_checked(stdout, Write::flush)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DrainOutcome {
    Continue,
    Eof,
    BrokenPipe,
}

fn write_watch_line<W: Write>(stdout: &mut W, line: &str) -> Result<bool, String> {
    match writeln!(stdout, "{line}").and_then(|()| stdout.flush()) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Ok(false),
        Err(e) => Err(format!("stdout write failed: {e}")),
    }
}

fn make_pollfd(fd: RawFd) -> libc::pollfd {
    libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    }
}

fn drain_hal<W: Write>(
    hal: &mut HalClient,
    limit: Option<usize>,
    emitted: &mut usize,
    json: bool,
    stdout: &mut W,
) -> Result<DrainOutcome, String> {
    loop {
        if limit.is_some_and(|max| *emitted >= max) {
            return Ok(DrainOutcome::Continue);
        }
        match hal.try_recv() {
            Ok(Some(HalFrame::Ack { id: 0, ref ack }))
                if ack.status == AckStatus::UnknownOpcode =>
            {
                // Older `mzdd` builds reply `Ack(UnknownOpcode, id=0)` to the utility `CmdPing`
                // handshake; suppress it so `watch` output remains pure event frames.
                continue;
            }
            Ok(Some(frame)) => {
                let line = if json {
                    format_hal_frame_json(&frame)
                } else {
                    format_hal_frame_text(&frame)
                };
                if !write_watch_line(stdout, &line)? {
                    return Ok(DrainOutcome::BrokenPipe);
                }
                *emitted += 1;
            }
            Ok(None) => return Ok(DrainOutcome::Continue),
            Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Ok(DrainOutcome::Eof);
            }
            Err(e) => return Err(format!("hal.sock decode error: {e}")),
        }
    }
}

fn drain_input<W: Write>(
    inp: &mut InputClient,
    limit: Option<usize>,
    emitted: &mut usize,
    json: bool,
    stdout: &mut W,
) -> Result<DrainOutcome, String> {
    loop {
        if limit.is_some_and(|max| *emitted >= max) {
            return Ok(DrainOutcome::Continue);
        }
        match inp.try_recv() {
            Ok(Some(ev)) => {
                let line = if json {
                    format_input_event_json(&ev)
                } else {
                    format_input_event_text(&ev)
                };
                if !write_watch_line(stdout, &line)? {
                    return Ok(DrainOutcome::BrokenPipe);
                }
                *emitted += 1;
            }
            Ok(None) => return Ok(DrainOutcome::Continue),
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof => return Ok(DrainOutcome::Eof),
            Err(e) => return Err(format!("input.sock read error: {e}")),
        }
    }
}

#[cfg(test)]
mod tests;
