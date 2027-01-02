// SPDX-License-Identifier: GPL-3.0-or-later
//! Linux-only unit tests for `bt_worker::linux::DbusWorker` (zero fake D-Bus transport mocks).

use super::*;
use std::sync::Mutex;

#[test]
fn worker_emits_ready_false_on_owner_lost_adapter_removed_and_fatal_disconnect() {
    let (_tx, rx) = mpsc::sync_channel::<BtHwCommand>(8);
    let stop = Arc::new(AtomicBool::new(false));
    let updates: Arc<Mutex<Vec<BtBackendUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let updates_cb = Arc::clone(&updates);
    let mut worker = DbusWorker::new("Mazda Greenlight".to_string(), false, rx, stop, move |u| {
        updates_cb.lock().unwrap().push(u);
    });

    // Pre-bootstrap owner/adapter transitions must NOT spam redundant `Ready(false)`.
    worker.forward_events(vec![BluezDbusEvent::BluezOwnerChanged { online: false }]);
    worker.forward_events(vec![BluezDbusEvent::AdapterRemoved]);
    assert!(updates.lock().unwrap().is_empty());

    // Once bootstrapped, `BluezOwnerChanged { online: false }` MUST clear `bootstrapped`
    // and emit `Ready(false)`.
    worker.bootstrapped = true;
    worker.forward_events(vec![BluezDbusEvent::BluezOwnerChanged { online: false }]);
    assert!(!worker.bootstrapped);
    assert_eq!(
        *updates.lock().unwrap(),
        vec![BtBackendUpdate::Ready(false)]
    );
    updates.lock().unwrap().clear();

    // `AdapterRemoved` while bootstrapped MUST emit `Ready(false)`.
    worker.bootstrapped = true;
    worker.forward_events(vec![BluezDbusEvent::AdapterRemoved]);
    assert!(!worker.bootstrapped);
    assert_eq!(
        *updates.lock().unwrap(),
        vec![BtBackendUpdate::Ready(false)]
    );
    updates.lock().unwrap().clear();

    // Fatal transport error while bootstrapped MUST emit `Ready(false)`.
    worker.bootstrapped = true;
    worker.on_err("poll", DbusError::Disconnected);
    assert!(!worker.bootstrapped);
    assert_eq!(
        *updates.lock().unwrap(),
        vec![BtBackendUpdate::Ready(false)]
    );
}

#[test]
fn worker_forwards_pairing_fault_clear_and_fails_loud_on_unbootstrapped_clear_all() {
    let (_tx, rx) = mpsc::sync_channel::<BtHwCommand>(8);
    let stop = Arc::new(AtomicBool::new(false));
    let updates: Arc<Mutex<Vec<BtBackendUpdate>>> = Arc::new(Mutex::new(Vec::new()));
    let updates_cb = Arc::clone(&updates);
    let mut worker = DbusWorker::new("Mazda Greenlight".to_string(), false, rx, stop, move |u| {
        updates_cb.lock().unwrap().push(u);
    });

    // ClearAll while not bootstrapped must fail loud instead of falsely emitting Devices([]).
    worker.handle_cmd(BtHwCommand::ClearAll);
    assert_eq!(
        *updates.lock().unwrap(),
        vec![BtBackendUpdate::Fault(Some(
            BT_ADAPTER_NOT_READY_FAULT.to_string()
        ))]
    );
    updates.lock().unwrap().clear();

    // DiscoverableFailed emits Fault(Some) + AdapterState(false, false); PairingCleared clears fault.
    worker.forward_events(vec![
        BluezDbusEvent::DiscoverableFailed("busy".into()),
        BluezDbusEvent::PairingCleared,
    ]);
    assert_eq!(
        *updates.lock().unwrap(),
        vec![
            BtBackendUpdate::Fault(Some("busy".into())),
            BtBackendUpdate::AdapterState {
                discoverable: false,
                pairable: false,
            },
            BtBackendUpdate::Fault(None),
        ]
    );
}
