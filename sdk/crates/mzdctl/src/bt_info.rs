// SPDX-License-Identifier: GPL-3.0-or-later
//! Zero-dependency Bluetooth adapter and paired-device snapshot (`mzdctl bt info` / `mzdctl bt-info`).
//!
//! Reads the connect-burst `HalEvent::Bluetooth` (`0x000C`) cached in RAM by `mzdd` over
//! `/run/mzd/hal.sock` (zero HCI air probes, zero D-Bus traffic, zero `serde`, zero LinkKeys)
//! while completing a zero-side-effect `HalCommand::Ping` (`0x016A`) ACK handshake so `mzdd`
//! classifies this transient CLI connection as a utility peer (never incrementing
//! `consec_crashes_without_ready` when no Guest is connected). On Linux it also enriches the
//! snapshot with a read-only kernel `AF_BLUETOOTH` MGMT `MGMT_OP_READ_INFO` (`0x0004`) query
//! for `hci0` (`BD_ADDR`, 24-bit Class of Device, `Powered`, `Connectable`, `FastConnectable`).

use crate::fmt::{format_bt_devices_json, json_escape, opt_json_str};
use crate::{
    connect_hal_nonblocking, is_skippable_forward_compat, poll_hal_readable, write_stdout_checked,
};
use mzd_protocol::{
    AckStatus, BluetoothDevice, HalClient, HalCommand, HalEvent, HalFrame, ProtocolError,
};
use std::fmt::Write as _;
use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

#[cfg(any(target_os = "linux", test))]
const MGMT_HDR_SIZE: usize = 6;
#[cfg(any(target_os = "linux", test))]
const MGMT_OP_READ_INFO: u16 = 0x0004;
#[cfg(any(target_os = "linux", test))]
const MGMT_EV_CMD_COMPLETE: u16 = 0x0001;
#[cfg(any(target_os = "linux", test))]
const MGMT_EV_CMD_STATUS: u16 = 0x0002;
#[cfg(any(target_os = "linux", test))]
const MGMT_STATUS_SUCCESS: u8 = 0x00;

/// Linux `include/net/bluetooth/mgmt.h` controller setting bits (`current_settings`).
pub(crate) const MGMT_SETTING_POWERED: u32 = 1 << 0;
pub(crate) const MGMT_SETTING_CONNECTABLE: u32 = 1 << 1;
pub(crate) const MGMT_SETTING_FAST_CONNECTABLE: u32 = 1 << 2;
#[cfg(test)]
pub(crate) const MGMT_SETTING_DISCOVERABLE: u32 = 1 << 3;

/// Kernel Bluetooth controller metadata returned by read-only `MGMT_OP_READ_INFO (0x0004)`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BtControllerMgmtInfo {
    pub address: String,
    pub class_of_device: u32,
    pub current_settings: u32,
}

impl BtControllerMgmtInfo {
    pub(crate) const fn powered(&self) -> bool {
        (self.current_settings & MGMT_SETTING_POWERED) != 0
    }

    pub(crate) const fn connectable(&self) -> bool {
        (self.current_settings & MGMT_SETTING_CONNECTABLE) != 0
    }

    pub(crate) const fn fast_connectable(&self) -> bool {
        (self.current_settings & MGMT_SETTING_FAST_CONNECTABLE) != 0
    }

    #[cfg(test)]
    pub(crate) const fn discoverable(&self) -> bool {
        (self.current_settings & MGMT_SETTING_DISCOVERABLE) != 0
    }
}

/// Decoded Bluetooth diagnostic snapshot (strictly zero LinkKeys or secrets).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BtInfoSnapshot {
    pub controller: Option<BtControllerMgmtInfo>,
    pub adapter_name: String,
    pub bt_ready: bool,
    pub discoverable: bool,
    pub remaining_s: u16,
    pub pairable: bool,
    pub fault: Option<String>,
    pub devices: Vec<BluetoothDevice>,
}

/// Parse a Linux `struct mgmt_rp_read_info` payload (`>= 20` bytes) returned by `MGMT_OP_READ_INFO`.
///
/// Layout (`include/net/bluetooth/mgmt.h`):
/// `bdaddr[6]` (LE) + `version[1]` + `manufacturer[2]` + `supported_settings[4]` +
/// `current_settings[4]` + `dev_class[3]` (LSB-first: minor, major, service).
#[cfg(any(target_os = "linux", test))]
pub(crate) fn parse_mgmt_read_info_reply(data: &[u8]) -> Option<BtControllerMgmtInfo> {
    if data.len() < 20 {
        return None;
    }
    let bd = &data[0..6];
    if bd.iter().all(|&b| b == 0) {
        return None;
    }
    let address = format!(
        "{:02X}:{:02X}:{:02X}:{:02X}:{:02X}:{:02X}",
        bd[5], bd[4], bd[3], bd[2], bd[1], bd[0]
    );
    let current_settings = u32::from_le_bytes([data[13], data[14], data[15], data[16]]);
    let class_of_device = ((data[19] as u32) << 16) | ((data[18] as u32) << 8) | (data[17] as u32);
    Some(BtControllerMgmtInfo {
        address,
        class_of_device,
        current_settings,
    })
}

/// Match a raw kernel MGMT frame against `MGMT_OP_READ_INFO (0x0004)` for `expected_index`.
#[cfg(any(target_os = "linux", test))]
pub(crate) fn decode_mgmt_read_info_frame(
    raw: &[u8],
    expected_index: u16,
) -> Option<Result<BtControllerMgmtInfo, u8>> {
    if raw.len() < MGMT_HDR_SIZE {
        return None;
    }
    let event = u16::from_le_bytes([raw[0], raw[1]]);
    let index = u16::from_le_bytes([raw[2], raw[3]]);
    let param_len = u16::from_le_bytes([raw[4], raw[5]]) as usize;
    if index != expected_index || raw.len() < MGMT_HDR_SIZE + param_len || param_len < 3 {
        return None;
    }
    let params = &raw[MGMT_HDR_SIZE..MGMT_HDR_SIZE + param_len];
    let cmd_op = u16::from_le_bytes([params[0], params[1]]);
    if cmd_op != MGMT_OP_READ_INFO {
        return None;
    }
    let status = params[2];
    match event {
        MGMT_EV_CMD_COMPLETE => {
            if status != MGMT_STATUS_SUCCESS {
                return Some(Err(status));
            }
            parse_mgmt_read_info_reply(&params[3..])
                .map(Ok)
                .or(Some(Err(0x03)))
        }
        MGMT_EV_CMD_STATUS => Some(Err(status)),
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn write_mgmt_cmd_eintr(fd: libc::c_int, cmd: &[u8; MGMT_HDR_SIZE]) -> bool {
    loop {
        // SAFETY: `cmd` is a valid 6-byte stack buffer; `fd` is an open bound MGMT socket.
        let wr = unsafe { libc::write(fd, cmd.as_ptr().cast::<libc::c_void>(), cmd.len()) };
        if wr < 0 {
            if io::Error::last_os_error().kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return false;
        }
        // Linux `hci_mgmt_cmd()` returns either `cmd.len()` or `0` (early-queued CMD_STATUS).
        return wr == 0 || wr == cmd.len() as isize;
    }
}

#[cfg(target_os = "linux")]
fn probe_linux_hci0_mgmt_info(timeout: Duration) -> Option<BtControllerMgmtInfo> {
    const AF_BLUETOOTH: libc::c_int = 31;
    const BTPROTO_HCI: libc::c_int = 1;
    const HCI_DEV_NONE: u16 = 0xffff;
    const HCI_CHANNEL_CONTROL: u16 = 3;

    #[repr(C)]
    struct SockAddrHci {
        hci_family: u16,
        hci_dev: u16,
        hci_channel: u16,
    }

    struct FdGuard(libc::c_int);
    impl Drop for FdGuard {
        fn drop(&mut self) {
            // SAFETY: `self.0` is an owned descriptor returned by `socket(2)`.
            unsafe {
                libc::close(self.0);
            }
        }
    }

    // SAFETY: Standard Linux `AF_BLUETOOTH` non-blocking CLOEXEC control socket creation.
    let fd = unsafe {
        libc::socket(
            AF_BLUETOOTH,
            libc::SOCK_RAW | libc::SOCK_CLOEXEC | libc::SOCK_NONBLOCK,
            BTPROTO_HCI,
        )
    };
    if fd < 0 {
        return None;
    }
    let _guard = FdGuard(fd);

    let addr = SockAddrHci {
        hci_family: AF_BLUETOOTH as u16,
        hci_dev: HCI_DEV_NONE,
        hci_channel: HCI_CHANNEL_CONTROL,
    };
    // SAFETY: `addr` is a valid `sockaddr_hci` initialized with exact byte size.
    let bind_rc = unsafe {
        libc::bind(
            fd,
            (&addr as *const SockAddrHci).cast::<libc::sockaddr>(),
            std::mem::size_of::<SockAddrHci>() as libc::socklen_t,
        )
    };
    if bind_rc < 0 {
        return None;
    }

    // `MGMT_OP_READ_INFO (0x0004)`, `hci_index = 0`, `param_len = 0`.
    let cmd: [u8; MGMT_HDR_SIZE] = [0x04, 0x00, 0x00, 0x00, 0x00, 0x00];
    if !write_mgmt_cmd_eintr(fd, &cmd) {
        return None;
    }

    let mgmt_timeout = timeout.min(Duration::from_millis(250));
    let deadline = Instant::now() + mgmt_timeout;
    let mut buf = [0u8; 512];
    while poll_hal_readable(fd, deadline, mgmt_timeout, "HCI MGMT info").is_ok() {
        // SAFETY: `buf` is a writable 512-byte buffer; `fd` is open and non-blocking.
        let n = unsafe { libc::read(fd, buf.as_mut_ptr().cast::<libc::c_void>(), buf.len()) };
        if n < 0 {
            let kind = io::Error::last_os_error().kind();
            if kind == io::ErrorKind::WouldBlock || kind == io::ErrorKind::Interrupted {
                continue;
            }
            return None;
        }
        if n == 0 {
            return None;
        }
        if let Some(res) = decode_mgmt_read_info_frame(&buf[..n as usize], 0) {
            return res.ok();
        }
    }
    None
}

#[cfg(not(target_os = "linux"))]
fn probe_linux_hci0_mgmt_info(_timeout: Duration) -> Option<BtControllerMgmtInfo> {
    None
}

/// Format a [`BtInfoSnapshot`] as human-readable text suitable for diagnostic logs and operators.
pub(crate) fn format_bt_info_text(snap: &BtInfoSnapshot) -> String {
    let mut out = String::new();
    let ctrl = snap
        .controller
        .as_ref()
        .map(|c| c.address.as_str())
        .unwrap_or("unknown");
    let _ = writeln!(out, "Controller {ctrl}");
    let _ = writeln!(out, "  Adapter: {}", snap.adapter_name);
    if let Some(ref c) = snap.controller {
        let _ = writeln!(out, "  Class: 0x{:08x}", c.class_of_device);
        let _ = writeln!(out, "  Powered: {}", yes_no(c.powered()));
        let _ = writeln!(out, "  Connectable: {}", yes_no(c.connectable()));
        let _ = writeln!(out, "  FastConnectable: {}", yes_no(c.fast_connectable()));
    }
    let _ = writeln!(out, "  Ready: {}", yes_no(snap.bt_ready));
    let _ = writeln!(
        out,
        "  Discoverable: {} ({}s)",
        yes_no(snap.discoverable),
        snap.remaining_s
    );
    let _ = writeln!(out, "  Pairable: {}", yes_no(snap.pairable));
    if let Some(ref fault) = snap.fault {
        let _ = writeln!(out, "  Fault: {fault}");
    }
    let _ = writeln!(out, "  Paired devices: {}", snap.devices.len());
    for dev in &snap.devices {
        let _ = writeln!(out, "Device {} {}", dev.address, dev.name);
        let _ = writeln!(out, "  Paired: yes");
        let _ = writeln!(out, "  Connected: {}", yes_no(dev.connected));
        let _ = writeln!(out, "  Connecting: {}", yes_no(dev.connecting));
    }
    out
}

/// Format a [`BtInfoSnapshot`] as compact RFC-8259 JSON without `serde`.
pub(crate) fn format_bt_info_json(snap: &BtInfoSnapshot) -> String {
    let addr = snap.controller.as_ref().map(|c| c.address.clone());
    let cod = snap
        .controller
        .as_ref()
        .map(|c| format!("0x{:08x}", c.class_of_device));
    let powered = snap.controller.as_ref().map(BtControllerMgmtInfo::powered);
    let connectable = snap
        .controller
        .as_ref()
        .map(BtControllerMgmtInfo::connectable);
    let fast_connectable = snap
        .controller
        .as_ref()
        .map(BtControllerMgmtInfo::fast_connectable);
    format!(
        "{{\"adapter_address\":{},\"adapter_name\":{},\"class_of_device\":{},\"powered\":{},\"connectable\":{},\"fast_connectable\":{},\"bt_ready\":{},\"discoverable\":{},\"remaining_s\":{},\"pairable\":{},\"fault\":{},\"devices\":{}}}",
        opt_json_str(&addr),
        json_escape(&snap.adapter_name),
        opt_json_str(&cod),
        opt_json_bool(powered),
        opt_json_bool(connectable),
        opt_json_bool(fast_connectable),
        snap.bt_ready,
        snap.discoverable,
        snap.remaining_s,
        snap.pairable,
        opt_json_str(&snap.fault),
        format_bt_devices_json(&snap.devices),
    )
}

const fn yes_no(v: bool) -> &'static str {
    if v {
        "yes"
    } else {
        "no"
    }
}

const fn opt_json_bool(v: Option<bool>) -> &'static str {
    match v {
        Some(true) => "true",
        Some(false) => "false",
        None => "null",
    }
}

/// Connect to `hal.sock`, read `mzdd`'s cached connect-burst `HalEvent::Bluetooth` snapshot,
/// enrich it with read-only Linux MGMT controller metadata when available, and print text or JSON.
pub(crate) fn run_bt_info<W: Write>(
    run_dir: &Path,
    timeout: Duration,
    json: bool,
    stdout: &mut W,
) -> Result<(), String> {
    run_bt_info_inner(run_dir, timeout, json, stdout, || {
        probe_linux_hci0_mgmt_info(timeout)
    })
}

#[cfg(test)]
pub(crate) fn run_bt_info_with_controller<W: Write>(
    run_dir: &Path,
    controller: Option<BtControllerMgmtInfo>,
    timeout: Duration,
    json: bool,
    stdout: &mut W,
) -> Result<(), String> {
    run_bt_info_inner(run_dir, timeout, json, stdout, move || controller)
}

fn drain_bt_frames(
    client: &mut HalClient,
    req_id: u32,
    bt: &mut Option<BtInfoSnapshot>,
    ack_seen: &mut bool,
) -> Result<(), String> {
    loop {
        if *ack_seen && bt.is_some() {
            return Ok(());
        }
        match client.try_recv() {
            Ok(Some(HalFrame::Event(HalEvent::Bluetooth {
                adapter_name,
                discoverable,
                remaining_s,
                pairable,
                bt_ready,
                devices,
                fault,
            }))) => {
                *bt = Some(BtInfoSnapshot {
                    controller: None,
                    adapter_name,
                    bt_ready,
                    discoverable,
                    remaining_s,
                    pairable,
                    fault,
                    devices,
                });
            }
            Ok(Some(HalFrame::Ack { id, ack }))
                if (id == req_id && ack.status == AckStatus::Ok)
                    || (ack.status == AckStatus::UnknownOpcode && (id == req_id || id == 0)) =>
            {
                *ack_seen = true;
            }
            Ok(Some(HalFrame::Ack { id, ack })) if id == req_id => {
                return Err(format!(
                    "utility ping rejected ({:?}: {})",
                    ack.status, ack.detail
                ));
            }
            Ok(Some(_)) => {}
            Ok(None) => return Ok(()),
            Err(ref e) if is_skippable_forward_compat(e) => continue,
            Err(ProtocolError::Io(e)) if e.kind() == io::ErrorKind::UnexpectedEof => {
                return Err("hal.sock closed before Bluetooth snapshot arrived".to_string());
            }
            Err(e) => return Err(format!("hal.sock recv failed: {e}")),
        }
    }
}

fn run_bt_info_inner<W: Write>(
    run_dir: &Path,
    timeout: Duration,
    json: bool,
    stdout: &mut W,
    probe_controller: impl FnOnce() -> Option<BtControllerMgmtInfo>,
) -> Result<(), String> {
    let mut client = connect_hal_nonblocking(run_dir)?;

    // Identify as a read-only utility peer before disconnecting so `mzdd` sets
    // `sent_utility_cmd = true` and never counts `mzdctl bt info` as a crashed unready Guest
    // when no primary Guest is connected. Older `mzdd` builds reply `Ack(UnknownOpcode, id=0)`.
    let req_id: u32 = 1;
    client
        .send_cmd(req_id, true, HalCommand::Ping)
        .map_err(|e| format!("failed to send utility ping command: {e}"))?;

    let deadline = Instant::now() + timeout;
    let mut bt: Option<BtInfoSnapshot> = None;
    let mut ack_seen = false;
    loop {
        drain_bt_frames(&mut client, req_id, &mut bt, &mut ack_seen)?;
        if ack_seen {
            if let Some(mut snap) = bt.take() {
                snap.controller = probe_controller();
                return write_stdout_checked(stdout, |w| {
                    if json {
                        writeln!(w, "{}", format_bt_info_json(&snap))
                    } else {
                        write!(w, "{}", format_bt_info_text(&snap))
                    }
                });
            }
        }
        poll_hal_readable(client.raw_fd(), deadline, timeout, "Bluetooth snapshot")?;
    }
}
