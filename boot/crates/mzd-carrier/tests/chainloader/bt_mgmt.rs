// SPDX-License-Identifier: GPL-3.0-or-later
//! `bt_mgmt` integration tests for `mzd-carrier`.

use mzd_carrier::bt_mgmt::{
    BdAddr, BtMgmtError, ControllerProbe, ControllerSettingsUpdate, MGMT_EV_CMD_COMPLETE,
    MGMT_EV_CMD_STATUS, MGMT_EV_INDEX_ADDED, MGMT_EV_UNCONF_INDEX_ADDED, MGMT_OP_READ_CONFIG_INFO,
    MGMT_OP_READ_INFO, MGMT_OP_SET_CONNECTABLE, MGMT_OP_SET_FAST_CONNECTABLE, MGMT_OP_SET_POWERED,
    MGMT_OP_SET_PUBLIC_ADDRESS, MGMT_OPTION_PUBLIC_ADDRESS, MGMT_SETTING_CONNECTABLE,
    MGMT_SETTING_FAST_CONNECTABLE, MGMT_SETTING_POWERED, MGMT_STATUS_INVALID_INDEX,
    MGMT_STATUS_REJECTED, MGMT_STATUS_SUCCESS, MgmtFrame, MgmtTransport, apply_controller_settings,
    decode_mgmt_frame, encode_mgmt_cmd, ensure_public_address, validate_mgmt_write_len,
    wait_for_controller,
};
use std::collections::VecDeque;
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Default)]
struct MockMgmtTransport {
    sent: Vec<(u16, u16, Vec<u8>)>,
    rx: VecDeque<Option<MgmtFrame>>,
}

impl MockMgmtTransport {
    fn push_cmd_complete(&mut self, index: u16, opcode: u16, status: u8, data: &[u8]) {
        let mut params = Vec::with_capacity(3 + data.len());
        params.extend_from_slice(&opcode.to_le_bytes());
        params.push(status);
        params.extend_from_slice(data);
        self.rx.push_back(Some(MgmtFrame {
            event: MGMT_EV_CMD_COMPLETE,
            index,
            params,
        }));
    }

    fn push_cmd_status(&mut self, index: u16, opcode: u16, status: u8) {
        let mut params = Vec::with_capacity(3);
        params.extend_from_slice(&opcode.to_le_bytes());
        params.push(status);
        self.rx.push_back(Some(MgmtFrame {
            event: MGMT_EV_CMD_STATUS,
            index,
            params,
        }));
    }

    fn push_event(&mut self, event: u16, index: u16, params: &[u8]) {
        self.rx.push_back(Some(MgmtFrame {
            event,
            index,
            params: params.to_vec(),
        }));
    }

    fn push_timeout(&mut self) {
        self.rx.push_back(None);
    }

    fn read_info_payload(addr: BdAddr, supported: u32, current: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(17);
        out.extend_from_slice(&addr.to_wire_le());
        out.push(0x06);
        out.extend_from_slice(&0x000du16.to_le_bytes());
        out.extend_from_slice(&supported.to_le_bytes());
        out.extend_from_slice(&current.to_le_bytes());
        out
    }

    fn read_config_info_payload(supported_opts: u32, missing_opts: u32) -> Vec<u8> {
        let mut out = Vec::with_capacity(10);
        out.extend_from_slice(&0x000du16.to_le_bytes());
        out.extend_from_slice(&supported_opts.to_le_bytes());
        out.extend_from_slice(&missing_opts.to_le_bytes());
        out
    }
}

impl MgmtTransport for MockMgmtTransport {
    fn send_cmd(&mut self, opcode: u16, index: u16, params: &[u8]) -> Result<(), BtMgmtError> {
        let _ = encode_mgmt_cmd(opcode, index, params)?;
        self.sent.push((opcode, index, params.to_vec()));
        Ok(())
    }

    fn recv_frame(&mut self, _timeout: Duration) -> Result<Option<MgmtFrame>, BtMgmtError> {
        Ok(self.rx.pop_front().flatten())
    }
}

fn assert_bt_addr_cli_validation_errors() {
    let bin = env!("CARGO_BIN_EXE_mzd-carrier");
    for bad_args in [
        &["bt-addr", "00:00:00:00:00:00"][..],
        &["bt-addr", "--set", "not-a-mac"][..],
        &["bt-addr", "--mac", "00:00:00:00:00:00"][..],
        &["bt-addr", "--index", "65535", "--info"][..],
        &["bt-addr", "--timeout-ms", "0", "--info"][..],
        &["bt-addr", "--info", "--power", "on"][..],
        &["bt-addr", "--power", "maybe"][..],
    ] {
        let out = Command::new(bin)
            .args(bad_args)
            .output()
            .expect("run mzd-carrier bt-addr");
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected exit 1 for {bad_args:?}, got {:?}",
            out.status.code()
        );
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("BT_ADDR_FAIL:"),
            "expected BT_ADDR_FAIL stderr for {bad_args:?}, got {:?}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

#[test]
fn bt_mgmt_bdaddr_parsing_wire_order_and_framing() {
    let addr = BdAddr::parse("70:77:81:aa:bb:cc").expect("valid MAC");
    assert_eq!(addr.to_string(), "70:77:81:AA:BB:CC");
    assert_eq!(addr.to_wire_le(), [0xCC, 0xBB, 0xAA, 0x81, 0x77, 0x70]);
    assert_eq!(BdAddr::from_wire_le(addr.to_wire_le()), addr);

    for bad in [
        "00:00:00:00:00:00",
        "70:77:81:AA:BB",
        "70:77:81:AA:BB:CC:DD",
        "70-77-81-AA-BB-CC",
        "ZZ:77:81:AA:BB:CC",
        "",
    ] {
        assert!(
            matches!(BdAddr::parse(bad), Err(BtMgmtError::InvalidAddress(_))),
            "expected InvalidAddress for {bad:?}"
        );
    }

    let pkt = encode_mgmt_cmd(MGMT_OP_SET_PUBLIC_ADDRESS, 0, &addr.to_wire_le()).unwrap();
    assert_eq!(pkt.len(), 12);
    assert_eq!(&pkt[0..6], &[0x39, 0x00, 0x00, 0x00, 0x06, 0x00]);
    assert_eq!(&pkt[6..12], &[0xCC, 0xBB, 0xAA, 0x81, 0x77, 0x70]);

    let raw_ev = [0x01, 0x00, 0x00, 0x00, 0x03, 0x00, 0x39, 0x00, 0x00];
    let frame = decode_mgmt_frame(&raw_ev).unwrap();
    assert_eq!(frame.event, MGMT_EV_CMD_COMPLETE);
    assert_eq!(frame.index, 0);
    assert_eq!(frame.params, vec![0x39, 0x00, 0x00]);
    assert!(matches!(
        decode_mgmt_frame(&raw_ev[..5]),
        Err(BtMgmtError::Protocol(_))
    ));

    // Linux hci_sock.c:hci_mgmt_cmd() returns 0 on early mgmt_cmd_status() (e.g. READ_INFO on
    // HCI_UNCONFIGURED / HCI_SETUP / HCI_CONFIG / absent hci0) and skb->len on normal dispatch!
    assert_eq!(validate_mgmt_write_len(0, 6), Ok(()));
    assert_eq!(validate_mgmt_write_len(6, 6), Ok(()));
    assert_eq!(validate_mgmt_write_len(12, 12), Ok(()));
    assert!(matches!(
        validate_mgmt_write_len(3, 6),
        Err(BtMgmtError::Io(_))
    ));
    assert!(matches!(
        validate_mgmt_write_len(7, 6),
        Err(BtMgmtError::Io(_))
    ));
    assert!(matches!(
        validate_mgmt_write_len(-1, 6),
        Err(BtMgmtError::Io(_))
    ));

    assert_bt_addr_cli_validation_errors();
}

fn assert_bt_mgmt_already_configured_and_unconfigured(target: BdAddr, timeout: Duration) {
    // 1. Already configured with target BD_ADDR -> changed=false in a single READ_INFO!
    let mut t1 = MockMgmtTransport::default();
    t1.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, MGMT_SETTING_POWERED),
    );
    let r1 = ensure_public_address(&mut t1, 0, target, timeout).unwrap();
    assert!(!r1.changed);
    assert_eq!(r1.addr, target);
    assert_eq!(t1.sent.len(), 1);
    assert_eq!(t1.sent[0].0, MGMT_OP_READ_INFO);

    // 2. HCI_UNCONFIGURED WL1285Q flow -> READ_INFO(INVALID_INDEX) -> READ_CONFIG_INFO(missing=0x2)
    //    -> SET_PUBLIC_ADDRESS(0x0039) -> READ_INFO(INVALID_INDEX while power_on runs 0xFC06)
    //    -> MGMT_EV_INDEX_ADDED(0x0004) -> READ_INFO(target) => changed=true!
    let mut t2 = MockMgmtTransport::default();
    t2.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t2.push_cmd_complete(
        0,
        MGMT_OP_READ_CONFIG_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_config_info_payload(
            MGMT_OPTION_PUBLIC_ADDRESS,
            MGMT_OPTION_PUBLIC_ADDRESS,
        ),
    );
    t2.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t2.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t2.push_event(MGMT_EV_INDEX_ADDED, 0, &[]);
    t2.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let r2 = ensure_public_address(&mut t2, 0, target, timeout).unwrap();
    assert!(r2.changed);
    assert_eq!(r2.addr, target);
    assert_eq!(
        t2.sent.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            MGMT_OP_READ_INFO,
            MGMT_OP_READ_CONFIG_INFO,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            MGMT_OP_READ_INFO,
            MGMT_OP_READ_INFO,
        ]
    );
    assert_eq!(t2.sent[2].2, target.to_wire_le());
}

fn assert_bt_mgmt_auto_off_and_rejected_retry(target: BdAddr, other: BdAddr, timeout: Duration) {
    // 3a. Configured + !info.powered() + mismatched addr (Linux 7.3.7 2 s HCI_AUTO_OFF trap):
    //     MUST proactively send SET_POWERED(1) -> SET_POWERED(0) BEFORE SET_PUBLIC_ADDRESS!
    let mut t3 = MockMgmtTransport::default();
    t3.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, 0),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &MGMT_SETTING_POWERED.to_le_bytes(),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let r3 = ensure_public_address(&mut t3, 0, target, timeout).unwrap();
    assert!(r3.changed);
    assert_eq!(
        t3.sent
            .iter()
            .map(|c| (c.0, c.2.clone()))
            .collect::<Vec<_>>(),
        vec![
            (MGMT_OP_READ_INFO, vec![]),
            (MGMT_OP_SET_POWERED, vec![1]),
            (MGMT_OP_SET_POWERED, vec![0]),
            (MGMT_OP_SET_PUBLIC_ADDRESS, target.to_wire_le().to_vec()),
            (MGMT_OP_READ_INFO, vec![]),
        ]
    );

    // 3b. Configured + powered + mismatched addr -> single SET_POWERED(0); also test defense-in-depth
    //     REJECTED retry if another process concurrently powered hci0 back on before SET_PUBLIC_ADDRESS!
    let mut t3b = MockMgmtTransport::default();
    t3b.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, MGMT_SETTING_POWERED),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3b.push_cmd_status(0, MGMT_OP_SET_PUBLIC_ADDRESS, MGMT_STATUS_REJECTED);
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &MGMT_SETTING_POWERED.to_le_bytes(),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t3b.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let r3b = ensure_public_address(&mut t3b, 0, target, timeout).unwrap();
    assert!(r3b.changed);
    assert_eq!(
        t3b.sent.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            MGMT_OP_READ_INFO,
            MGMT_OP_SET_POWERED,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            MGMT_OP_SET_POWERED,
            MGMT_OP_SET_POWERED,
            MGMT_OP_SET_PUBLIC_ADDRESS,
            MGMT_OP_READ_INFO,
        ]
    );
}

fn assert_bt_mgmt_settings_wakeup_and_failures(target: BdAddr, other: BdAddr, timeout: Duration) {
    // 4. Settings update applies connectable (0x0007) -> fast_conn (0x0008) -> power (0x0005)!
    let mut t4 = MockMgmtTransport::default();
    t4.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(target, 0x07, 0),
    );
    let s_conn = MGMT_SETTING_CONNECTABLE;
    let s_fast = MGMT_SETTING_CONNECTABLE | MGMT_SETTING_FAST_CONNECTABLE;
    let s_all = s_fast | MGMT_SETTING_POWERED;
    t4.push_cmd_complete(
        0,
        MGMT_OP_SET_CONNECTABLE,
        MGMT_STATUS_SUCCESS,
        &s_conn.to_le_bytes(),
    );
    t4.push_cmd_complete(
        0,
        MGMT_OP_SET_FAST_CONNECTABLE,
        MGMT_STATUS_SUCCESS,
        &s_fast.to_le_bytes(),
    );
    t4.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &s_all.to_le_bytes(),
    );
    let final_s = apply_controller_settings(
        &mut t4,
        0,
        ControllerSettingsUpdate {
            power: Some(true),
            connectable: Some(true),
            fast_conn: Some(true),
        },
        timeout,
    )
    .unwrap();
    assert_eq!(final_s, s_all);
    assert_eq!(
        t4.sent.iter().map(|c| c.0).collect::<Vec<_>>(),
        vec![
            MGMT_OP_READ_INFO,
            MGMT_OP_SET_CONNECTABLE,
            MGMT_OP_SET_FAST_CONNECTABLE,
            MGMT_OP_SET_POWERED,
        ]
    );

    // 5. Initially absent hci0 wakes up on MGMT_EV_UNCONF_INDEX_ADDED (0x001d)!
    let mut t5 = MockMgmtTransport::default();
    t5.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t5.push_cmd_status(0, MGMT_OP_READ_CONFIG_INFO, MGMT_STATUS_INVALID_INDEX);
    t5.push_event(MGMT_EV_UNCONF_INDEX_ADDED, 0, &[]);
    t5.push_cmd_status(0, MGMT_OP_READ_INFO, MGMT_STATUS_INVALID_INDEX);
    t5.push_cmd_complete(
        0,
        MGMT_OP_READ_CONFIG_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_config_info_payload(
            MGMT_OPTION_PUBLIC_ADDRESS,
            MGMT_OPTION_PUBLIC_ADDRESS,
        ),
    );
    assert_eq!(
        wait_for_controller(&mut t5, 0, timeout).unwrap(),
        ControllerProbe::Unconfigured {
            supported_options: MGMT_OPTION_PUBLIC_ADDRESS,
            missing_options: MGMT_OPTION_PUBLIC_ADDRESS,
        }
    );

    // 6. Readback mismatch fails closed with AddressMismatch; timeout fails closed with Timeout!
    let mut t6 = MockMgmtTransport::default();
    t6.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, 0),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &MGMT_SETTING_POWERED.to_le_bytes(),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_SET_POWERED,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_SET_PUBLIC_ADDRESS,
        MGMT_STATUS_SUCCESS,
        &0u32.to_le_bytes(),
    );
    t6.push_cmd_complete(
        0,
        MGMT_OP_READ_INFO,
        MGMT_STATUS_SUCCESS,
        &MockMgmtTransport::read_info_payload(other, 0x07, 0),
    );
    assert!(matches!(
        ensure_public_address(&mut t6, 0, target, timeout),
        Err(BtMgmtError::AddressMismatch { expected, actual }) if expected == target && actual == other
    ));

    let mut t7 = MockMgmtTransport::default();
    t7.push_timeout();
    assert!(matches!(
        ensure_public_address(&mut t7, 0, target, Duration::from_millis(50)),
        Err(BtMgmtError::Timeout(_))
    ));
}

#[test]
fn bt_mgmt_unconfigured_auto_off_settings_and_timeout_state_machine() {
    let target = BdAddr::parse("70:77:81:12:34:56").unwrap();
    let other = BdAddr::parse("00:11:22:33:44:55").unwrap();
    let timeout = Duration::from_millis(500);

    assert_bt_mgmt_already_configured_and_unconfigured(target, timeout);
    assert_bt_mgmt_auto_off_and_rejected_retry(target, other, timeout);
    assert_bt_mgmt_settings_wakeup_and_failures(target, other, timeout);
}
