// SPDX-License-Identifier: GPL-3.0-or-later
//! `cargo xtask build-slim-radio`: lean ARMv7 dbus, bluez, hostapd, static-OpenSSL
//! wpa_supplicant, and static-OpenSSL OpenSSH cross-builder & pure-Rust ELF verifier.

use crate::bsp::{elf_imports_dynsym, ensure_safe_out_dir, host_uid_gid, run_status};
use clap::Args;
use mzd_check::{check_elf_file_abi_only, GlibcVersion};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Args)]
pub struct BuildSlimRadioArgs {
    /// Output overlay directory (default: build/slim-radio-overlay)
    #[arg(long)]
    pub out: Option<PathBuf>,
    /// Docker builder image
    #[arg(long, default_value = "mzd-kernel-builder:release")]
    pub image: String,
    /// Optional make job count
    #[arg(long)]
    pub jobs: Option<usize>,
}

const SLIM_RADIO_CONTAINER_SH: &str = r#"
set -euo pipefail
export DEBIAN_FRONTEND=noninteractive TZ=UTC LC_ALL=C SOURCE_DATE_EPOCH=0
NPROC="${JOBS:-$(nproc)}"

DBUS_VER=1.14.10
BLUEZ_VER=5.66
OPENSSL_VER=3.5.10
WPA_VER=2.11
OPENSSH_VER=10.7p2

dpkg --add-architecture armhf
apt-get -o Acquire::ForceIPv4=true update -qq
apt-get -o Acquire::ForceIPv4=true install -y -qq --no-install-recommends \
  ca-certificates curl perl xz-utils pkg-config autoconf automake libtool \
  libexpat1-dev:armhf libglib2.0-dev:armhf libnl-3-dev:armhf libnl-genl-3-dev:armhf >/dev/null

mkdir -p /tmp/src /tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig
cat > /usr/local/bin/armhf-pkg-config << 'PKGEOF'
#!/bin/sh
export PKG_CONFIG_LIBDIR=/tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/lib/arm-linux-gnueabihf/pkgconfig:/usr/share/pkgconfig
export PKG_CONFIG_PATH=
exec /usr/bin/pkg-config "$@"
PKGEOF
chmod +x /usr/local/bin/armhf-pkg-config

export CC=arm-linux-gnueabihf-gcc AR=arm-linux-gnueabihf-ar RANLIB=arm-linux-gnueabihf-ranlib STRIP=arm-linux-gnueabihf-strip
export PKG_CONFIG=/usr/local/bin/armhf-pkg-config
export COMMON_CFLAGS="-Os -mcpu=cortex-a9 -mfpu=neon -mfloat-abi=hard -ffunction-sections -fdata-sections"
export COMMON_LDFLAGS="-Wl,--gc-sections -Wl,--build-id=none"

fetch_tarball() {
  local dest="$1" sha="$2"; shift 2
  for url in "$@"; do
    rm -f "$dest"
    if curl -fsSL --proto '=https' --proto-redir '=https' --connect-timeout 15 --max-time 180 --retry 2 --retry-delay 2 --retry-connrefused "$url" -o "$dest"; then
      printf '%s  %s\n' "$sha" "$dest" | sha256sum -c - >/dev/null && return 0
      rm -f "$dest"; return 1
    fi
  done
  return 1
}

fetch_tarball /tmp/src/dbus.tar.xz ba1f21d2bd9d339da2d4aa8780c09df32fea87998b73da24f49ab9df1e36a50f \
  "https://deb.debian.org/debian/pool/main/d/dbus/dbus_${DBUS_VER}.orig.tar.xz"
mkdir -p /tmp/src/dbus && tar -xf /tmp/src/dbus.tar.xz -C /tmp/src/dbus --strip-components=1
(cd /tmp/src/dbus && CFLAGS="$COMMON_CFLAGS" LDFLAGS="$COMMON_LDFLAGS" ./configure \
  --host=arm-linux-gnueabihf --prefix=/usr --sysconfdir=/etc --localstatedir=/var --runstatedir=/run \
  --libdir=/usr/lib/arm-linux-gnueabihf --with-system-socket=/run/dbus/system_bus_socket \
  --with-system-pid-file=/run/dbus/pid --with-dbus-user=messagebus \
  --disable-systemd --disable-selinux --disable-apparmor --disable-libaudit --disable-x11-autolaunch \
  --disable-xml-docs --disable-doxygen-docs --disable-ducktype-docs --disable-tests \
  --disable-modular-tests --disable-installed-tests --disable-verbose-mode --disable-asserts \
  --disable-static --enable-shared --without-x >/dev/null && make -j"$NPROC" >/dev/null && make DESTDIR=/tmp/prefix install >/dev/null)
sed -i 's|^prefix=/usr|prefix=/tmp/prefix/usr|g; s|^exec_prefix=/usr|exec_prefix=/tmp/prefix/usr|g; s|^libdir=/usr/|libdir=/tmp/prefix/usr/|g; s|^includedir=/usr/|includedir=/tmp/prefix/usr/|g' \
  /tmp/prefix/usr/lib/arm-linux-gnueabihf/pkgconfig/dbus-1.pc

fetch_tarball /tmp/src/bluez.tar.xz 39fea64b590c9492984a0c27a89fc203e1cdc74866086efb8f4698677ab2b574 \
  "https://www.kernel.org/pub/linux/bluetooth/bluez-${BLUEZ_VER}.tar.xz"
mkdir -p /tmp/src/bluez && tar -xf /tmp/src/bluez.tar.xz -C /tmp/src/bluez --strip-components=1
(cd /tmp/src/bluez && [ -x ./configure ] || autoreconf -fi >/dev/null
  DBUS_CFLAGS="-I/tmp/prefix/usr/include/dbus-1.0 -I/tmp/prefix/usr/lib/arm-linux-gnueabihf/dbus-1.0/include" \
  DBUS_LIBS="-L/tmp/prefix/usr/lib/arm-linux-gnueabihf -ldbus-1" \
  CFLAGS="$COMMON_CFLAGS -I/tmp/prefix/usr/include/dbus-1.0 -I/tmp/prefix/usr/lib/arm-linux-gnueabihf/dbus-1.0/include" \
  LDFLAGS="$COMMON_LDFLAGS -L/tmp/prefix/usr/lib/arm-linux-gnueabihf" \
  ./configure --host=arm-linux-gnueabihf --prefix=/usr --sysconfdir=/etc --localstatedir=/var --libexecdir=/usr/libexec \
    --disable-systemd --disable-udev --disable-client --disable-monitor --disable-tools --disable-cups \
    --disable-obex --disable-a2dp --disable-avrcp --disable-hid --disable-hog --disable-health --disable-network \
    --disable-mesh --disable-midi --disable-sap --disable-sixaxis --disable-bap --disable-mcp --disable-vcp \
    --disable-testing --disable-manpages --disable-datafiles --disable-experimental --disable-deprecated \
    --disable-nfc --disable-backtrace >/dev/null && make -j"$NPROC" >/dev/null)

fetch_tarball /tmp/src/openssl.tar.gz 809c73022dfbda5dc7c6c6908cb838d59cbbace61c02f4e6b5cbf0b3c456ca03 \
  "https://github.com/openssl/openssl/releases/download/openssl-${OPENSSL_VER}/openssl-${OPENSSL_VER}.tar.gz"
mkdir -p /tmp/src/openssl && tar -xf /tmp/src/openssl.tar.gz -C /tmp/src/openssl --strip-components=1
(cd /tmp/src/openssl && unset CC AR RANLIB STRIP
  ./Configure linux-armv4 --cross-compile-prefix=arm-linux-gnueabihf- --prefix=/tmp/ossl-static --openssldir=/etc/ssl \
    no-shared no-module no-dso no-engine no-dynamic-engine no-apps no-docs no-tests \
    no-ssl3 no-ssl3-method no-tls1 no-tls1-method no-tls1_1 no-tls1_1-method \
    no-dtls no-dtls1 no-dtls1-method no-dtls1_2 no-dtls1_2-method no-quic \
    no-aria no-bf no-blake2 no-camellia no-cast no-dsa no-ec2m no-idea no-mdc2 no-ocb no-rc4 no-rc5 \
    no-rmd160 no-scrypt no-seed no-siphash no-siv no-sm2 no-sm3 no-sm4 no-whirlpool no-gost \
    no-cms no-ts no-ct no-srp no-psk no-nextprotoneg no-srtp no-comp no-zlib \
    no-async no-ui-console no-cmp no-multiblock no-ssl-trace no-filenames \
    no-ml-dsa no-ml-kem no-slh-dsa no-argon2 enable-legacy ${COMMON_CFLAGS} >/dev/null
  make -j"$NPROC" build_libs >/dev/null && make install_dev >/dev/null)

fetch_tarball /tmp/src/wpa.tar.xz 4bc22d37533b53f0e9dfc4788cd7798457908dfb57e08ab5894a721061e66247 \
  "https://deb.debian.org/debian/pool/main/w/wpa/wpa_${WPA_VER}.orig.tar.xz"
mkdir -p /tmp/src/wpa && tar -xf /tmp/src/wpa.tar.xz -C /tmp/src/wpa --strip-components=1
(cd /tmp/src/wpa/hostapd && cat > .config << 'HCFG'
CONFIG_DRIVER_NL80211=y
CONFIG_LIBNL32=y
CONFIG_IEEE80211N=y
CONFIG_INTERWORKING=y
CONFIG_TLS=internal
CONFIG_INTERNAL_LIBTOMMATH=y
CONFIG_INTERNAL_LIBTOMMATH_FAST=y
CONFIG_NO_RADIUS=y
CONFIG_NO_ACCOUNTING=y
CONFIG_NO_VLAN=y
CONFIG_NO_DUMP_STATE=y
CONFIG_NO_RANDOM_POOL=y
HCFG
  CFLAGS="$COMMON_CFLAGS $(/usr/local/bin/armhf-pkg-config --cflags libnl-3.0 libnl-genl-3.0)" \
  LDFLAGS="$COMMON_LDFLAGS" LIBS="$(/usr/local/bin/armhf-pkg-config --libs libnl-3.0 libnl-genl-3.0) -lm -lpthread" \
  make -j"$NPROC" CC=arm-linux-gnueabihf-gcc PKG_CONFIG=/usr/local/bin/armhf-pkg-config hostapd >/dev/null)
(cd /tmp/src/wpa/wpa_supplicant && cat > .config << 'WCFG'
CONFIG_DRIVER_NL80211=y
CONFIG_LIBNL32=y
CONFIG_TLS=openssl
CONFIG_EAP_TLS=y
CONFIG_EAP_TLSV1_3=y
CONFIG_EAP_PEAP=y
CONFIG_EAP_MSCHAPV2=y
CONFIG_PKCS12=y
CONFIG_SAE=y
CONFIG_IEEE80211W=y
CONFIG_BACKEND=file
CONFIG_NO_RANDOM_POOL=y
CONFIG_NO_VLAN=y
CONFIG_NO_RADIUS=y
CONFIG_NO_ROAMING=y
WCFG
  CFLAGS="$COMMON_CFLAGS -I/tmp/ossl-static/include $(/usr/local/bin/armhf-pkg-config --cflags libnl-3.0 libnl-genl-3.0)" \
  LDFLAGS="$COMMON_LDFLAGS -L/tmp/ossl-static/lib" \
  LIBS="/tmp/ossl-static/lib/libssl.a /tmp/ossl-static/lib/libcrypto.a $(/usr/local/bin/armhf-pkg-config --libs libnl-3.0 libnl-genl-3.0) -lpthread -ldl" \
  make -j"$NPROC" CC=arm-linux-gnueabihf-gcc PKG_CONFIG=/usr/local/bin/armhf-pkg-config wpa_supplicant >/dev/null)

fetch_tarball /tmp/src/openssh.tar.gz 16f91007ae0b9730bafaa2d5f2ecf085e03e815d2c4283c325b4bfbb20d12460 \
  "https://cdn.openbsd.org/pub/OpenBSD/OpenSSH/portable/openssh-${OPENSSH_VER}.tar.gz" \
  "https://ftp.openbsd.org/pub/OpenBSD/OpenSSH/portable/openssh-${OPENSSH_VER}.tar.gz"
mkdir -p /tmp/src/openssh && tar -xf /tmp/src/openssh.tar.gz -C /tmp/src/openssh --strip-components=1
(cd /tmp/src/openssh && CFLAGS="$COMMON_CFLAGS" LDFLAGS="$COMMON_LDFLAGS" LIBS="-lpthread -ldl" ac_cv_have_decl_O_NONBLOCK=yes \
  ./configure --host=arm-linux-gnueabihf --prefix=/usr --sysconfdir=/etc/ssh --libexecdir=/usr/libexec/openssh \
    --with-ssl-dir=/tmp/ossl-static --without-ssl-engine --without-zlib --without-pam --without-selinux \
    --without-kerberos5 --without-audit --with-sandbox=no --disable-utmp --disable-utmpx --disable-wtmp \
    --disable-wtmpx --disable-lastlog --disable-strip \
    --with-default-path=/usr/sbin:/usr/bin:/sbin:/bin --with-superuser-path=/usr/sbin:/usr/bin:/sbin:/bin \
    --with-pid-dir=/run --with-privsep-path=/run/sshd --with-privsep-user=sshd >/dev/null
  make -j"$NPROC" sshd sshd-session sshd-auth ssh-keygen sftp-server scp >/dev/null)

rm -rf /out/usr/bin /out/usr/sbin /out/usr/libexec /out/lib/arm-linux-gnueabihf /out/usr/share/greenlight
mkdir -p /out/usr/bin /out/usr/sbin /out/usr/libexec/bluetooth /out/usr/libexec/openssh /out/lib/arm-linux-gnueabihf /out/usr/share/greenlight
cp -L /tmp/prefix/usr/bin/dbus-daemon /out/usr/bin/dbus-daemon
cp -L /tmp/prefix/usr/lib/arm-linux-gnueabihf/libdbus-1.so.3 /out/lib/arm-linux-gnueabihf/libdbus-1.so.3
cp -f /tmp/src/bluez/src/bluetoothd /out/usr/libexec/bluetooth/bluetoothd
cp -f /tmp/src/wpa/hostapd/hostapd /out/usr/sbin/hostapd
cp -f /tmp/src/wpa/wpa_supplicant/wpa_supplicant /out/usr/sbin/wpa_supplicant
cp -f /tmp/src/openssh/sshd /out/usr/sbin/sshd
cp -f /tmp/src/openssh/sshd-session /out/usr/libexec/openssh/sshd-session
cp -f /tmp/src/openssh/sshd-auth /out/usr/libexec/openssh/sshd-auth
cp -f /tmp/src/openssh/sftp-server /out/usr/libexec/openssh/sftp-server
cp -f /tmp/src/openssh/ssh-keygen /out/usr/bin/ssh-keygen
cp -f /tmp/src/openssh/scp /out/usr/bin/scp

for b in /out/usr/bin/dbus-daemon /out/lib/arm-linux-gnueabihf/libdbus-1.so.3 \
         /out/usr/libexec/bluetooth/bluetoothd /out/usr/sbin/hostapd /out/usr/sbin/wpa_supplicant \
         /out/usr/sbin/sshd /out/usr/libexec/openssh/sshd-session /out/usr/libexec/openssh/sshd-auth \
         /out/usr/libexec/openssh/sftp-server /out/usr/bin/ssh-keygen /out/usr/bin/scp; do
  chmod 755 "$b" && arm-linux-gnueabihf-strip --strip-unneeded "$b"
done

cat > /out/usr/share/greenlight/slim-radio-profile.txt << PROFEOF
schema=6
dbus=${DBUS_VER}
bluez=${BLUEZ_VER}
hostapd=${WPA_VER}
hostapd_tls=internal
wpa_supplicant=${WPA_VER}
wpa_supplicant_tls=openssl-${OPENSSL_VER}-static
wpa_supplicant_features=wpa2-psk,wpa3-sae,ieee80211w,eap-tls,eap-tlsv1.3,pkcs12,eap-peap,eap-mschapv2,domain-suffix-match
openssh=${OPENSSH_VER}
openssh_openssl=${OPENSSL_VER}
openssh_zlib=no
openssh_sandbox=no
PROFEOF
chmod 644 /out/usr/share/greenlight/slim-radio-profile.txt
chown -R "${HOST_UID}:${HOST_GID}" /out/usr /out/lib 2>/dev/null || true
"#;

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

fn verify_slim_radio_outputs(out: &Path) -> Result<(), String> {
    const BINS: &[&str] = &[
        "usr/bin/dbus-daemon",
        "lib/arm-linux-gnueabihf/libdbus-1.so.3",
        "usr/libexec/bluetooth/bluetoothd",
        "usr/sbin/hostapd",
        "usr/sbin/wpa_supplicant",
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
    for rel in BINS {
        let p = out.join(rel);
        let rep = check_elf_file_abi_only(&p, GlibcVersion(2, 36, 0))?;
        if !rep.is_ok() {
            return Err(format!("{rel} ELF ABI check failed: {:?}", rep.violations));
        }
        for dep in &rep.needed_libs {
            if FORBIDDEN_NEEDED.iter().any(|bad| dep.starts_with(bad)) {
                return Err(format!("{rel} has forbidden DT_NEEDED `{dep}`"));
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
    let out_dir = args
        .out
        .clone()
        .unwrap_or_else(|| repo.join("build/slim-radio-overlay"));
    let out_canon = ensure_safe_out_dir(&out_dir, "--out", true)?;
    let (uid, gid) = host_uid_gid();

    let mut cmd = Command::new("docker");
    cmd.args(["run", "--rm", "-v"])
        .arg(format!("{}:/out", out_canon.display()))
        .args(["-e", &format!("HOST_UID={uid}")])
        .args(["-e", &format!("HOST_GID={gid}")]);
    if let Some(j) = args.jobs {
        cmd.args(["-e", &format!("JOBS={j}")]);
    }
    cmd.arg(&args.image)
        .args(["bash", "-c", SLIM_RADIO_CONTAINER_SH]);
    run_status(&mut cmd, "build-slim-radio docker")?;
    verify_slim_radio_outputs(&out_canon)?;
    println!("SLIM_RADIO_OVERLAY_OK: {}", out_canon.display());
    Ok(())
}
