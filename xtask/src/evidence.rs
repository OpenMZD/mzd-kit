// SPDX-License-Identifier: GPL-3.0-or-later
//! Capability verification evidence, conformance scenario, and `WireRef` target checking.

use crate::markdown::{collect_markdown_anchors, is_safe_rel_path};
use crate::CONFORMANCE_SUITE_REL;
use mzd_protocol::{capability_entry, CapabilityEntry, CapabilityId, WireRef, ALL_CAPABILITIES};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

struct EvidenceChecker<'a> {
    root: &'a Path,
    site_html: String,
    proto_anchors: HashSet<String>,
    conformance_src: String,
    file_cache: BTreeMap<PathBuf, String>,
    md_anchor_cache: BTreeMap<PathBuf, HashSet<String>>,
    errors: Vec<String>,
}

impl<'a> EvidenceChecker<'a> {
    fn load(root: &'a Path) -> Result<Self, Vec<String>> {
        let site_path = root.join("docs/site/index.html");
        let site_html = fs::read_to_string(&site_path)
            .map_err(|e| vec![format!("failed to read {}: {e}", site_path.display())])?;

        let proto_path = root.join("docs/PROTOCOL_V1.md");
        let proto_anchors = fs::read_to_string(&proto_path)
            .map(|s| collect_markdown_anchors(&s))
            .map_err(|e| vec![format!("failed to read {}: {e}", proto_path.display())])?;

        let conformance_path = root.join(CONFORMANCE_SUITE_REL);
        let conformance_src = fs::read_to_string(&conformance_path).map_err(|e| {
            vec![format!(
                "failed to read {}: {e}",
                conformance_path.display()
            )]
        })?;

        Ok(Self {
            root,
            site_html,
            proto_anchors,
            conformance_src,
            file_cache: BTreeMap::new(),
            md_anchor_cache: BTreeMap::new(),
            errors: Vec::new(),
        })
    }

    fn verify_entry(&mut self, id: CapabilityId) {
        let entry = capability_entry(id);
        self.verify_evidence(id, &entry);
        if let Some(scenario) = entry.conformance_scenario {
            if !self.conformance_src.contains(scenario) {
                self.errors.push(format!(
                    "{id:?}: conformance_scenario {scenario:?} not found in {CONFORMANCE_SUITE_REL}"
                ));
            }
        }
        self.verify_wire_ref(id, entry.wire_ref);
    }

    fn verify_evidence(&mut self, id: CapabilityId, entry: &CapabilityEntry) {
        if !entry.status.requires_evidence() {
            if entry.evidence.is_some() {
                self.errors.push(format!(
                    "{id:?} ({}) must not attach verified hardware evidence",
                    entry.status.label()
                ));
            }
            return;
        }
        let Some(ev) = entry.evidence else {
            self.errors.push(format!(
                "{id:?} ({}) is missing VerificationEvidence",
                entry.status.label()
            ));
            return;
        };
        if !is_safe_rel_path(ev.file) {
            self.errors
                .push(format!("{id:?} has unsafe evidence path {:?}", ev.file));
            return;
        }
        let full = self.root.join(ev.file);
        match fs::symlink_metadata(&full) {
            Ok(meta) if meta.file_type().is_file() => {
                if !self.file_cache.contains_key(&full) {
                    match fs::read_to_string(&full) {
                        Ok(s) => {
                            self.file_cache.insert(full.clone(), s);
                        }
                        Err(e) => {
                            self.errors.push(format!(
                                "{id:?}: failed reading evidence file {}: {e}",
                                ev.file
                            ));
                            return;
                        }
                    }
                }
                let text = self.file_cache.get(&full).map_or("", String::as_str);
                if !text.is_empty() && !text.contains(ev.symbol) {
                    self.errors.push(format!(
                        "{id:?}: evidence symbol {:?} not found in {}",
                        ev.symbol, ev.file
                    ));
                }
            }
            Ok(_) => self.errors.push(format!(
                "{id:?}: evidence path {} is not a regular file",
                ev.file
            )),
            Err(e) => self
                .errors
                .push(format!("{id:?}: evidence file {} missing: {e}", ev.file)),
        }
    }

    fn verify_wire_ref(&mut self, id: CapabilityId, wire_ref: WireRef) {
        match wire_ref {
            WireRef::Protocol {
                protocol_anchor,
                site_anchor,
                ..
            } => {
                if !self.proto_anchors.contains(protocol_anchor) {
                    self.errors.push(format!(
                        "{id:?}: protocol_anchor {protocol_anchor:?} not found among docs/PROTOCOL_V1.md headings"
                    ));
                }
                let needle = format!("id=\"{site_anchor}\"");
                if !self.site_html.contains(&needle) {
                    self.errors.push(format!(
                        "{id:?}: site_anchor {site_anchor:?} ({needle}) not found in docs/site/index.html"
                    ));
                }
            }
            WireRef::Doc {
                doc_rel_path,
                site_anchor,
                ..
            } => {
                let mut parts = doc_rel_path.splitn(2, '#');
                let file_part = parts.next().unwrap_or(doc_rel_path);
                let frag = parts.next();
                let resolved = self.root.join("docs").join(file_part);
                if !resolved.is_file() {
                    self.errors.push(format!(
                        "{id:?}: referenced doc {doc_rel_path} does not exist (resolved {})",
                        resolved.display()
                    ));
                } else if let Some(anchor) = frag {
                    let anchors =
                        self.md_anchor_cache
                            .entry(resolved.clone())
                            .or_insert_with(|| {
                                fs::read_to_string(&resolved)
                                    .map(|s| collect_markdown_anchors(&s))
                                    .unwrap_or_default()
                            });
                    if !anchors.contains(anchor) {
                        self.errors.push(format!(
                            "{id:?}: doc anchor #{anchor} not found in {file_part}"
                        ));
                    }
                }
                if let Some(anchor) = site_anchor {
                    let needle = format!("id=\"{anchor}\"");
                    if !self.site_html.contains(&needle) {
                        self.errors.push(format!(
                            "{id:?}: doc site_anchor {anchor:?} not found in docs/site/index.html"
                        ));
                    }
                }
            }
            WireRef::Issue { number, .. } => {
                if number == 0 {
                    self.errors.push(format!("{id:?}: invalid GitHub issue #0"));
                }
            }
        }
    }
}

pub(crate) fn verify_all_evidence_and_links(root: &Path) -> Result<(), Vec<String>> {
    let mut checker = EvidenceChecker::load(root)?;
    for &id in ALL_CAPABILITIES {
        checker.verify_entry(id);
    }
    if checker.errors.is_empty() {
        Ok(())
    } else {
        Err(checker.errors)
    }
}
