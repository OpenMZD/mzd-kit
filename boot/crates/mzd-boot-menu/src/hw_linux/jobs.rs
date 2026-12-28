// SPDX-License-Identifier: GPL-3.0-or-later
//! Background keepalive and non-blocking worker primitives for VIP SPI / `DO_WDI`-safe I/O.

#![forbid(unsafe_code)]

use std::time::Duration;

#[cfg(target_os = "linux")]
use std::sync::{atomic::AtomicBool, Arc};

/// Run a potentially slow blocking I/O closure (`work`) on a short-lived worker thread while
/// repeatedly invoking `on_keepalive` on the caller thread every `tick` until completion.
///
/// Guarantees Renesas VIP SPI `0x0030` heartbeats and hardware `DO_WDI` kicks NEVER stall > ~40 ms
/// during slow USB 2.0 `mount()` / `verify_os_bundle()` / `stage_usb_stock_toob_fallback()` /
/// `probe_rw_3gib()` operations — even on 1–2 MiB/s USB sticks!
///
/// Always joins the worker thread before returning and fails loudly (`Err`) if thread spawn fails
/// or the worker panics.
pub fn run_with_keepalive<T, W, K>(
    tick: Duration,
    work: W,
    mut on_keepalive: K,
) -> Result<T, String>
where
    T: Send + 'static,
    W: FnOnce() -> T + Send + 'static,
    K: FnMut(),
{
    let (tx, rx) = std::sync::mpsc::sync_channel::<T>(1);
    let handle = std::thread::Builder::new()
        .name("mzd-usb-io".to_string())
        .spawn(move || {
            let val = work();
            let _ = tx.send(val);
        })
        .map_err(|e| format!("spawn mzd-usb-io worker thread failed: {e}"))?;

    let step = if tick.is_zero() {
        Duration::from_millis(1)
    } else {
        tick
    };

    let res = loop {
        on_keepalive();
        match rx.recv_timeout(step) {
            Ok(val) => break Ok(val),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                break Err("mzd-usb-io worker terminated without returning a result".to_string());
            }
        }
    };

    match handle.join() {
        Ok(()) => res,
        Err(_) => Err("mzd-usb-io worker thread panicked".to_string()),
    }
}

/// Non-blocking single-shot background worker handle with cooperative cancellation and
/// guaranteed thread join (`try_take` never blocks the VIP SPI / Commander UI event loop).
pub struct NonBlockingJob<T: Send + 'static> {
    rx: std::sync::mpsc::Receiver<T>,
    cancel: std::sync::Arc<std::sync::atomic::AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    name: &'static str,
}

impl<T: Send + 'static> NonBlockingJob<T> {
    pub fn spawn<W>(name: &'static str, work: W) -> Result<Self, String>
    where
        W: FnOnce(std::sync::Arc<std::sync::atomic::AtomicBool>) -> T + Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::sync_channel::<T>(1);
        let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let cancel_worker = std::sync::Arc::clone(&cancel);
        let handle = std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                let val = work(cancel_worker);
                let _ = tx.send(val);
            })
            .map_err(|e| format!("spawn {name} worker thread failed: {e}"))?;
        Ok(Self {
            rx,
            cancel,
            handle: Some(handle),
            name,
        })
    }

    pub fn request_cancel(&self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
    }

    /// Strictly non-blocking completion poll (`0` blocking waits).
    /// Returns `None` while the worker is still running; joins the thread cleanly once finished.
    pub fn try_take(&mut self) -> Option<Result<T, String>> {
        match self.rx.try_recv() {
            Ok(val) => {
                let joined = self.join_handle();
                Some(joined.map(|()| val))
            }
            Err(std::sync::mpsc::TryRecvError::Empty) => None,
            Err(std::sync::mpsc::TryRecvError::Disconnected) => {
                let _ = self.join_handle();
                Some(Err(format!(
                    "{} worker terminated without returning a result",
                    self.name
                )))
            }
        }
    }

    /// Wait for the worker to finish while invoking `on_keepalive` every `tick` (keeping VIP
    /// `0x0030` + `DO_WDI` continuously fed), optionally signaling cooperative cancellation first.
    pub fn join_with_keepalive<K>(
        mut self,
        cancel_first: bool,
        tick: Duration,
        mut on_keepalive: K,
    ) -> Result<T, String>
    where
        K: FnMut(),
    {
        if cancel_first {
            self.request_cancel();
        }
        let step = if tick.is_zero() {
            Duration::from_millis(1)
        } else {
            tick
        };
        let res = loop {
            on_keepalive();
            match self.rx.recv_timeout(step) {
                Ok(val) => break Ok(val),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => continue,
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    break Err(format!(
                        "{} worker terminated without returning a result",
                        self.name
                    ));
                }
            }
        };
        match self.join_handle() {
            Ok(()) => res,
            Err(err) => Err(err),
        }
    }

    fn join_handle(&mut self) -> Result<(), String> {
        if let Some(h) = self.handle.take() {
            h.join()
                .map_err(|_| format!("{} worker thread panicked", self.name))?;
        }
        Ok(())
    }
}

impl<T: Send + 'static> Drop for NonBlockingJob<T> {
    fn drop(&mut self) {
        self.cancel
            .store(true, std::sync::atomic::Ordering::Relaxed);
        let _ = self.join_handle();
    }
}

/// Compile-time capability token minted ONLY inside [`spawn_blocking_io_job`].
/// Required by every blocking USB/scratch I/O primitive so calling any blocking USB/scratch
/// filesystem probe directly on the VIP SPI UI thread is a compile-time error.
#[cfg(target_os = "linux")]
pub(super) struct KeepaliveWorkerToken(());

#[cfg(target_os = "linux")]
pub(super) fn spawn_blocking_io_job<T, W>(
    name: &'static str,
    work: W,
) -> Result<NonBlockingJob<T>, String>
where
    T: Send + 'static,
    W: FnOnce(KeepaliveWorkerToken, Arc<AtomicBool>) -> T + Send + 'static,
{
    NonBlockingJob::spawn(name, move |cancel| work(KeepaliveWorkerToken(()), cancel))
}
