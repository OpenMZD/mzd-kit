# Opt-In Plain-Linux Dev SSH Reference Layer (`dev-ssh`)

> **Strictly opt-in for development:** This layer is **OFF by default** and is **never** included in `mzd-kit-base` or consumer OS bundles. Do **not** ship private host keys or personal `authorized_keys` in public or consumer `.mzd` releases.

`mzd-kit-base` already ships standard OpenSSH (`/usr/sbin/sshd`, `/usr/bin/ssh-keygen`, `/usr/bin/scp`, `/run/sshd`, and the `sshd` user). Following `mzd-kit` Principle #4 (*"Bridge the car; leave Linux alone"*), custom OS authors in Rust, C, or any language can enable pubkey-only root SSH with **zero custom code** by copying these two files into their `[guest] rootfs` overlay:

1. **Copy the pubkey-only config and declarative `mzd-init` manifest into your Guest `rootfs/`:**

   ```bash
   mkdir -p rootfs/etc/ssh rootfs/etc/mzd/services.d rootfs/root/.ssh
   cp bsp/mazda-gen1/layers/dev-ssh/etc/ssh/sshd_config rootfs/etc/ssh/sshd_config
   cp bsp/mazda-gen1/layers/dev-ssh/etc/mzd/services.d/sshd.toml rootfs/etc/mzd/services.d/sshd.toml
   ```

2. **Generate a dev-only Ed25519 host key (keep it gitignored!) and install your public key:**

   ```bash
   ssh-keygen -t ed25519 -N "" -f rootfs/etc/ssh/ssh_host_ed25519_key
   chmod 0600 rootfs/etc/ssh/ssh_host_ed25519_key
   cp ~/.ssh/id_ed25519.pub rootfs/root/.ssh/authorized_keys
   chmod 0700 rootfs/root/.ssh
   chmod 0600 rootfs/root/.ssh/authorized_keys
   ```

3. **Pack with `[guest] rootfs = "rootfs"` in `mzd-guest.toml` and connect on the bench or car:**

   ```bash
   # Over the built-in CarPlay SoftAP (192.168.100.1) or a USB Ethernet adapter:
   ssh root@192.168.100.1
   ```

`mzd-init` supervises `/usr/sbin/sshd -D -e -f /etc/ssh/sshd_config` automatically and streams stderr to `/tmp/sshd.log` (automatically discovered by `mzd-diag`). Passwords, keyboard-interactive auth, and forwarding are disabled (`PermitRootLogin prohibit-password`, `PasswordAuthentication no`, `PubkeyAuthentication yes`).
