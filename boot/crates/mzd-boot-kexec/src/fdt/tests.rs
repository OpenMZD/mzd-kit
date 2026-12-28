// SPDX-License-Identifier: GPL-3.0-or-later

#![forbid(unsafe_code)]

use super::*;

fn build_synthetic_dtb(include_chosen: bool, bootargs: Option<&str>) -> Vec<u8> {
    let mut strings = Vec::new();
    let mut st = Vec::new();
    // root "/"
    st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
    st.extend_from_slice(&[0u8; 4]);
    let compat_off = intern_string(&mut strings, "compatible").unwrap();
    push_prop(&mut st, compat_off, b"mazda,gen1-cmu\0").unwrap();

    if include_chosen {
        st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        st.extend_from_slice(b"chosen\0\0");
        if let Some(args) = bootargs {
            let ba_off = intern_string(&mut strings, "bootargs").unwrap();
            let mut v = args.as_bytes().to_vec();
            v.push(0);
            push_prop(&mut st, ba_off, &v).unwrap();
        }
        // Nested child node under /chosen whose own `bootargs` property must stay untouched
        // AND must appear AFTER all `/chosen` properties (Devicetree Spec §5.4.1).
        st.extend_from_slice(&FDT_BEGIN_NODE.to_be_bytes());
        st.extend_from_slice(b"sub\0");
        let sub_ba_off = intern_string(&mut strings, "bootargs").unwrap();
        push_prop(&mut st, sub_ba_off, b"nested-unchanged\0").unwrap();
        st.extend_from_slice(&FDT_END_NODE.to_be_bytes());

        st.extend_from_slice(&FDT_END_NODE.to_be_bytes());
    }

    // close root
    st.extend_from_slice(&FDT_END_NODE.to_be_bytes());
    st.extend_from_slice(&FDT_END.to_be_bytes());

    let off_mem_rsvmap = 48usize;
    let rsv_len = 32usize; // 1 entry + terminator
    let off_dt_struct = off_mem_rsvmap + rsv_len;
    let off_dt_strings = off_dt_struct + st.len();
    let totalsize = align4(off_dt_strings + strings.len()).unwrap();

    let mut blob = Vec::with_capacity(totalsize);
    blob.extend_from_slice(&FDT_MAGIC);
    blob.extend_from_slice(&(totalsize as u32).to_be_bytes());
    blob.extend_from_slice(&(off_dt_struct as u32).to_be_bytes());
    blob.extend_from_slice(&(off_dt_strings as u32).to_be_bytes());
    blob.extend_from_slice(&(off_mem_rsvmap as u32).to_be_bytes());
    blob.extend_from_slice(&17u32.to_be_bytes());
    blob.extend_from_slice(&16u32.to_be_bytes());
    blob.extend_from_slice(&0u32.to_be_bytes());
    blob.extend_from_slice(&(strings.len() as u32).to_be_bytes());
    blob.extend_from_slice(&(st.len() as u32).to_be_bytes());
    blob.resize(off_mem_rsvmap, 0);
    // 1 reserved region + terminator
    blob.extend_from_slice(&0x1800_0000u64.to_be_bytes());
    blob.extend_from_slice(&0x0030_0000u64.to_be_bytes());
    blob.extend_from_slice(&0u64.to_be_bytes());
    blob.extend_from_slice(&0u64.to_be_bytes());
    blob.extend_from_slice(&st);
    blob.extend_from_slice(&strings);
    blob.resize(totalsize, 0);
    blob
}

/// Verify Devicetree Spec §5.4.1: inside every node, NO `FDT_PROP` appears after a child `FDT_BEGIN_NODE`.
fn assert_props_precede_subnodes(dtb: &[u8]) {
    let hdr = parse_header(dtb).unwrap();
    let st = &dtb[hdr.off_dt_struct..hdr.off_dt_struct + hdr.size_dt_struct];
    let mut pos = 0usize;
    let mut saw_child_stack: Vec<bool> = Vec::new();
    while pos < st.len() {
        let tok = read_be_u32(st, pos).unwrap();
        pos += 4;
        match tok {
            FDT_BEGIN_NODE => {
                if let Some(parent_saw_child) = saw_child_stack.last_mut() {
                    *parent_saw_child = true;
                }
                let (_, consumed) = read_cstr(st, pos).unwrap();
                pos += align4(consumed).unwrap();
                saw_child_stack.push(false);
            }
            FDT_END_NODE => {
                saw_child_stack.pop().unwrap();
            }
            FDT_PROP => {
                assert!(
                    !*saw_child_stack.last().unwrap(),
                    "Devicetree Spec §5.4.1 violated: FDT_PROP emitted after child subnode"
                );
                let len = read_be_u32(st, pos).unwrap() as usize;
                pos += 8 + align4(len).unwrap();
            }
            FDT_NOP => {}
            FDT_END => break,
            other => panic!("unexpected token {other}"),
        }
    }
}

#[test]
fn patches_existing_chosen_with_subnode_respecting_spec_ordering() {
    let orig = build_synthetic_dtb(true, Some("console=ttymxc1,115200 quiet"));
    let patched = patch_fdt_chosen(
        &orig,
        &["mzd_boot.live_usb=1", "quiet"],
        Some((0x1c00_0000, 0x1c45_0000)),
    )
    .expect("patch ok");

    assert_props_precede_subnodes(&patched);
    assert_eq!(
        read_chosen_bootargs(&patched).unwrap().as_deref(),
        Some("console=ttymxc1,115200 quiet mzd_boot.live_usb=1")
    );
    assert_eq!(
        read_chosen_u32(&patched, "linux,initrd-start").unwrap(),
        Some(0x1c00_0000)
    );
    assert_eq!(
        read_chosen_u32(&patched, "linux,initrd-end").unwrap(),
        Some(0x1c45_0000)
    );

    // Re-patching must remain idempotent and keep valid property ordering.
    let repatched = patch_fdt_chosen(
        &patched,
        &["mzd_boot.live_usb=1"],
        Some((0x1c00_0000, 0x1c50_0000)),
    )
    .expect("repatch ok");
    assert_props_precede_subnodes(&repatched);
    assert_eq!(
        read_chosen_bootargs(&repatched).unwrap().as_deref(),
        Some("console=ttymxc1,115200 quiet mzd_boot.live_usb=1")
    );
    assert_eq!(
        read_chosen_u32(&repatched, "linux,initrd-end").unwrap(),
        Some(0x1c50_0000)
    );
    // Verify mem_rsvmap was preserved!
    let hdr = parse_header(&repatched).unwrap();
    assert_eq!(
        parse_mem_rsvmap(&repatched, &hdr).unwrap(),
        vec![(0x1800_0000, 0x0030_0000)]
    );
}

#[test]
fn synthesizes_chosen_node_when_absent_and_rejects_v16_and_bad_fdt() {
    let orig = build_synthetic_dtb(false, None);
    assert_eq!(read_chosen_bootargs(&orig).unwrap(), None);

    let patched = patch_fdt_chosen(&orig, &["mzd_boot.live_usb=1"], None).expect("patch ok");
    assert_props_precede_subnodes(&patched);
    assert_eq!(
        read_chosen_bootargs(&patched).unwrap().as_deref(),
        Some("mzd_boot.live_usb=1")
    );

    // Reject FDT v16 (header lacks v17 size_dt_struct at offset 36).
    let mut v16 = orig.clone();
    v16[20..24].copy_from_slice(&16u32.to_be_bytes());
    assert!(patch_fdt_chosen(&v16, &["mzd_boot.live_usb=1"], None).is_err());

    assert!(patch_fdt_chosen(b"not-a-dtb", &["mzd_boot.live_usb=1"], None).is_err());
    assert!(patch_fdt_chosen(&orig, &["mzd_boot.live_usb=1"], Some((0x2000, 0x2000))).is_err());
}
