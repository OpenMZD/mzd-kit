// SPDX-License-Identifier: GPL-3.0-or-later
//! Cached `GLK2` DDR3 physical-RAM handoff stager for `oc_kexec_jump.ko` (#18, #45).
//!
//! Assembles a contiguous, 4-byte-aligned, 32-byte-padded `zImage || dtb || zero_pad`
//! payload in pinned userspace RAM, computes 4x-unrolled word-wise FNV-1a, detects
//! `/chosen/greenlight,inplace-zreladdr` via the canonical FDT v17 parser, and builds the
//! 32-byte `"GLK2"` descriptor written at physical `0x37ff1000` (mapping just 8 KiB of
//! `/dev/mem` — zero bulk uncached DDR3 writes!). `oc_kexec_jump.ko` streams the payload
//! straight into `MT_DEVICE_CACHED` DDR3 (`0x38000000`) via Stock 3.0.35 `__copy_from_user`.

mod plan;
mod prepare;

pub use plan::{dtb_has_chosen_property, plan_staged_payload_from_slices};
pub use prepare::{
    prepare_cached_stage_payload, prepare_cached_stage_payload_with_initramfs,
    prepare_stock_pid1_stage_payload,
};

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
pub const GLK2_INITRD_HEADROOM_BYTES: usize = 2 * 1024 * 1024;

/// Handoff header magic `"GLK2"` (`0x474c4b32` little-endian `u32`, cached `__copy_from_user`).
pub const GLK2_MAGIC: u32 = 0x474c_4b32;
/// XOR mask mixed into `hdr[7]` to guard the 32-byte `GLK2` descriptor against torn writes.
pub const GLK2_HDR_XOR_MASK: u32 = 0xa5a5_5a5a;
/// `GLK2` header flag (bit 0): target Linux 7 kernel supports in-place boot at `0x38000000`
/// (0 ms trampoline copy; detected from DTB `/chosen/greenlight,inplace-zreladdr`).
pub const GLKX_FLAG_INPLACE_BOOT: u32 = 0x0000_0001;
/// `GLK2` header flag (bit 3): Stage 2 (#37) direct Stock `3.0.35` -> Stock `3.0.35` PID-1 jump
/// via a Page-0 `"SP1H"` descriptor + pre-built ATAGS + Stock `zImage` + optional Stage 2 `initrd`.
/// Mutually exclusive with `INPLACE_BOOT`.
pub const GLKX_FLAG_STOCK_PID1: u32 = 0x0000_0008;
/// Union of all valid `GLK2` descriptor flag bits accepted by `oc_kexec_jump.ko`.
pub const GLKX_FLAGS_ALLOWED: u32 = GLKX_FLAG_INPLACE_BOOT | GLKX_FLAG_STOCK_PID1;
/// `.modinfo` capability marker embedded in `oc_kexec_jump.ko` when `GLK2` cached staging is supported.
pub const GLKX_V2_ABI_MARKER: &[u8] = b"glkx_abi=v2_cached\0";
/// `.modinfo` capability marker embedded in `oc_kexec_jump.ko` when the trampoline passes
/// `r2 = appended_dtb_phys`.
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
/// Maximum staged payload size permitted in `GLKX_FLAG_STOCK_PID1` mode (`40 MiB`).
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
    pub kernel_staged_len: usize,
    pub kernel_file_len: usize,
    pub replaced_embedded_dtb: bool,
    pub dtb_len: usize,
    pub initrd_offset: Option<usize>,
    pub initrd_len: usize,
    pub payload_bytes: usize,
    pub payload_aligned_bytes: usize,
}

/// Summary returned after `GLK2` handoff preparation succeeds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StagedSummary {
    pub phys_addr: u64,
    pub payload_bytes: usize,
    pub payload_aligned_bytes: usize,
    pub fnv1a: u32,
    pub replaced_embedded_dtb: bool,
    /// `true` when DTB `/chosen/greenlight,inplace-zreladdr` armed 0 ms in-place `0x38000000` boot.
    pub in_place_boot: bool,
    /// Exact `GLK2` descriptor flags word written into `hdr[5]`.
    pub flags: u32,
}

/// Staging errors (always fail-closed).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StageError {
    #[error("staged zImage+dtb payload size {payload_bytes} bytes outside [{min}, {max}]")]
    InvalidSize {
        payload_bytes: u64,
        min: usize,
        max: usize,
    },
    #[error("invalid ARM zImage header: {0}")]
    InvalidZimageHeader(String),
    #[error("staging integrity check failed: {0}")]
    IntegrityMismatch(String),
    #[error("staging I/O error: {0}")]
    Io(String),
}

/// Return `true` iff `module_bytes` advertises `glkx_abi=v2_cached\0` in `.modinfo`.
pub fn module_supports_glk2_cached(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_V2_ABI_MARKER.len())
        .any(|w| w == GLKX_V2_ABI_MARKER)
}

/// Return `true` iff `module_bytes` advertises `glkx_dtb_r2=1\0` in `.modinfo`.
pub fn module_supports_glk2_dtb_r2(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_DTB_R2_ABI_MARKER.len())
        .any(|w| w == GLKX_DTB_R2_ABI_MARKER)
}

/// Return `true` iff `module_bytes` advertises `glkx_stock_pid1=1\0` in `.modinfo`.
pub fn module_supports_stock_pid1(module_bytes: &[u8]) -> bool {
    module_bytes
        .windows(GLKX_STOCK_PID1_ABI_MARKER.len())
        .any(|w| w == GLKX_STOCK_PID1_ABI_MARKER)
}

/// Resolve the exact `GLK2` `hdr[5]` flags word from DTB in-place support.
pub const fn resolve_glk2_flags(in_place_boot: bool) -> u32 {
    if in_place_boot {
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
    if (flags & GLKX_FLAG_STOCK_PID1) != 0 && flags != GLKX_FLAG_STOCK_PID1 {
        return Err(StageError::IntegrityMismatch(
            "GLKX_FLAG_STOCK_PID1 is mutually exclusive with GLKX_FLAG_INPLACE_BOOT".to_string(),
        ));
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

/// Guaranteed 4-byte-aligned, 32-byte-padded contiguous payload buffer in userspace RAM.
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

/// Validate `GLK2` descriptor invariants and build the exact 8-word (`32 B`) descriptor for
/// `0x37ff1000` (`hdr[0]` is `GLK2_MAGIC`, written LAST with memory barriers by `/dev/mem`).
pub fn build_glk2_handoff_header(
    plan: &StagedPayloadPlan,
    fnv1a: u32,
    user_vaddr: u32,
    flags: u32,
    caller_pid: u32,
) -> Result<([u32; 8], StagedSummary), StageError> {
    validate_glk2_flags(flags, plan.payload_aligned_bytes)?;
    if user_vaddr == 0
        || !user_vaddr.is_multiple_of(4)
        || u64::from(user_vaddr) >= USER_VADDR_LIMIT_32
        || (plan.payload_aligned_bytes as u64) > (USER_VADDR_LIMIT_32 - u64::from(user_vaddr))
    {
        return Err(StageError::IntegrityMismatch(format!(
            "invalid GLK2 user_vaddr 0x{user_vaddr:08x} for {} bytes (must be 4B-aligned below 0x{USER_VADDR_LIMIT_32:08x})",
            plan.payload_aligned_bytes
        )));
    }

    let hdr7 = [
        GLK2_MAGIC,
        plan.payload_bytes as u32,
        fnv1a,
        ZIMAGE_MAGIC,
        user_vaddr,
        flags,
        caller_pid,
    ];
    let chk = compute_glk2_header_check(hdr7);
    let words = [
        hdr7[0], hdr7[1], hdr7[2], hdr7[3], hdr7[4], hdr7[5], hdr7[6], chk,
    ];

    Ok((
        words,
        StagedSummary {
            phys_addr: PHYS_STAGING,
            payload_bytes: plan.payload_bytes,
            payload_aligned_bytes: plan.payload_aligned_bytes,
            fnv1a,
            replaced_embedded_dtb: plan.replaced_embedded_dtb,
            in_place_boot: (flags & GLKX_FLAG_INPLACE_BOOT) != 0,
            flags,
        },
    ))
}
