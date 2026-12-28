// SPDX-License-Identifier: GPL-3.0-or-later
//! Cached `GLK2` DDR3 physical-RAM handoff stager for `oc_kexec_jump.ko` (#18, #45).
//!
//! Assembles a contiguous, 4-byte-aligned, 32-byte-padded `zImage || dtb || zero_pad`
//! payload in pinned userspace RAM, computes 4x-unrolled word-wise FNV-1a, detects
//! `/chosen/greenlight,inplace-zreladdr` via a pure-Rust FDT v16/v17 walker, and publishes
//! ONLY the 32-byte `"GLK2"` descriptor at physical `0x37ff1000` (mapping just 8 KiB of
//! `/dev/mem` — zero bulk uncached DDR3 writes!). `oc_kexec_jump.ko` streams the payload
//! straight into `MT_DEVICE_CACHED` DDR3 (`0x38000000`) via Stock 3.0.35 `__copy_from_user`.
//!
//! Safety invariants:
//! - `/dev/mem` descriptor access is strictly confined to `[0x37ff0000, 0x37ff2000)` inside
//!   the 256 MiB `galcore` carveout — never touches Linux System RAM, MMIO, or flash.
//! - Invalidates `hdr[0..8] = 0` before writing and on any error/abort so no stale
//!   `GLK2` descriptor ever lingers in DDR3.

mod plan;
mod prepare;

pub use plan::{dtb_has_chosen_property, plan_staged_payload, plan_staged_payload_from_slices};
pub use prepare::{
    prepare_cached_stage_payload, prepare_cached_stage_payload_with_initramfs,
    prepare_stock_pid1_stage_payload,
};

use std::fmt;
use std::sync::atomic::{Ordering, fence};

/// Physical base of the MMU-off trampoline + handoff header page (`galcore` carveout).
pub const PHYS_TRAMP: u64 = 0x37ff_0000;
/// Byte offset from `PHYS_TRAMP` to the 32-byte `"GLK2"` handoff header (`0x37ff_1000`).
pub const HDR_OFF: usize = 0x1000;
/// Word (`u32`) offset from `PHYS_TRAMP` to the handoff header.
pub const HDR_WORD_OFF: usize = HDR_OFF / 4;
/// Exact `/dev/mem` mapping size for the trampoline + `GLK2` handoff header (`8 KiB`).
pub const HDR_MAP_BYTES: usize = HDR_OFF + PAGE_ALIGN;
/// Byte offset from `PHYS_TRAMP` to the DDR3 payload staging buffer (`0x3800_0000`).
pub const STAGING_OFF: usize = 0x10000;
/// Physical base of the DDR3 payload staging buffer.
pub const PHYS_STAGING: u64 = PHYS_TRAMP + (STAGING_OFF as u64);
/// Physical base of legacy (non-inplace) `zImage` relocation inside `oc_kexec_jump_tramp.S`.
pub const PHYS_LEGACY_ZIMAGE: u64 = 0x1200_0000;
/// Mandatory zero-filled scratch headroom placed between `zImage || dtb` and an external
/// `initramfs` staged inside the 64 MiB `GLK2` DDR3 buffer (`2 MiB`).
///
/// Linux ARM `arch/arm/boot/compressed/head.S` uses up to `1 MiB` (`atags_to_fdt` max DTB
/// workspace) + `.bss` + 4 KiB stack + 64 KiB `MALLOC_SIZE` + 16 KiB page directory directly
/// above `_edata + fdt_totalsize`. Keeping `2 MiB` headroom guarantees zero overlap with the
/// staged `initramfs` before `vmlinux` unpacks `/chosen/linux,initrd-{start,end}`.
pub const GLK2_INITRD_HEADROOM_BYTES: usize = 2 * 1024 * 1024;

/// Handoff header magic `"GLK2"` (`0x474c4b32` little-endian `u32`, cached `__copy_from_user`).
pub const GLK2_MAGIC: u32 = 0x474c_4b32;
/// XOR mask mixed into `hdr[7]` to guard the 32-byte `GLK2` descriptor against torn writes.
pub const GLK2_HDR_XOR_MASK: u32 = 0xa5a5_5a5a;
/// `GLK2` header flag (bit 0): target Linux 7 kernel supports in-place boot at `0x38000000`
/// (0 ms trampoline copy; detected from DTB `/chosen/greenlight,inplace-zreladdr`).
pub const GLKX_FLAG_INPLACE_BOOT: u32 = 0x0000_0001;
/// `GLK2` header flag (bit 1): Gate 2A RAM-only IBC 1.68.21 emulation (`0x10008000` load +
/// exact 2-entry ATAGS @ `0x10000100` + `r0=0/r1=0x0efd/r2=0x10000100` + `SCTLR.M=0,I=1,C=1`).
pub const GLKX_FLAG_IBC_EMU: u32 = 0x0000_0002;
/// `GLK2` header flag (bit 2): Gate 2A Cold-IBC GPIO reset simulation (`i2css_reset=0`,
/// `DO_CODEC_RESET=0`, `DO_LVDS_PWRDWN=0`, `DI_ACC_SENSE=out 0`, `DO_BT_EN=0`, `DO_WDI=0`,
/// `DO_WDI_DISABLE=1`; requires `GLKX_FLAG_IBC_EMU`).
pub const GLKX_FLAG_IBC_COLD_GPIO: u32 = 0x0000_0004;
/// `GLK2` header flag (bit 3): Stage 2 (#37) direct Stock `3.0.35` -> Stock `3.0.35` PID-1 jump
/// via a Page-0 `"SP1H"` descriptor + pre-built ATAGS + Stock `zImage` + optional Stage 2 `initrd`.
/// Mutually exclusive with `INPLACE_BOOT`, `IBC_EMU`, and `IBC_COLD_GPIO`.
pub const GLKX_FLAG_STOCK_PID1: u32 = 0x0000_0008;
/// Union of all valid `GLK2` descriptor flag bits accepted by `oc_kexec_jump.ko`.
pub const GLKX_FLAGS_ALLOWED: u32 =
    GLKX_FLAG_INPLACE_BOOT | GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO | GLKX_FLAG_STOCK_PID1;
/// `.modinfo` capability marker embedded in `oc_kexec_jump.ko` when `GLK2` cached staging is supported.
pub const GLKX_V2_ABI_MARKER: &[u8] = b"glkx_abi=v2_cached\0";
/// `.modinfo` capability marker embedded in `oc_kexec_jump.ko` when `GLKX_FLAG_IBC_EMU` is supported.
pub const GLKX_IBC_EMU_ABI_MARKER: &[u8] = b"glkx_ibc_emu=1\0";
/// `.modinfo` capability marker embedded in `oc_kexec_jump.ko` when the trampoline passes
/// `r2 = appended_dtb_phys` (skipping stale Stock `0x10000100` ATAG fallback on
/// `CONFIG_ARM_ATAG_DTB_COMPAT=y` kernels).
pub const GLKX_DTB_R2_ABI_MARKER: &[u8] = b"glkx_dtb_r2=1\0";
/// `.modinfo` capability marker embedded in `oc_kexec_jump.ko` when `GLKX_FLAG_STOCK_PID1` is supported.
pub const GLKX_STOCK_PID1_ABI_MARKER: &[u8] = b"glkx_stock_pid1=1\0";
/// Page-0 `"SP1H"` descriptor magic inside `GLKX_FLAG_STOCK_PID1` payloads (`0x53503148`).
pub const SP1H_MAGIC: u32 = 0x5350_3148;
/// XOR mask mixed into `sp1h[7]` matching `oc_kexec_jump.c`.
pub const SP1H_HDR_XOR_MASK: u32 = 0x5a5a_a5a5;
/// Byte offset of pre-built ATAGS inside the `SP1H` Page-0 header (`0x0100`).
pub const SP1H_ATAGS_OFF: usize = 0x0100;
/// Maximum ATAGS byte length inside the `SP1H` Page-0 header (`3,840 B`).
pub const SP1H_MAX_ATAGS_BYTES: usize = 0x0f00;
/// Fixed 4 KiB offset of Stock `3.0.35` `zImage` inside a `GLKX_FLAG_STOCK_PID1` payload (`0x1000`).
pub const SP1H_ZIMAGE_OFF: usize = 0x1000;
/// Maximum staged payload size permitted in `GLKX_FLAG_IBC_EMU` mode (`32 MiB`, keeping
/// `0x10008000 + size << 0x37ff0000` trampoline!).
pub const MAX_IBC_EMU_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
/// Maximum staged payload size permitted in `GLKX_FLAG_STOCK_PID1` mode (`40 MiB`:
/// `4 KiB` SP1H/ATAGS + `<= 8 MiB` Stock `zImage` + `<= 32 MiB` Stock/Stage 2 `initrd`).
pub const MAX_STOCK_PID1_PAYLOAD_BYTES: usize = 40 * 1024 * 1024;
/// Authoritative DTB boolean property under `/chosen` advertising zero-copy `0x38000000` zImage boot.
pub const DTB_INPLACE_ZRELADDR_PROP: &str = "greenlight,inplace-zreladdr";
/// Strict Stock Linux 3.0.35 `VMSPLIT_2G` userspace virtual address ceiling (`0x7f000000`).
pub const USER_VADDR_LIMIT_32: u64 = 0x7f00_0000;
/// ARM32 Linux `zImage` header magic (`0x016f2818` at byte offset `0x24`).
pub const ZIMAGE_MAGIC: u32 = 0x016f_2818;

/// Minimum staged `zImage+dtb` payload size accepted by `oc_kexec_jump.ko` (4 KiB).
pub const MIN_STAGED_PAYLOAD_BYTES: usize = 4096;
/// Maximum staged `zImage+dtb` payload size accepted by `oc_kexec_jump.ko` (64 MiB).
/// Bounds staging strictly to `0x38000000..0x3c000000` inside the `0x30000000..0x3fffffff`
/// `galcore` carveout.
pub const MAX_STAGED_PAYLOAD_BYTES: usize = 64 * 1024 * 1024;
/// Required 32-byte payload alignment for the `ldmia`/`stmia` copy loop in `oc_kexec_jump_tramp.S`.
pub const STAGING_ALIGN: usize = 32;
/// Page granularity for `/dev/mem` `mmap` sizing.
pub const PAGE_ALIGN: usize = 4096;

/// Upper bound on a decoupled `oc_kexec_jump.ko` jump module (actual compiled size is ~6-7 KiB).
pub const MAX_STAGED_JUMP_MODULE_BYTES: u64 = 512 * 1024;

/// FNV-1a 32-bit offset basis matching `oc_kexec_jump.c`.
pub const FNV1A_OFFSET_BASIS: u32 = 2_166_136_261;
/// FNV-1a 32-bit prime matching `oc_kexec_jump.c`.
pub const FNV1A_PRIME: u32 = 16_777_619;

/// Word-wise (`u32`) FNV-1a checksum matching `oc_kexec_jump.c` bit-for-bit.
#[derive(Debug, Clone, Copy)]
pub struct Fnv1a32Words(u32);

impl Default for Fnv1a32Words {
    fn default() -> Self {
        Self::new()
    }
}

impl Fnv1a32Words {
    pub const fn new() -> Self {
        Self(FNV1A_OFFSET_BASIS)
    }

    #[inline]
    pub fn update_word(&mut self, word: u32) {
        self.0 ^= word;
        self.0 = self.0.wrapping_mul(FNV1A_PRIME);
    }

    #[inline]
    pub const fn finalize(self) -> u32 {
        self.0
    }
}

/// Round `n` up to the next multiple of 32 bytes (returns `None` on overflow).
pub const fn align_up_32(n: usize) -> Option<usize> {
    match n.checked_add(STAGING_ALIGN - 1) {
        Some(v) => Some(v & !(STAGING_ALIGN - 1)),
        None => None,
    }
}

/// Round `n` up to the next 4 KiB page boundary (returns `None` on overflow).
pub const fn align_up_4096(n: usize) -> Option<usize> {
    match n.checked_add(PAGE_ALIGN - 1) {
        Some(v) => Some(v & !(PAGE_ALIGN - 1)),
        None => None,
    }
}

/// Verified plan computed before touching `/dev/mem`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedPayloadPlan {
    /// Bytes from `kernel` staged to DDR3 (`zImage` prefix if an old DTB was appended).
    pub kernel_staged_len: usize,
    /// Total length of the `kernel` file on disk (hashed in full against `manifest.sha256.kernel`).
    pub kernel_file_len: usize,
    /// Whether an already-appended DTB at `zImage` `_end - _start` will be replaced by `manifest.dtb`.
    pub replaced_embedded_dtb: bool,
    /// Exact length of the `dtb` file appended after `kernel_staged_len`.
    pub dtb_len: usize,
    /// Optional byte offset from `LOAD_BASE` (`0x38000000` / `0x12000000`) where an external
    /// `manifest.initramfs` is staged inside the contiguous 64 MiB `GLK2` DDR3 buffer.
    pub initrd_offset: Option<usize>,
    /// Length of the external `manifest.initramfs` staged at `initrd_offset` (`0` if embedded).
    pub initrd_len: usize,
    /// Combined payload length written into `hdr[1]` (`zImage || dtb` or `zImage || dtb || gap || initrd`).
    pub payload_bytes: usize,
    /// 32-byte-aligned payload size hashed by FNV-1a and copied by `oc_kexec_jump.ko`.
    pub payload_aligned_bytes: usize,
}

/// Opt-in Gate 2A RAM-only IBC 1.68.21 emulation mode for `oc_kexec_jump.ko` (#46).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum IbcEmuMode {
    /// Normal production soft-kexec (0 ms in-place `0x38000000` or legacy `0x12000000`).
    #[default]
    Disabled,
    /// Emulate IBC 1.68.21 load/registers/ATAGS/SCTLR (`GLKX_FLAG_IBC_EMU`).
    Standard,
    /// Emulate IBC 1.68.21 load/registers/ATAGS/SCTLR + reset Stock-vs-IBC diff GPIOs
    /// (`GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO`).
    ColdGpio,
}

impl IbcEmuMode {
    pub const fn is_enabled(self) -> bool {
        !matches!(self, Self::Disabled)
    }

    pub const fn is_cold_gpio(self) -> bool {
        matches!(self, Self::ColdGpio)
    }

    pub const fn to_glk2_flags(self) -> u32 {
        match self {
            Self::Disabled => 0,
            Self::Standard => GLKX_FLAG_IBC_EMU,
            Self::ColdGpio => GLKX_FLAG_IBC_EMU | GLKX_FLAG_IBC_COLD_GPIO,
        }
    }
}

/// Summary returned after `GLK2` handoff preparation succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedSummary {
    pub phys_addr: u64,
    pub payload_bytes: usize,
    pub payload_aligned_bytes: usize,
    pub fnv1a: u32,
    pub replaced_embedded_dtb: bool,
    /// Always `true` (`GLK2` cached `__copy_from_user` protocol).
    pub cached_v2: bool,
    /// `true` when DTB `/chosen/greenlight,inplace-zreladdr` armed 0 ms in-place `0x38000000` boot.
    pub in_place_boot: bool,
    /// Exact `GLK2` descriptor flags word written into `hdr[5]`.
    pub flags: u32,
}

/// Staging errors (always fail-closed; `hdr[0..8]` is invalidated before returning).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageError {
    InvalidSize {
        payload_bytes: u64,
        min: usize,
        max: usize,
    },
    InvalidZimageHeader(String),
    IntegrityMismatch(String),
    RegionTooSmall {
        needed_words: usize,
        available_words: usize,
    },
    Io(String),
}

impl fmt::Display for StageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSize {
                payload_bytes,
                min,
                max,
            } => write!(
                f,
                "staged zImage+dtb payload size {payload_bytes} bytes outside [{min}, {max}]"
            ),
            Self::InvalidZimageHeader(s) => write!(f, "invalid ARM zImage header: {s}"),
            Self::IntegrityMismatch(s) => write!(f, "staging integrity check failed: {s}"),
            Self::RegionTooSmall {
                needed_words,
                available_words,
            } => write!(
                f,
                "staging region too small: need {needed_words} u32 words, have {available_words}"
            ),
            Self::Io(s) => write!(f, "staging I/O error: {s}"),
        }
    }
}

impl std::error::Error for StageError {}

/// Testable volatile word-addressable view of the 8 KiB handoff header window
/// `[PHYS_TRAMP, PHYS_TRAMP + HDR_MAP_BYTES)`.
pub trait StagingRegion {
    fn len_words(&self) -> usize;
    fn read_word(&self, word_idx: usize) -> u32;
    fn write_word(&mut self, word_idx: usize, val: u32);

    fn memory_barrier(&self) {
        fence(Ordering::SeqCst);
    }
}

/// In-memory mock DDR3 handoff header region for deterministic host tests (`8 KiB` layout).
#[derive(Debug, Clone)]
pub struct MockStagingRegion {
    pub words: Vec<u32>,
}

impl MockStagingRegion {
    pub fn for_header() -> Self {
        Self {
            words: vec![0u32; HDR_MAP_BYTES / 4],
        }
    }

    /// Return the full 8-word (32-byte) `GLK2` handoff header at `0x37ff1000`.
    pub fn header_v2(&self) -> [u32; 8] {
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

/// Immediately invalidate `hdr[0]` (`GLK2` magic = 0) and scrub `hdr[1..8]` with barriers.
pub fn clear_handoff_header(region: &mut dyn StagingRegion) {
    if region.len_words() > HDR_WORD_OFF {
        region.memory_barrier();
        region.write_word(HDR_WORD_OFF, 0);
        region.memory_barrier();
        let clear_words = (region.len_words() - HDR_WORD_OFF).min(8);
        for off in 1..clear_words {
            region.write_word(HDR_WORD_OFF + off, 0);
        }
        if clear_words > 1 {
            region.memory_barrier();
        }
    }
}

/// Return `true` iff `module_bytes` advertises `glkx_abi=v2_cached\0` in `.modinfo`.
pub fn module_supports_glk2_cached(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_V2_ABI_MARKER.len())
        .any(|w| w == GLKX_V2_ABI_MARKER)
}

/// Return `true` iff `module_bytes` advertises `glkx_ibc_emu=1\0` in `.modinfo`.
pub fn module_supports_ibc_emu(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_IBC_EMU_ABI_MARKER.len())
        .any(|w| w == GLKX_IBC_EMU_ABI_MARKER)
}

/// Return `true` iff `module_bytes` advertises `glkx_dtb_r2=1\0` in `.modinfo` (passes
/// `r2 = appended_dtb_phys` so `CONFIG_ARM_ATAG_DTB_COMPAT=y` kernels skip `0x10000100`).
pub fn module_supports_glk2_dtb_r2(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_DTB_R2_ABI_MARKER.len())
        .any(|w| w == GLKX_DTB_R2_ABI_MARKER)
}

/// Return `true` iff `module_bytes` advertises `glkx_stock_pid1=1\0` in `.modinfo` (supports
/// direct Stock `3.0.35` -> Stock `3.0.35` PID-1 handoff via `GLKX_FLAG_STOCK_PID1` + `SP1H`).
pub fn module_supports_stock_pid1(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_STOCK_PID1_ABI_MARKER.len())
        .any(|w| w == GLKX_STOCK_PID1_ABI_MARKER)
}

/// Resolve the exact `GLK2` `hdr[5]` flags word from DTB in-place support and opt-in `IbcEmuMode`.
///
/// When `ibc_emu` is enabled, `GLKX_FLAG_INPLACE_BOOT` is strictly cleared (mutually exclusive:
/// IBC emulation copies the payload to physical `0x10008000`!).
pub const fn resolve_glk2_flags(in_place_boot: bool, ibc_emu: IbcEmuMode) -> u32 {
    if ibc_emu.is_enabled() {
        ibc_emu.to_glk2_flags()
    } else if in_place_boot {
        GLKX_FLAG_INPLACE_BOOT
    } else {
        0
    }
}

/// Validate `GLK2` flags and size invariants matching `oc_kexec_jump.c` fail-closed checks.
pub fn validate_glk2_flags(flags: u32, payload_aligned_bytes: usize) -> Result<(), StageError> {
    if (flags & !GLKX_FLAGS_ALLOWED) != 0 {
        return Err(StageError::IntegrityMismatch(format!(
            "unknown GLK2 flag bits in 0x{flags:08x} (allowed mask 0x{GLKX_FLAGS_ALLOWED:08x})"
        )));
    }
    if (flags & GLKX_FLAG_INPLACE_BOOT) != 0 && (flags & GLKX_FLAG_IBC_EMU) != 0 {
        return Err(StageError::IntegrityMismatch(
            "GLKX_FLAG_INPLACE_BOOT and GLKX_FLAG_IBC_EMU are mutually exclusive".to_string(),
        ));
    }
    if (flags & GLKX_FLAG_IBC_COLD_GPIO) != 0 && (flags & GLKX_FLAG_IBC_EMU) == 0 {
        return Err(StageError::IntegrityMismatch(
            "GLKX_FLAG_IBC_COLD_GPIO requires GLKX_FLAG_IBC_EMU".to_string(),
        ));
    }
    if (flags & GLKX_FLAG_STOCK_PID1) != 0 && flags != GLKX_FLAG_STOCK_PID1 {
        return Err(StageError::IntegrityMismatch(
            "GLKX_FLAG_STOCK_PID1 is mutually exclusive with INPLACE_BOOT and IBC_EMU flags"
                .to_string(),
        ));
    }
    if (flags & GLKX_FLAG_IBC_EMU) != 0 && payload_aligned_bytes > MAX_IBC_EMU_PAYLOAD_BYTES {
        return Err(StageError::InvalidSize {
            payload_bytes: payload_aligned_bytes as u64,
            min: MIN_STAGED_PAYLOAD_BYTES,
            max: MAX_IBC_EMU_PAYLOAD_BYTES,
        });
    }
    if (flags & GLKX_FLAG_STOCK_PID1) != 0
        && !(SP1H_ZIMAGE_OFF + 48..=MAX_STOCK_PID1_PAYLOAD_BYTES).contains(&payload_aligned_bytes)
    {
        return Err(StageError::InvalidSize {
            payload_bytes: payload_aligned_bytes as u64,
            min: SP1H_ZIMAGE_OFF + 48,
            max: MAX_STOCK_PID1_PAYLOAD_BYTES,
        });
    }
    Ok(())
}

/// Compute the `GLK2` header integrity check word (`hdr[7]`) matching `oc_kexec_jump.c`.
pub const fn compute_glk2_header_check(hdr: [u32; 7]) -> u32 {
    hdr[0] ^ hdr[1] ^ hdr[2] ^ hdr[3] ^ hdr[4] ^ hdr[5] ^ hdr[6] ^ GLK2_HDR_XOR_MASK
}

/// Compute the `SP1H` Stock PID-1 Page-0 descriptor check word (`sp1h[7]`) matching `oc_kexec_jump.c`.
pub const fn compute_sp1h_header_check(hdr: [u32; 7]) -> u32 {
    hdr[0] ^ hdr[1] ^ hdr[2] ^ hdr[3] ^ hdr[4] ^ hdr[5] ^ hdr[6] ^ SP1H_HDR_XOR_MASK
}

/// Guaranteed 4-byte-aligned, 32-byte-padded contiguous `zImage || dtb || zero_pad` buffer
/// owned in userspace RAM for `GLK2` `oc_kexec_jump.ko` `__copy_from_user` staging (#45).
#[derive(Debug)]
pub enum AlignedStagePayload {
    /// Zero-copy reuse of `kernel_bytes` when allocator address is already 4-byte aligned.
    Bytes(Vec<u8>),
    /// Fallback `Vec<u32>` guarantee when a tiny `Vec<u8>` happened not to be 4-byte aligned.
    Words(Vec<u32>),
}

impl AlignedStagePayload {
    pub fn as_ptr(&self) -> *const u8 {
        match self {
            Self::Bytes(v) => v.as_ptr(),
            Self::Words(v) => v.as_ptr().cast::<u8>(),
        }
    }

    pub fn byte_len(&self) -> usize {
        match self {
            Self::Bytes(v) => v.len(),
            Self::Words(v) => v.len() * 4,
        }
    }

    pub fn as_bytes(&self) -> &[u8] {
        match self {
            Self::Bytes(v) => v.as_slice(),
            Self::Words(v) => {
                // SAFETY: `Vec<u32>` backing memory is contiguous initialized bytes of length `v.len() * 4`.
                unsafe { std::slice::from_raw_parts(v.as_ptr().cast::<u8>(), v.len() * 4) }
            }
        }
    }
}

/// Result of assembling a cached `GLK2` userspace payload (zero extra multi-MiB copy).
#[derive(Debug)]
pub struct PreparedCachedPayload {
    pub buffer: AlignedStagePayload,
    pub fnv1a: u32,
    pub in_place_boot: bool,
    /// `true` when payload carries an `"SP1H"` Page-0 descriptor for `GLKX_FLAG_STOCK_PID1`.
    pub stock_pid1: bool,
}

/// Publish the 32-byte `GLK2` handoff descriptor at `0x37ff1000` (writing `GLK2_MAGIC` LAST
/// after a full memory barrier so partial writes can never appear valid).
pub fn write_glk2_handoff_header(
    region: &mut dyn StagingRegion,
    plan: &StagedPayloadPlan,
    fnv1a: u32,
    user_vaddr: u32,
    in_place_boot: bool,
    caller_pid: u32,
) -> Result<StagedSummary, StageError> {
    let flags = resolve_glk2_flags(in_place_boot, IbcEmuMode::Disabled);
    write_glk2_handoff_header_with_flags(region, plan, fnv1a, user_vaddr, flags, caller_pid)
}

/// Publish the 32-byte `GLK2` handoff descriptor at `0x37ff1000` with explicit validated flags
/// (`GLKX_FLAG_INPLACE_BOOT`, `GLKX_FLAG_IBC_EMU`, `GLKX_FLAG_IBC_COLD_GPIO`).
pub fn write_glk2_handoff_header_with_flags(
    region: &mut dyn StagingRegion,
    plan: &StagedPayloadPlan,
    fnv1a: u32,
    user_vaddr: u32,
    flags: u32,
    caller_pid: u32,
) -> Result<StagedSummary, StageError> {
    if region.len_words() < HDR_WORD_OFF + 8 {
        clear_handoff_header(region);
        return Err(StageError::RegionTooSmall {
            needed_words: HDR_WORD_OFF + 8,
            available_words: region.len_words(),
        });
    }
    if let Err(err) = validate_glk2_flags(flags, plan.payload_aligned_bytes) {
        clear_handoff_header(region);
        return Err(err);
    }
    if user_vaddr == 0
        || !user_vaddr.is_multiple_of(4)
        || u64::from(user_vaddr) >= USER_VADDR_LIMIT_32
        || (plan.payload_aligned_bytes as u64) > (USER_VADDR_LIMIT_32 - u64::from(user_vaddr))
    {
        clear_handoff_header(region);
        return Err(StageError::IntegrityMismatch(format!(
            "invalid GLK2 user_vaddr 0x{user_vaddr:08x} for {} bytes (must be 4B-aligned below 0x{USER_VADDR_LIMIT_32:08x})",
            plan.payload_aligned_bytes
        )));
    }

    let hdr_words = [
        GLK2_MAGIC,
        plan.payload_bytes as u32,
        fnv1a,
        ZIMAGE_MAGIC,
        user_vaddr,
        flags,
        caller_pid,
    ];
    let chk = compute_glk2_header_check(hdr_words);

    clear_handoff_header(region);
    region.write_word(HDR_WORD_OFF + 1, hdr_words[1]);
    region.write_word(HDR_WORD_OFF + 2, hdr_words[2]);
    region.write_word(HDR_WORD_OFF + 3, hdr_words[3]);
    region.write_word(HDR_WORD_OFF + 4, hdr_words[4]);
    region.write_word(HDR_WORD_OFF + 5, hdr_words[5]);
    region.write_word(HDR_WORD_OFF + 6, hdr_words[6]);
    region.write_word(HDR_WORD_OFF + 7, chk);
    region.memory_barrier();
    region.write_word(HDR_WORD_OFF, GLK2_MAGIC);
    region.memory_barrier();

    Ok(StagedSummary {
        phys_addr: PHYS_STAGING,
        payload_bytes: plan.payload_bytes,
        payload_aligned_bytes: plan.payload_aligned_bytes,
        fnv1a,
        replaced_embedded_dtb: plan.replaced_embedded_dtb,
        cached_v2: true,
        in_place_boot: (flags & GLKX_FLAG_INPLACE_BOOT) != 0,
        flags,
    })
}
