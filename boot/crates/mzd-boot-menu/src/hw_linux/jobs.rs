// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking worker primitive for VIP SPI / `DO_WDI`-safe background I/O.

#![forbid(unsafe_code)]

use std::time::Duration;

#[cfg(target_os = "linux")]
use std::sync::{atomic::AtomicBool, Arc};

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
