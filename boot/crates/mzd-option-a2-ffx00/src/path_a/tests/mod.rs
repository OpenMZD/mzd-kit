// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared real-RelFS loopback fixtures for Path A install, update, crash-recovery, and Zero-USB
//! Restore Factory end-to-end integration tests (zero fake RelFS mocks!).

mod lifecycle;
mod progress;
mod updates;

use super::staging::{StageProgressRange, stage_os_from_mzd_with_progress};
use super::*;
use crate::sha256::{Digest, Sha256};
use crate::{
    ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, FDT_MAGIC_BE, FFX_ERASED_FILL_BYTE,
    FFX00_TOTAL_BYTES, STOCK_PROTECTED_SECTOR_COUNT, TOOB_ENTRIES_OFFSET, TOOB_ENTRY_SIZE,
    TOOB_MAGIC, TOOB_TYPE_CMDLINE, TOOB_TYPE_INITRD, TOOB_TYPE_KERNEL, write_atomic_regular_backup,
};
use mzd_boot_layout::{
    DiskGeometry, FactoryMbrLayout, MBR_SIG_OFFSET, MBR_SIGNATURE, MBR_TABLE_OFFSET,
    MBR_TYPE_LINUX, MbrPartition, SECTORS_PER_MIB, ShrinkPolicy,
};
use mzd_boot_menu::mzd_boot_kexec::kexec::{BUNDLE_README_TEXT, MzdBundleReader};
use relrs::btree_build::{build_alloc_tree, build_dir_tree, plan_btree_geometry};
use relrs::format::{
    AllocKey, AllocValue, BlockSize, DirKey, EXPECTED_META_FIELD_28, JournalMetaroot, MasterBlock,
    Metaroot, QMetaroot, ROOT_INODE, UNUSED_SEQ, dir_name_hash,
};
use relrs::volume::{FsEntry, Volume};
use std::collections::BTreeMap;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

/// Compact 68 MiB loopback factory eMMC geometry for fast (< 50 ms) real `relrs` tests:
/// - `p2` (immutable `data_persist`): sectors `16..8,192` (~4 MiB)
/// - `p1` (factory `relfs` `-B:4096`): sectors `8,192..139,264` (exact `64 MiB` = `16,384` blocks)
///
/// Shrinks cleanly to `24 MiB` (`6,144` blocks) + `p3 = 16 MiB` + `p4 = 24 MiB`!
pub(super) fn compact_test_factory_layout() -> FactoryMbrLayout {
    let p2_start = 16u64;
    let p1_start = 4 * SECTORS_PER_MIB; // 8,192 (4 MiB aligned)
    let p1_sectors = 64 * SECTORS_PER_MIB; // 131,072 sectors = 64 MiB = 16,384 * 4 KiB blocks
    FactoryMbrLayout {
        disk: DiskGeometry {
            sector_size: 512,
            total_sectors: p1_start + p1_sectors,
        },
        p1: MbrPartition {
            index: 1,
            start_sector: p1_start,
            sector_count: p1_sectors,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        },
        p2: MbrPartition {
            index: 2,
            start_sector: p2_start,
            sector_count: p1_start - p2_start,
            partition_type: MBR_TYPE_LINUX,
            bootable: false,
        },
        p3: None,
        p4: None,
    }
}

/// Companion compact `ShrinkPolicy` paired with [`compact_test_factory_layout`] so `64 MiB` `p1`
/// shrinks to `24 MiB`, leaving `16 MiB` `p3` + `24 MiB` `p4`.
pub(super) fn compact_test_shrink_policy() -> ShrinkPolicy {
    ShrinkPolicy {
        relfs_overhead_num: 105,
        relfs_overhead_den: 100,
        relfs_fixed_metadata_mib: 4,
        relfs_safety_margin_mib: 16,
        relfs_target_cushion_mib: 16,
        min_p1_mib: 24,
        align_sectors: 2048,
        min_p3_mib: 16,
        ext4_overhead_pct: 6,
        ext4_fixed_reserve_mib: 2,
        persist_target_pct: 20,
        min_persist_mib: 2,
        max_persist_mib: 8,
        min_slot_mib: 4,
    }
}

fn encode_relfs_dir_entry(
    dir_map: &mut BTreeMap<DirKey, [u8; 20]>,
    parent_ino: u32,
    name: &str,
    child_ino: u32,
) {
    let name_bytes = name.as_bytes();
    let hash14 = dir_name_hash(name);
    let mut chunk1 = [0u8; 20];
    let first_len = name_bytes.len().min(16);
    chunk1[..first_len].copy_from_slice(&name_bytes[..first_len]);
    chunk1[16..20].copy_from_slice(&child_ino.to_le_bytes());
    dir_map.insert(DirKey::from_parts(parent_ino, hash14, 0, 1), chunk1);
    let mut rem = &name_bytes[first_len..];
    let mut seq = 2u8;
    while !rem.is_empty() {
        let take = rem.len().min(20);
        let mut chunk = [0u8; 20];
        chunk[..take].copy_from_slice(&rem[..take]);
        dir_map.insert(DirKey::from_parts(parent_ino, hash14, 0, seq), chunk);
        rem = &rem[take..];
        seq += 1;
    }
}

fn push_relfs_inode_attrs(
    alloc_map: &mut BTreeMap<AllocKey, AllocValue>,
    ino: u32,
    posix_mode: u32,
    nlink: u32,
    attr2: u64,
    ts: u64,
) {
    let attr1 = u64::from(posix_mode) | (0x0100u64 << 16);
    alloc_map.insert(AllocKey::new((ino << 2) | 1, 0), AllocValue::new(0, 0));
    alloc_map.insert(
        AllocKey::new((ino << 2) | 1, 1),
        AllocValue::from_u64(attr1),
    );
    alloc_map.insert(
        AllocKey::new((ino << 2) | 1, 2),
        AllocValue::from_u64(attr2 | (u64::from(nlink) << 8)),
    );
    for attr_idx in 3..=5 {
        alloc_map.insert(
            AllocKey::new((ino << 2) | 1, attr_idx),
            AllocValue::from_u64(ts),
        );
    }
}

fn pop_tail_block(used: &mut [bool], total_blocks: u32) -> u32 {
    let b = (1..total_blocks)
        .rev()
        .find(|&i| !used[i as usize])
        .expect("free tail block available");
    used[b as usize] = true;
    b
}

/// Build a genuine RelFS v2.7.1 `-B:4096` filesystem image of `total_blocks` blocks containing
/// real directories, files, symlinks, AND tail-block data extents placed well past the shrink
/// boundary (`phys_start >= 10_000`) so `relrs::resize::shrink_volume_with_progress` performs real
/// Copy-on-Write tail-data relocation + B-tree rebuild + Block 0 commit!
pub(super) fn build_real_relfs_p1_image(path: &Path, total_blocks: u32) -> Vec<FsEntry> {
    let block_size = BlockSize::B4096;
    let bs = block_size.usize();
    assert!(
        total_blocks >= 12_000,
        "fixture needs >= 12,000 4 KiB blocks"
    );

    let mut img = vec![0u8; total_blocks as usize * bs];
    let mut used = vec![false; total_blocks as usize];
    used[0] = true;

    let mut alloc_map: BTreeMap<AllocKey, AllocValue> = BTreeMap::new();
    let mut dir_map: BTreeMap<DirKey, [u8; 20]> = BTreeMap::new();
    let ts: u64 = 1_750_000_000_000_000;

    // Root dir (inode 2): children = `jci` (5), `version.txt` (6)
    push_relfs_inode_attrs(&mut alloc_map, ROOT_INODE, 0o040755, 4, 0x10, ts);

    // `/jci` dir (inode 5): children = `fonts` (7), `latest.lnk` (8)
    encode_relfs_dir_entry(&mut dir_map, ROOT_INODE, "jci", 5);
    push_relfs_inode_attrs(
        &mut alloc_map,
        5,
        0o040755,
        4,
        0x11 | (3u64 << 16) | (u64::from(ROOT_INODE) << 26),
        ts,
    );

    // `/jci/fonts` dir (inode 7): children = `mazda_tail_relocated.ttf` (9)
    encode_relfs_dir_entry(&mut dir_map, 5, "fonts", 7);
    push_relfs_inode_attrs(
        &mut alloc_map,
        7,
        0o040755,
        3,
        0x11 | (5u64 << 16) | (5u64 << 26),
        ts,
    );

    // Helper to place a file or symlink payload at an explicit physical block start.
    let mut add_extent_node =
        |parent: u32, name: &str, ino: u32, is_symlink: bool, phys_start: u32, payload: &[u8]| {
            encode_relfs_dir_entry(&mut dir_map, parent, name, ino);
            let len_blocks = payload.len().div_ceil(bs) as u32;
            for b_off in 0..len_blocks {
                let pblk = phys_start + b_off;
                assert!(!used[pblk as usize], "block collision at {pblk}");
                used[pblk as usize] = true;
                let s = b_off as usize * bs;
                let e = (s + bs).min(payload.len());
                img[pblk as usize * bs..pblk as usize * bs + (e - s)]
                    .copy_from_slice(&payload[s..e]);
            }
            alloc_map.insert(
                AllocKey::new(ino << 2, len_blocks - 1),
                AllocValue::new(phys_start, len_blocks),
            );
            let mode = if is_symlink { 0o120777 } else { 0o100644 };
            let tag = if is_symlink { 0x0fu64 } else { 0x01u64 };
            push_relfs_inode_attrs(
                &mut alloc_map,
                ino,
                mode,
                1,
                tag | ((payload.len() as u64) << 16),
                ts,
            );
        };

    // Low-region file (< shrink boundary)
    add_extent_node(ROOT_INODE, "version.txt", 6, false, 10, b"74.00.324A-NA\n");

    // Tail-region symlink (phys_start = total_blocks - 300 -> MUST relocate during shrink!)
    add_extent_node(
        5,
        "latest.lnk",
        8,
        true,
        total_blocks - 300,
        b"fonts/mazda_tail_relocated.ttf",
    );

    // Tail-region 64 KiB file (16 blocks at total_blocks - 250 -> MUST relocate during shrink!)
    let font_payload: Vec<u8> = (0..(64 * 1024))
        .map(|i| ((i * 29 + 13) & 0xff) as u8)
        .collect();
    add_extent_node(
        7,
        "mazda_tail_relocated.ttf",
        9,
        false,
        total_blocks - 250,
        &font_payload,
    );

    encode_relfs_metadata_and_master(
        &mut img,
        &mut used,
        block_size,
        total_blocks,
        ts,
        10,
        20,
        dir_map,
        alloc_map,
    );
    fs::write(path, &img).unwrap();

    let mut vol = Volume::open(path).expect("synthetic RelFS fixture must parse cleanly");
    assert!(!vol.has_corrupt_backup_slot);
    assert_eq!(vol.backing_size_bytes, vol.master.volume_bytes());
    vol.entries().expect("read original RelFS entries")
}

#[allow(clippy::too_many_arguments)]
fn encode_relfs_metadata_and_master(
    img: &mut [u8],
    used: &mut [bool],
    block_size: BlockSize,
    total_blocks: u32,
    ts: u64,
    next_ino: u32,
    alloc_tree_reserved_keys: u64,
    dir_map: BTreeMap<DirKey, [u8; 20]>,
    mut alloc_map: BTreeMap<AllocKey, AllocValue>,
) {
    let bs = block_size.usize();
    let meta1 = pop_tail_block(used, total_blocks);
    let meta0 = pop_tail_block(used, total_blocks);
    let jmet1 = pop_tail_block(used, total_blocks);
    let jmet0 = pop_tail_block(used, total_blocks);
    let qmet_blk = pop_tail_block(used, total_blocks);
    let qmet_sh = pop_tail_block(used, total_blocks);
    let q_sp_a = pop_tail_block(used, total_blocks);
    let q_sp_b = pop_tail_block(used, total_blocks);

    let dir_entries: Vec<_> = dir_map.iter().map(|(&k, &v)| (k, v)).collect();
    let dir_geom = plan_btree_geometry(
        dir_entries.len(),
        block_size.dir_leaf_max_keys(),
        block_size.internal_max_keys(),
    );
    let dir_pairs: Vec<_> = (0..dir_geom.total_nodes())
        .map(|_| {
            (
                pop_tail_block(used, total_blocks),
                pop_tail_block(used, total_blocks),
            )
        })
        .collect();
    let built_dir = build_dir_tree(&dir_entries, block_size, 0, &dir_pairs).unwrap();

    let free_run_count = used
        .iter()
        .skip(1)
        .fold((0usize, false), |(runs, in_run), &is_used| {
            if !is_used {
                (runs + usize::from(!in_run), true)
            } else {
                (runs, false)
            }
        })
        .0;
    let alloc_geom = plan_btree_geometry(
        alloc_map.len() + free_run_count,
        block_size.alloc_leaf_max_keys(),
        block_size.internal_max_keys(),
    );
    let alloc_pairs: Vec<_> = (0..alloc_geom.total_nodes())
        .map(|_| {
            (
                pop_tail_block(used, total_blocks),
                pop_tail_block(used, total_blocks),
            )
        })
        .collect();

    let mut free_runs: Vec<(u32, u32)> = Vec::new();
    for (b, &is_used) in used.iter().enumerate().skip(1) {
        if !is_used {
            let b = b as u32;
            if let Some(last) = free_runs.last_mut()
                && last.0 + last.1 == b
            {
                last.1 += 1;
            } else {
                free_runs.push((b, 1));
            }
        }
    }
    let mut free_blocks = 0u32;
    for &(start, len) in &free_runs {
        alloc_map.insert(
            AllocKey::free_extent(start + len - 1),
            AllocValue::new(start, len),
        );
        free_blocks += len;
    }
    let alloc_entries: Vec<_> = alloc_map.iter().map(|(&k, &v)| (k, v)).collect();
    let built_alloc = build_alloc_tree(&alloc_entries, block_size, 0, &alloc_pairs).unwrap();

    for (blk, data, _) in built_dir.blocks.iter().chain(built_alloc.blocks.iter()) {
        img[*blk as usize * bs..(*blk as usize + 1) * bs].copy_from_slice(data);
    }

    write_relfs_master_and_metaroots(
        img,
        block_size,
        total_blocks,
        ts,
        next_ino,
        alloc_tree_reserved_keys,
        free_blocks,
        (
            meta0, meta1, jmet0, jmet1, qmet_blk, qmet_sh, q_sp_a, q_sp_b,
        ),
        &built_dir,
        &built_alloc,
    );
}

#[allow(clippy::too_many_arguments, clippy::type_complexity)]
fn write_relfs_master_and_metaroots(
    img: &mut [u8],
    block_size: BlockSize,
    total_blocks: u32,
    ts: u64,
    next_ino: u32,
    alloc_tree_reserved_keys: u64,
    free_blocks: u32,
    slots: (u32, u32, u32, u32, u32, u32, u32, u32),
    built_dir: &relrs::btree_build::BuiltTree,
    built_alloc: &relrs::btree_build::BuiltTree,
) {
    let bs = block_size.usize();
    let (meta0, meta1, jmet0, jmet1, qmet_blk, qmet_sh, q_sp_a, q_sp_b) = slots;
    let qmet = QMetaroot {
        block_index: qmet_blk,
        next_block: 0,
        shadow_block: qmet_sh,
        branched_count: 0,
        spare_pairs: vec![(q_sp_a, q_sp_b)],
    };
    img[qmet_blk as usize * bs..(qmet_blk as usize + 1) * bs]
        .copy_from_slice(&qmet.encode(block_size).unwrap());
    img[jmet0 as usize * bs..(jmet0 as usize + 1) * bs]
        .copy_from_slice(&JournalMetaroot::encode_clean(block_size, 0, next_ino, 0));
    img[jmet1 as usize * bs..(jmet1 as usize + 1) * bs].copy_from_slice(
        &JournalMetaroot::encode_clean(block_size, UNUSED_SEQ, next_ino, 0),
    );

    let mut meta = Metaroot {
        block_index: meta0,
        crc32: 0,
        tx_seq: 0,
        jmet_base_tx: 0,
        dir_tree_root: built_dir.root_block,
        alloc_tree_root: built_alloc.root_block,
        qmet_block: qmet_blk,
        first_free_inode: next_ino,
        bad_blocks: 0,
        free_blocks,
        field_28: EXPECTED_META_FIELD_28,
        qmet_total_pairs: 2,
        field_30: 0,
        field_34: 0,
        field_38: 0,
        reserved_3c: 0,
        alloc_tree_height: built_alloc.geometry.height,
        dir_tree_height: built_dir.geometry.height,
        alloc_tree_keys: built_alloc.key_count,
        dir_tree_keys: built_dir.key_count,
        alloc_tree_leaves: built_alloc.geometry.leaves,
        dir_tree_leaves: built_dir.geometry.leaves,
        alloc_tree_branches: built_alloc.geometry.branches,
        dir_tree_branches: built_dir.geometry.branches,
        alloc_tree_reserved_keys,
        dir_tree_reserved_keys: 0,
        alloc_tree_unreclaimed_reserved_keys: 0,
        remaps: Vec::new(),
    };
    img[meta0 as usize * bs..(meta0 as usize + 1) * bs]
        .copy_from_slice(&meta.encode(block_size).unwrap());
    meta.block_index = meta1;
    meta.tx_seq = UNUSED_SEQ;
    img[meta1 as usize * bs..(meta1 as usize + 1) * bs]
        .copy_from_slice(&meta.encode(block_size).unwrap());

    let master = MasterBlock {
        block_size_log2: block_size.log2(),
        flags: 0,
        format_minor: 1,
        format_major: 2,
        block_size,
        total_blocks,
        created_unix_us: ts,
        build_id: "2175BA".to_owned(),
        meta0_block: meta0,
        meta1_block: meta1,
        jmet0_block: jmet0,
        jmet1_block: jmet1,
        crc32: 0,
    };
    img[..bs].copy_from_slice(&master.encode(None).unwrap());
}

/// Write a standard Stored (`method = 0`) ZIP archive for offline `.mzd` unit tests.
pub(crate) fn write_stored_test_zip(out: &Path, entries: &[(&str, &[u8])]) {
    let mut zip = Vec::new();
    let mut cd = Vec::new();
    for (name, data) in entries {
        let off = zip.len() as u32;
        let crc = crc32fast::hash(data);
        let nb = name.as_bytes();
        let len = data.len() as u32;
        zip.extend_from_slice(&0x0403_4b50u32.to_le_bytes());
        zip.extend_from_slice(&20u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(&crc.to_le_bytes());
        zip.extend_from_slice(&len.to_le_bytes());
        zip.extend_from_slice(&len.to_le_bytes());
        zip.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        zip.extend_from_slice(&0u16.to_le_bytes());
        zip.extend_from_slice(nb);
        zip.extend_from_slice(data);

        cd.extend_from_slice(&0x0201_4b50u32.to_le_bytes());
        cd.extend_from_slice(&((3u16 << 8) | 20).to_le_bytes());
        cd.extend_from_slice(&20u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&(nb.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes());
        cd.extend_from_slice(&((0o100_644u32) << 16).to_le_bytes());
        cd.extend_from_slice(&off.to_le_bytes());
        cd.extend_from_slice(nb);
    }
    let cd_off = zip.len() as u32;
    let cd_len = cd.len() as u32;
    let n = entries.len() as u16;
    zip.extend_from_slice(&cd);
    zip.extend_from_slice(&0x0605_4b50u32.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    zip.extend_from_slice(&n.to_le_bytes());
    zip.extend_from_slice(&n.to_le_bytes());
    zip.extend_from_slice(&cd_len.to_le_bytes());
    zip.extend_from_slice(&cd_off.to_le_bytes());
    zip.extend_from_slice(&0u16.to_le_bytes());
    fs::write(out, &zip).unwrap();
}

pub(super) fn make_synthetic_factory_mbr(factory: &FactoryMbrLayout) -> [u8; 512] {
    let mut mbr = [0u8; 512];
    mbr[0..4].copy_from_slice(&[0xFA, 0x31, 0xC0, 0x8E]);
    mbr[440..444].copy_from_slice(&[0xCA, 0xFE, 0xBA, 0xBE]);
    let enc = |p: MbrPartition, lba_chs: bool| -> [u8; 16] {
        let mut e = [0u8; 16];
        if lba_chs {
            e[1..4].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
            e[5..8].copy_from_slice(&[0xFE, 0xFF, 0xFF]);
        }
        e[4] = p.partition_type;
        e[8..12].copy_from_slice(&(p.start_sector as u32).to_le_bytes());
        e[12..16].copy_from_slice(&(p.sector_count as u32).to_le_bytes());
        e
    };
    mbr[MBR_TABLE_OFFSET..MBR_TABLE_OFFSET + 16].copy_from_slice(&enc(factory.p1, true));
    mbr[MBR_TABLE_OFFSET + 16..MBR_TABLE_OFFSET + 32].copy_from_slice(&enc(factory.p2, false));
    mbr[MBR_SIG_OFFSET..512].copy_from_slice(&MBR_SIGNATURE);
    mbr
}

pub(super) fn make_synthetic_ffx00(path: &Path) -> ([u8; 512], Digest) {
    let mut f = fs::File::create(path).unwrap();
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    s0[4..8].copy_from_slice(&3u32.to_le_bytes());
    let entries = [
        (TOOB_TYPE_KERNEL, 4000 * 512u32, 1u32, 4000u32),
        (TOOB_TYPE_CMDLINE, 64u32, 4001u32, 1u32),
        (TOOB_TYPE_INITRD, 3782 * 512u32, 4002u32, 3782u32),
    ];
    for (i, (k, sz, st, n)) in entries.iter().enumerate() {
        let o = TOOB_ENTRIES_OFFSET + i * 20;
        s0[o..o + 4].copy_from_slice(&k.to_le_bytes());
        s0[o + 4..o + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
        s0[o + 8..o + 12].copy_from_slice(&sz.to_le_bytes());
        s0[o + 12..o + 16].copy_from_slice(&st.to_le_bytes());
        s0[o + 16..o + 20].copy_from_slice(&n.to_le_bytes());
    }
    f.write_all(&s0).unwrap();

    let mut stock_buf = vec![0x33u8; (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512];
    stock_buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
        .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    let cmd_off = 4000 * 512;
    stock_buf[cmd_off..cmd_off + 19].copy_from_slice(b"console=ttymxc1,115");
    stock_buf[cmd_off + 19] = 0;
    let stock_sha = Sha256::hash_bytes(&stock_buf);
    f.write_all(&stock_buf).unwrap();

    let rem_bytes =
        (FFX00_TOTAL_BYTES as usize) - 512 - (STOCK_PROTECTED_SECTOR_COUNT as usize) * 512;
    let chunk = vec![FFX_ERASED_FILL_BYTE; 65536];
    let mut left = rem_bytes;
    while left > 0 {
        let n = left.min(chunk.len());
        f.write_all(&chunk[..n]).unwrap();
        left -= n;
    }
    f.sync_all().unwrap();
    assert_eq!(fs::metadata(path).unwrap().len(), FFX00_TOTAL_BYTES);
    (s0, stock_sha)
}

pub(super) fn make_synthetic_zimage_bytes(len: usize, salt: u8) -> Vec<u8> {
    let mut buf = vec![salt; len];
    buf[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    buf[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    buf[0x2c..0x30].copy_from_slice(&(len as u32).to_le_bytes());
    buf
}

pub(super) fn make_synthetic_dtb_bytes() -> Vec<u8> {
    let mut dtb = vec![0u8; 4096];
    dtb[0..4].copy_from_slice(&FDT_MAGIC_BE);
    dtb[4..8].copy_from_slice(&(4096u32).to_be_bytes());
    dtb
}

pub(super) fn make_synthetic_boot_pair(tag: &str, ver_patch: u16, salt: u8) -> (Vec<u8>, Vec<u8>) {
    let s1 = mzd_boot_layout::mzd1::build_synthetic_mzd1_image(
        2,
        0,
        ver_patch,
        2,
        &vec![salt; 76 * 1024],
    );
    let mut ov = vec![0x1fu8, 0x8bu8, 0x08u8, 0x00u8];
    ov.extend_from_slice(format!("synthetic-stage2-overlay-{tag}").as_bytes());
    (s1, ov)
}

pub(super) fn make_synthetic_early_init_zst(tag: &str) -> Vec<u8> {
    let mut zst = vec![0x28u8, 0xb5u8, 0x2fu8, 0xfdu8];
    zst.extend_from_slice(format!("synthetic-zstd-slot-initramfs-{tag}").as_bytes());
    zst
}

pub(super) struct TestMzdBundleSpec<'a> {
    pub(super) id: Option<&'a str>,
    pub(super) name: &'a str,
    pub(super) version: Option<&'a str>,
    pub(super) cmdline: Option<&'a str>,
    pub(super) kernel: Vec<u8>,
    pub(super) dtb: Vec<u8>,
    pub(super) initramfs_name: &'a str,
    pub(super) initramfs: Vec<u8>,
    pub(super) initramfs_manifest_sha_override: Option<Digest>,
    pub(super) loader_bin: Option<Vec<u8>>,
    pub(super) recovery: Option<(&'a str, Vec<u8>)>,
    pub(super) early_init: Option<(&'a str, Vec<u8>)>,
}

impl<'a> TestMzdBundleSpec<'a> {
    pub(super) fn two_stage(
        id: &'a str,
        name: &'a str,
        version: &'a str,
        initramfs: Vec<u8>,
        loader_bin: Vec<u8>,
        recovery_gz: Vec<u8>,
        early_init_zst: Vec<u8>,
    ) -> Self {
        Self {
            id: Some(id),
            name,
            version: Some(version),
            cmdline: Some("console=ttymxc1,115200 quiet"),
            kernel: make_synthetic_zimage_bytes(16 * 1024, 0x11),
            dtb: make_synthetic_dtb_bytes(),
            initramfs_name: "os/initramfs.cpio",
            initramfs,
            initramfs_manifest_sha_override: None,
            loader_bin: Some(loader_bin),
            recovery: Some(("boot/recovery.cpio.gz", recovery_gz)),
            early_init: Some(("boot/early-init.cpio.zst", early_init_zst)),
        }
    }

    pub(super) fn os_only(
        id: &'a str,
        name: &'a str,
        version: &'a str,
        initramfs: Vec<u8>,
    ) -> Self {
        Self {
            id: Some(id),
            name,
            version: Some(version),
            cmdline: Some("console=ttymxc1,115200 quiet"),
            kernel: make_synthetic_zimage_bytes(16 * 1024, 0x22),
            dtb: make_synthetic_dtb_bytes(),
            initramfs_name: "os/initramfs.cpio",
            initramfs,
            initramfs_manifest_sha_override: None,
            loader_bin: None,
            recovery: None,
            early_init: None,
        }
    }
}

pub(super) fn build_test_mzd_bundle(out: &Path, spec: &TestMzdBundleSpec<'_>) -> PathBuf {
    let k_sha = Sha256::hash_bytes(&spec.kernel);
    let d_sha = Sha256::hash_bytes(&spec.dtb);
    let i_sha = spec
        .initramfs_manifest_sha_override
        .unwrap_or_else(|| Sha256::hash_bytes(&spec.initramfs));

    let mut manifest = String::from("schema = 2\n");
    if let Some(id) = spec.id {
        manifest.push_str(&format!("id = \"{id}\"\n"));
    }
    manifest.push_str(&format!("name = \"{}\"\n", spec.name));
    if let Some(ver) = spec.version {
        manifest.push_str(&format!("version = \"{ver}\"\n"));
    }
    manifest.push_str("board = \"mazda-gen1-imx6q\"\n");
    if let Some(cmd) = spec.cmdline {
        manifest.push_str(&format!("cmdline = \"{cmd}\"\n"));
    }
    manifest.push_str("[files]\n");
    manifest.push_str(&format!("\"os/zImage\" = \"{k_sha}\"\n"));
    manifest.push_str(&format!("\"os/board.dtb\" = \"{d_sha}\"\n"));
    manifest.push_str(&format!("\"{}\" = \"{i_sha}\"\n", spec.initramfs_name));

    let mut entries: Vec<(&str, &[u8])> = Vec::new();
    entries.push(("README.txt", BUNDLE_README_TEXT.as_bytes()));
    if let Some(ref loader) = spec.loader_bin {
        let s1_sha = Sha256::hash_bytes(loader);
        manifest.push_str(&format!("\"boot/loader.bin\" = \"{s1_sha}\"\n"));
    }
    if let Some((rec_name, ref rec_bytes)) = spec.recovery {
        let r_sha = Sha256::hash_bytes(rec_bytes);
        manifest.push_str(&format!("\"{rec_name}\" = \"{r_sha}\"\n"));
    }
    if let Some((ei_name, ref ei_bytes)) = spec.early_init {
        let e_sha = Sha256::hash_bytes(ei_bytes);
        manifest.push_str(&format!("\"{ei_name}\" = \"{e_sha}\"\n"));
    }
    let manifest_bytes = manifest.into_bytes();
    entries.push(("manifest.toml", &manifest_bytes));
    entries.push(("os/zImage", &spec.kernel));
    entries.push(("os/board.dtb", &spec.dtb));
    entries.push((spec.initramfs_name, &spec.initramfs));
    if let Some(ref loader) = spec.loader_bin {
        entries.push(("boot/loader.bin", loader));
    }
    if let Some((rec_name, ref rec_bytes)) = spec.recovery {
        entries.push((rec_name, rec_bytes));
    }
    if let Some((ei_name, ref ei_bytes)) = spec.early_init {
        entries.push((ei_name, ei_bytes));
    }
    write_stored_test_zip(out, &entries);
    out.to_path_buf()
}

pub(super) fn seed_staged_os_from_mzd(
    p4_dir: &Path,
    os_rel: &str,
    bundle_path: &Path,
    mzd_boot_version: Option<&str>,
) -> (OsMeta, Digest) {
    let mut reader = MzdBundleReader::open(bundle_path).unwrap();
    stage_os_from_mzd_with_progress(
        &mut reader,
        p4_dir,
        os_rel,
        mzd_boot_version,
        StageProgressRange {
            extract_start: 0,
            extract_end: 70,
            verify_end: 80,
            boot_start: 80,
            boot_end: 95,
        },
        &mut |_, _| {},
    )
    .unwrap()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum LoopbackOpEvent {
    UnmountP1,
    UnmountP3P4,
    WritesStarted,
    WriteMbr {
        p1_bytes: u64,
        p3_sectors: u64,
        p4_sectors: u64,
        ffx00_is_factory_stock: bool,
    },
    FormatP3,
    FormatP4,
    Progress(PathAProgressPhase, u8),
}

/// Real loopback test harness implementing [`PathAOps`] over genuine on-disk files:
/// - `p1_img`: genuine RelFS v2.7.1 `-B:4096` volume image directly resized by `relrs`!
/// - `write_mbr_and_verify`: genuinely resizes `p1_img` via `File::set_len(p1_sectors * 512)` to
///   model Linux kernel `BLKPG` partition resizing so `Volume::open(p1_img)` observes exact
///   `backing_size_bytes == p1_sectors * 512` after every MBR commit!
pub(super) struct LoopbackPathAOps {
    pub(super) disk: DiskGeometry,
    pub(super) mbr_file: PathBuf,
    pub(super) p1_img: PathBuf,
    pub(super) p3_dir: PathBuf,
    pub(super) p4_dir: Option<PathBuf>,
    pub(super) ffx00: PathBuf,
    pub(super) boot1: PathBuf,
    pub(super) p3_format_calls: usize,
    pub(super) p4_format_calls: usize,
    pub(super) writes_started: bool,
    pub(super) events: Vec<LoopbackOpEvent>,
}

impl LoopbackPathAOps {
    pub(super) fn new(
        disk: DiskGeometry,
        mbr_file: PathBuf,
        p1_img: PathBuf,
        p3_dir: PathBuf,
        p4_dir: Option<PathBuf>,
        ffx00: PathBuf,
        boot1: PathBuf,
    ) -> Self {
        Self {
            disk,
            mbr_file,
            p1_img,
            p3_dir,
            p4_dir,
            ffx00,
            boot1,
            p3_format_calls: 0,
            p4_format_calls: 0,
            writes_started: false,
            events: Vec::new(),
        }
    }
}

impl PathAOps for LoopbackPathAOps {
    fn disk_geometry(&self) -> DiskGeometry {
        self.disk
    }

    fn read_mbr(&self) -> Result<[u8; 512], OptionA2Error> {
        read_prefix_512(&self.mbr_file)
    }

    fn unmount_p1_if_mounted(&mut self) -> Result<(), OptionA2Error> {
        self.events.push(LoopbackOpEvent::UnmountP1);
        Ok(())
    }

    fn unmount_p3_and_p4(&mut self) -> Result<(), OptionA2Error> {
        self.events.push(LoopbackOpEvent::UnmountP3P4);
        Ok(())
    }

    fn write_mbr_and_verify(&mut self, mbr: &[u8; 512]) -> Result<(), OptionA2Error> {
        write_atomic_regular_backup(&self.mbr_file, mbr)?;
        let rb = read_prefix_512(&self.mbr_file)?;
        assert_eq!(&rb, mbr);

        let p1_sectors = u64::from(u32::from_le_bytes(mbr[458..462].try_into().unwrap()));
        let p3_sectors = u64::from(u32::from_le_bytes(mbr[490..494].try_into().unwrap()));
        let p4_sectors = u64::from(u32::from_le_bytes(mbr[506..510].try_into().unwrap()));
        let p1_bytes = p1_sectors * 512;

        // Simulate kernel BLKPG partition table update on the loopback p1 backing file!
        let f = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.p1_img)
            .map_err(|e| OptionA2Error::Io(format!("open p1_img for resize: {e}")))?;
        f.set_len(p1_bytes)
            .map_err(|e| OptionA2Error::Io(format!("set_len p1_img -> {p1_bytes}: {e}")))?;
        f.sync_all()
            .map_err(|e| OptionA2Error::Io(format!("sync p1_img: {e}")))?;

        let ffx00_is_factory_stock = read_prefix_512(&self.ffx00)
            .ok()
            .and_then(|s0| {
                let len = fs::metadata(&self.ffx00).ok()?.len();
                let total_sec = u32::try_from(len / 512).ok()?;
                mzd_boot_layout::classifier::classify_ffx00_toob(&s0, total_sec).ok()
            })
            .is_some_and(|k| k == mzd_boot_layout::classifier::Ffx00ToobKind::FactoryStock);

        self.events.push(LoopbackOpEvent::WriteMbr {
            p1_bytes,
            p3_sectors,
            p4_sectors,
            ffx00_is_factory_stock,
        });
        Ok(())
    }

    fn p1_dev_path(&self) -> &Path {
        &self.p1_img
    }

    fn p3_dir(&self) -> &Path {
        &self.p3_dir
    }

    fn format_and_mount_p3(&mut self, _p3_sectors: u64) -> Result<(), OptionA2Error> {
        self.p3_format_calls += 1;
        self.events.push(LoopbackOpEvent::FormatP3);
        if self.p3_dir.exists() {
            fs::remove_dir_all(&self.p3_dir).unwrap();
        }
        fs::create_dir_all(&self.p3_dir).unwrap();
        Ok(())
    }

    fn p4_dir(&self) -> Option<&Path> {
        self.p4_dir.as_deref()
    }

    fn format_and_mount_p4(&mut self, _p4_sectors: u64) -> Result<(), OptionA2Error> {
        self.p4_format_calls += 1;
        self.events.push(LoopbackOpEvent::FormatP4);
        let p4 = self
            .p4_dir
            .as_ref()
            .ok_or_else(|| OptionA2Error::InvalidInput("loopback missing p4_dir".into()))?;
        if p4.exists() {
            fs::remove_dir_all(p4).unwrap();
        }
        fs::create_dir_all(p4).unwrap();
        Ok(())
    }

    fn ffx00_path(&self) -> &Path {
        &self.ffx00
    }

    fn boot1_path(&self) -> Option<&Path> {
        Some(&self.boot1)
    }

    fn write_auth(&self) -> WriteSafetyAuth {
        WriteSafetyAuth {
            allow_regular_file: true,
            human_signoff_and_backup: false,
            confirmed_device_size: None,
        }
    }

    fn mark_car_writes_started(&mut self) {
        self.writes_started = true;
        self.events.push(LoopbackOpEvent::WritesStarted);
    }

    fn on_progress(&mut self, phase: PathAProgressPhase, pct: u8, _eta: Option<&str>) {
        self.events.push(LoopbackOpEvent::Progress(phase, pct));
    }
}

/// Build a synthetic post-`.up` `/dev/ffx00` image with a newer 4A ADR `74.00.333A`-sized
/// `FactoryStock` TOOB (`stock_entries_end_excl = 7,786`, protected `1..7,791`) plus dirty
/// non-`0xFE` orphaned Stage 1 bytes at sectors `8,192..8,260`.
pub(super) fn make_synthetic_newer_post_up_ffx00(
    path: &Path,
    cmdline: &[u8],
    fill_byte: u8,
    orphan_byte: u8,
) -> ([u8; 512], Digest, crate::Ffx00Layout) {
    let mut s0 = [0u8; 512];
    s0[0..4].copy_from_slice(&TOOB_MAGIC.to_le_bytes());
    s0[4..8].copy_from_slice(&3u32.to_le_bytes());
    for (i, (k, sz, st, n)) in [
        (TOOB_TYPE_KERNEL, 4_002 * 512u32, 1u32, 4_002u32),
        (TOOB_TYPE_CMDLINE, cmdline.len() as u32, 4_003u32, 1u32),
        (TOOB_TYPE_INITRD, 3_782 * 512u32, 4_004u32, 3_782u32),
    ]
    .iter()
    .enumerate()
    {
        let o = TOOB_ENTRIES_OFFSET + i * 20;
        s0[o..o + 4].copy_from_slice(&k.to_le_bytes());
        s0[o + 4..o + 8].copy_from_slice(&TOOB_ENTRY_SIZE.to_le_bytes());
        s0[o + 8..o + 12].copy_from_slice(&sz.to_le_bytes());
        s0[o + 12..o + 16].copy_from_slice(&st.to_le_bytes());
        s0[o + 16..o + 20].copy_from_slice(&n.to_le_bytes());
    }
    let (_, layout) = crate::Ffx00Layout::from_factory_toob(&s0, crate::FFX00_TOTAL_SECTORS)
        .expect("newer 7,791-sector FactoryStock layout");
    let mut img = vec![FFX_ERASED_FILL_BYTE; FFX00_TOTAL_BYTES as usize];
    img[0..512].copy_from_slice(&s0);
    let stock_slice = &mut img[512..(layout.stock_protected_end_excl as usize) * 512];
    stock_slice.fill(fill_byte);
    stock_slice[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4]
        .copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    let cmd_off = 4_002 * 512;
    stock_slice[cmd_off..cmd_off + cmdline.len()].copy_from_slice(cmdline);
    let stock_sha = Sha256::hash_bytes(stock_slice);
    img[8_192 * 512..8_260 * 512].fill(orphan_byte);
    fs::write(path, &img).unwrap();
    (s0, stock_sha, layout)
}
