// SPDX-License-Identifier: GPL-3.0-or-later
//! Non-blocking ~5 s periodic USB diagnostic log flusher (`mzd-drive-logs/mzd-boot.log`).

#![forbid(unsafe_code)]

use super::jobs::{spawn_blocking_io_job, NonBlockingJob};
use std::path::Path;
use std::time::Duration;

type DiagFlushJobResult = (Result<crate::diag_log::FlushOutcome, String>, Vec<String>);

/// Non-blocking ~5 s periodic USB diagnostic log flusher (`mzd-drive-logs/mzd-boot.log`).
/// Strictly opt-in (`MZD_DRIVE_DIAG` regular non-symlink file on a removable FAT32 USB drive),
/// runs off the VIP SPI Commander thread via [`NonBlockingJob`], and stays mutually exclusive
/// with `LiveUsbScanner`.
pub(super) struct LiveDiagLogFlusher {
    ignored_devs: Vec<String>,
    in_flight: Option<NonBlockingJob<DiagFlushJobResult>>,
}

impl LiveDiagLogFlusher {
    pub(super) fn new() -> Self {
        Self {
            ignored_devs: Vec::new(),
            in_flight: None,
        }
    }

    pub(super) fn is_busy(&self) -> bool {
        self.in_flight.is_some()
    }

    pub(super) fn try_collect_in_flight(&mut self) {
        let Some(mut job) = self.in_flight.take() else {
            return;
        };
        match job.try_take() {
            None => self.in_flight = Some(job),
            Some(Ok((res, updated_ignored))) => {
                self.ignored_devs = updated_ignored;
                if let Err(err) = res {
                    // Use plain eprintln! (never record_line) so warnings cannot self-feed!
                    eprintln!("MZD_BOOT_DIAG_LOG_WARN: {err}");
                }
            }
            Some(Err(worker_err)) => {
                eprintln!("MZD_BOOT_DIAG_LOG_WORKER_ERR: {worker_err}");
            }
        }
    }

    pub(super) fn poll_nonblocking(&mut self, active_usb_mount: Option<(&str, &Path)>) {
        self.try_collect_in_flight();
        if self.in_flight.is_some() || !crate::diag_log::has_pending_bytes() {
            return;
        }
        let active_owned = active_usb_mount.map(|(d, p)| (d.to_string(), p.to_path_buf()));
        let mut ignored_owned = self.ignored_devs.clone();
        match spawn_blocking_io_job("mzd-diag-log", move |_worker, _cancel| {
            let mut skip_dev: Option<String> = None;
            if let Some((ref dev, ref mnt)) = active_owned {
                skip_dev = Some(dev.clone());
                if !ignored_owned.iter().any(|d| d == dev) {
                    match crate::diag_log::flush_to_existing_ro_mount(mnt) {
                        Ok(crate::diag_log::FlushOutcome::Written { bytes, rotated }) => {
                            return (
                                Ok(crate::diag_log::FlushOutcome::Written { bytes, rotated }),
                                ignored_owned,
                            );
                        }
                        Ok(crate::diag_log::FlushOutcome::NothingToWrite) => {
                            return (
                                Ok(crate::diag_log::FlushOutcome::NothingToWrite),
                                ignored_owned,
                            );
                        }
                        Ok(crate::diag_log::FlushOutcome::NotArmed) => {
                            ignored_owned.push(dev.clone());
                        }
                        Err(e) => {
                            eprintln!("MZD_BOOT_DIAG_FLUSH_ERR: existing_ro={dev} err={e}");
                        }
                    }
                }
            }
            let res = crate::diag_log::flush_to_any_armed_usb_blocking(
                skip_dev.as_deref(),
                Some(&mut ignored_owned),
            );
            (res, ignored_owned)
        }) {
            Ok(job) => self.in_flight = Some(job),
            Err(e) => eprintln!("MZD_BOOT_DIAG_LOG_WORKER_ERR: {e}"),
        }
    }

    pub(super) fn join_with_keepalive<K: FnMut()>(&mut self, keepalive: K) {
        if let Some(job) = self.in_flight.take() {
            match job.join_with_keepalive(false, Duration::from_millis(20), keepalive) {
                Ok((res, updated_ignored)) => {
                    self.ignored_devs = updated_ignored;
                    if let Err(err) = res {
                        eprintln!("MZD_BOOT_DIAG_LOG_WARN: {err}");
                    }
                }
                Err(e) => eprintln!("MZD_BOOT_DIAG_LOG_WORKER_ERR: {e}"),
            }
        }
    }
}

impl Drop for LiveDiagLogFlusher {
    fn drop(&mut self) {
        if let Some(job) = self.in_flight.take() {
            let _ = job.join_with_keepalive(false, Duration::from_millis(10), || {});
        }
    }
}
