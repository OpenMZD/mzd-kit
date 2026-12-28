// SPDX-License-Identifier: GPL-3.0-or-later
//! USB OS bundle insertion, hosted `mzd-boot usb-prompt` completion, and early-boot menu handover.

use super::state::MzdCoreEngine;
use super::types::{
    BootPromptOutcome, DrmFailoverMode, EngineStepOutput, LifecycleRequest, UsbUpdateRequest,
};
use super::DRM_YIELD_TIMEOUT_MS;
use crate::power::{evaluate_lifecycle_interlock, evaluate_usb_try_interlock};
use mzd_protocol::{DrmYieldReason, HalEvent, InterlockBlock, UsbBundleInfo, UsbUpdateMode};

impl MzdCoreEngine {
    pub(super) fn activate_boot_menu_handover(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.drm.clear_boot_prompt_yield();
        if self.drm.mode() != DrmFailoverMode::Off {
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        self.drm.set_boot_menu_active(true);
        self.guest.clear_backlight_scale_owner();
        let _ = self.backlight.reset_transient_scale();
        out.drm_failover_changed = Some(true);
        out.desired_pwm = Some(self.effective_lvds_pwm());
        out.hal_events.push(self.backlight.to_hal_event(true));
        LifecycleRequest::merge_into(&mut out.lifecycle_request, Some(LifecycleRequest::BootMenu));
        self.flight
            .record(now_ms, "boot", "drm free -> invoking mzd-boot menu");
    }

    pub(super) fn request_or_arm_boot_menu(&mut self, now_ms: u64, out: &mut EngineStepOutput) {
        self.drm.clear_boot_prompt_yield();
        if self.drm.mode() == DrmFailoverMode::BootPrompt {
            self.drm.mark_guest_yielded();
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
        }
        if (self.guest.connected_count() == 0 && self.guest.primary_guest_id().is_none())
            || self.drm.guest_yielded()
        {
            self.drm.clear_boot_menu_yield();
            self.activate_boot_menu_handover(now_ms, out);
            return;
        }
        self.drm
            .arm_boot_menu_yield(now_ms.saturating_add(DRM_YIELD_TIMEOUT_MS));
        out.hal_events.push(HalEvent::YieldDrmMaster {
            reason: DrmYieldReason::Recovery,
            deadline_ms: DRM_YIELD_TIMEOUT_MS as u16,
        });
        self.flight.record(
            now_ms,
            "drm",
            "emitted EvtYieldDrmMaster(Recovery, 150ms) for early-boot menu",
        );
    }

    /// Release Layer-1 DRM handover state after `/bin/mzd-boot menu` exits back to the installed OS.
    pub fn finish_boot_menu_handover(&mut self, now_ms: u64) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.drm.clear_boot_menu_yield();
        if self.drm.finish_boot_menu_active() {
            let now_active = self.drm.is_active();
            out.drm_failover_changed = Some(now_active);
            out.desired_pwm = Some(self.effective_lvds_pwm());
            out.hal_events.push(self.backlight.to_hal_event(now_active));
            self.flight.record(
                now_ms,
                "boot",
                "mzd-boot menu exited -> restored drm handover",
            );
        }
        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }

    /// Update the active verified removable USB OS bundle (inserted or unplugged).
    pub fn on_usb_bundle_changed(
        &mut self,
        bundle: Option<UsbBundleInfo>,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.apply_usb_bundle_changed(bundle, now_ms, &mut out);
        out
    }

    pub(super) fn apply_usb_bundle_changed(
        &mut self,
        bundle: Option<UsbBundleInfo>,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        if self.cfg.boot.live_usb {
            // Never emit EvtUsbBundleReady or launch hosted mzd-boot usb-prompt in Live-USB Try
            // mode — the car is already running from the inserted USB OS stick.
            return;
        }
        let next = bundle.filter(|b| b.present);
        if !self.guest.update_usb_bundle(next) {
            return;
        }
        match self.guest.usb_bundle().cloned() {
            Some(info) => {
                self.flight.record(
                    now_ms,
                    "usb",
                    &format!(
                        "bundle ready name='{}' dir='{}' can_install={}",
                        info.name, info.bundle_dir, info.can_install
                    ),
                );
                out.hal_events.push(HalEvent::UsbBundleReady(info));
            }
            None => {
                self.guest.clear_dismissed_bundle();
                self.drm.clear_boot_prompt_yield();
                self.flight.record(now_ms, "usb", "bundle removed");
                out.hal_events
                    .push(HalEvent::UsbBundleReady(UsbBundleInfo::absent()));
                if self.drm.mode() == DrmFailoverMode::BootPrompt {
                    self.drm.clear_guest_yielded();
                    self.set_failover_mode(DrmFailoverMode::Off, now_ms, out);
                }
            }
        }
        out.hal_events.push(self.lifecycle_event(now_ms));
        self.evaluate_drm_failover(now_ms, out);
    }

    /// Record completion of the hosted `/bin/mzd-boot usb-prompt` process.
    pub fn on_boot_prompt_finished(
        &mut self,
        outcome: BootPromptOutcome,
        now_ms: u64,
    ) -> EngineStepOutput {
        let mut out = EngineStepOutput::default();
        self.drm.clear_boot_prompt_yield();
        self.guest.dismiss_current_bundle();
        self.flight.record(
            now_ms,
            "usb",
            &format!("boot_prompt finished outcome={outcome:?}"),
        );
        if self.drm.mode() == DrmFailoverMode::BootPrompt {
            self.drm.clear_guest_yielded();
            self.set_failover_mode(DrmFailoverMode::Off, now_ms, &mut out);
        }
        match outcome {
            BootPromptOutcome::TryLive => {
                if let Some(bundle) = self.guest.usb_bundle().cloned() {
                    let block = evaluate_usb_try_interlock(self.interlock_inputs(now_ms));
                    if block == InterlockBlock::None {
                        self.flight.record(now_ms, "usb", "boot_prompt -> TryLive");
                        LifecycleRequest::merge_into(
                            &mut out.lifecycle_request,
                            Some(LifecycleRequest::UsbUpdate(UsbUpdateRequest {
                                mode: UsbUpdateMode::Try,
                                bundle,
                            })),
                        );
                    } else {
                        self.flight.record(
                            now_ms,
                            "usb",
                            &format!("boot_prompt TryLive blocked by interlock={block:?}"),
                        );
                    }
                }
            }
            BootPromptOutcome::InstallFastBoot => {
                if let Some(bundle) = self.guest.usb_bundle().cloned() {
                    let block = evaluate_lifecycle_interlock(self.interlock_inputs(now_ms), true);
                    if block == InterlockBlock::None {
                        self.flight
                            .record(now_ms, "usb", "boot_prompt -> InstallFastBoot");
                        LifecycleRequest::merge_into(
                            &mut out.lifecycle_request,
                            Some(LifecycleRequest::UsbUpdate(UsbUpdateRequest {
                                mode: UsbUpdateMode::Install,
                                bundle,
                            })),
                        );
                    } else {
                        self.flight.record(
                            now_ms,
                            "usb",
                            &format!("boot_prompt Install blocked by interlock={block:?}"),
                        );
                    }
                }
            }
            BootPromptOutcome::Dismissed
            | BootPromptOutcome::Preempted
            | BootPromptOutcome::Error => {}
        }
        let eco_step = self.eco.tick(now_ms);
        self.apply_eco_step(eco_step, now_ms, &mut out);

        self.evaluate_drm_failover(now_ms, &mut out);
        out
    }
}
