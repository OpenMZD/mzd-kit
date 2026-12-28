// SPDX-License-Identifier: GPL-3.0-or-later
//! HTML fragment generators for `docs/site/index.html`.

use crate::render_md::status_sort_rank;
use crate::REPO_GITHUB_BASE;
use mzd_protocol::{
    capability_entry, hal_opcode_meta, state_shm_field_meta, state_shm_flag_meta, CapabilityDomain,
    CapabilityEntry, VerificationStatus, WireRef, ALL_CAPABILITIES, ALL_HAL_OPCODES,
    ALL_STATE_SHM_FIELDS, ALL_STATE_SHM_FLAGS,
};
use std::fmt::Write as _;

fn html_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Convert lightweight inline Markdown (`code`, **bold**) to safe HTML.
pub(crate) fn render_inline_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 16);
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_code = false;
    let mut in_bold = false;

    while i < bytes.len() {
        if bytes[i] == b'`' {
            if in_code {
                out.push_str("</code>");
                in_code = false;
            } else {
                out.push_str("<code>");
                in_code = true;
            }
            i += 1;
            continue;
        }
        if !in_code && i + 1 < bytes.len() && bytes[i] == b'*' && bytes[i + 1] == b'*' {
            if in_bold {
                out.push_str("</strong>");
                in_bold = false;
            } else {
                out.push_str("<strong>");
                in_bold = true;
            }
            i += 2;
            continue;
        }
        let ch = s[i..].chars().next().expect("valid utf-8 boundary");
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            _ => out.push(ch),
        }
        i += ch.len_utf8();
    }
    if in_code {
        out.push_str("</code>");
    }
    if in_bold {
        out.push_str("</strong>");
    }
    out
}

fn status_dot_class(status: VerificationStatus) -> &'static str {
    match status {
        VerificationStatus::VerifiedOnCar => "dot-car",
        VerificationStatus::VerifiedOnBench => "dot-bench",
        VerificationStatus::SimulatorOnly => "dot-sim",
        VerificationStatus::KnownInStockNotDecoded => "dot-gap",
        VerificationStatus::NotPossibleOnGen1 => "dot-no",
    }
}

fn format_card_action_html(w: WireRef, chapter_slug: &str) -> String {
    match w {
        WireRef::Protocol {
            label, site_anchor, ..
        } => format!(
            "<a class=\"cap-spec-link\" href=\"#{anchor}\" data-api-anchor=\"#{anchor}\" data-from-cap=\"{slug}\" title=\"{title}\">Wire spec &rarr;</a>",
            anchor = html_escape(site_anchor),
            slug = html_escape(chapter_slug),
            title = html_escape(&format!("Open {label} in API Reference")),
        ),
        WireRef::Doc {
            label,
            doc_rel_path,
            site_anchor,
        } => {
            if let Some(anchor) = site_anchor {
                format!(
                    "<a class=\"cap-spec-link\" href=\"#{anchor}\" data-api-anchor=\"#{anchor}\" data-from-cap=\"{slug}\" title=\"{title}\">Read guide &rarr;</a>",
                    anchor = html_escape(anchor),
                    slug = html_escape(chapter_slug),
                    title = html_escape(label),
                )
            } else {
                let clean = doc_rel_path.trim_start_matches("../");
                let path = if doc_rel_path.starts_with("../") {
                    clean.to_string()
                } else {
                    format!("docs/{clean}")
                };
                format!(
                    "<a class=\"cap-spec-link\" href=\"{REPO_GITHUB_BASE}/blob/main/{path}\" target=\"_blank\" rel=\"noopener\" title=\"{title}\">Read guide &rarr;</a>",
                    title = html_escape(label),
                )
            }
        }
        WireRef::Issue { label, number } => format!(
            "<a class=\"cap-spec-link\" href=\"{REPO_GITHUB_BASE}/issues/{number}\" target=\"_blank\" rel=\"noopener\" title=\"{title}\">Track #{number} &rarr;</a>",
            title = html_escape(label),
        ),
    }
}

fn render_cap_card_html(e: &CapabilityEntry) -> String {
    let search_blob = html_escape(&format!(
        "{} {} {} {} {} {} {}",
        e.domain.title(),
        e.title,
        e.status.label(),
        e.status.short_label(),
        e.notes,
        e.tech_note,
        e.direction.human_arrow(),
    ))
    .to_ascii_lowercase();

    format!(
        "            <article class=\"cap-card\" data-status=\"{status_key}\" data-search=\"{search}\">\n\
         \x20             <div class=\"cap-card-meta\">\n\
         \x20               <span class=\"cap-badge {dot_cls}\" title=\"{full_status}\"><span class=\"cap-dot\" aria-hidden=\"true\"></span>{short_status}</span>\n\
         \x20               <span class=\"cap-dir-chip\" title=\"{dir_tip}\">{dir_arrow}</span>\n\
         \x20             </div>\n\
         \x20             <h3 class=\"cap-card-title\">{title}</h3>\n\
         \x20             <p class=\"cap-card-desc\">{desc}</p>\n\
         \x20             <div class=\"cap-card-foot\">\n\
         \x20               <details class=\"cap-tech\">\n\
         \x20                 <summary>Technical details</summary>\n\
         \x20                 <p class=\"cap-tech-body\">{tech}</p>\n\
         \x20               </details>\n\
         \x20               {action}\n\
         \x20             </div>\n\
         \x20           </article>\n",
        status_key = e.status.filter_key(),
        search = search_blob,
        dot_cls = status_dot_class(e.status),
        full_status = html_escape(e.status.label()),
        short_status = html_escape(e.status.short_label()),
        dir_tip = html_escape(e.direction.direction_tooltip()),
        dir_arrow = html_escape(e.direction.human_arrow()),
        title = html_escape(e.title),
        desc = html_escape(e.notes),
        tech = render_inline_html(e.tech_note),
        action = format_card_action_html(e.wire_ref, e.domain.slug()),
    )
}

fn write_cap_sidebar(out: &mut String) {
    // Sticky Left Chapter Navigation Sidebar
    out.push_str("    <aside class=\"cap-sidebar\" aria-label=\"Capability chapters\">\n");
    out.push_str("      <div class=\"nav-group\">\n");
    out.push_str("        <div class=\"nav-label\">Chapters</div>\n");
    for (idx, &domain) in CapabilityDomain::ALL.iter().enumerate() {
        let count = ALL_CAPABILITIES
            .iter()
            .filter(|&&id| capability_entry(id).domain == domain)
            .count();
        let active_cls = if idx == 0 { " active" } else { "" };
        let _ = writeln!(
            out,
            "        <a class=\"cap-nav-link{active_cls}\" href=\"#cap-{slug}\" data-cap-nav=\"{slug}\"><span class=\"cap-nav-num\">{num}</span><span class=\"cap-nav-text\">{title}</span><span class=\"cap-nav-count\" data-cap-nav-count=\"{slug}\">{count}</span></a>",
            slug = domain.slug(),
            num = domain.chapter_num(),
            title = html_escape(domain.title()),
        );
    }
    out.push_str("      </div>\n");

    out.push_str("      <div class=\"cap-legend\">\n");
    out.push_str("        <div class=\"nav-label\">Verification</div>\n");
    for &tier in VerificationStatus::ALL {
        let _ = writeln!(
            out,
            "        <div class=\"cap-legend-item\"><span class=\"cap-dot {dot}\" aria-hidden=\"true\"></span><span>{lbl}</span></div>",
            dot = status_dot_class(tier),
            lbl = html_escape(tier.short_label()),
        );
    }
    out.push_str("      </div>\n");

    out.push_str("      <div class=\"nav-group cap-side-links\">\n");
    out.push_str("        <div class=\"nav-label\">Go Deeper</div>\n");
    out.push_str("        <a class=\"nav-link\" href=\"#api\" data-goto-view=\"api\">API Reference &rarr;</a>\n");
    out.push_str("        <a class=\"nav-link\" href=\"https://github.com/aeharding/mzd-kit/blob/main/docs/HARDWARE_GUIDANCE.md\" target=\"_blank\" rel=\"noopener\">Hardware Guide &rarr;</a>\n");
    out.push_str("        <a class=\"nav-link\" href=\"https://github.com/aeharding/mzd-kit/blob/main/docs/CAPABILITIES.md\" target=\"_blank\" rel=\"noopener\">Markdown Catalog &rarr;</a>\n");
    out.push_str("      </div>\n");
    out.push_str("    </aside>\n\n");
}

fn write_cap_hero_and_toolbar(out: &mut String) {
    out.push_str("      <header class=\"cap-hero\" id=\"capabilities\">\n");
    out.push_str(
        "        <p class=\"cap-eyebrow\">Mazda Connect Gen-1 &middot; Capability Catalog</p>\n",
    );
    out.push_str("        <h1>What your OS and your Mazda can exchange.</h1>\n");
    out.push_str("        <p class=\"cap-hero-sub\">A plain-English tour of everything your car shares with a custom OS&mdash;from the 7-inch screen and backup camera to Bose audio, steering controls, and battery safety. Safe defaults run out of the box, with full Linux root freedom and zero-interference opt-outs whenever you want direct control.</p>\n");
    out.push_str("      </header>\n\n");

    // Compact Filter + Search Toolbar
    out.push_str(
        "      <div class=\"cap-toolbar\" role=\"region\" aria-label=\"Filter capabilities\">\n",
    );
    out.push_str(
        "        <div class=\"cap-filters\" role=\"group\" aria-label=\"Filter by verification status\">\n",
    );
    let _ = writeln!(
        out,
        "          <button class=\"cap-filter-btn active\" type=\"button\" data-cap-filter=\"all\" aria-pressed=\"true\">All <span class=\"cap-count\">{}</span></button>",
        ALL_CAPABILITIES.len()
    );
    for &tier in VerificationStatus::ALL {
        let count = ALL_CAPABILITIES
            .iter()
            .filter(|&&id| capability_entry(id).status == tier)
            .count();
        let _ = writeln!(
            out,
            "          <button class=\"cap-filter-btn\" type=\"button\" data-cap-filter=\"{key}\" aria-pressed=\"false\"><span class=\"cap-dot {dot}\" aria-hidden=\"true\"></span>{lbl} <span class=\"cap-count\">{count}</span></button>",
            key = tier.filter_key(),
            dot = status_dot_class(tier),
            lbl = html_escape(tier.short_label()),
        );
    }
    out.push_str("        </div>\n");
    out.push_str("        <label class=\"cap-search-wrap\">\n");
    out.push_str("          <span class=\"sr-only\">Search capabilities</span>\n");
    out.push_str("          <input id=\"capSearch\" class=\"cap-search\" type=\"search\" placeholder=\"Search (e.g. Bose, camera, GPS, CarPlay)...\" autocomplete=\"off\" />\n");
    out.push_str("        </label>\n");
    out.push_str("      </div>\n");
    out.push_str("      <p id=\"capEmpty\" class=\"cap-empty\" hidden>No capabilities match that filter. Try clearing the search or choosing <strong>All</strong>.</p>\n\n");
}

fn write_cap_chapter(out: &mut String, domain: CapabilityDomain) {
    let mut entries: Vec<CapabilityEntry> = ALL_CAPABILITIES
        .iter()
        .map(|&id| capability_entry(id))
        .filter(|e| e.domain == domain)
        .collect();
    entries.sort_by_key(|e| status_sort_rank(e.status));

    let extra_cls = if domain == CapabilityDomain::StillDecodingAndLimits {
        " cap-chapter-limits"
    } else {
        ""
    };
    let _ = writeln!(
        out,
        "      <section class=\"cap-chapter{extra_cls}\" id=\"cap-{slug}\" data-cap-domain=\"{slug}\">",
        slug = domain.slug(),
    );
    let _ = writeln!(
        out,
        "        <header class=\"cap-chapter-head\">\n\
         \x20         <span class=\"cap-chapter-num\">Chapter {num}</span>\n\
         \x20         <div class=\"cap-chapter-title-row\">\n\
         \x20           <h2>{title}</h2>\n\
         \x20           <span class=\"cap-domain-count\">{count}</span>\n\
         \x20         </div>\n\
         \x20         <p>{summary}</p>\n\
         \x20       </header>",
        num = domain.chapter_num(),
        title = html_escape(domain.title()),
        count = entries.len(),
        summary = html_escape(domain.summary()),
    );

    if domain == CapabilityDomain::StillDecodingAndLimits {
        write_cap_subgroup(
            out,
            "stock-gap",
            "Known in Mazda&rsquo;s factory software &mdash; still decoding",
            entries
                .iter()
                .filter(|e| e.status == VerificationStatus::KnownInStockNotDecoded),
        );
        write_cap_subgroup(
            out,
            "not-possible",
            "Permanent Gen-1 hardware &amp; zero-brick limits",
            entries
                .iter()
                .filter(|e| e.status == VerificationStatus::NotPossibleOnGen1),
        );
        out.push_str("        <p class=\"cap-sim-callout\">Items marked <strong>Simulator only</strong> in earlier chapters (steering wheel angle, gear/parking brake, car customization settings, windshield HUD, live Bluetooth pairing, and door-unlock pre-wake) already work in the laptop simulator while awaiting live in-car verification.</p>\n");
    } else {
        out.push_str("        <div class=\"cap-grid\">\n");
        for e in &entries {
            out.push_str(&render_cap_card_html(e));
        }
        out.push_str("        </div>\n");
    }
    out.push_str("      </section>\n\n");
}

fn write_cap_subgroup<'a>(
    out: &mut String,
    subgroup_key: &str,
    heading: &str,
    entries: impl Iterator<Item = &'a CapabilityEntry>,
) {
    let _ = writeln!(
        out,
        "        <div class=\"cap-subgroup\" data-cap-subgroup=\"{subgroup_key}\">"
    );
    let _ = writeln!(out, "          <h3 class=\"cap-subhead\">{heading}</h3>");
    out.push_str("          <div class=\"cap-grid\">\n");
    for e in entries {
        out.push_str(&render_cap_card_html(e));
    }
    out.push_str("          </div>\n");
    out.push_str("        </div>\n");
}

pub(crate) fn render_site_capabilities_html() -> String {
    let mut out = String::new();
    out.push_str("  <div class=\"cap-shell\">\n");
    write_cap_sidebar(&mut out);

    // Main Generous Content Column
    out.push_str("    <div class=\"cap-main\">\n");
    write_cap_hero_and_toolbar(&mut out);
    for &domain in CapabilityDomain::ALL {
        write_cap_chapter(&mut out, domain);
    }
    out.push_str("    </div>\n");
    out.push_str("  </div>\n");
    out
}

pub(crate) fn render_site_state_shm_fields_html() -> String {
    let mut out = String::new();
    for &f in ALL_STATE_SHM_FIELDS {
        let m = state_shm_field_meta(f);
        let _ = writeln!(
            out,
            "              <tr><td class=\"num\">{}..{}</td><td class=\"num\">{} B</td><td class=\"mono\">{}</td><td class=\"mono\">{}</td><td>{}</td></tr>",
            m.offset,
            m.offset + m.size,
            m.size,
            html_escape(m.name),
            html_escape(m.wire_type),
            render_inline_html(m.meaning),
        );
    }
    out
}

pub(crate) fn render_site_state_shm_flags_html() -> String {
    let mut out = String::new();
    for &flag in ALL_STATE_SHM_FLAGS {
        let m = state_shm_flag_meta(flag);
        let _ = writeln!(
            out,
            "          <span class=\"pill\"><b>{}</b>{}</span>",
            m.bit,
            html_escape(m.name),
        );
    }
    out
}

pub(crate) fn render_site_hal_events_html() -> String {
    let mut out = String::new();
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "                <tr><td class=\"num\">0x{:04X}</td><td><code>{}</code> ({}) &mdash; {}</td></tr>",
            op as u16,
            html_escape(m.wire_name),
            render_inline_html(m.payload_spec),
            render_inline_html(m.site_brief),
        );
    }
    out
}

pub(crate) fn render_site_hal_commands_html() -> String {
    let mut out = String::new();
    for &op in ALL_HAL_OPCODES {
        let m = hal_opcode_meta(op);
        if !m.is_command {
            continue;
        }
        let _ = writeln!(
            out,
            "                <tr><td class=\"num\">0x{:04X}</td><td><code>{}</code> &mdash; {}</td></tr>",
            op as u16,
            html_escape(m.wire_name),
            render_inline_html(m.site_brief),
        );
    }
    out
}
