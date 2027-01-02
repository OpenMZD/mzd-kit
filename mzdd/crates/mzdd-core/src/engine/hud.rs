// SPDX-License-Identifier: GPL-3.0-or-later
//! Owning Active Driving Display (HUD) equipment, TSR, guidance ownership, and simulator controller.

use super::types::{EngineHardwareCaps, EngineStepOutput};
use crate::flight::FlightRecorder;
use crate::hud::HudTxController;
use crate::tuner::{OemBusTxPolicy, OemControls};
use mzd_protocol::{
    CapabilitySupport, HalEvent, HudStatusEvent, VehicleRegion, HUD_OWNER_NONE, HUD_TYPE_NONE,
    HUD_VALID_ACTIVE, HUD_VALID_EQUIPPED, HUD_VALID_OWNER, HUD_VALID_TSR, HUD_VALID_TYPE,
};
#[cfg(feature = "sim")]
use mzd_protocol::{HUD_TYPE_COLOR_COMBINER, HUD_TYPE_J78_WINDSHIELD, HUD_TYPE_MONO_COMBINER};

pub(super) struct HudEquipmentUpdate {
    pub(super) equipped: Option<bool>,
    pub(super) active: Option<bool>,
    pub(super) hud_type: Option<u8>,
    pub(super) version_status: Option<u8>,
    pub(super) dist_unit_cfg: Option<u8>,
}

impl HudEquipmentUpdate {
    pub(super) const fn new(
        equipped: Option<bool>,
        active: Option<bool>,
        hud_type: Option<u8>,
        version_status: Option<u8>,
        dist_unit_cfg: Option<u8>,
    ) -> Self {
        Self {
            equipped,
            active,
            hud_type,
            version_status,
            dist_unit_cfg,
        }
    }
}

/// Owns ADD / HUD equipment discovery, TSR mirror state, guidance client ownership, and
/// `EvtHudStatus` (`0x0020`) projection.
pub(super) struct HudController {
    hw_has_hud: bool,
    hud_live_tx_forced: bool,
    region: VehicleRegion,
    #[cfg(feature = "sim")]
    default_hud_support: CapabilitySupport,
    #[cfg(feature = "sim")]
    default_hud_live_tx: bool,
    status: HudStatusEvent,
    #[cfg(feature = "sim")]
    type_sim_override: Option<u8>,
    tsr_mode: Option<u8>,
    tsr_status: Option<u8>,
    nav_owner_client_id: Option<u64>,
    equipped: Option<bool>,
    active: Option<bool>,
    hud_type: Option<u8>,
    version_status: Option<u8>,
    dist_unit_cfg: Option<u8>,
    hw_logged: bool,
}

impl HudController {
    pub(super) fn new(
        equipped: Option<bool>,
        hw: EngineHardwareCaps,
        region: VehicleRegion,
        #[allow(unused_variables)] default_policy: OemBusTxPolicy,
    ) -> Self {
        let mut status = HudStatusEvent::default();
        if let Some(eq) = equipped {
            status.valid_mask |= HUD_VALID_EQUIPPED | HUD_VALID_OWNER;
            status.equipped = u8::from(eq);
            status.owner = HUD_OWNER_NONE;
            if !eq {
                status.valid_mask |= HUD_VALID_TYPE;
                status.hud_type = HUD_TYPE_NONE;
            }
        }
        Self {
            hw_has_hud: hw.has_hud,
            hud_live_tx_forced: hw.hud_live_tx_forced,
            region,
            #[cfg(feature = "sim")]
            default_hud_support: default_policy.hud_support,
            #[cfg(feature = "sim")]
            default_hud_live_tx: default_policy.hud_live_tx,
            status,
            #[cfg(feature = "sim")]
            type_sim_override: None,
            tsr_mode: None,
            tsr_status: None,
            nav_owner_client_id: None,
            equipped,
            active: None,
            hud_type: None,
            version_status: None,
            dist_unit_cfg: None,
            hw_logged: false,
        }
    }

    #[inline]
    pub(super) const fn status(&self) -> HudStatusEvent {
        self.status
    }

    #[cfg(feature = "sim")]
    pub(super) fn seed_virtual_cmu_baseline(&mut self, status: HudStatusEvent) {
        self.status = status;
        self.equipped = Some(status.equipped != 0);
        self.active = Some(status.active != 0);
        self.hud_type = Some(0);
    }

    #[inline]
    pub(super) const fn equipped(&self) -> Option<bool> {
        self.equipped
    }

    #[inline]
    pub(super) fn is_nav_owner_client(&self, client_id: u64) -> bool {
        self.nav_owner_client_id == Some(client_id)
    }

    #[inline]
    pub(super) fn set_nav_owner_client(&mut self, client_id: u64) {
        if client_id != 0 {
            self.nav_owner_client_id = Some(client_id);
        }
    }

    #[inline]
    pub(super) fn clear_nav_owner_client(&mut self) {
        self.nav_owner_client_id = None;
    }

    #[inline]
    pub(super) fn has_hud_hello(&self, oem_hud_support: CapabilitySupport) -> bool {
        (self.hw_has_hud && self.equipped != Some(false))
            || oem_hud_support != CapabilitySupport::Unsupported
    }

    #[inline]
    pub(super) fn use_imperial(&self) -> bool {
        match self.dist_unit_cfg {
            Some(2) => true,
            Some(1) => false,
            _ => self.region == VehicleRegion::NorthAmerica,
        }
    }

    fn build_hw_status(&self, oem: &OemControls) -> HudStatusEvent {
        let mut ev = HudStatusEvent::default();
        let mut has_any = false;
        if let Some(eq) = self.equipped {
            ev.valid_mask |= HUD_VALID_EQUIPPED;
            ev.equipped = u8::from(eq);
            has_any = true;
        }
        if let Some(act) = self.active {
            ev.valid_mask |= HUD_VALID_ACTIVE;
            ev.active = u8::from(act);
            has_any = true;
        }
        #[cfg(feature = "sim")]
        let sim_override = self.type_sim_override;
        #[cfg(not(feature = "sim"))]
        let sim_override: Option<u8> = None;
        if let Some(sim_t) = sim_override {
            ev.valid_mask |= HUD_VALID_TYPE;
            ev.hud_type = sim_t;
            has_any = true;
        } else if self.equipped == Some(false) && self.active != Some(true) {
            ev.valid_mask |= HUD_VALID_TYPE;
            ev.hud_type = HUD_TYPE_NONE;
            has_any = true;
        } else if let Some(raw_type) = self.hud_type {
            // Wire raw `0` is ambiguous between unequipped (`0`) and Gen-1 Mono Combiner (`0`)
            // until `0x0124` (`hud_equipped`) or `0x0134` (`hud_active == true`) confirms
            // equipment; non-zero types (`1` Color Combiner, `2` Windshield Projection) are
            // unambiguously equipped HUD hardware.
            if raw_type > 0 || self.equipped == Some(true) {
                if let Some(mapped) = HudStatusEvent::map_wire_hud_type(raw_type) {
                    ev.valid_mask |= HUD_VALID_TYPE;
                    ev.hud_type = mapped;
                    has_any = true;
                }
            }
        }
        if let (Some(mode), Some(status)) = (self.tsr_mode, self.tsr_status) {
            ev.valid_mask |= HUD_VALID_TSR;
            ev.tsr_mode = mode;
            ev.tsr_status = status;
            has_any = true;
        }
        if has_any || oem.hud_owner().is_some() {
            ev.valid_mask |= HUD_VALID_OWNER;
            ev.owner = oem.hud_owner().map_or(HUD_OWNER_NONE, |src| src as u8);
        }
        ev
    }

    fn sync_status_from_hw(&mut self, oem: &OemControls, out: &mut EngineStepOutput) {
        let next = self.build_hw_status(oem);
        if !next.is_empty() && next != self.status {
            self.status = next;
            out.hal_events.push(HalEvent::HudStatus(self.status));
        }
    }

    pub(super) fn sync_owner_in_status(&mut self, oem: &OemControls, out: &mut EngineStepOutput) {
        let owner_opt = oem.hud_owner();
        if self.status.is_empty() && owner_opt.is_none() {
            return;
        }
        let mut next = self.status;
        next.valid_mask |= HUD_VALID_OWNER;
        next.owner = owner_opt.map_or(HUD_OWNER_NONE, |src| src as u8);
        if next != self.status {
            self.status = next;
            out.hal_events.push(HalEvent::HudStatus(self.status));
        }
    }

    pub(super) fn clear_for_safety(
        &mut self,
        reason: &str,
        oem: &mut OemControls,
        hud_tx: &mut HudTxController,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        oem.release_hud_owner();
        self.nav_owner_client_id = None;
        self.sync_owner_in_status(oem, out);
        if !oem.policy.hud_live_tx {
            let _ = hud_tx.clear();
            return;
        }
        let cmds = hud_tx.clear();
        if !cmds.is_empty() {
            out.bus_tx.extend(cmds);
            flight.record(now_ms, "hud", &format!("hud_nav_clear reason={reason}"));
        }
    }

    pub(super) fn on_bus_tsr(
        &mut self,
        tsr_mode: u8,
        tsr_status: u8,
        oem: &OemControls,
        out: &mut EngineStepOutput,
    ) {
        self.tsr_mode = Some(tsr_mode);
        self.tsr_status = Some(tsr_status);
        self.sync_status_from_hw(oem, out);
    }

    fn sync_hello_and_settings(
        &self,
        prev_hud_caps: (bool, CapabilitySupport, bool),
        hud_type: Option<u8>,
        oem: &mut OemControls,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let hud_effective = oem.policy.hud_support == CapabilitySupport::Verified;
        let vs_hud = oem.sync_hud_settings(hud_effective, hud_type, now_ms);
        if vs_hud.hello_changed
            || (
                self.has_hud_hello(oem.policy.hud_support),
                oem.policy.hud_support,
                oem.policy.hud_live_tx,
            ) != prev_hud_caps
        {
            out.broadcast_hello = true;
        }
        out.hal_events.extend(vs_hud.events);
    }

    pub(super) fn on_bus_equipment(
        &mut self,
        upd: HudEquipmentUpdate,
        oem: &mut OemControls,
        hud_tx: &mut HudTxController,
        now_ms: u64,
        flight: &mut FlightRecorder,
        out: &mut EngineStepOutput,
    ) {
        let HudEquipmentUpdate {
            equipped,
            active,
            hud_type,
            version_status,
            dist_unit_cfg,
        } = upd;
        let prev_state = (
            self.equipped,
            self.active,
            self.hud_type,
            self.version_status,
            self.dist_unit_cfg,
            oem.policy.hud_live_tx,
        );
        let prev_hud_caps = (
            self.has_hud_hello(oem.policy.hud_support),
            oem.policy.hud_support,
            oem.policy.hud_live_tx,
        );
        if let Some(a) = active {
            self.active = Some(a);
        }
        if let Some(t) = hud_type {
            self.hud_type = Some(t);
        }
        #[cfg(feature = "sim")]
        if equipped.is_some() || hud_type.is_some() {
            self.type_sim_override = None;
        }
        if let Some(v) = version_status {
            self.version_status = Some(v);
        }
        if let Some(u) = dist_unit_cfg {
            self.dist_unit_cfg = Some(u);
        }
        let detected_hud = equipped == Some(true) || active == Some(true);
        let confirmed_no_hud =
            equipped == Some(false) && active != Some(true) && self.active != Some(true);
        if detected_hud {
            oem.policy.hud_support = CapabilitySupport::Verified;
            oem.policy.hud_live_tx = true;
            oem.settings.confirm_hud_live_equipped(true);
            if self.equipped != Some(true) {
                self.equipped = Some(true);
                out.persistence.hw_prefs = true;
            }
        } else if confirmed_no_hud && !self.hud_live_tx_forced {
            oem.policy.hud_support = CapabilitySupport::Unsupported;
            oem.policy.hud_live_tx = false;
            oem.settings.confirm_hud_live_equipped(false);
            oem.release_hud_owner();
            self.nav_owner_client_id = None;
            hud_tx.reset();
            if self.equipped != Some(false) {
                self.equipped = Some(false);
                out.persistence.hw_prefs = true;
            }
        }
        self.sync_hello_and_settings(prev_hud_caps, self.hud_type, oem, now_ms, out);
        let new_state = (
            self.equipped,
            self.active,
            self.hud_type,
            self.version_status,
            self.dist_unit_cfg,
            oem.policy.hud_live_tx,
        );
        if !self.hw_logged || new_state != prev_state {
            self.hw_logged = true;
            flight.record(
                now_ms,
                "hud",
                &format!(
                    "hud_hw equipped={:?} active={:?} type={:?} ver={:?} dist_unit={:?} live_tx={}",
                    self.equipped,
                    self.active,
                    self.hud_type,
                    self.version_status,
                    self.dist_unit_cfg,
                    oem.policy.hud_live_tx,
                ),
            );
        }
        self.sync_status_from_hw(oem, out);
    }

    #[cfg(feature = "sim")]
    fn apply_sim_equipped(&mut self, probe: &HudStatusEvent, oem: &mut OemControls) {
        let eq = probe.equipped != 0;
        self.equipped = Some(eq);
        if eq {
            oem.policy.hud_support = CapabilitySupport::Verified;
            oem.policy.hud_live_tx = true;
            oem.settings.confirm_hud_live_equipped(true);
            if (probe.valid_mask & HUD_VALID_TYPE) == 0
                && self.status.hud_type() == Some(HUD_TYPE_NONE)
            {
                self.type_sim_override = None;
                self.status.valid_mask &= !HUD_VALID_TYPE;
            }
            return;
        }
        if (probe.valid_mask & HUD_VALID_TYPE) == 0 {
            self.hud_type = None;
            self.type_sim_override = Some(HUD_TYPE_NONE);
            oem.settings.reset_hud_type_for_sim();
            self.status.valid_mask |= HUD_VALID_TYPE;
            self.status.hud_type = HUD_TYPE_NONE;
        }
        if (probe.valid_mask & HUD_VALID_ACTIVE) == 0 && self.active == Some(true) {
            self.active = Some(false);
            if (self.status.valid_mask & HUD_VALID_ACTIVE) != 0 {
                self.status.active = 0;
            }
        }
        if !self.hud_live_tx_forced {
            oem.policy.hud_support = CapabilitySupport::Unsupported;
            oem.policy.hud_live_tx = false;
            oem.settings.confirm_hud_live_equipped(false);
            if (probe.valid_mask & HUD_VALID_OWNER) == 0 {
                oem.release_hud_owner();
                self.nav_owner_client_id = None;
                if (self.status.valid_mask & HUD_VALID_OWNER) != 0 {
                    self.status.owner = HUD_OWNER_NONE;
                }
            }
        }
    }

    #[cfg(feature = "sim")]
    pub(super) fn on_sim_inject(
        &mut self,
        ev: HudStatusEvent,
        oem: &mut OemControls,
        now_ms: u64,
        out: &mut EngineStepOutput,
    ) {
        let prev_hud_caps = (
            self.has_hud_hello(oem.policy.hud_support),
            oem.policy.hud_support,
            oem.policy.hud_live_tx,
        );
        if ev.valid_mask == 0 {
            self.status = HudStatusEvent::default();
            self.equipped = None;
            self.active = None;
            self.hud_type = None;
            self.type_sim_override = None;
            self.tsr_mode = None;
            self.tsr_status = None;
            oem.release_hud_owner();
            self.nav_owner_client_id = None;
            oem.policy.hud_support = self.default_hud_support;
            oem.policy.hud_live_tx = self.default_hud_live_tx;
            oem.settings
                .confirm_hud_live_equipped(self.default_hud_live_tx);
            oem.settings.reset_hud_type_for_sim();
            self.sync_hello_and_settings(prev_hud_caps, None, oem, now_ms, out);
            return;
        }
        let mut probe = HudStatusEvent::default();
        probe.merge_from(&ev);
        if probe.is_empty() {
            return;
        }
        self.status.merge_from(&ev);
        if (probe.valid_mask & HUD_VALID_ACTIVE) != 0 {
            self.active = Some(probe.active != 0);
        }
        if (probe.valid_mask & HUD_VALID_TYPE) != 0 {
            self.type_sim_override = Some(probe.hud_type);
            self.hud_type = match probe.hud_type {
                HUD_TYPE_NONE => None,
                HUD_TYPE_MONO_COMBINER => Some(0),
                HUD_TYPE_COLOR_COMBINER => Some(1),
                HUD_TYPE_J78_WINDSHIELD => Some(2),
                _ => None,
            };
            if self.hud_type.is_none() {
                oem.settings.reset_hud_type_for_sim();
            }
        }
        if (probe.valid_mask & HUD_VALID_EQUIPPED) != 0 {
            self.apply_sim_equipped(&probe, oem);
        }
        if (probe.valid_mask & HUD_VALID_TSR) != 0 {
            self.tsr_mode = Some(probe.tsr_mode);
            self.tsr_status = Some(probe.tsr_status);
        }
        if (probe.valid_mask & HUD_VALID_OWNER) != 0 {
            oem.set_hud_owner_for_sim(self.status.guidance_owner());
            self.nav_owner_client_id = None;
        }
        if (probe.valid_mask & (HUD_VALID_EQUIPPED | HUD_VALID_TYPE)) != 0 {
            self.sync_hello_and_settings(prev_hud_caps, self.hud_type, oem, now_ms, out);
        }
        out.hal_events.push(HalEvent::HudStatus(self.status));
    }
}
