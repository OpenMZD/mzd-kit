// SPDX-License-Identifier: GPL-3.0-or-later
//! Shared fixtures, synthetic payloads, test doubles, and FDT/ZIP test helpers.

use mzd_boot_kexec::kexec::{BUNDLE_README_TEXT, read_mzd_bundle_manifest};
use mzd_carrier::kexec_stock::{KexecError, KexecPlan, KexecTransport};
use mzd_carrier::manifest::{BootManifest, EscapeHatch, SafetyPolicy};
use mzd_carrier::platform::{ChainloadPlatform, KexecRequest, PlatformError};
use mzd_carrier::sha256::{Digest, Sha256};
use mzd_carrier::stager::{
    AlignedStagePayload, GLKX_FLAG_STOCK_PID1, HDR_MAP_BYTES, HDR_WORD_OFF, IbcEmuMode,
    PreparedCachedPayload, StagedPayloadPlan, StagedSummary, StagingRegion, align_up_32,
    clear_handoff_header, resolve_glk2_flags, write_glk2_handoff_header_with_flags,
};
use mzd_carrier::verify::{ARM_ZIMAGE_MAGIC_LE, ARM_ZIMAGE_MAGIC_OFFSET, ELF_MAGIC, FDT_MAGIC};
use std::collections::VecDeque;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Test-only in-memory DDR3 handoff header region (`8 KiB` layout).
#[derive(Debug, Clone)]
pub(crate) struct MockStagingRegion {
    pub(crate) words: Vec<u32>,
}

impl MockStagingRegion {
    pub(crate) fn for_header() -> Self {
        Self {
            words: vec![0u32; HDR_MAP_BYTES / 4],
        }
    }

    pub(crate) fn header_v2(&self) -> [u32; 8] {
        [
            self.words[HDR_WORD_OFF],
            self.words[HDR_WORD_OFF + 1],
            self.words[HDR_WORD_OFF + 2],
            self.words[HDR_WORD_OFF + 3],
            self.words[HDR_WORD_OFF + 4],
            self.words[HDR_WORD_OFF + 5],
            self.words[HDR_WORD_OFF + 6],
            self.words[HDR_WORD_OFF + 7],
        ]
    }
}

impl StagingRegion for MockStagingRegion {
    fn len_words(&self) -> usize {
        self.words.len()
    }

    fn read_word(&self, word_idx: usize) -> u32 {
        self.words[word_idx]
    }

    fn write_word(&mut self, word_idx: usize, val: u32) {
        self.words[word_idx] = val;
    }
}

/// Recorded platform call events for deterministic ordering assertions in tests.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum PlatformEvent {
    CheckReverse,
    CheckEscapeHatch(EscapeHatch),
    QuiesceStorage,
    RestoreStorage,
    StageKernelCachedV2 {
        payload_bytes: usize,
        fnv1a: u32,
        in_place_boot: bool,
    },
    ClearStagedKernel,
    KexecLoadModule {
        module_len: usize,
        module_sha256: Digest,
    },
}

/// Test-only implementation of [`ChainloadPlatform`] for chainloader state-machine tests.
#[derive(Debug)]
pub(crate) struct MockPlatform {
    pub(crate) reverse_sequence: VecDeque<Result<bool, PlatformError>>,
    pub(crate) reverse_result: Result<bool, PlatformError>,
    pub(crate) escape_sequence: VecDeque<Result<bool, PlatformError>>,
    pub(crate) escape_result: Result<bool, PlatformError>,
    pub(crate) quiesce_result: Result<(), PlatformError>,
    pub(crate) restore_result: Result<(), PlatformError>,
    pub(crate) stage_result: Option<Result<StagedSummary, PlatformError>>,
    pub(crate) mock_ddr3: Option<MockStagingRegion>,
    pub(crate) kexec_result: Result<(), PlatformError>,
    pub(crate) events: Vec<PlatformEvent>,
    pub(crate) last_kexec_bytes: Option<Vec<u8>>,
    pub(crate) last_kexec_cmdline: Option<String>,
    pub(crate) last_kexec_params: Option<String>,
    pub(crate) mock_pinned_v2_payload: Option<AlignedStagePayload>,
    pub(crate) v2_payload_live_at_kexec: bool,
    pub(crate) ibc_emu_mode: IbcEmuMode,
    pub(crate) extra_cmdline: Option<String>,
}

impl Default for MockPlatform {
    fn default() -> Self {
        Self {
            reverse_sequence: VecDeque::new(),
            reverse_result: Ok(false),
            escape_sequence: VecDeque::new(),
            escape_result: Ok(false),
            quiesce_result: Ok(()),
            restore_result: Ok(()),
            stage_result: None,
            mock_ddr3: None,
            kexec_result: Ok(()),
            events: Vec::new(),
            last_kexec_bytes: None,
            last_kexec_cmdline: None,
            last_kexec_params: None,
            mock_pinned_v2_payload: None,
            v2_payload_live_at_kexec: false,
            ibc_emu_mode: IbcEmuMode::Disabled,
            extra_cmdline: None,
        }
    }
}

impl ChainloadPlatform for MockPlatform {
    fn is_reverse_engaged(&mut self) -> Result<bool, PlatformError> {
        self.events.push(PlatformEvent::CheckReverse);
        if let Some(next) = self.reverse_sequence.pop_front() {
            return next;
        }
        self.reverse_result.clone()
    }

    fn is_escape_hatch_triggered(&mut self, hatch: EscapeHatch) -> Result<bool, PlatformError> {
        self.events.push(PlatformEvent::CheckEscapeHatch(hatch));
        if let Some(next) = self.escape_sequence.pop_front() {
            return next;
        }
        self.escape_result.clone()
    }

    fn quiesce_storage(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::QuiesceStorage);
        self.quiesce_result.clone()
    }

    fn restore_storage(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::RestoreStorage);
        self.restore_result.clone()
    }

    fn stage_kernel_cached_v2(
        &mut self,
        prepared: PreparedCachedPayload,
        plan: &StagedPayloadPlan,
    ) -> Result<StagedSummary, PlatformError> {
        if let Some(ref forced) = self.stage_result {
            let res = forced.clone();
            if let Ok(summary) = res {
                self.events.push(PlatformEvent::StageKernelCachedV2 {
                    payload_bytes: summary.payload_bytes,
                    fnv1a: summary.fnv1a,
                    in_place_boot: summary.in_place_boot,
                });
            }
            return res;
        }
        let mut region = MockStagingRegion::for_header();
        let synthetic_vaddr: u32 = 0x1000_4000;
        if prepared.stock_pid1 && self.ibc_emu_mode.is_enabled() {
            return Err(PlatformError::KernelStaging(
                "GLKX_FLAG_STOCK_PID1 is mutually exclusive with IBC emulation".to_string(),
            ));
        }
        let flags = if prepared.stock_pid1 {
            GLKX_FLAG_STOCK_PID1
        } else {
            resolve_glk2_flags(prepared.in_place_boot, self.ibc_emu_mode)
        };
        let summary = write_glk2_handoff_header_with_flags(
            &mut region,
            plan,
            prepared.fnv1a,
            synthetic_vaddr,
            flags,
            std::process::id(),
        )
        .map_err(|e| PlatformError::KernelStaging(e.to_string()))?;
        self.mock_ddr3 = Some(region);
        self.mock_pinned_v2_payload = Some(prepared.buffer);
        self.events.push(PlatformEvent::StageKernelCachedV2 {
            payload_bytes: summary.payload_bytes,
            fnv1a: summary.fnv1a,
            in_place_boot: summary.in_place_boot,
        });
        Ok(summary)
    }

    fn clear_staged_kernel(&mut self) -> Result<(), PlatformError> {
        self.events.push(PlatformEvent::ClearStagedKernel);
        self.mock_pinned_v2_payload = None;
        if let Some(ref mut region) = self.mock_ddr3 {
            clear_handoff_header(region);
        }
        Ok(())
    }

    fn kexec_load_module(&mut self, req: &KexecRequest<'_>) -> Result<(), PlatformError> {
        let digest = Sha256::hash_bytes(req.module_bytes);
        self.v2_payload_live_at_kexec = self.mock_pinned_v2_payload.is_some();
        self.events.push(PlatformEvent::KexecLoadModule {
            module_len: req.module_bytes.len(),
            module_sha256: digest,
        });
        self.last_kexec_bytes = Some(req.module_bytes.to_vec());
        self.last_kexec_cmdline = req.cmdline.map(str::to_string);
        self.last_kexec_params = Some(req.module_params.to_string());
        self.kexec_result.clone()
    }

    fn ibc_emu_mode(&self) -> IbcEmuMode {
        self.ibc_emu_mode
    }

    fn extra_cmdline(&self) -> Option<&str> {
        self.extra_cmdline.as_deref()
    }
}

/// Test-only [`KexecTransport`] recording call order and segment specs.
#[derive(Debug, Default)]
pub(crate) struct MockKexecTransport {
    pub(crate) calls: Vec<String>,
    pub(crate) last_entry: Option<u32>,
    pub(crate) last_flags: Option<usize>,
    pub(crate) last_segments: Vec<(String, u32, usize, usize)>,
}

impl KexecTransport for MockKexecTransport {
    fn kexec_load(&mut self, plan: &KexecPlan) -> Result<(), KexecError> {
        self.calls.push("kexec_load".to_string());
        self.last_entry = Some(plan.entry_phys);
        self.last_flags = Some(plan.arch_flags);
        self.last_segments = plan
            .segments
            .iter()
            .map(|s| (s.name.to_string(), s.phys_addr, s.data.len(), s.mem_size))
            .collect();
        Ok(())
    }

    fn sync_fs(&mut self) {
        self.calls.push("sync".to_string());
    }

    fn prepare_emmc_user_area(&mut self) -> Result<(), KexecError> {
        self.calls.push("prepare_emmc_user_area".to_string());
        Ok(())
    }

    fn reboot_kexec(&mut self) -> Result<(), KexecError> {
        self.calls.push("reboot_kexec".to_string());
        Ok(())
    }
}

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
    pub(crate) kexec_bytes: Vec<u8>,
}

impl Fixture {
    pub(crate) fn create(prefix: &str, safety: SafetyPolicy) -> Self {
        let dir = TempDir::new(prefix);
        let kexec_bytes = synthetic_kexec_bytes(b"OC-KEXEC-TRAMPOLINE-PAYLOAD");
        let kernel_bytes = synthetic_zimage_bytes(b"ARM-ZIMAGE-7.3.7-GREENLIGHT");
        let dtb_bytes = synthetic_dtb_bytes(b"IMX6Q-MAZDA-CMU-DTB");
        let initramfs_bytes = synthetic_initramfs_bytes(b"INITRAMFS-CPIO-GZ");

        let bundle_path = dir.path().join("greenlight-0.1.0.mzd");
        let _manifest = write_test_mzd_bundle(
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

        Self {
            dir,
            bundle_path,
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
/// `crc32fast::hash` so integration tests build valid `.mzd` bundles.
pub(crate) fn write_stored_zip(out: &Path, entries: &[(&str, &[u8])]) {
    let mut buf = Vec::new();
    let mut cd = Vec::new();
    for &(name, data) in entries {
        let name_b = name.as_bytes();
        let crc = crc32fast::hash(data);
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
