// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit and repository verification tests for `xtask`.

use super::*;
use crate::evidence::verify_all_evidence_and_links;
use crate::hygiene::{
    check_ambiguous_wire_ranges_in_text, check_hello_cmu_readme_dep_honesty,
    check_retired_tokens_in_text, verify_doc_hygiene, verify_markdown_links_and_anchors,
};
use crate::markdown::collect_markdown_anchors;
use crate::render_html::render_inline_html;

#[test]
fn verified_capability_evidence_and_wire_links_exist_in_repo() {
    let root = repo_root();
    if let Err(errs) = verify_all_evidence_and_links(&root) {
        panic!("evidence/link verification failed:\n{}", errs.join("\n"));
    }
}

#[test]
fn generated_docs_are_in_sync_with_mzd_protocol() {
    let root = repo_root();
    if let Err(errs) = sync_generated_docs(&root, true) {
        panic!(
            "generated docs drifted from mzd-protocol::catalog (run `cargo xtask docs`):\n{}",
            errs.join("\n")
        );
    }
}

#[test]
fn marker_rewriter_preserves_surrounding_prose_and_fails_closed() {
    let doc = "Header\n<!-- generated:demo:start -->\nold\n<!-- generated:demo:end -->\nFooter\n";
    let updated = replace_marker_region(doc, "demo", "new line 1\nnew line 2\n").unwrap();
    assert_eq!(
        updated,
        "Header\n<!-- generated:demo:start -->\nnew line 1\nnew line 2\n<!-- generated:demo:end -->\nFooter\n"
    );

    assert!(replace_marker_region("no markers", "demo", "x").is_err());
    let dup =
        "<!-- generated:demo:start --><!-- generated:demo:start --><!-- generated:demo:end -->";
    assert!(replace_marker_region(dup, "demo", "x").is_err());
    let rev = "<!-- generated:demo:end -->\n<!-- generated:demo:start -->";
    assert!(replace_marker_region(rev, "demo", "x").is_err());
}

#[test]
fn inline_markdown_to_html_escapes_html_safely() {
    assert_eq!(
        render_inline_html("Use `$MZD_DRM_DEVICE` (`< 50 ns`) & **never** `<script>`"),
        "Use <code>$MZD_DRM_DEVICE</code> (<code>&lt; 50 ns</code>) &amp; <strong>never</strong> <code>&lt;script&gt;</code>"
    );
}

#[test]
fn repo_doc_hygiene_passes_cleanly() {
    let root = repo_root();
    if let Err(errs) = verify_doc_hygiene(&root) {
        panic!("doc hygiene verification failed:\n{}", errs.join("\n"));
    }
}

#[test]
fn markdown_anchor_slugger_handles_formatting_and_duplicates() {
    let md = "\
# Intro\n\
## [`Foo` & **Bar**](README.md)\n\
## Intro\n\
## Intro\n\
```markdown\n\
# Not A Heading\n\
```\n";
    let anchors = collect_markdown_anchors(md);
    assert!(anchors.contains("intro"));
    assert!(anchors.contains("intro-1"));
    assert!(anchors.contains("intro-2"));
    assert!(anchors.contains("foo--bar"));
    assert!(!anchors.contains("not-a-heading"));
}

#[test]
fn markdown_link_checker_catches_bad_paths_escapes_and_anchors() {
    struct TempDirGuard(PathBuf);
    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
    let tmp = TempDirGuard(
        std::env::temp_dir().join(format!("mzd-xtask-links-test-{}", std::process::id())),
    );
    let _ = fs::remove_dir_all(&tmp.0);
    fs::create_dir_all(tmp.0.join("docs")).unwrap();
    fs::write(
        tmp.0.join("docs/target.md"),
        "# Alpha\n\n## Alpha\n\n## `Beta` Section\n",
    )
    .unwrap();
    fs::write(
        tmp.0.join("docs/good.md"),
        "See [ok](target.md#alpha), [dup](target.md#alpha-1), [fmt](target.md#beta-section), \
         [ext](https://example.com/x), and `[ignored](missing.md#nope)`.\n\
         ```\n[fenced](missing.md#nope)\n```\n",
    )
    .unwrap();
    assert!(verify_markdown_links_and_anchors(
        &tmp.0,
        &[
            PathBuf::from("docs/good.md"),
            PathBuf::from("docs/target.md")
        ]
    )
    .is_ok());

    fs::write(
        tmp.0.join("docs/bad.md"),
        "```inline``` see [after-inline](still-missing.md)\n\
         literal ` then [after-odd-tick](odd-tick.md)\n\
         ``unclosed` [after-mismatch-tick](mismatch-tick.md)\n\
         [missing](nope.md)\n\
         [escape](../../etc/passwd)\n\
         [bad-anchor](target.md#alpha-2)\n",
    )
    .unwrap();
    let errs = verify_markdown_links_and_anchors(
        &tmp.0,
        &[
            PathBuf::from("docs/bad.md"),
            PathBuf::from("docs/target.md"),
        ],
    )
    .unwrap_err();
    assert_eq!(errs.len(), 6, "expected 6 link errors, got: {errs:?}");
    assert!(errs[0].contains("still-missing.md"));
    assert!(errs[1].contains("odd-tick.md"));
    assert!(errs[2].contains("mismatch-tick.md"));
    assert!(errs[3].contains("broken relative link"));
    assert!(errs[4].contains("escapes repository root"));
    assert!(errs[5].contains("broken heading anchor"));
}

#[test]
fn retired_token_lint_catches_banned_tokens_and_passes_clean_text() {
    assert!(check_retired_tokens_in_text(
        "docs/clean.md",
        "i.MX6Q fused dual-core, MAX9259 + MAX9264, Hold Back while booting, VehicleSettingKey 0..=31"
    )
    .is_empty());

    let bad = "\
line1: quad-core Cortex-A9\n\
line2: paired with MAX9260 deserializer\n\
line3: MAX9265 deserializer\n\
line4: legacy 5 s escape hatch\n\
line5: VehicleSettingKey 0..=10\n\
line6: Split-TOOB dual-boot\n\
line7: send `M take` on hid.sock\n\
line8: send M untake and M keyframe\n\
line9: pass --debug-udp to cprxd\n";
    let errs = check_retired_tokens_in_text("docs/bad.md", bad);
    assert_eq!(
        errs.len(),
        10,
        "expected 10 retired-token errors, got: {errs:?}"
    );
    // Ensure `DRM takeover` never false-positives on `M take`.
    assert!(check_retired_tokens_in_text("docs/ok.md", "DRM takeover active").is_empty());

    // hello-cmu dependency honesty lint.
    let cargo_with_ab =
        "[dependencies]\nab_glyph = \"0.2\"\nlibc = \"0.2\"\nmzd-protocol = { path = \"x\" }\n";
    assert!(!check_hello_cmu_readme_dep_honesty(
        cargo_with_ab,
        "Built with **zero external crates beyond `libc`**."
    )
    .is_empty());
    assert!(check_hello_cmu_readme_dep_honesty(
        cargo_with_ab,
        "Uses `ab_glyph` for anti-aliased typography."
    )
    .is_empty());
}

#[test]
fn wire_range_lint_catches_ambiguous_ranges_and_allows_valid_slices() {
    let valid = "\
frame[0..2], payload[0..len], lane[0..8], text[0..5], b[0..10], buf[0..2]\n\
p[1..=5], p[2..], 0x0100..=0x0120, tcp[0..4]\n";
    assert!(check_ambiguous_wire_ranges_in_text("docs/clean.md", valid).is_empty());

    let bad = "\
bad1: p[1..5] payload span\n\
bad2: 0x0100..0x0120 hex span\n";
    let errs = check_ambiguous_wire_ranges_in_text("docs/bad.md", bad);
    assert_eq!(errs.len(), 2, "expected 2 range errors, got: {errs:?}");
    assert!(errs[0].contains("p[1..5]"));
    assert!(errs[1].contains("0x0100..0x0120"));
}
