// SPDX-License-Identifier: GPL-3.0-or-later
//! Unit & synthetic ELF / GLSL / live-SHM tests for `mzd-check`.

use mzd_check::{
    ElfCheckOptions, GlibcVersion, check_elf_bytes, check_elf_bytes_with_options, check_glsl_file,
    check_glsl_shader,
};
use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

fn temp_path(tag: &str) -> PathBuf {
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("mzd-check-test-{tag}-{}-{id}", std::process::id()))
}

struct SyntheticElfSpec<'a> {
    e_flags: u32,
    cpu_name: &'a str,
    fp_arch: u8,
    vfp_args: u8,
    needed: &'a [&'a str],
    glibc_vers: &'a [&'a str],
    undef_syms: &'a [&'a str],
    rodata: &'a [u8],
}

impl Default for SyntheticElfSpec<'_> {
    fn default() -> Self {
        Self {
            e_flags: 0x0500_0400,
            cpu_name: "7-A",
            fp_arch: 4,  // VFPv3-D16
            vfp_args: 1, // VFP registers
            needed: &["libc.so.6"],
            glibc_vers: &["GLIBC_2.28"],
            undef_syms: &[],
            rodata: b"",
        }
    }
}

fn build_verneed_section(glibc_vers: &[&str], add_str: &mut impl FnMut(&str) -> u32) -> Vec<u8> {
    let mut verneed = Vec::new();
    if glibc_vers.is_empty() {
        return verneed;
    }
    let libc_off = add_str("libc.so.6");
    verneed.extend_from_slice(&1u16.to_le_bytes()); // vn_version
    verneed.extend_from_slice(&(glibc_vers.len() as u16).to_le_bytes()); // vn_cnt
    verneed.extend_from_slice(&libc_off.to_le_bytes()); // vn_file
    verneed.extend_from_slice(&16u32.to_le_bytes()); // vn_aux
    verneed.extend_from_slice(&0u32.to_le_bytes()); // vn_next
    for (idx, gv) in glibc_vers.iter().enumerate() {
        let name_off = add_str(gv);
        let next = if idx + 1 < glibc_vers.len() { 16u32 } else { 0 };
        verneed.extend_from_slice(&0u32.to_le_bytes()); // vna_hash
        verneed.extend_from_slice(&0u16.to_le_bytes()); // vna_flags
        verneed.extend_from_slice(&((idx + 2) as u16).to_le_bytes()); // vna_other
        verneed.extend_from_slice(&name_off.to_le_bytes()); // vna_name
        verneed.extend_from_slice(&next.to_le_bytes()); // vna_next
    }
    verneed
}

fn build_arm_attributes_section(spec: &SyntheticElfSpec<'_>) -> Vec<u8> {
    let mut file_attrs = Vec::new();
    file_attrs.push(5); // Tag_CPU_name
    file_attrs.extend_from_slice(spec.cpu_name.as_bytes());
    file_attrs.push(0);
    file_attrs.extend_from_slice(&[6, 10]); // Tag_CPU_arch = ARMv7 (10)
    file_attrs.extend_from_slice(&[10, spec.fp_arch]); // Tag_FP_arch
    file_attrs.extend_from_slice(&[28, spec.vfp_args]); // Tag_ABI_VFP_args
    let sub_len = (5 + file_attrs.len()) as u32;
    let mut aeabi_body = Vec::new();
    aeabi_body.extend_from_slice(b"aeabi\0");
    aeabi_body.push(1); // Tag_File
    aeabi_body.extend_from_slice(&sub_len.to_le_bytes());
    aeabi_body.extend_from_slice(&file_attrs);
    let sec_len = (4 + aeabi_body.len()) as u32;
    let mut arm_attrs = vec![b'A'];
    arm_attrs.extend_from_slice(&sec_len.to_le_bytes());
    arm_attrs.extend_from_slice(&aeabi_body);
    arm_attrs
}

/// Build a synthetic 32-bit little-endian ARM ELF with `PT_LOAD` + `PT_DYNAMIC` plus
/// `.ARM.attributes`, `.gnu.version_r`, `.dynamic` (`DT_NEEDED`/`DT_STRTAB`/`DT_VERNEED`),
/// `.dynsym`, `.dynstr`, and `.rodata`.
fn build_synthetic_arm_elf(spec: &SyntheticElfSpec<'_>) -> Vec<u8> {
    // 52 B ELF header + 2 * 32 B program headers (PT_LOAD + PT_DYNAMIC) = 116 B.
    let phoff = 52u32;
    let phnum = 2u16;
    let mut out = vec![0u8; (phoff as usize) + (phnum as usize) * 32];
    out[0..4].copy_from_slice(b"\x7fELF");
    out[4] = 1; // ELFCLASS32
    out[5] = 1; // ELFDATA2LSB
    out[6] = 1; // EV_CURRENT
    out[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    out[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    out[20..24].copy_from_slice(&1u32.to_le_bytes());
    out[28..32].copy_from_slice(&phoff.to_le_bytes()); // e_phoff
    out[36..40].copy_from_slice(&spec.e_flags.to_le_bytes());
    out[40..42].copy_from_slice(&52u16.to_le_bytes());
    out[42..44].copy_from_slice(&32u16.to_le_bytes()); // e_phentsize
    out[44..46].copy_from_slice(&phnum.to_le_bytes()); // e_phnum
    out[46..48].copy_from_slice(&40u16.to_le_bytes());

    let mut dynstr = vec![0u8];
    let mut add_str = |s: &str| -> u32 {
        let off = dynstr.len() as u32;
        dynstr.extend_from_slice(s.as_bytes());
        dynstr.push(0);
        off
    };

    let needed_offs: Vec<u32> = spec.needed.iter().map(|lib| add_str(lib)).collect();
    let verneed = build_verneed_section(spec.glibc_vers, &mut add_str);
    let mut dynsym = vec![0u8; 16]; // STN_UNDEF
    for sym in spec.undef_syms {
        let off = add_str(sym);
        let mut ent = [0u8; 16];
        ent[0..4].copy_from_slice(&off.to_le_bytes());
        dynsym.extend_from_slice(&ent);
    }
    let arm_attrs = build_arm_attributes_section(spec);
    let mut hash_sec = Vec::with_capacity(8);
    hash_sec.extend_from_slice(&1u32.to_le_bytes()); // nbucket
    hash_sec.extend_from_slice(&((spec.undef_syms.len() + 1) as u32).to_le_bytes()); // nchain

    // Reserve exact .dynamic size so vaddr == file offset for every section.
    let dyn_entries = needed_offs.len() + 5 + if verneed.is_empty() { 0 } else { 2 } + 1;
    let dynamic_placeholder = vec![0u8; dyn_entries * 8];
    let blobs: &[(u32, &[u8], u32, u32)] = &[
        (0, &[], 0, 0),                  // 0: SHT_NULL
        (3, &dynstr, 0, 0),              // 1: SHT_STRTAB (.dynstr)
        (6, &dynamic_placeholder, 1, 8), // 2: SHT_DYNAMIC
        (0x6FFF_FFFE, &verneed, 1, 0),   // 3: SHT_GNU_VERNEED
        (11, &dynsym, 1, 16),            // 4: SHT_DYNSYM
        (0x7000_0003, &arm_attrs, 0, 0), // 5: SHT_ARM_ATTRIBUTES
        (1, spec.rodata, 0, 0),          // 6: SHT_PROGBITS (.rodata)
        (5, &hash_sec, 4, 4),            // 7: SHT_HASH (.hash)
    ];

    let mut offsets = Vec::new();
    for &(_ty, data, _link, _entsz) in blobs {
        while !out.len().is_multiple_of(4) {
            out.push(0);
        }
        offsets.push(out.len() as u32);
        out.extend_from_slice(data);
    }

    // Populate .dynamic in-place now that section file offsets (= vaddrs) are known.
    let mut dynamic = Vec::with_capacity(dynamic_placeholder.len());
    let mut push_dyn = |tag: u32, val: u32| {
        dynamic.extend_from_slice(&tag.to_le_bytes());
        dynamic.extend_from_slice(&val.to_le_bytes());
    };
    for off in needed_offs {
        push_dyn(1, off); // DT_NEEDED
    }
    push_dyn(4, offsets[7]); // DT_HASH
    push_dyn(5, offsets[1]); // DT_STRTAB
    push_dyn(10, dynstr.len() as u32); // DT_STRSZ
    push_dyn(6, offsets[4]); // DT_SYMTAB
    push_dyn(11, 16); // DT_SYMENT
    if !verneed.is_empty() {
        push_dyn(0x6FFF_FFFE, offsets[3]); // DT_VERNEED
        push_dyn(0x6FFF_FFFF, 1); // DT_VERNEEDNUM
    }
    push_dyn(0, 0); // DT_NULL
    let dyn_off = offsets[2] as usize;
    out[dyn_off..dyn_off + dynamic.len()].copy_from_slice(&dynamic);

    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
    let shoff = out.len() as u32;
    out[32..36].copy_from_slice(&shoff.to_le_bytes());
    out[48..50].copy_from_slice(&(blobs.len() as u16).to_le_bytes());

    let write_phdr = |buf: &mut [u8], idx: usize, ty: u32, off: u32, sz: u32, flags: u32| {
        let base = (phoff as usize) + idx * 32;
        buf[base..base + 4].copy_from_slice(&ty.to_le_bytes());
        buf[base + 4..base + 8].copy_from_slice(&off.to_le_bytes());
        buf[base + 8..base + 12].copy_from_slice(&off.to_le_bytes());
        buf[base + 12..base + 16].copy_from_slice(&off.to_le_bytes());
        buf[base + 16..base + 20].copy_from_slice(&sz.to_le_bytes());
        buf[base + 20..base + 24].copy_from_slice(&sz.to_le_bytes());
        buf[base + 24..base + 28].copy_from_slice(&flags.to_le_bytes());
        buf[base + 28..base + 32].copy_from_slice(&4u32.to_le_bytes());
    };
    write_phdr(&mut out, 0, 1, 0, shoff, 5); // PT_LOAD
    write_phdr(&mut out, 1, 2, offsets[2], dynamic.len() as u32, 6); // PT_DYNAMIC

    for (idx, &(ty, data, link, entsz)) in blobs.iter().enumerate() {
        let mut sh = [0u8; 40];
        let info: u32 = if ty == 0x6FFF_FFFE && !data.is_empty() {
            1 // vn_num for SHT_GNU_VERNEED
        } else {
            0
        };
        sh[4..8].copy_from_slice(&ty.to_le_bytes());
        sh[12..16].copy_from_slice(&offsets[idx].to_le_bytes());
        sh[16..20].copy_from_slice(&offsets[idx].to_le_bytes());
        sh[20..24].copy_from_slice(&(data.len() as u32).to_le_bytes());
        sh[24..28].copy_from_slice(&link.to_le_bytes());
        sh[28..32].copy_from_slice(&info.to_le_bytes());
        sh[36..40].copy_from_slice(&entsz.to_le_bytes());
        out.extend_from_slice(&sh);
    }
    out
}

#[test]
fn elf_checker_passes_clean_armv7_hf_and_catches_every_abi_violation() {
    let clean = build_synthetic_arm_elf(&SyntheticElfSpec {
        needed: &["libc.so.6", "libGLESv2.so.2"],
        glibc_vers: &["GLIBC_2.4", "GLIBC_2.34"],
        undef_syms: &["printf", "mmap"],
        rodata: b"clean-guest-binary\0",
        ..SyntheticElfSpec::default()
    });
    let rep = check_elf_bytes(&clean, GlibcVersion(2, 34, 0));
    assert!(rep.is_ok(), "unexpected violations: {:?}", rep.violations);
    assert_eq!(rep.cpu_name.as_deref(), Some("7-A"));
    assert_eq!(rep.max_glibc_found, Some(GlibcVersion(2, 34, 0)));

    // 1. GLIBC > 2.34 rejected
    let too_new = build_synthetic_arm_elf(&SyntheticElfSpec {
        glibc_vers: &["GLIBC_2.38"],
        ..SyntheticElfSpec::default()
    });
    let rep_new = check_elf_bytes(&too_new, GlibcVersion(2, 34, 0));
    assert!(!rep_new.is_ok());
    assert!(rep_new.violations.iter().any(|v| v.contains("GLIBC_2.38")));

    // 2. libatomic & __atomic_load_8 rejected
    let atomic_bad = build_synthetic_arm_elf(&SyntheticElfSpec {
        needed: &["libatomic.so.1"],
        undef_syms: &["__atomic_load_8"],
        ..SyntheticElfSpec::default()
    });
    let rep_atom = check_elf_bytes(&atomic_bad, GlibcVersion(2, 34, 0));
    assert!(rep_atom.violations.iter().any(|v| v.contains("libatomic")));
    assert!(
        rep_atom
            .violations
            .iter()
            .any(|v| v.contains("__atomic_load_8"))
    );

    // 3. Banned raw hardware device paths rejected
    let mut bad_rodata = Vec::new();
    bad_rodata.extend_from_slice(b"/dev/");
    bad_rodata.extend_from_slice(b"spidev0.0\0");
    let hw_bad = build_synthetic_arm_elf(&SyntheticElfSpec {
        rodata: &bad_rodata,
        ..SyntheticElfSpec::default()
    });
    let rep_hw = check_elf_bytes(&hw_bad, GlibcVersion(2, 34, 0));
    assert!(rep_hw.violations.iter().any(|v| v.contains("raw SPI")));

    // 4. X11 DT_NEEDED rejected on both Layer-2 and Layer-1 ELFs
    let x11_bad = build_synthetic_arm_elf(&SyntheticElfSpec {
        needed: &["libc.so.6", "libX11.so.6", "libxcb.so.1"],
        ..SyntheticElfSpec::default()
    });
    let rep_x11 = check_elf_bytes(&x11_bad, GlibcVersion(2, 34, 0));
    assert!(rep_x11.violations.iter().any(|v| v.contains("libX11.so.6")));
    assert!(rep_x11.violations.iter().any(|v| v.contains("libxcb.so.1")));

    // 5. Layer-1 daemon mode allows VIP spidev1.0 while still rejecting SPI-NOR spidev0.0, MTD & X11
    let mut vip_rodata = Vec::new();
    vip_rodata.extend_from_slice(b"/dev/");
    vip_rodata.extend_from_slice(b"spidev1.0\0");
    let l1_ok = build_synthetic_arm_elf(&SyntheticElfSpec {
        glibc_vers: &["GLIBC_2.31"],
        rodata: &vip_rodata,
        ..SyntheticElfSpec::default()
    });
    assert!(
        !check_elf_bytes(&l1_ok, GlibcVersion(2, 34, 0)).is_ok(),
        "Layer-2 guest check must reject /dev/spidev1.0"
    );
    assert!(
        check_elf_bytes_with_options(
            &l1_ok,
            ElfCheckOptions {
                max_glibc: GlibcVersion(2, 34, 0),
                layer1_daemon: true,
            }
        )
        .is_ok(),
        "Layer-1 check must allow VIP spidev1.0"
    );
    let rep_l1_bad = check_elf_bytes_with_options(
        &hw_bad,
        ElfCheckOptions {
            max_glibc: GlibcVersion(2, 34, 0),
            layer1_daemon: true,
        },
    );
    assert!(
        rep_l1_bad.violations.iter().any(|v| v.contains("spidev0")),
        "Layer-1 check must still reject SPI-NOR spidev0.0: {:?}",
        rep_l1_bad.violations
    );
}

#[test]
fn elf_abi_only_skips_doc_paths_but_enforces_abi_gates() {
    let mut doc_rodata = Vec::from(&b"/dev/"[..]);
    doc_rodata.extend_from_slice(b"dri/card0\0");
    let self_doc_elf = build_synthetic_arm_elf(&SyntheticElfSpec {
        glibc_vers: &["GLIBC_2.31"],
        rodata: &doc_rodata,
        ..SyntheticElfSpec::default()
    });
    assert!(
        !check_elf_bytes_with_options(
            &self_doc_elf,
            ElfCheckOptions {
                max_glibc: GlibcVersion(2, 34, 0),
                layer1_daemon: true,
            }
        )
        .is_ok(),
        "--layer1 must still forbid hardcoded /dev/dri/card0"
    );
    assert!(
        mzd_check::check_elf_bytes_abi_only(&self_doc_elf, GlibcVersion(2, 34, 0)).is_ok(),
        "--abi-only must allow rule doc strings when ARMv7-A/GLIBC/libatomic/X11 gates pass"
    );
    let bad_abi = build_synthetic_arm_elf(&SyntheticElfSpec {
        glibc_vers: &["GLIBC_2.35"],
        needed: &["libX11.so.6", "libatomic.so.1"],
        rodata: &doc_rodata,
        ..SyntheticElfSpec::default()
    });
    let rep = mzd_check::check_elf_bytes_abi_only(&bad_abi, GlibcVersion(2, 34, 0));
    assert!(
        rep.violations.iter().any(|v| v.contains("GLIBC_2.35"))
            && rep.violations.iter().any(|v| v.contains("libX11"))
            && rep.violations.iter().any(|v| v.contains("libatomic")),
        "--abi-only must still reject GLIBC>2.34, X11, and libatomic: {:?}",
        rep.violations
    );
}

#[test]
fn glsl_checker_enforces_es100_and_gc2000_limits() {
    let good_frag = r#"
        #version 100
        precision mediump float;
        varying vec2 v_uv;
        uniform sampler2D u_tex;
        uniform vec4 u_tint;
        void main() {
            float a = smoothstep(0.1, 0.9, v_uv.x);
            gl_FragColor = texture2D(u_tex, v_uv) * u_tint * a;
        }
    "#;
    let ok = check_glsl_shader("good.frag", good_frag);
    assert!(ok.is_ok(), "violations: {:?}", ok.violations);
    assert_eq!(ok.shaders_checked, 1);

    let bad_frag = r#"
        #version 300 es
        varying vec2 v1;
        varying vec2 v2;
        varying vec2 v3;
        varying vec2 v4;
        varying vec2 v5;
        varying vec2 v6;
        varying vec2 v7;
        varying vec2 v8;
        varying vec2 v9;
        uniform samplerExternalOES u_cam;
        void main() {
            float x = pow(v1.x, 2.2) + fwidth(v1.y) + smoothstep(0.8, 0.2, v1.x);
            gl_FragColor = vec4(x);
        }
    "#;
    let bad = check_glsl_shader("bad.frag", bad_frag);
    assert!(!bad.is_ok());
    assert!(bad.violations.iter().any(|v| v.contains("#version 300 es")));
    assert!(bad.violations.iter().any(|v| v.contains("precision")));
    assert!(
        bad.violations
            .iter()
            .any(|v| v.contains("GL_OES_EGL_image_external"))
    );
    assert!(bad.violations.iter().any(|v| v.contains("pow()")));
    assert!(bad.violations.iter().any(|v| v.contains("fwidth()")));
    assert!(
        bad.violations
            .iter()
            .any(|v| v.contains("inverted smoothstep"))
    );
    assert!(bad.violations.iter().any(|v| v.contains("varyings exceed")));

    // Real GLSL ES 3.00 fragment shader (no gl_FragColor / no gl_Position!) MUST NOT silently pass!
    let es300_frag = r#"
        #version 300 es
        precision mediump float;
        in vec2 v_uv;
        uniform sampler2D u_tex;
        layout(location = 0) out vec4 fragColor;
        void main() {
            fragColor = texture(u_tex, v_uv);
        }
    "#;
    let rep_300 = check_glsl_shader("es300.frag", es300_frag);
    assert_eq!(rep_300.shaders_checked, 1);
    assert!(!rep_300.is_ok());
    assert!(
        rep_300
            .violations
            .iter()
            .any(|v| v.contains("#version 300 es")),
        "missing #version 300 es violation: {:?}",
        rep_300.violations
    );
    assert!(
        rep_300.violations.iter().any(|v| v.contains("layout(")),
        "missing layout() violation: {:?}",
        rep_300.violations
    );
    assert!(
        rep_300.violations.iter().any(|v| v.contains("texture()")),
        "missing texture() violation: {:?}",
        rep_300.violations
    );
}

#[test]
fn glsl_file_scanner_extracts_rust_raw_string_shaders() {
    let p = temp_path("shaders").with_extension("rs");
    let src = r####"
const GOOD: &str = r#"
    #version 100
    precision mediump float;
    void main() { gl_FragColor = vec4(1.0); }
"#;
const BAD: &str = r#"
    #version 300 es
    precision mediump float;
    out vec4 fragColor;
    void main() { fragColor = vec4(1.0); }
"#;
"####;
    fs::write(&p, src).unwrap();
    let rep = check_glsl_file(&p).expect("scan rust shader file");
    let _ = fs::remove_file(&p);
    assert_eq!(rep.shaders_checked, 2);
    assert!(!rep.is_ok());
    assert!(rep.violations.iter().any(|v| v.contains("#version 300 es")));
}

fn clean_guest_elf() -> Vec<u8> {
    build_synthetic_arm_elf(&SyntheticElfSpec {
        glibc_vers: &["GLIBC_2.4", "GLIBC_2.31"],
        undef_syms: &["printf"],
        rodata: b"clean-guest\0",
        ..SyntheticElfSpec::default()
    })
}

#[test]
fn cli_package_missing_binary_reports_actionable_hints() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_mzd-check");
    let dir = temp_path("pkg-cli-missing");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let bare_manifest = dir.join("mzd-guest.toml");
    fs::write(
        &bare_manifest,
        "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    let out_missing = Command::new(bin)
        .args(["package", bare_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out_missing.status.success());
    let stderr_missing = String::from_utf8_lossy(&out_missing.stderr);
    assert!(
        stderr_missing.contains("MZD_CHECK_PKG_FAIL:"),
        "got: {stderr_missing}"
    );
    assert!(stderr_missing.contains("Tried:"), "got: {stderr_missing}");
    assert!(
        stderr_missing.contains(&dir.join("amber-os").display().to_string()),
        "got: {stderr_missing}"
    );
    assert!(
        stderr_missing.contains("--binary "),
        "got: {stderr_missing}"
    );
    assert!(
        stderr_missing.contains("binary = \""),
        "got: {stderr_missing}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_package_resolves_manifest_binary_and_warns_on_pre_v1_lock() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_mzd-check");
    let dir = temp_path("pkg-cli-compat");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let clean_elf = clean_guest_elf();
    let bare_manifest = dir.join("mzd-guest.toml");

    // [guest] binary = "target/armv7-unknown-linux-gnueabihf/release/amber-os" + compatible 0.2.0 base & 0.3.0 crate -> PASS, 0 warnings!
    let rel_bin = "target/armv7-unknown-linux-gnueabihf/release/amber-os";
    fs::create_dir_all(dir.join("target/armv7-unknown-linux-gnueabihf/release")).unwrap();
    fs::write(dir.join(rel_bin), &clean_elf).unwrap();
    fs::write(
        &bare_manifest,
        format!(
            "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{rel_bin}\"\n\n[runtime]\nprotocol_version = 1\n"
        ),
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.toml"),
        "[package]\nname = \"amber-os\"\nversion = \"0.1.0\"\n[dependencies]\nmzd-protocol = \"0.3\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("Cargo.lock"),
        "version = 4\n\n[[package]]\nname = \"mzd-protocol\"\nversion = \"0.3.0\"\n",
    )
    .unwrap();
    fs::write(
        dir.join("mzd-kit.lock"),
        "schema = 1\nkit_version = \"0.2.0\"\nprofile = \"fastboot-emmc-boot1\"\nbase_bundle = \"mzd-kit-base-0.2.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();

    let out_manifest = Command::new(bin)
        .args(["manifest", bare_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(out_manifest.status.success());
    let stdout_manifest = String::from_utf8_lossy(&out_manifest.stdout);
    assert!(
        stdout_manifest.contains(&format!("binary={rel_bin}")),
        "got: {stdout_manifest}"
    );

    let out_ok = Command::new(bin)
        .args(["package", bare_manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        out_ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_ok.stderr)
    );
    let stdout_ok = String::from_utf8_lossy(&out_ok.stdout);
    let stderr_ok = String::from_utf8_lossy(&out_ok.stderr);
    assert!(stdout_ok.contains("MZD_CHECK_PKG_OK:"), "got: {stdout_ok}");
    assert!(
        !stderr_ok.contains("MZD_COMPAT_WARN"),
        "unexpected warning: {stderr_ok}"
    );

    // CLI --binary override works even to an external path + --lock with pre-v1 kit_version warns
    let alt_bin = dir.join("alt-amber-os");
    fs::write(&alt_bin, &clean_elf).unwrap();
    let old_lock = dir.join("old.lock");
    fs::write(
        &old_lock,
        "schema = 1\nkit_version = \"0.1.0\"\nprofile = \"sd-only\"\nbase_bundle = \"mzd-kit-base-0.1.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();
    let out_override = Command::new(bin)
        .args([
            "package",
            bare_manifest.to_str().unwrap(),
            "--binary",
            alt_bin.to_str().unwrap(),
            "--lock",
            old_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(out_override.status.success());
    let stdout_ov = String::from_utf8_lossy(&out_override.stdout);
    let stderr_ov = String::from_utf8_lossy(&out_override.stderr);
    assert!(stdout_ov.contains("alt-amber-os"), "got: {stdout_ov}");
    assert!(
        stderr_ov.contains("MZD_COMPAT_WARN: [BASE_PRE_PROTOCOL_V1]"),
        "expected BASE_PRE_PROTOCOL_V1 warning, got: {stderr_ov}"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_package_enforces_required_layers_in_lockfile() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_mzd-check");
    let dir = temp_path("pkg-cli-layers");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();

    let rel_bin = "target/armv7-unknown-linux-gnueabihf/release/amber-os";
    fs::create_dir_all(dir.join("target/armv7-unknown-linux-gnueabihf/release")).unwrap();
    fs::write(dir.join(rel_bin), clean_guest_elf()).unwrap();

    let layer_manifest = dir.join("mzd-guest-layers.toml");
    fs::write(
        &layer_manifest,
        format!(
            "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\nbinary = \"{rel_bin}\"\n\n[runtime]\nprotocol_version = 1\n\n[[layers]]\nid = \"cprxd\"\n\n[[layers]]\nid = \"opt-layer\"\noptional = true\n"
        ),
    )
    .unwrap();
    let unpinned_lock = dir.join("unpinned.lock");
    fs::write(
        &unpinned_lock,
        "schema = 1\nkit_version = \"0.4.0\"\nprofile = \"fastboot-emmc-boot1\"\nbase_bundle = \"mzd-kit-base-0.4.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n",
    )
    .unwrap();
    let out_missing_layer = Command::new(bin)
        .args([
            "package",
            layer_manifest.to_str().unwrap(),
            "--lock",
            unpinned_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_missing_layer.status.success());
    let stderr_ml = String::from_utf8_lossy(&out_missing_layer.stderr);
    assert!(
        stderr_ml.contains("MZD_CHECK_PKG_FAIL: required [[layers]] `cprxd`"),
        "got: {stderr_ml}"
    );
    assert!(
        stderr_ml.contains("--layer cprxd=<PATH>"),
        "got: {stderr_ml}"
    );
    assert!(
        !stderr_ml.contains("opt-layer"),
        "optional layer must not fail check: {stderr_ml}"
    );

    let pinned_lock = dir.join("pinned.lock");
    fs::write(
        &pinned_lock,
        "schema = 1\nkit_version = \"0.4.0\"\nprofile = \"fastboot-emmc-boot1\"\nbase_bundle = \"mzd-kit-base-0.4.0.tar.zst\"\nbase_sha256 = \"0000000000000000000000000000000000000000000000000000000000000000\"\n\n[[layers]]\nid = \"cprxd\"\nbundle = \"cprxd-0.4.0.tar.zst\"\nsha256 = \"1111111111111111111111111111111111111111111111111111111111111111\"\n",
    )
    .unwrap();
    let out_pinned = Command::new(bin)
        .args([
            "package",
            layer_manifest.to_str().unwrap(),
            "--lock",
            pinned_lock.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out_pinned.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_pinned.stderr)
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn cli_package_fails_closed_on_corrupt_sibling_lockfile() {
    use std::process::Command;

    let bin = env!("CARGO_BIN_EXE_mzd-check");
    let dir = temp_path("pkg-corrupt-lock");
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let bin_path = dir.join("amber-os");
    fs::write(&bin_path, clean_guest_elf()).unwrap();
    let manifest = dir.join("mzd-guest.toml");
    fs::write(
        &manifest,
        "[guest]\nid = \"amber-os\"\nname = \"Amber OS\"\nentrypoint = \"/usr/bin/amber-os\"\n\n[runtime]\nprotocol_version = 1\n",
    )
    .unwrap();
    fs::write(dir.join("mzd-kit.lock"), "not valid toml = [[[\n").unwrap();

    let out = Command::new(bin)
        .args(["package", manifest.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        !out.status.success(),
        "corrupt sibling lock must fail closed"
    );
    assert!(String::from_utf8_lossy(&out.stderr).contains("MZD_CHECK_PKG_FAIL:"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn elf_static_and_freestanding_slot_init_profiles_enforce_invariants() {
    let mut b = vec![0u8; 256];
    b[0..4].copy_from_slice(b"\x7fELF");
    b[4] = 1;
    b[5] = 1;
    b[6] = 1;
    b[16..18].copy_from_slice(&2u16.to_le_bytes()); // ET_EXEC
    b[18..20].copy_from_slice(&40u16.to_le_bytes()); // EM_ARM
    b[20..24].copy_from_slice(&1u32.to_le_bytes());
    b[28..32].copy_from_slice(&52u32.to_le_bytes()); // e_phoff
    b[36..40].copy_from_slice(&0x0500_0400u32.to_le_bytes());
    b[40..42].copy_from_slice(&52u16.to_le_bytes());
    b[42..44].copy_from_slice(&32u16.to_le_bytes());
    b[44..46].copy_from_slice(&2u16.to_le_bytes()); // 2 phdrs
    // phdr 0: PT_LOAD
    b[52..56].copy_from_slice(&1u32.to_le_bytes());
    // phdr 1: PT_GNU_STACK (0x6474e551), p_flags = PF_R | PF_W (6)
    b[84..88].copy_from_slice(&0x6474_e551u32.to_le_bytes());
    b[108..112].copy_from_slice(&6u32.to_le_bytes());

    let ok_musl = mzd_check::check_static_arm32_elf_bytes(&b, false, Some(1024));
    assert!(ok_musl.is_ok(), "violations: {:?}", ok_musl.violations);

    let ok_slot = mzd_check::check_static_arm32_elf_bytes(&b, true, Some(16_384));
    assert!(ok_slot.is_ok(), "violations: {:?}", ok_slot.violations);

    let too_big = mzd_check::check_static_arm32_elf_bytes(&b, true, Some(128));
    assert!(too_big.violations.iter().any(|v| v.contains("max-bytes")));

    // Executable PT_GNU_STACK must fail freestanding slot-init check
    b[108..112].copy_from_slice(&7u32.to_le_bytes()); // PF_R | PF_W | PF_X
    let exec_stack = mzd_check::check_static_arm32_elf_bytes(&b, true, Some(16_384));
    assert!(
        exec_stack
            .violations
            .iter()
            .any(|v| v.contains("PT_GNU_STACK"))
    );
}
