// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared fixtures, synthetic payloads, and FDT/GLP1/CPIO test helpers.

use mzd_carrier::manifest::SafetyPolicy;
use mzd_carrier::pack::{PackOptions, pack_boot_dir};
use mzd_carrier::stager::align_up_32;
use mzd_carrier::state::state_file_path;
use mzd_carrier::verify::{ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, ELF_MAGIC, FDT_MAGIC};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);

pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(prefix: &str) -> Self {
        let id = TEST_COUNTER.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("mzd-carrier-test-{prefix}-{pid}-{id}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp test dir");
        Self { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

pub(crate) fn synthetic_kexec_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = Vec::new();
    v.extend_from_slice(&ELF_MAGIC);
    v.extend_from_slice(&[1, 1, 1, 0]); // ELF32 LE v1 SYSV
    v.extend_from_slice(&tag.repeat(256));
    v
}

pub(crate) fn synthetic_zimage_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = vec![0x00; ARM_ZIMAGE_MAGIC_OFFSET];
    v.extend_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    v.extend_from_slice(&tag.repeat(512));
    v
}

pub(crate) fn synthetic_dtb_bytes(_tag: &[u8]) -> Vec<u8> {
    build_synthetic_fdt_v17(false, false, false)
}

pub(crate) fn synthetic_initramfs_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = vec![0x1f, 0x8b, 0x08, 0x00];
    v.extend_from_slice(&tag.repeat(384));
    v
}

pub(crate) struct Fixture {
    pub(crate) dir: TempDir,
    pub(crate) manifest_path: PathBuf,
    pub(crate) kexec_bytes: Vec<u8>,
}

impl Fixture {
    pub(crate) fn create(prefix: &str, safety: SafetyPolicy) -> Self {
        let dir = TempDir::new(prefix);
        let src = TempDir::new(&format!("{prefix}-src"));

        // Synthetic payloads large enough to span multiple SHA-256 blocks with valid binary headers
        let kexec_bytes = synthetic_kexec_bytes(b"OC-KEXEC-TRAMPOLINE-PAYLOAD");
        let kernel_bytes = synthetic_zimage_bytes(b"ARM-ZIMAGE-7.3.7-GREENLIGHT");
        let dtb_bytes = synthetic_dtb_bytes(b"IMX6Q-MAZDA-CMU-DTB");
        let initramfs_bytes = synthetic_initramfs_bytes(b"INITRAMFS-CPIO-GZ");

        let kexec_src = src.path().join("oc_kexec_greenlight-hw11.ko");
        let kernel_src = src.path().join("zImage-7.3.7-greenlight");
        let dtb_src = src.path().join("imx6q-mazda-cmu.dtb");
        let initramfs_src = src.path().join("initramfs-hw11.cpio.gz");

        fs::write(&kexec_src, &kexec_bytes).unwrap();
        fs::write(&kernel_src, &kernel_bytes).unwrap();
        fs::write(&dtb_src, &dtb_bytes).unwrap();
        fs::write(&initramfs_src, &initramfs_bytes).unwrap();

        let packed = pack_boot_dir(&PackOptions {
            out_dir: dir.path().to_path_buf(),
            name: "Greenlight OS 0.1.0".to_string(),
            board: "mazda-gen1-imx6q".to_string(),
            cmdline: Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro".to_string()),
            kexec_mode: None,
            safety,
            kexec_module_src: kexec_src,
            kernel_src,
            dtb_src,
            initramfs_src,
            boot_subdir: "boot".to_string(),
            in_place: false,
        })
        .expect("pack valid fixture");

        // Remove initial settled state when testing fresh boot behavior unless caller wants it
        let _ = fs::remove_file(state_file_path(dir.path()));

        Self {
            dir,
            manifest_path: packed.manifest_path,
            kexec_bytes,
        }
    }

    pub(crate) fn boot_dir(&self) -> &Path {
        self.dir.path()
    }
}

/// Reference implementation of `oc_kexec_jump.c`'s exact word-wise FNV-1a checksum.
pub(crate) fn reference_c_fnv1a_words(payload: &[u8]) -> u32 {
    let aligned = align_up_32(payload.len()).unwrap();
    let mut padded = payload.to_vec();
    padded.resize(aligned, 0u8);
    let mut hash: u32 = 2_166_136_261;
    for chunk in padded.as_chunks::<4>().0 {
        let w = u32::from_le_bytes(*chunk);
        hash ^= w;
        hash = hash.wrapping_mul(16_777_619);
    }
    hash
}

pub(crate) fn synthetic_zimage_with_end_header(body_len: usize, extra_tail: &[u8]) -> Vec<u8> {
    assert!(body_len >= 48);
    let mut v = vec![0u8; body_len];
    v[ARM_ZIMAGE_MAGIC_OFFSET..ARM_ZIMAGE_MAGIC_OFFSET + 4].copy_from_slice(&ARM_ZIMAGE_MAGIC_LE);
    // ARM zImage header: 0x28 = _start (0), 0x2c = _end (body_len)
    v[0x28..0x2c].copy_from_slice(&0u32.to_le_bytes());
    v[0x2c..0x30].copy_from_slice(&(body_len as u32).to_le_bytes());
    for (i, b) in v[0x30..].iter_mut().enumerate() {
        *b = ((i.wrapping_mul(37) ^ 0xa5) & 0xff) as u8;
    }
    v.extend_from_slice(extra_tail);
    v
}

/// Build a spec-compliant FDT v17 binary for testing `dtb_has_chosen_property` and `GLK2`.
pub(crate) fn build_synthetic_fdt_v17(
    include_inplace_in_chosen: bool,
    include_inplace_in_other_node: bool,
    include_inplace_in_chosen_subnode: bool,
) -> Vec<u8> {
    const FDT_BEGIN_NODE: u32 = 1;
    const FDT_END_NODE: u32 = 2;
    const FDT_PROP: u32 = 3;
    const FDT_END: u32 = 9;

    let mut strings = Vec::<u8>::new();
    let mut add_str = |s: &str| -> u32 {
        let off = strings.len() as u32;
        strings.extend_from_slice(s.as_bytes());
        strings.push(0);
        off
    };
    let bootargs_off = add_str("bootargs");
    let inplace_off = add_str("greenlight,inplace-zreladdr");

    let mut st = Vec::<u8>::new();
    let push_be32 = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_be_bytes());
    let push_begin = |v: &mut Vec<u8>, name: &str| {
        push_be32(v, FDT_BEGIN_NODE);
        v.extend_from_slice(name.as_bytes());
        v.push(0);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
    };
    let push_prop = |v: &mut Vec<u8>, nameoff: u32, data: &[u8]| {
        push_be32(v, FDT_PROP);
        push_be32(v, data.len() as u32);
        push_be32(v, nameoff);
        v.extend_from_slice(data);
        while !v.len().is_multiple_of(4) {
            v.push(0);
        }
    };

    // Root node "/"
    push_begin(&mut st, "");
    // Sibling node "/other"
    push_begin(&mut st, "other");
    if include_inplace_in_other_node {
        push_prop(&mut st, inplace_off, &[]);
    }
    push_be32(&mut st, FDT_END_NODE);

    // "/chosen"
    push_begin(&mut st, "chosen");
    push_prop(&mut st, bootargs_off, b"console=ttymxc1,115200\0");
    if include_inplace_in_chosen {
        push_prop(&mut st, inplace_off, &[]);
    }
    if include_inplace_in_chosen_subnode {
        push_begin(&mut st, "sub");
        push_prop(&mut st, inplace_off, &[]);
        push_be32(&mut st, FDT_END_NODE);
    }
    push_be32(&mut st, FDT_END_NODE);

    // End root + FDT_END
    push_be32(&mut st, FDT_END_NODE);
    push_be32(&mut st, FDT_END);

    // Empty memreserve terminator (16 bytes of 0) right after 40-byte header
    let off_mem_rsvmap: u32 = 40;
    let off_struct: u32 = 40 + 16;
    let size_struct: u32 = st.len() as u32;
    let off_strings: u32 = off_struct + size_struct;
    let size_strings: u32 = strings.len() as u32;
    let totalsize: u32 = off_strings + size_strings;

    let mut fdt = Vec::with_capacity(totalsize as usize);
    fdt.extend_from_slice(&FDT_MAGIC);
    push_be32(&mut fdt, totalsize);
    push_be32(&mut fdt, off_struct);
    push_be32(&mut fdt, off_strings);
    push_be32(&mut fdt, off_mem_rsvmap);
    push_be32(&mut fdt, 17); // version
    push_be32(&mut fdt, 16); // last_comp_version
    push_be32(&mut fdt, 0); // boot_cpuid_phys
    push_be32(&mut fdt, size_strings);
    push_be32(&mut fdt, size_struct);
    fdt.extend_from_slice(&[0u8; 16]); // memreserve terminator
    fdt.extend_from_slice(&st);
    fdt.extend_from_slice(&strings);
    fdt
}

pub(crate) fn synthetic_glk2_jump_module_bytes(tag: &[u8]) -> Vec<u8> {
    let mut v = synthetic_kexec_bytes(tag);
    v.extend_from_slice(mzd_carrier::GLKX_V2_ABI_MARKER);
    v
}

pub(crate) fn encode_glp1_frame(json: &str, schema: u32, gen_num: u64, ts: u64) -> Vec<u8> {
    let body = json.as_bytes();
    let canonical = format!(
        "GLP1 schema={schema} gen={gen_num} ts={ts} len={}\n",
        body.len()
    );
    let mut crc_buf = Vec::with_capacity(canonical.len() + body.len());
    crc_buf.extend_from_slice(canonical.as_bytes());
    crc_buf.extend_from_slice(body);
    let crc = mzd_carrier::crc32_ieee(&crc_buf);
    let mut out = format!(
        "GLP1 crc32={crc:08x} schema={schema} gen={gen_num} ts={ts} len={}\n",
        body.len()
    )
    .into_bytes();
    out.extend_from_slice(body);
    out
}

pub(crate) fn b64_encode_test(input: &[u8]) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    let mut i = 0;
    while i < input.len() {
        let b0 = input[i];
        let b1 = if i + 1 < input.len() { input[i + 1] } else { 0 };
        let b2 = if i + 2 < input.len() { input[i + 2] } else { 0 };
        out.push(TABLE[(b0 >> 2) as usize] as char);
        out.push(TABLE[(((b0 & 0x03) << 4) | (b1 >> 4)) as usize] as char);
        if i + 1 < input.len() {
            out.push(TABLE[(((b1 & 0x0f) << 2) | (b2 >> 6)) as usize] as char);
        } else {
            out.push('=');
        }
        if i + 2 < input.len() {
            out.push(TABLE[(b2 & 0x3f) as usize] as char);
        } else {
            out.push('=');
        }
        i += 3;
    }
    out
}

pub(crate) fn minimal_valid_fdt_with_chosen_bootargs(bootargs: &str) -> Vec<u8> {
    let mut strings = Vec::new();
    let nameoff = strings.len() as u32;
    strings.extend_from_slice(b"bootargs\0");

    let mut dt_struct = Vec::new();
    // FDT_BEGIN_NODE ""
    dt_struct.extend_from_slice(&1u32.to_be_bytes());
    dt_struct.extend_from_slice(&[0u8; 4]);
    // FDT_BEGIN_NODE "chosen"
    dt_struct.extend_from_slice(&1u32.to_be_bytes());
    dt_struct.extend_from_slice(b"chosen\0\0");
    // FDT_PROP "bootargs"
    dt_struct.extend_from_slice(&3u32.to_be_bytes());
    let mut val = bootargs.as_bytes().to_vec();
    val.push(0);
    dt_struct.extend_from_slice(&(val.len() as u32).to_be_bytes());
    dt_struct.extend_from_slice(&nameoff.to_be_bytes());
    dt_struct.extend_from_slice(&val);
    while dt_struct.len() % 4 != 0 {
        dt_struct.push(0);
    }
    // FDT_END_NODE chosen, FDT_END_NODE root, FDT_END
    dt_struct.extend_from_slice(&2u32.to_be_bytes());
    dt_struct.extend_from_slice(&2u32.to_be_bytes());
    dt_struct.extend_from_slice(&9u32.to_be_bytes());

    let off_mem_rsvmap = 40u32;
    let rsvmap = [0u8; 16];
    let off_dt_struct = off_mem_rsvmap + rsvmap.len() as u32;
    let size_dt_struct = dt_struct.len() as u32;
    let off_dt_strings = off_dt_struct + size_dt_struct;
    let size_dt_strings = strings.len() as u32;
    let totalsize = off_dt_strings + size_dt_strings;

    let mut out = Vec::with_capacity(totalsize as usize);
    out.extend_from_slice(&0xd00d_feedu32.to_be_bytes());
    out.extend_from_slice(&totalsize.to_be_bytes());
    out.extend_from_slice(&off_dt_struct.to_be_bytes());
    out.extend_from_slice(&off_dt_strings.to_be_bytes());
    out.extend_from_slice(&off_mem_rsvmap.to_be_bytes());
    out.extend_from_slice(&17u32.to_be_bytes()); // version
    out.extend_from_slice(&16u32.to_be_bytes()); // last_comp_version
    out.extend_from_slice(&0u32.to_be_bytes()); // boot_cpuid_phys
    out.extend_from_slice(&size_dt_strings.to_be_bytes());
    out.extend_from_slice(&size_dt_struct.to_be_bytes());
    out.extend_from_slice(&rsvmap);
    out.extend_from_slice(&dt_struct);
    out.extend_from_slice(&strings);
    out
}
