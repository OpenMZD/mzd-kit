// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-slim-radio`: lean ARMv7 dbus, bluez, hostapd, static-OpenSSL
//! wpa_supplicant, and static-OpenSSL OpenSSH cross-builder & pure-Rust ELF verifier.

use crate::bsp::{
    chown_from_env, copy_file_mode, elf_imports_dynsym, ensure_container_xtask,
    ensure_kernel_builder_image, ensure_safe_out_dir, fetch_verified_tarball, host_uid_gid,
    nproc_str, run_capture, run_status,
};
use clap::Args;
use mzd_check::{check_elf_file_abi_only, GlibcVersion};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

const DBUS_VER: &str = "1.14.10";
const BLUEZ_VER: &str = "5.66";
const OPENSSL_VER: &str = "3.5.10";
const WPA_VER: &str = "2.11";
const OPENSSH_VER: &str = "10.7p2";

const COMMON_CFLAGS: &str =
    "-Os -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard -ffunction-sections -fdata-sections";
const COMMON_LDFLAGS: &str = "-Wl,--gc-sections -Wl,--build-id=none";
const PKG_LIBDIR: &str =
    "/tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig";

#[derive(Args)]
pub struct BuildSlimRadioArgs {
    /// Output overlay directory (default: build/slim-radio-overlay)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Docker builder image (default: content-hashed mzd-kernel-builder:<sha12>)
    #[arg(long)]
    pub image: Option<String>,
    /// Optional Bookworm Rust builder image used to compile container xtask binary
    #[arg(long)]
    pub rust_image: Option<String>,
    /// Optional make job count
    #[arg(long)]
    pub jobs: Option<usize>,
    /// Execute directly inside the Linux kernel-builder container
    #[arg(long)]
    pub in_container: bool,
}

fn armhf_cmd(program: &str, cwd: &Path) -> Command {
    let mut cmd = Command::new(program);
    cmd.current_dir(cwd)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("SOURCE_DATE_EPOCH", "0")
        .env("CC", "arm-linux-gnueabihf-gcc")
        .env("AR", "arm-linux-gnueabihf-ar")
        .env("RANLIB", "arm-linux-gnueabihf-ranlib")
        .env("STRIP", "arm-linux-gnueabihf-strip")
        .env("PKG_CONFIG", "/usr/bin/pkg-config")
        .env("PKG_CONFIG_LIBDIR", PKG_LIBDIR)
        .env("PKG_CONFIG_PATH", "");
    cmd
}

fn pkg_config_query(flag: &str) -> Result<String, String> {
    run_capture(
        Command::new("/usr/bin/pkg-config")
            .args([flag, "libnl-3.0", "libnl-genl-3.0"])
            .env("PKG_CONFIG_LIBDIR", PKG_LIBDIR)
            .env("PKG_CONFIG_PATH", ""),
        &format!("pkg-config {flag}"),
    )
}

fn fetch_and_unpack(
    name: &str,
    tar_path: &Path,
    sha: &str,
    urls: &[&str],
    dst: &Path,
) -> Result<(), String> {
    fetch_verified_tarball(tar_path, sha, urls)?;
    let _ = fs::remove_dir_all(dst);
    fs::create_dir_all(dst).map_err(|e| format!("mkdir {}: {e}", dst.display()))?;
    run_status(
        Command::new("tar")
            .arg("-xf")
            .arg(tar_path)
            .arg("-C")
            .arg(dst)
            .arg("--strip-components=1"),
        &format!("extract {name}"),
    )
}

fn build_dbus(jobs: &str) -> Result<(), String> {
    let dbus_dir = Path::new("/tmp/src/dbus");
    fetch_and_unpack(
        "dbus",
        Path::new("/tmp/src/dbus.tar.xz"),
        "ba1f21d2bd9d339da2d4aa8780c09df32fea87998b73da24f49ab9df1e36a50f",
        &[&format!(
            "https://deb.debian.org/debian/pool/main/d/dbus/dbus_{DBUS_VER}.orig.tar.xz"
        )],
        dbus_dir,
    )?;
    run_status(
        armhf_cmd("./configure", dbus_dir)
            .env("CFLAGS", COMMON_CFLAGS)
            .env("LDFLAGS", COMMON_LDFLAGS)
            .args([
                "--host=arm-linux-gnueabihf",
                "--prefix=/usr",
                "--sysconfdir=/etc",
                "--localstatedir=/var",
                "--runstatedir=/run",
                "--libdir=/usr/lib/arm-linux-gnueabihf",
                "--with-system-socket=/run/dbus/system_bus_socket",
                "--with-system-pid-file=/run/dbus/pid",
                "--with-dbus-user=messagebus",
                "--disable-systemd",
                "--disable-selinux",
                "--disable-apparmor",
                "--disable-libaudit",
                "--disable-x11-autolaunch",
                "--disable-xml-docs",
                "--disable-doxygen-docs",
                "--disable-ducktype-docs",
                "--disable-tests",
                "--disable-modular-tests",
                "--disable-installed-tests",
                "--disable-verbose-mode",
                "--disable-asserts",
                "--disable-static",
                "--enable-shared",
                "--without-x",
            ]),
        "dbus configure",
    )?;
    run_status(
        armhf_cmd("make", dbus_dir).arg(format!("-j{jobs}")),
        "dbus make",
    )?;
    run_status(
        armhf_cmd("make", dbus_dir).args(["DESTDIR=/tmp/prefix", "install"]),
        "dbus install",
    )?;

    let pc_path = Path::new("/tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig/dbus-1.pc");
    let pc = fs::read_to_string(pc_path).map_err(|e| format!("read dbus-1.pc: {e}"))?;
    let rewritten: String = pc
        .lines()
        .map(|l| {
            if let Some(rest) = l.strip_prefix("prefix=/usr") {
                format!("prefix=/tmp/prefix/usr{rest}")
            } else if let Some(rest) = l.strip_prefix("exec_prefix=/usr") {
                format!("exec_prefix=/tmp/prefix/usr{rest}")
            } else if let Some(rest) = l.strip_prefix("libdir=/usr/") {
                format!("libdir=/tmp/prefix/usr/{rest}")
            } else if let Some(rest) = l.strip_prefix("includedir=/usr/") {
                format!("includedir=/tmp/prefix/usr/{rest}")
            } else {
                l.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n")
        + "\n";
    fs::write(pc_path, rewritten).map_err(|e| format!("write dbus-1.pc: {e}"))
}

fn build_bluez(jobs: &str) -> Result<(), String> {
    let bluez_dir = Path::new("/tmp/src/bluez");
    fetch_and_unpack(
        "bluez",
        Path::new("/tmp/src/bluez.tar.xz"),
        "39fea64b590c9492984a0c27a89fc203e1cdc74866086efb8f4698677ab2b574",
        &[&format!(
            "https://www.kernel.org/pub/linux/bluetooth/bluez-{BLUEZ_VER}.tar.xz"
        )],
        bluez_dir,
    )?;
    if !bluez_dir.join("configure").is_file() {
        run_status(
            armhf_cmd("autoreconf", bluez_dir).arg("-fi"),
            "bluez autoreconf",
        )?;
    }
    let dbus_inc =
        "-I/tmp/prefix/usr/include/dbus-1.0 -I/tmp/prefix/usr/lib/arm-linux-gnueabihf/dbus-1.0/include";
    run_status(
        armhf_cmd("./configure", bluez_dir)
            .env("DBUS_CFLAGS", dbus_inc)
            .env(
                "DBUS_LIBS",
                "-L/tmp/prefix/usr/lib/arm-linux-gnueabihf -ldbus-1",
            )
            .env("CFLAGS", format!("{COMMON_CFLAGS} {dbus_inc}"))
            .env(
                "LDFLAGS",
                format!("{COMMON_LDFLAGS} -L/tmp/prefix/usr/lib/arm-linux-gnueabihf"),
            )
            .args([
                "--host=arm-linux-gnueabihf",
                "--prefix=/usr",
                "--sysconfdir=/etc",
                "--localstatedir=/var",
                "--libexecdir=/usr/libexec",
                "--disable-systemd",
                "--disable-udev",
                "--disable-client",
                "--disable-monitor",
                "--disable-tools",
                "--disable-cups",
                "--disable-obex",
                "--disable-a2dp",
                "--disable-avrcp",
                "--disable-hid",
                "--disable-hog",
                "--disable-health",
                "--disable-network",
                "--disable-mesh",
                "--disable-midi",
                "--disable-sap",
                "--disable-sixaxis",
                "--disable-bap",
                "--disable-mcp",
                "--disable-vcp",
                "--disable-testing",
                "--disable-manpages",
                "--disable-datafiles",
                "--disable-experimental",
                "--disable-deprecated",
                "--disable-nfc",
                "--disable-backtrace",
            ]),
        "bluez configure",
    )?;
    run_status(
        armhf_cmd("make", bluez_dir).arg(format!("-j{jobs}")),
        "bluez make",
    )
}

fn build_openssl_static(jobs: &str) -> Result<(), String> {
    let ossl_dir = Path::new("/tmp/src/openssl");
    fetch_and_unpack(
        "openssl",
        Path::new("/tmp/src/openssl.tar.gz"),
        "809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03",
        &[&format!(
            "https://github.com/openssl/openssl/releases/download/openssl-{OPENSSL_VER}/openssl-{OPENSSL_VER}.tar.gz"
        )],
        ossl_dir,
    )?;
    let mut cfg = Command::new("./Configure");
    cfg.current_dir(ossl_dir)
        .env("TZ", "UTC")
        .env("LC_ALL", "C")
        .env("SOURCE_DATE_EPOCH", "0")
        .env_remove("CC")
        .env_remove("AR")
        .env_remove("RANLIB")
        .env_remove("STRIP")
        .args([
            "linux-armv4",
            "--cross-compile-prefix=arm-linux-gnueabihf-",
            "--prefix=/tmp/ossl-static",
            "--openssldir=/etc/ssl",
            "no-shared",
            "no-module",
            "no-dso",
            "no-engine",
            "no-dynamic-engine",
            "no-apps",
            "no-docs",
            "no-tests",
            "no-ssl3",
            "no-ssl3-method",
            "no-tls1",
            "no-tls1-method",
            "no-tls1_1",
            "no-tls1_1-method",
            "no-dtls",
            "no-dtls1",
            "no-dtls1-method",
            "no-dtls1_2",
            "no-dtls1_2-method",
            "no-quic",
            "no-aria",
            "no-bf",
            "no-blake2",
            "no-camellia",
            "no-cast",
            "no-dsa",
            "no-ec2m",
            "no-idea",
            "no-mdc2",
            "no-ocb",
            "no-rc4",
            "no-rc5",
            "no-rmd160",
            "no-scrypt",
            "no-seed",
            "no-siphash",
            "no-siv",
            "no-sm2",
            "no-sm3",
            "no-sm4",
            "no-whirlpool",
            "no-gost",
            "no-cms",
            "no-ts",
            "no-ct",
            "no-srp",
            "no-psk",
            "no-nextprotoneg",
            "no-srtp",
            "no-comp",
            "no-zlib",
            "no-async",
            "no-ui-console",
            "no-cmp",
            "no-multiblock",
            "no-ssl-trace",
            "no-filenames",
            "no-ml-dsa",
            "no-ml-kem",
            "no-slh-dsa",
            "no-argon2",
            "enable-legacy",
        ])
        .args(COMMON_CFLAGS.split_whitespace());
    run_status(&mut cfg, "openssl Configure")?;
    run_status(
        Command::new("make")
            .current_dir(ossl_dir)
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("SOURCE_DATE_EPOCH", "0")
            .args([&format!("-j{jobs}"), "build_libs"]),
        "openssl build_libs",
    )?;
    run_status(
        Command::new("make")
            .current_dir(ossl_dir)
            .env("TZ", "UTC")
            .env("LC_ALL", "C")
            .env("SOURCE_DATE_EPOCH", "0")
            .arg("install_dev"),
        "openssl install_dev",
    )
}

fn build_wpa_and_openssh(repo: &Path, jobs: &str) -> Result<(), String> {
    let wpa_dir = Path::new("/tmp/src/wpa");
    fetch_and_unpack(
        "wpa",
        Path::new("/tmp/src/wpa.tar.xz"),
        "4bc22d37533b53f0e9dfc4788cd7798457908dfb57e08ab5894a721061e66247",
        &[&format!(
            "https://deb.debian.org/debian/pool/main/w/wpa/wpa_{WPA_VER}.orig.tar.xz"
        )],
        wpa_dir,
    )?;
    let libnl_cflags = pkg_config_query("--cflags")?;
    let libnl_libs = pkg_config_query("--libs")?;

    let configs_dir = repo.join("bsp/mazda-gen1/configs");
    let hostapd_dir = wpa_dir.join("hostapd");
    copy_file_mode(
        &configs_dir.join("hostapd.config"),
        &hostapd_dir.join(".config"),
        0o644,
    )?;
    run_status(
        armhf_cmd("make", &hostapd_dir)
            .env("CFLAGS", format!("{COMMON_CFLAGS} {libnl_cflags}"))
            .env("LDFLAGS", COMMON_LDFLAGS)
            .env("LIBS", format!("{libnl_libs} -lm -lpthread"))
            .args([
                &format!("-j{jobs}"),
                "CC=arm-linux-gnueabihf-gcc",
                "PKG_CONFIG=/usr/bin/pkg-config",
                "hostapd",
            ]),
        "hostapd make",
    )?;

    let sup_dir = wpa_dir.join("wpa_supplicant");
    copy_file_mode(
        &configs_dir.join("wpa_supplicant.config"),
        &sup_dir.join(".config"),
        0o644,
    )?;
    run_status(
        armhf_cmd("make", &sup_dir)
            .env(
                "CFLAGS",
                format!("{COMMON_CFLAGS} -I/tmp/ossl-static/include {libnl_cflags}"),
            )
            .env("LDFLAGS", format!("{COMMON_LDFLAGS} -L/tmp/ossl-static/lib"))
            .env(
                "LIBS",
                format!(
                    "/tmp/ossl-static/lib/libssl.a /tmp/ossl-static/lib/libcrypto.a {libnl_libs} -lpthread -ldl"
                ),
            )
            .args([
                &format!("-j{jobs}"),
                "CC=arm-linux-gnueabihf-gcc",
                "PKG_CONFIG=/usr/bin/pkg-config",
                "wpa_supplicant",
            ]),
        "wpa_supplicant make",
    )?;

    let ssh_dir = Path::new("/tmp/src/openssh");
    fetch_and_unpack(
        "openssh",
        Path::new("/tmp/src/openssh.tar.gz"),
        "16f91007ae0b9730bafaa2d5f2ecf085e03e815d2c4283c325b4bfbb20d12460",
        &[
            &format!(
                "https://cdn.openbsd.org/pub/OpenBSD/OpenSSH/portable/openssh-{OPENSSH_VER}.tar.gz"
            ),
            &format!(
                "https://ftp.openbsd.org/pub/OpenBSD/OpenSSH/portable/openssh-{OPENSSH_VER}.tar.gz"
            ),
        ],
        ssh_dir,
    )?;
    run_status(
        armhf_cmd("./configure", ssh_dir)
            .env("CFLAGS", COMMON_CFLAGS)
            .env("LDFLAGS", COMMON_LDFLAGS)
            .env("LIBS", "-lpthread -ldl")
            .env("ac_cv_have_decl_O_NONBLOCK", "yes")
            .args([
                "--host=arm-linux-gnueabihf",
                "--prefix=/usr",
                "--sysconfdir=/etc/ssh",
                "--libexecdir=/usr/libexec/openssh",
                "--with-ssl-dir=/tmp/ossl-static",
                "--without-ssl-engine",
                "--without-zlib",
                "--without-pam",
                "--without-selinux",
                "--without-kerberos5",
                "--without-audit",
                "--with-sandbox=no",
                "--disable-utmp",
                "--disable-utmpx",
                "--disable-wtmp",
                "--disable-wtmpx",
                "--disable-lastlog",
                "--disable-strip",
                "--with-default-path=/usr/sbin:/usr/bin:/sbin:/bin",
                "--with-superuser-path=/usr/sbin:/usr/bin:/sbin:/bin",
                "--with-pid-dir=/run",
                "--with-privsep-path=/run/sshd",
                "--with-privsep-user=sshd",
            ]),
        "openssh configure",
    )?;
    run_status(
        armhf_cmd("make", ssh_dir).args([
            &format!("-j{jobs}"),
            "sshd",
            "sshd-session",
            "sshd-auth",
            "ssh-keygen",
            "sftp-server",
            "scp",
        ]),
        "openssh make",
    )
}

fn build_slim_radio_inner(
    repo: &Path,
    out_dir: &Path,
    jobs_opt: Option<usize>,
) -> Result<(), String> {
    let jobs = nproc_str(jobs_opt);
    run_status(
        Command::new("dpkg").args(["--add-architecture", "armhf"]),
        "dpkg --add-architecture armhf",
    )?;
    run_status(
        Command::new("apt-get")
            .args(["-o", "Acquire::ForceIPv4=true", "update", "-qq"])
            .env("DEBIAN_FRONTEND", "noninteractive"),
        "apt-get update",
    )?;
    run_status(
        Command::new("apt-get")
            .args([
                "-o",
                "Acquire::ForceIPv4=true",
                "install",
                "-y",
                "-qq",
                "--no-install-recommends",
                "ca-certificates",
                "curl",
                "perl",
                "xz-utils",
                "pkg-config",
                "autoconf",
                "automake",
                "libtool",
                "libexpat1-dev:armhf",
                "libglib2.0-dev:armhf",
                "libnl-3-dev:armhf",
                "libnl-genl-3-dev:armhf",
            ])
            .env("DEBIAN_FRONTEND", "noninteractive"),
        "apt-get install slim-radio deps",
    )?;

    fs::create_dir_all("/tmp/src").map_err(|e| format!("mkdir /tmp/src: {e}"))?;
    fs::create_dir_all("/tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig")
        .map_err(|e| format!("mkdir /tmp/prefix: {e}"))?;

    build_dbus(&jobs)?;
    build_bluez(&jobs)?;
    build_openssl_static(&jobs)?;
    build_wpa_and_openssh(repo, &jobs)?;

    for sub in [
        "usr/bin",
        "usr/sbin",
        "usr/libexec",
        "lib/arm-linux-gnueabihf",
        "usr/share/greenlight",
    ] {
        let _ = fs::remove_dir_all(out_dir.join(sub));
    }
    let stage_pairs: &[(&str, &str)] = &[
        ("/tmp/prefix/usr/bin/dbus-daemon", "usr/bin/dbus-daemon"),
        (
            "/tmp/prefix/usr/lib/arm-linux-gnueabihf/libdbus-1.so.3",
            "lib/arm-linux-gnueabihf/libdbus-1.so.3",
        ),
        (
            "/tmp/src/bluez/src/bluetoothd",
            "usr/libexec/bluetooth/bluetoothd",
        ),
        ("/tmp/src/wpa/hostapd/hostapd", "usr/sbin/hostapd"),
        (
            "/tmp/src/wpa/wpa_supplicant/wpa_supplicant",
            "usr/sbin/wpa_supplicant",
        ),
        ("/tmp/src/openssh/sshd", "usr/sbin/sshd"),
        (
            "/tmp/src/openssh/sshd-session",
            "usr/libexec/openssh/sshd-session",
        ),
        (
            "/tmp/src/openssh/sshd-auth",
            "usr/libexec/openssh/sshd-auth",
        ),
        (
            "/tmp/src/openssh/sftp-server",
            "usr/libexec/openssh/sftp-server",
        ),
        ("/tmp/src/openssh/ssh-keygen", "usr/bin/ssh-keygen"),
        ("/tmp/src/openssh/scp", "usr/bin/scp"),
    ];
    for &(src, dst_rel) in stage_pairs {
        let dst = out_dir.join(dst_rel);
        copy_file_mode(Path::new(src), &dst, 0o755)?;
        run_status(
            Command::new("arm-linux-gnueabihf-strip")
                .arg("--strip-unneeded")
                .arg(&dst),
            &format!("strip {dst_rel}"),
        )?;
    }

    let profile_path = out_dir.join(SLIM_RADIO_PROFILE_REL);
    fs::create_dir_all(profile_path.parent().unwrap())
        .map_err(|e| format!("mkdir greenlight: {e}"))?;
    let profile = format!(
        "schema=7\ndbus={DBUS_VER}\nbluez={BLUEZ_VER}\nhostapd={WPA_VER}\nhostapd_tls=internal\nhostapd_debug_file=yes\nwpa_supplicant={WPA_VER}\nwpa_supplicant_tls=openssl-{OPENSSL_VER}-static\nwpa_supplicant_features=wpa2-psk,wpa3-sae,ieee80211w,eap-tls,eap-tlsv1.3,pkcs12,eap-peap,eap-mschapv2,domain-suffix-match\nopenssh={OPENSSH_VER}\nopenssh_openssl={OPENSSL_VER}\nopenssh_zlib=no\nopenssh_sandbox=no\n"
    );
    fs::write(&profile_path, profile).map_err(|e| format!("write slim-radio-profile.txt: {e}"))?;
    chown_from_env(&[&out_dir.join("usr"), &out_dir.join("lib")]);
    Ok(())
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

fn require_tokens(
    path: &Path,
    label: &str,
    required: &[&[u8]],
    forbidden: &[&[u8]],
) -> Result<(), String> {
    let data = fs::read(path).map_err(|e| format!("read {label}: {e}"))?;
    for tok in required {
        if !contains_bytes(&data, tok) {
            return Err(format!(
                "{label} missing token {:?}",
                String::from_utf8_lossy(tok)
            ));
        }
    }
    for bad in forbidden {
        if contains_bytes(&data, bad) {
            return Err(format!(
                "{label} contains forbidden token {:?}",
                String::from_utf8_lossy(bad)
            ));
        }
    }
    Ok(())
}

pub const SLIM_RADIO_PROFILE_REL: &str = "usr/share/greenlight/slim-radio-profile.txt";
const REQUIRED_SLIM_RADIO_SCHEMA: &str = "schema=7";
const REQUIRED_HOSTAPD_DEBUG_FILE: &str = "hostapd_debug_file=yes";

/// Verify that a staged `slim-radio` overlay carries the current schema (`schema=7`) with
/// `hostapd` debug-file logging (`CONFIG_DEBUG_FILE=y`) enabled.
pub fn verify_slim_radio_profile(slim_radio_dir: &Path) -> Result<(), String> {
    let profile_path = slim_radio_dir.join(SLIM_RADIO_PROFILE_REL);
    let meta = fs::symlink_metadata(&profile_path)
        .map_err(|_| format!("missing required {}", profile_path.display()))?;
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "{} must be a regular non-symlink file",
            profile_path.display()
        ));
    }
    let prof = fs::read_to_string(&profile_path)
        .map_err(|e| format!("read {}: {e}", profile_path.display()))?;
    if !prof.lines().any(|l| l.trim() == REQUIRED_SLIM_RADIO_SCHEMA) {
        return Err(format!(
            "slim-radio-profile.txt missing `{REQUIRED_SLIM_RADIO_SCHEMA}` (stale slim-radio overlay; rebuild via `cargo xtask build-slim-radio`)"
        ));
    }
    if !prof
        .lines()
        .any(|l| l.trim() == REQUIRED_HOSTAPD_DEBUG_FILE)
    {
        return Err(format!(
            "slim-radio-profile.txt missing `{REQUIRED_HOSTAPD_DEBUG_FILE}` (hostapd lacks CONFIG_DEBUG_FILE=y)"
        ));
    }
    Ok(())
}

fn verify_slim_radio_outputs(out: &Path) -> Result<(), String> {
    verify_slim_radio_profile(out)?;
    const NON_OPENSSH_BINS: &[&str] = &[
        "usr/bin/dbus-daemon",
        "lib/arm-linux-gnueabihf/libdbus-1.so.3",
        "usr/libexec/bluetooth/bluetoothd",
        "usr/sbin/hostapd",
        "usr/sbin/wpa_supplicant",
    ];
    const OPENSSH_BINS: &[&str] = &[
        "usr/sbin/sshd",
        "usr/libexec/openssh/sshd-session",
        "usr/libexec/openssh/sshd-auth",
        "usr/libexec/openssh/sftp-server",
        "usr/bin/ssh-keygen",
        "usr/bin/scp",
    ];
    const FORBIDDEN_NEEDED: &[&str] = &[
        "libsystemd",
        "libgcrypt",
        "libgpg-error",
        "libzstd",
        "liblz4",
        "libdw",
        "libelf",
        "libcrypto",
        "libssl",
        "libpam",
        "libz.so",
        "libatomic",
        "libnl-route",
    ];
    for (bins, cap) in [
        (NON_OPENSSH_BINS, GlibcVersion(2, 34, 0)),
        (OPENSSH_BINS, GlibcVersion(2, 36, 0)),
    ] {
        for &rel in bins {
            let p = out.join(rel);
            let rep = check_elf_file_abi_only(&p, cap)?;
            if !rep.is_ok() {
                return Err(format!(
                    "{rel} ELF ABI check failed (cap {cap:?}): {:?}",
                    rep.violations
                ));
            }
            for dep in &rep.needed_libs {
                if FORBIDDEN_NEEDED.iter().any(|bad| dep.starts_with(bad)) {
                    return Err(format!("{rel} has forbidden DT_NEEDED `{dep}`"));
                }
            }
        }
    }

    require_tokens(
        &out.join("lib/arm-linux-gnueabihf/libdbus-1.so.3"),
        "libdbus-1.so.3",
        &[b"LIBDBUS_1_3"],
        &[],
    )?;
    require_tokens(
        &out.join("usr/sbin/hostapd"),
        "slim hostapd",
        &[
            b"interworking",
            b"ieee80211n",
            b"vendor_elements",
            b"wpa_passphrase",
            b"beacon_int",
            b"wpa_debug_open_file",
        ],
        &[b"OpenSSL "],
    )?;
    require_tokens(
        &out.join("usr/sbin/wpa_supplicant"),
        "slim wpa_supplicant",
        &[
            b"SAE",
            b"ieee80211w",
            b"EAP-TLS",
            b"PEAP",
            b"MSCHAPV2",
            b"domain_suffix_match",
            b"TLSv1.3",
        ],
        &[],
    )?;
    let auth_path = out.join("usr/libexec/openssh/sshd-auth");
    require_tokens(
        &auth_path,
        "sshd-auth",
        &[
            b"ssh-ed25519-cert-v01@openssh.com",
            b"ecdsa-sha2-nistp256-cert-v01@openssh.com",
            b"rsa-sha2-256-cert-v01@openssh.com",
            b"mlkem768x25519-sha256",
        ],
        &[
            b"PR_SET_SECCOMP",
            b"SECCOMP_MODE_FILTER",
            b"sandbox-seccomp-filter",
        ],
    )?;
    if elf_imports_dynsym(&auth_path, "prctl")? {
        return Err(
            "sshd-auth unexpectedly imports prctl() (--with-sandbox=no regression)".to_string(),
        );
    }
    require_tokens(
        &out.join("usr/libexec/bluetooth/bluetoothd"),
        "bluetoothd",
        &[
            b"org.bluez.Adapter1",
            b"org.bluez.ProfileManager1",
            b"org.bluez.AgentManager1",
        ],
        &[],
    )?;
    Ok(())
}

pub fn run(repo: &Path, args: &BuildSlimRadioArgs) -> Result<(), String> {
    if args.in_container {
        let out_dir = args.out.clone().unwrap_or_else(|| PathBuf::from("/out"));
        return build_slim_radio_inner(repo, &out_dir, args.jobs);
    }

    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("build/slim-radio-overlay"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", true)?;
    let (uid, gid) = host_uid_gid();
    let xtask_bin = ensure_container_xtask(repo, args.rust_image.as_deref(), false)?;
    let image = ensure_kernel_builder_image(repo, args.image.as_deref())?;

    let mut inner: Vec<String> = vec![
        "/usr/local/bin/xtask".into(),
        "build-slim-radio".into(),
        "--in-container".into(),
        "--out".into(),
        "/out".into(),
    ];
    if let Some(j) = args.jobs {
        inner.push("--jobs".into());
        inner.push(j.to_string());
    }
    run_status(
        Command::new("docker")
            .args(["run", "--rm"])
            .args(["-v", &format!("{}:/repo:ro", repo.display())])
            .args(["-v", &format!("{}:/out", out_canon.display())])
            .args([
                "-v",
                &format!("{}:/usr/local/bin/xtask:ro", xtask_bin.display()),
            ])
            .args(["-e", "MZD_REPO_DIR=/repo"])
            .args(["-e", &format!("HOST_UID={uid}")])
            .args(["-e", &format!("HOST_GID={gid}")])
            .arg(&image)
            .args(&inner),
        "build-slim-radio docker",
    )?;
    verify_slim_radio_outputs(&out_canon)?;
    println!("SLIM_RADIO_OVERLAY_OK: {}", out_canon.display());
    Ok(())
}
