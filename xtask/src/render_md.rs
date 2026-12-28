// SPDX-License-Identifier: GPL-3.0-or-later
//! Markdown table and catalog generators for `docs/*.md`.

use crate::{CONFORMANCE_SUITE_REL, REPO_GITHUB_BASE};
use mzd_check::elf::ELF_CHECK_RULES;
use mzd_hal_mazda_gen1::vip_catalog::{
    VipDirection, VipDomain, VipMsgEntry, VipProvenance, VIP_MSG_CATALOG,
};
use mzd_pack::manifest::GUEST_TOML_SCHEMA;
use mzd_protocol::{
    audio_eq_param_meta, capability_entry, hal_opcode_meta, state_shm_field_meta,
    state_shm_flag_meta, vehicle_setting_key_meta, CapabilityDomain, CapabilityEntry,
    VerificationStatus, WireRef, ALL_AUDIO_EQ_PARAMS, ALL_CAPABILITIES, ALL_HAL_OPCODES,
    ALL_STATE_SHM_FIELDS, ALL_STATE_SHM_FLAGS, ALL_VEHICLE_SETTING_KEYS,
};
use mzd_vm::inject::SCRIPT_COMMANDS;
use std::fmt::Write as _;

fn escape_md_cell(s: &str) -> String {
    s.replace('|', "\\|")
}

fn format_wire_ref_md(w: WireRef) -> String {
    match w {
        WireRef::Protocol {
            label,
            protocol_anchor,
            ..
        } => format!(
            "[{}](PROTOCOL_V1.md#{})",
            escape_md_cell(label),
            protocol_anchor
        ),
        WireRef::Doc {
            label,
            doc_rel_path,
            ..
        } => format!("[{}]({})", escape_md_cell(label), doc_rel_path),
        WireRef::Issue { label, number } => format!(
            "[{}]({}/issues/{})",
            escape_md_cell(label),
            REPO_GITHUB_BASE,
            number
        ),
    }
}

fn format_status_md(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::VerifiedOnCar => "**Verified on car**",
        VerificationStatus::VerifiedOnBench => "Verified on bench",
        VerificationStatus::SimulatorOnly => "Simulator only",
        VerificationStatus::KnownInStockNotDecoded => "**Known in stock, not yet decoded**",
        VerificationStatus::NotPossibleOnGen1 => "Not possible on Gen-1",
    }
}

pub(crate) fn status_sort_rank(status: VerificationStatus) -> u8 {
    match status {
        VerificationStatus::VerifiedOnCar => 0,
        VerificationStatus::VerifiedOnBench => 1,
        VerificationStatus::SimulatorOnly => 2,
        VerificationStatus::KnownInStockNotDecoded => 3,
        VerificationStatus::NotPossibleOnGen1 => 4,
    }
}

pub(crate) fn render_capabilities_summary_md() -> String {
    let mut out = String::new();
    out.push_str("| Verification Tier | Count | Meaning |\n");
    out.push_str("| --- | ---: | --- |\n");
    for &tier in VerificationStatus::ALL {
        let count = ALL_CAPABILITIES
            .iter()
            .filter(|&&id| capability_entry(id).status == tier)
            .count();
        let meaning = match tier {
            VerificationStatus::VerifiedOnCar => {
                "Proven on real Mazda Connect Gen-1 vehicle hardware with an in-repo trace or test receipt"
            }
            VerificationStatus::VerifiedOnBench => {
                "Proven on real Gen-1 bench CMU silicon (no vehicle CAN/BCM) with an in-repo receipt"
            }
            VerificationStatus::SimulatorOnly => {
                "Implemented in `mzd-vm`; not yet confirmed on car or bench hardware"
            }
            VerificationStatus::KnownInStockNotDecoded => {
                "Known in Stock Mazda Connect firmware, not yet decoded or wired in `mzd-kit`"
            }
            VerificationStatus::NotPossibleOnGen1 => {
                "Physically limited or permanently blocked by Gen-1 zero-brick safety invariants"
            }
        };
        let _ = writeln!(
            out,
            "| {} | `{}` | {} |",
            format_status_md(tier),
            count,
            meaning
        );
    }
    let _ = writeln!(
        out,
        "| **Total cataloged capabilities** | **`{}`** | Covers 100% of `PROTOCOL_V1` ({} HAL opcodes, {} `state.shm` fields, {} status flags) plus documented Gen-1 gaps |",
        ALL_CAPABILITIES.len(),
        ALL_HAL_OPCODES.len(),
        ALL_STATE_SHM_FIELDS.len(),
        ALL_STATE_SHM_FLAGS.len(),
    );
    out
}

pub(crate) fn render_capabilities_catalog_md() -> String {
    let mut out = String::new();
    let mut first = true;
    for &domain in CapabilityDomain::ALL {
        if domain == CapabilityDomain::StillDecodingAndLimits {
            continue;
        }
        if !first {
            out.push('\n');
        }
        first = false;
        let _ = writeln!(out, "### {}. {}", domain.chapter_num(), domain.title());
        let _ = writeln!(out);
        let _ = writeln!(out, "{}", domain.summary());
        let _ = writeln!(out);
        out.push_str(
            "| Capability | Direction | Status | Plain-English Summary | Wire details |\n",
        );
        out.push_str("| --- | --- | --- | --- | --- |\n");
        let mut entries: Vec<CapabilityEntry> = ALL_CAPABILITIES
            .iter()
            .map(|&id| capability_entry(id))
            .filter(|e| e.domain == domain)
            .collect();
        entries.sort_by_key(|e| status_sort_rank(e.status));
        for e in entries {
            let _ = writeln!(
                out,
                "| **{}** | {} | {} | {} | {} |",
                escape_md_cell(e.title),
                e.direction.markdown_label(),
                format_status_md(e.status),
                escape_md_cell(e.notes),
                format_wire_ref_md(e.wire_ref),
            );
        }
    }
    out
}

pub(crate) fn render_capabilities_gaps_md() -> String {
    let mut out = String::new();
    out.push_str("### Known in Stock Mazda Connect, Not Yet Decoded\n\n");
    out.push_str("| Capability | Direction | Notes | Tracking |\n");
    out.push_str("| --- | --- | --- | --- |\n");
    for &id in ALL_CAPABILITIES {
        let e = capability_entry(id);
        if e.status != VerificationStatus::KnownInStockNotDecoded {
            continue;
        }
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} |",
            escape_md_cell(e.title),
            e.direction.markdown_label(),
            escape_md_cell(e.notes),
            format_wire_ref_md(e.wire_ref),
        );
    }

    out.push_str("\n### Not Possible / Hardware-Limited on Gen-1\n\n");
    out.push_str("| Limitation | Notes | Reference |\n");
    out.push_str("| --- | --- | --- |\n");
    for &id in ALL_CAPABILITIES {
        let e = capability_entry(id);
        if e.status != VerificationStatus::NotPossibleOnGen1 {
            continue;
        }
        let _ = writeln!(
            out,
            "| {} | {} | {} |",
            escape_md_cell(e.title),
            escape_md_cell(e.notes),
            format_wire_ref_md(e.wire_ref),
        );
    }
    out
}

pub(crate) fn render_capabilities_evidence_md() -> String {
    let mut out = String::new();
    out.push_str(
        "| Capability | Status | Backing Evidence (`cargo xtask docs --check` verified) | Conformance Suite (`mzd-conformance`) |\n",
    );
    out.push_str("| --- | --- | --- | --- |\n");
    for &id in ALL_CAPABILITIES {
        let e = capability_entry(id);
        let Some(ev) = e.evidence else {
            continue;
        };
        let conf_cell = match e.conformance_scenario {
            Some(sym) => {
                let short = sym.strip_prefix("fn ").unwrap_or(sym);
                format!("[`{short}`](../{CONFORMANCE_SUITE_REL})")
            }
            None => "—".to_string(),
        };
        let _ = writeln!(
            out,
            "| {} | {} | [`{}`](../{}) (`{}`) | {} |",
            escape_md_cell(e.title),
            format_status_md(e.status),
            ev.file,
            ev.file,
            escape_md_cell(ev.symbol),
            conf_cell,
        );
    }
    out
}

pub(crate) fn render_protocol_state_shm_md() -> String {
    let mut out = String::new();
    out.push_str("| Offset | Size | Field | Type | Meaning |\n");
    out.push_str("|---:|---:|---|---|---|\n");
    for &f in ALL_STATE_SHM_FIELDS {
        let m = state_shm_field_meta(f);
        let _ = writeln!(
            out,
            "| `{}` | {} | `{}` | `{}` | {} |",
            m.offset,
            m.size,
            m.name,
            m.wire_type,
            escape_md_cell(m.meaning),
        );
    }
    out
}

pub(crate) fn render_protocol_state_flags_md() -> String {
    let mut parts = Vec::with_capacity(ALL_STATE_SHM_FLAGS.len());
    for &flag in ALL_STATE_SHM_FLAGS {
        let m = state_shm_flag_meta(flag);
        if let Some(note) = m.note {
            parts.push(format!("`{}` `{}` ({note})", m.bit, m.name));
        } else {
            parts.push(format!("`{}` `{}`", m.bit, m.name));
        }
    }
    format!("**`flags` (`12..16`):**\n{}.\n", parts.join(" · "))
}

pub(crate) fn render_protocol_hal_events_md() -> String {
    let mut out = String::new();
    out.push_str("| Opcode | Name | Fixed Size | Fixed Fields + Optional TLVs |\n");
    out.push_str("|---|---|---:|---|\n");
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "| `0x{:04X}` | `{}` | {} | {} |",
            op as u16,
            m.wire_name,
            escape_md_cell(m.payload_spec),
            escape_md_cell(m.wire_details),
        );
    }
    out
}

pub(crate) fn render_protocol_hal_commands_md() -> String {
    let mut out = String::new();
    out.push_str("| Opcode | Name | Payload | Semantics & Safety Guards |\n");
    out.push_str("|---|---|---|---|\n");
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if !m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "| `0x{:04X}` | `{}` | {} | {} |",
            op as u16,
            m.wire_name,
            escape_md_cell(m.payload_spec),
            escape_md_cell(m.wire_details),
        );
    }
    out
}

pub(crate) fn render_protocol_audio_eq_md() -> String {
    let mut out = String::new();
    out.push_str("| `AudioEqParam` (`u8`) | Range (`i8`) | Default | Hardware Scope | VIP PID (`0x0189`) |\n");
    out.push_str("|---|---|---|---|---|\n");
    for &p in ALL_AUDIO_EQ_PARAMS {
        let m = audio_eq_param_meta(p);
        let _ = writeln!(
            out,
            "| `{}` `{}` | {} | `{}` | {} | {} |",
            p as u8,
            m.name,
            escape_md_cell(m.range_str),
            m.default_val,
            escape_md_cell(m.hardware_scope),
            escape_md_cell(m.vip_pid),
        );
    }
    out
}

pub(crate) fn render_protocol_vehicle_settings_md() -> String {
    let mut out = String::new();
    out.push_str(
        "| `key_id` (`u16`) | Enum / Canonical Key | `value_kind` | Wire Type & Meaning |\n",
    );
    out.push_str("|---:|---|---|---|\n");
    for &k in ALL_VEHICLE_SETTING_KEYS {
        let m = vehicle_setting_key_meta(k);
        let _ = writeln!(
            out,
            "| `{}` | {} | {} | {} |",
            k as u16,
            escape_md_cell(m.enum_and_key),
            escape_md_cell(m.value_kind_str),
            escape_md_cell(m.meaning),
        );
    }
    out
}

#[derive(Default)]
struct VipTally {
    total: usize,
    rx: usize,
    tx: usize,
    bidi: usize,
    verified: usize,
    observed: usize,
    decoded_static: usize,
    unknown: usize,
    car_observed: usize,
}

impl VipTally {
    fn from_iter<'a>(entries: impl Iterator<Item = &'a VipMsgEntry>) -> Self {
        let mut t = Self::default();
        for e in entries {
            t.total += 1;
            match e.dir {
                VipDirection::Rx => t.rx += 1,
                VipDirection::Tx => t.tx += 1,
                VipDirection::BiDi => t.bidi += 1,
            }
            match e.provenance {
                VipProvenance::VerifiedOnCar => t.verified += 1,
                VipProvenance::ObservedOnCarUnverified => t.observed += 1,
                VipProvenance::DecodedStaticUnverified => t.decoded_static += 1,
                VipProvenance::ObservedUnknown => t.unknown += 1,
            }
            if e.car_observed {
                t.car_observed += 1;
            }
        }
        t
    }
}

pub(crate) fn render_vip_catalog_summary_md() -> String {
    let all = VipTally::from_iter(VIP_MSG_CATALOG.iter());

    let mut out = String::new();
    let _ = writeln!(
        out,
        "**Machine-readable catalog totals (`VIP_MSG_CATALOG`, synced via `cargo xtask docs`):** `{}` entries — Direction: `Rx` `{}`, `Tx` `{}`, `BiDi` `{}` (`{}` `Rx+BiDi`, `{}` `Tx+BiDi`) · Provenance: `VerifiedOnCar` `{}`, `ObservedOnCarUnverified` `{}`, `DecodedStaticUnverified` `{}`, `ObservedUnknown` `{}` · `car_observed`: `{}`.\n",
        all.total,
        all.rx,
        all.tx,
        all.bidi,
        all.rx + all.bidi,
        all.tx + all.bidi,
        all.verified,
        all.observed,
        all.decoded_static,
        all.unknown,
        all.car_observed,
    );

    out.push_str(
        "| Domain (`VipDomain`) | Total | Rx | Tx | BiDi | Verified | Observed | Static | Unknown | Car Observed |\n",
    );
    out.push_str("|---|---:|---:|---:|---:|---:|---:|---:|---:|---:|\n");

    let domains = [
        (VipDomain::System, "System"),
        (VipDomain::Input, "Input"),
        (VipDomain::PublicCan, "PublicCan"),
        (VipDomain::PrivateCan, "PrivateCan"),
        (VipDomain::Audio, "Audio"),
        (VipDomain::Diagnostics, "Diagnostics"),
    ];
    for (dom, label) in domains {
        let d = VipTally::from_iter(VIP_MSG_CATALOG.iter().filter(|e| e.domain == dom));
        let _ = writeln!(
            out,
            "| `{label}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` | `{}` |",
            d.total,
            d.rx,
            d.tx,
            d.bidi,
            d.verified,
            d.observed,
            d.decoded_static,
            d.unknown,
            d.car_observed,
        );
    }
    let _ = writeln!(
        out,
        "| **Total** | **`{}`** | **`{}`** | **`{}`** | **`{}`** | **`{}`** | **`{}`** | **`{}`** | **`{}`** | **`{}`** |",
        all.total,
        all.rx,
        all.tx,
        all.bidi,
        all.verified,
        all.observed,
        all.decoded_static,
        all.unknown,
        all.car_observed,
    );
    out
}

pub(crate) fn render_mzd_vm_script_dsl_md() -> String {
    let mut out = String::new();
    out.push_str("| Command | Syntax | Summary |\n");
    out.push_str("| --- | --- | --- |\n");
    for c in SCRIPT_COMMANDS {
        let _ = writeln!(
            out,
            "| `{}` | `{}` | {} |",
            escape_md_cell(c.command),
            escape_md_cell(c.syntax),
            escape_md_cell(c.summary),
        );
    }
    out
}

pub(crate) fn render_mzd_guest_toml_schema_md() -> String {
    let mut out = String::new();
    out.push_str("| Section | Key | Type | Required | Description |\n");
    out.push_str("| --- | --- | --- | --- | --- |\n");
    for f in GUEST_TOML_SCHEMA {
        let req = if f.required { "Yes" } else { "No" };
        let _ = writeln!(
            out,
            "| `{}` | `{}` | `{}` | {} | {} |",
            escape_md_cell(f.section),
            escape_md_cell(f.key),
            escape_md_cell(f.ty),
            req,
            escape_md_cell(f.description),
        );
    }
    out
}

pub(crate) fn render_mzd_check_elf_rules_md() -> String {
    let mut out = String::new();
    out.push_str("| Rule | Enforced Requirement | Common Pitfall |\n");
    out.push_str("| --- | --- | --- |\n");
    for r in ELF_CHECK_RULES {
        let _ = writeln!(
            out,
            "| **{}** | {} | {} |",
            escape_md_cell(r.rule),
            escape_md_cell(r.requirement),
            escape_md_cell(r.common_pitfall),
        );
    }
    out
}
