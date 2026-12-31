// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-etnaviv`: lean Bookworm ARMv7 Mesa 24.0.9 etnaviv + kmsro GLES2 builder.

use crate::bsp::cpio_pack::write_reproducible_newc_cpio;
use crate::bsp::{
    chown_from_env, copy_file_mode, elf_needed_libs, ensure_container_xtask, ensure_safe_out_dir,
    fetch_verified_tarball, has_sha1_gnu_build_id, host_uid_gid, nproc_str, run_status,
};
use clap::Args;
use mzd_pack::archive::compress_gzip_deterministic;
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use walkdir::WalkDir;

const MESA_VER: &str = "24.0.9";
const MESA_URL: &str = "https://archive.mesa3d.org/mesa-24.0.9.tar.xz";
const MESA_SHA256: &str = "51aa686ca4060e38711a9e8f60c8f1efaa516baf411946ed7f2c265cd582ca4c";

const ARMHF_CROSS_INI: &str = "\
[binaries]
c = 'arm-linux-gnueabihf-gcc'
cpp = 'arm-linux-gnueabihf-g++'
ar = 'arm-linux-gnueabihf-ar'
strip = 'arm-linux-gnueabihf-strip'
pkgconfig = '/usr/bin/pkg-config'
pkg-config = '/usr/bin/pkg-config'

[properties]
needs_exe_wrapper = true
pkg_config_libdir = '/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig'

[built-in options]
c_args = ['-mcpu=cortex-a9', '-mfpu=neon', '-mfloat-abi=hard', '-Os', '-ffunction-sections', '-fdata-sections', '-fmerge-all-constants']
cpp_args = ['-mcpu=cortex-a9', '-mfpu=neon', '-mfloat-abi=hard', '-Os', '-ffunction-sections', '-fdata-sections', '-fmerge-all-constants', '-fno-exceptions', '-fno-rtti']
c_link_args = ['-Wl,--gc-sections', '-Wl,--build-id=sha1']
cpp_link_args = ['-Wl,--gc-sections', '-Wl,--build-id=sha1']

[host_machine]
system = 'linux'
cpu_family = 'arm'
cpu = 'armv7l'
endian = 'little'
";

#[derive(Args)]
pub struct BuildEtnavivArgs {
    /// Output overlay directory (default: build/etnaviv-overlay-lean)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Optional output .cpio.gz path
    #[arg(long)]
    pub cpio: Option<PathBuf>,
    /// Docker builder image
    #[arg(long, default_value = "mzd-kernel-builder:release")]
    pub image: String,
    /// Optional Bookworm Rust builder image used to compile container xtask binary
    #[arg(long)]
    pub rust_image: Option<String>,
    /// Optional ninja job count
    #[arg(long)]
    pub jobs: Option<usize>,
    /// Execute directly inside the Linux kernel-builder container
    #[arg(long)]
    pub in_container: bool,
}

fn strip_armhf_elf(path: &Path) {
    let _ = Command::new("arm-linux-gnueabihf-strip")
        .args(["--strip-unneeded"])
        .arg(path)
        .status();
}

fn stage_etnaviv_libs(
    mesa_install: &Path,
    out_dir: &Path,
    cpio_out: Option<&Path>,
) -> Result<(), String> {
    if out_dir.is_dir() {
        for ent in fs::read_dir(out_dir).map_err(|e| format!("read_dir /out: {e}"))? {
            let ent = ent.map_err(|e| format!("read_dir ent: {e}"))?;
            let p = ent.path();
            if p.is_dir() {
                fs::remove_dir_all(&p).map_err(|e| format!("rm {}: {e}", p.display()))?;
            } else {
                fs::remove_file(&p).map_err(|e| format!("rm {}: {e}", p.display()))?;
            }
        }
    }
    let out_lib = out_dir.join("usr/lib/arm-linux-gnueabihf");
    let out_dri = out_lib.join("dri");
    let out_share = out_dir.join("usr/share/greenlight");
    fs::create_dir_all(&out_dri).map_err(|e| format!("mkdir dri: {e}"))?;
    fs::create_dir_all(&out_share).map_err(|e| format!("mkdir share: {e}"))?;

    for sys_so in ["libdrm.so.2", "libz.so.1"] {
        let found = ["/usr/lib/arm-linux-gnueabihf", "/lib/arm-linux-gnueabihf"]
            .iter()
            .map(|d| Path::new(d).join(sys_so))
            .find(|p| p.exists())
            .ok_or_else(|| format!("missing system armhf lib {sys_so}"))?;
        let dst = out_lib.join(sys_so);
        copy_file_mode(&found, &dst, 0o755)?;
        strip_armhf_elf(&dst);
    }

    let inst_lib = mesa_install.join("usr/lib/arm-linux-gnueabihf");
    for so in [
        "libgbm.so.1",
        "libEGL.so.1",
        "libGLESv2.so.2",
        "libglapi.so.0",
    ] {
        let dst = out_lib.join(so);
        copy_file_mode(&inst_lib.join(so), &dst, 0o755)?;
        strip_armhf_elf(&dst);
    }

    let dri_dst = out_dri.join("etnaviv_dri.so");
    copy_file_mode(&inst_lib.join("dri/etnaviv_dri.so"), &dri_dst, 0o755)?;
    strip_armhf_elf(&dri_dst);
    let imx_dri = out_dri.join("imx-drm_dri.so");
    let _ = fs::remove_file(&imx_dri);
    fs::hard_link(&dri_dst, &imx_dri).map_err(|e| format!("hard_link imx-drm_dri.so: {e}"))?;

    let profile = format!(
        "profile=bookworm\nmesa_ver={MESA_VER}\nlayout=dri-megadriver\nopengl=false\nxmlconfig=disabled\nshader_cache=enabled\n"
    );
    fs::write(out_share.join("mesa-profile.txt"), profile)
        .map_err(|e| format!("write mesa-profile.txt: {e}"))?;

    if let Some(cpio_path) = cpio_out {
        let cpio = write_reproducible_newc_cpio(out_dir, &[])?;
        let gz =
            compress_gzip_deterministic(&cpio).map_err(|e| format!("gzip etnaviv cpio: {e}"))?;
        fs::write(cpio_path, gz).map_err(|e| format!("write {}: {e}", cpio_path.display()))?;
        chown_from_env(&[out_dir, cpio_path]);
    } else {
        chown_from_env(&[out_dir]);
    }
    Ok(())
}

fn run_mesa_meson_and_ninja(mesa_src: &Path, jobs: &str) -> Result<(), String> {
    let opt_file = if mesa_src.join("meson.options").is_file() {
        mesa_src.join("meson.options")
    } else {
        mesa_src.join("meson_options.txt")
    };
    let opt_text = fs::read_to_string(&opt_file).unwrap_or_default();
    let mut meson = Command::new("meson");
    meson
        .args([
            "setup",
            "/tmp/mesa-build",
            "/tmp/mesa-src",
            "--cross-file",
            "/tmp/armhf-cross.ini",
            "--prefix=/usr",
            "--libdir=lib/arm-linux-gnueabihf",
            "--buildtype=minsize",
            "-Dstrip=true",
            "-Dplatforms=",
            "-Degl-native-platform=drm",
            "-Dgallium-drivers=etnaviv,kmsro",
            "-Dvulkan-drivers=",
            "-Dglx=disabled",
            "-Dopengl=false",
            "-Dgles1=disabled",
            "-Dgles2=enabled",
            "-Degl=enabled",
            "-Dgbm=enabled",
            "-Dglvnd=false",
            "-Dshared-glapi=enabled",
            "-Dllvm=disabled",
            "-Dshared-llvm=disabled",
            "-Ddraw-use-llvm=false",
            "-Dlibunwind=disabled",
            "-Dlmsensors=disabled",
            "-Dzstd=disabled",
            "-Dshader-cache=enabled",
            "-Dgallium-vdpau=disabled",
            "-Dgallium-va=disabled",
            "-Dgallium-omx=disabled",
            "-Dgallium-xa=disabled",
            "-Dgallium-nine=false",
            "-Dgallium-opencl=disabled",
            "-Dosmesa=false",
            "-Dperfetto=false",
            "-Dvalgrind=disabled",
            "-Dbuild-tests=false",
        ])
        .env(
            "PKG_CONFIG_LIBDIR",
            "/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig",
        )
        .env("PKG_CONFIG_PATH", "")
        .env("LC_ALL", "C")
        .env("TZ", "UTC")
        .env("SOURCE_DATE_EPOCH", "0");
    for (needle, flag) in [
        ("'xmlconfig'", "-Dxmlconfig=disabled"),
        ("'expat'", "-Dexpat=disabled"),
        ("'gallium-rusticl'", "-Dgallium-rusticl=false"),
        ("'video-codecs'", "-Dvideo-codecs="),
    ] {
        if opt_text.contains(needle) {
            meson.arg(flag);
        }
    }
    run_status(&mut meson, "meson setup mesa")?;
    run_status(
        Command::new("ninja")
            .args(["-C", "/tmp/mesa-build", &format!("-j{jobs}")])
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("SOURCE_DATE_EPOCH", "0"),
        "ninja build mesa",
    )?;
    run_status(
        Command::new("ninja")
            .args(["-C", "/tmp/mesa-build", "install"])
            .env("DESTDIR", "/tmp/mesa-install")
            .env("LC_ALL", "C")
            .env("TZ", "UTC")
            .env("SOURCE_DATE_EPOCH", "0"),
        "ninja install mesa",
    )
}

fn build_etnaviv_inner(
    out_dir: &Path,
    cpio_out: Option<&Path>,
    jobs_opt: Option<usize>,
) -> Result<(), String> {
    let jobs = nproc_str(jobs_opt);
    run_status(
        Command::new("apt-get")
            .args(["update", "-qq"])
            .env("DEBIAN_FRONTEND", "noninteractive"),
        "apt-get update",
    )?;
    run_status(
        Command::new("apt-get")
            .args([
                "install",
                "-y",
                "-qq",
                "--no-install-recommends",
                "ca-certificates",
                "curl",
                "xz-utils",
                "meson",
                "ninja-build",
                "python3-mako",
                "python3-yaml",
                "pkg-config",
                "gcc-arm-linux-gnueabihf",
                "g++-arm-linux-gnueabihf",
                "libdrm-dev:armhf",
                "libdrm2:armhf",
                "zlib1g-dev:armhf",
            ])
            .env("DEBIAN_FRONTEND", "noninteractive"),
        "apt-get install mesa deps",
    )?;

    let mesa_src = Path::new("/tmp/mesa-src");
    let mesa_build = Path::new("/tmp/mesa-build");
    let mesa_install = Path::new("/tmp/mesa-install");
    for d in [mesa_src, mesa_build, mesa_install] {
        let _ = fs::remove_dir_all(d);
        fs::create_dir_all(d).map_err(|e| format!("mkdir {}: {e}", d.display()))?;
    }
    let tarball = Path::new("/tmp/mesa.tar.xz");
    fetch_verified_tarball(tarball, MESA_SHA256, &[MESA_URL])?;
    run_status(
        Command::new("tar")
            .args(["-xf"])
            .arg(tarball)
            .arg("-C")
            .arg(mesa_src)
            .arg("--strip-components=1"),
        "extract mesa tarball",
    )?;
    let cross_ini = Path::new("/tmp/armhf-cross.ini");
    fs::write(cross_ini, ARMHF_CROSS_INI).map_err(|e| format!("write cross.ini: {e}"))?;

    run_mesa_meson_and_ninja(mesa_src, &jobs)?;
    stage_etnaviv_libs(mesa_install, out_dir, cpio_out)
}

fn verify_etnaviv_outputs(out_canon: &Path) -> Result<usize, String> {
    let dri_path = out_canon.join("usr/lib/arm-linux-gnueabihf/dri/etnaviv_dri.so");
    if !has_sha1_gnu_build_id(&dri_path)? {
        return Err("etnaviv_dri.so missing 20-byte SHA-1 NT_GNU_BUILD_ID".to_string());
    }
    let profile_path = out_canon.join("usr/share/greenlight/mesa-profile.txt");
    let profile_txt =
        fs::read_to_string(&profile_path).map_err(|e| format!("read mesa-profile.txt: {e}"))?;
    if !profile_txt
        .lines()
        .any(|l| l.trim() == "shader_cache=enabled")
    {
        return Err("mesa-profile.txt missing shader_cache=enabled".to_string());
    }

    let lib_root = out_canon.join("usr/lib/arm-linux-gnueabihf");
    let mut staged_sonames = BTreeSet::new();
    let mut elfs = Vec::new();
    for ent in WalkDir::new(&lib_root).into_iter().filter_map(Result::ok) {
        if ent.file_type().is_file() {
            if let Some(name) = ent.file_name().to_str() {
                staged_sonames.insert(name.to_string());
            }
            elfs.push(ent.into_path());
        }
    }
    const BASE_OK: &[&str] = &[
        "libc.so.6",
        "libm.so.6",
        "libdl.so.2",
        "libpthread.so.0",
        "librt.so.1",
        "libgcc_s.so.1",
        "libstdc++.so.6",
        "ld-linux-armhf.so.3",
    ];
    const FORBIDDEN: &[&str] = &[
        "libLLVM",
        "libz3",
        "libicu",
        "libxml2",
        "libexpat",
        "libxcb",
        "libX11",
        "libwayland",
        "libsensors",
    ];
    for p in &elfs {
        for dep in elf_needed_libs(p)? {
            if FORBIDDEN.iter().any(|b| dep.starts_with(b)) {
                return Err(format!("forbidden dependency `{dep}` in {}", p.display()));
            }
            if !staged_sonames.contains(&dep) && !BASE_OK.contains(&dep.as_str()) {
                return Err(format!(
                    "unresolved non-base DT_NEEDED `{dep}` in {}",
                    p.display()
                ));
            }
        }
    }
    Ok(elfs.len())
}

pub fn run(repo: &Path, args: &BuildEtnavivArgs) -> Result<(), String> {
    if args.in_container {
        let out_dir = args.out.clone().unwrap_or_else(|| PathBuf::from("/out"));
        return build_etnaviv_inner(&out_dir, args.cpio.as_deref(), args.jobs);
    }

    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("build/etnaviv-overlay-lean"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", true)?;
    let (uid, gid) = host_uid_gid();
    let xtask_bin = ensure_container_xtask(repo, args.rust_image.as_deref(), false)?;

    let mut cmd = Command::new("docker");
    cmd.args(["run", "--rm"])
        .args(["-v", &format!("{}:/out", out_canon.display())])
        .args([
            "-v",
            &format!("{}:/usr/local/bin/xtask:ro", xtask_bin.display()),
        ])
        .args(["-e", &format!("HOST_UID={uid}")])
        .args(["-e", &format!("HOST_GID={gid}")]);
    let mut inner: Vec<String> = vec![
        "/usr/local/bin/xtask".into(),
        "build-etnaviv".into(),
        "--in-container".into(),
        "--out".into(),
        "/out".into(),
    ];
    if let Some(j) = args.jobs {
        inner.push("--jobs".into());
        inner.push(j.to_string());
    }
    if let Some(ref cpio_path) = args.cpio {
        let parent = cpio_path.parent().unwrap_or_else(|| Path::new("."));
        let parent_canon = ensure_safe_out_dir(parent, "--cpio parent", true)?;
        let fname = cpio_path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| format!("invalid --cpio path: {}", cpio_path.display()))?;
        cmd.args(["-v", &format!("{}:/cpio_out", parent_canon.display())]);
        inner.push("--cpio".into());
        inner.push(format!("/cpio_out/{fname}"));
    }
    cmd.arg(&args.image).args(&inner);
    run_status(&mut cmd, "build-etnaviv docker")?;

    let count = verify_etnaviv_outputs(&out_canon)?;
    println!(
        "ETNAVIV_OVERLAY_OK: {} (Mesa {MESA_VER}, {count} libs verified, SHA-1 build-id OK)",
        out_canon.display()
    );
    Ok(())
}
