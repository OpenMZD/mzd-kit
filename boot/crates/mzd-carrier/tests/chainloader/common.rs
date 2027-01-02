// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared fixtures, synthetic payloads, and FDT/GLP1/CPIO test helpers.

use mzd_boot_kexec::kexec::{BUNDLE_README_TEXT, read_mzd_bundle_manifest};
use mzd_carrier::manifest::{BootManifest, SafetyPolicy};
use mzd_carrier::sha256::{Digest, Sha256};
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

pub(crate) struct MzdFixtureSpec<'a> {
    pub(crate) name: &'a str,
    pub(crate) cmdline: Option<&'a str>,
    pub(crate) safety: SafetyPolicy,
    pub(crate) kexec_module: Option<&'a [u8]>,
    pub(crate) kernel: &'a [u8],
    pub(crate) dtb: &'a [u8],
    pub(crate) initramfs: Option<(&'a str, &'a [u8])>,
    pub(crate) kexec_sha_override: Option<Digest>,
    pub(crate) kernel_sha_override: Option<Digest>,
    pub(crate) dtb_sha_override: Option<Digest>,
    pub(crate) initramfs_sha_override: Option<Digest>,
}

impl<'a> MzdFixtureSpec<'a> {
    pub(crate) fn new(
        name: &'a str,
        kexec_module: Option<&'a [u8]>,
        kernel: &'a [u8],
        dtb: &'a [u8],
        initramfs: Option<(&'a str, &'a [u8])>,
    ) -> Self {
        Self {
            name,
            cmdline: None,
            safety: SafetyPolicy::default(),
            kexec_module,
            kernel,
            dtb,
            initramfs,
            kexec_sha_override: None,
            kernel_sha_override: None,
            dtb_sha_override: None,
            initramfs_sha_override: None,
        }
    }
}

pub(crate) fn write_test_mzd_bundle(out: &Path, spec: &MzdFixtureSpec<'_>) -> BootManifest {
    let k_sha = spec
        .kernel_sha_override
        .unwrap_or_else(|| Sha256::hash_bytes(spec.kernel));
    let d_sha = spec
        .dtb_sha_override
        .unwrap_or_else(|| Sha256::hash_bytes(spec.dtb));
    let mut manifest = format!(
        "schema = 2\nname = \"{}\"\nboard = \"mazda-gen1-imx6q\"\n",
        spec.name
    );
    if let Some(cmd) = spec.cmdline {
        manifest.push_str(&format!("cmdline = \"{cmd}\"\n"));
    }
    manifest.push_str("[files]\n");
    if let Some(ko) = spec.kexec_module {
        let ko_sha = spec
            .kexec_sha_override
            .unwrap_or_else(|| Sha256::hash_bytes(ko));
        manifest.push_str(&format!("\"boot/kexec.ko\" = \"{ko_sha}\"\n"));
    }
    manifest.push_str(&format!("\"os/zImage\" = \"{k_sha}\"\n"));
    manifest.push_str(&format!("\"os/board.dtb\" = \"{d_sha}\"\n"));
    if let Some((ir_name, ir_bytes)) = spec.initramfs {
        let ir_sha = spec
            .initramfs_sha_override
            .unwrap_or_else(|| Sha256::hash_bytes(ir_bytes));
        manifest.push_str(&format!("\"{ir_name}\" = \"{ir_sha}\"\n"));
    }
    manifest.push_str(&format!(
        "[safety]\nmax_unsettled_boots = {}\ndefer_on_reverse = {}\nescape_hatch = \"{}\"\n",
        spec.safety.max_unsettled_boots, spec.safety.defer_on_reverse, spec.safety.escape_hatch
    ));
    let manifest_bytes = manifest.into_bytes();
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("README.txt", BUNDLE_README_TEXT.as_bytes()),
        ("manifest.toml", &manifest_bytes),
        ("os/zImage", spec.kernel),
        ("os/board.dtb", spec.dtb),
    ];
    if let Some(ko) = spec.kexec_module {
        entries.push(("boot/kexec.ko", ko));
    }
    if let Some((ir_name, ir_bytes)) = spec.initramfs {
        entries.push((ir_name, ir_bytes));
    }
    write_stored_zip(out, &entries);
    read_mzd_bundle_manifest(out).expect("read test .mzd manifest")
}

pub(crate) struct Fixture {
    pub(crate) dir: TempDir,
    pub(crate) bundle_path: PathBuf,
    pub(crate) manifest: BootManifest,
    pub(crate) kexec_bytes: Vec<u8>,
    pub(crate) kernel_bytes: Vec<u8>,
    pub(crate) dtb_bytes: Vec<u8>,
    pub(crate) initramfs_bytes: Vec<u8>,
}

impl Fixture {
    pub(crate) fn create(prefix: &str, safety: SafetyPolicy) -> Self {
        let dir = TempDir::new(prefix);
        let kexec_bytes = synthetic_kexec_bytes(b"OC-KEXEC-TRAMPOLINE-PAYLOAD");
        let kernel_bytes = synthetic_zimage_bytes(b"ARM-ZIMAGE-7.3.7-GREENLIGHT");
        let dtb_bytes = synthetic_dtb_bytes(b"IMX6Q-MAZDA-CMU-DTB");
        let initramfs_bytes = synthetic_initramfs_bytes(b"INITRAMFS-CPIO-GZ");

        let bundle_path = dir.path().join("greenlight-0.1.0.mzd");
        let manifest = write_test_mzd_bundle(
            &bundle_path,
            &MzdFixtureSpec {
                name: "Greenlight OS 0.1.0",
                cmdline: Some("console=ttymxc1,115200 quiet loglevel=4 root=/dev/sda2 ro"),
                safety,
                kexec_module: Some(&kexec_bytes),
                kernel: &kernel_bytes,
                dtb: &dtb_bytes,
                initramfs: Some(("os/initramfs.cpio.gz", &initramfs_bytes)),
                kexec_sha_override: None,
                kernel_sha_override: None,
                dtb_sha_override: None,
                initramfs_sha_override: None,
            },
        );
        let _ = fs::remove_file(state_file_path(dir.path()));

        Self {
            dir,
            bundle_path,
            manifest,
            kexec_bytes,
            kernel_bytes,
            dtb_bytes,
            initramfs_bytes,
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

/// Write a standard Stored ZIP archive (UNIX host OS=3, regular file mode 0o100644) using
/// `mzd_carrier::crc32_ieee` so integration tests build valid `.mzd` bundles with zero extra deps.
pub(crate) fn write_stored_zip(out: &Path, entries: &[(&str, &[u8])]) {
    let mut buf = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in entries {
        let name_b = name.as_bytes();
        let crc = mzd_carrier::crc32_ieee(data);
        let len = data.len() as u32;
        let lho = buf.len() as u32;
        // Local file header
        buf.extend_from_slice(b"PK\x03\x04");
        buf.extend_from_slice(&20u16.to_le_bytes()); // version needed
        buf.extend_from_slice(&0u16.to_le_bytes()); // flags
        buf.extend_from_slice(&0u16.to_le_bytes()); // method Stored
        buf.extend_from_slice(&0u16.to_le_bytes()); // mod time
        buf.extend_from_slice(&0u16.to_le_bytes()); // mod date
        buf.extend_from_slice(&crc.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&len.to_le_bytes());
        buf.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        buf.extend_from_slice(&0u16.to_le_bytes()); // extra len
        buf.extend_from_slice(name_b);
        buf.extend_from_slice(data);

        // Central directory header
        cd.extend_from_slice(b"PK\x01\x02");
        cd.extend_from_slice(&((3u16 << 8) | 20u16).to_le_bytes()); // version made by: Unix
        cd.extend_from_slice(&20u16.to_le_bytes()); // version needed
        cd.extend_from_slice(&0u16.to_le_bytes()); // flags
        cd.extend_from_slice(&0u16.to_le_bytes()); // method Stored
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod time
        cd.extend_from_slice(&0u16.to_le_bytes()); // mod date
        cd.extend_from_slice(&crc.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&len.to_le_bytes());
        cd.extend_from_slice(&(name_b.len() as u16).to_le_bytes());
        cd.extend_from_slice(&0u16.to_le_bytes()); // extra len
        cd.extend_from_slice(&0u16.to_le_bytes()); // comment len
        cd.extend_from_slice(&0u16.to_le_bytes()); // disk number
        cd.extend_from_slice(&0u16.to_le_bytes()); // internal attrs
        cd.extend_from_slice(&(0o100_644u32 << 16).to_le_bytes()); // external attrs (regular)
        cd.extend_from_slice(&lho.to_le_bytes());
        cd.extend_from_slice(name_b);
    }
    let cd_start = buf.len() as u32;
    let cd_size = cd.len() as u32;
    buf.extend_from_slice(&cd);
    // EOCD
    buf.extend_from_slice(b"PK\x05\x06");
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&(entries.len() as u16).to_le_bytes());
    buf.extend_from_slice(&cd_size.to_le_bytes());
    buf.extend_from_slice(&cd_start.to_le_bytes());
    buf.extend_from_slice(&0u16.to_le_bytes());
    fs::write(out, &buf).expect("write stored zip");
}
