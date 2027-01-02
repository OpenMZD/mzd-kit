// SPDX-License-Identifier: GPL-3.0-or-later
//! Event-driven Stage 2 PID-1 self-reexec resume state (`/run/mzd-boot-resume.toml`).
//!
//! Written strictly to tmpfs immediately before an in-place Stage 2 `execve` (after the user
//! confirms a verified USB Install/Upgrade or when `next-action = apply-staged-update` finds a
//! newer `/mzd-boot` inside `boot/recovery.cpio.*` of `staged-update.mzd`). Unlinked immediately
//! upon consumption by the re-execed PID 1 so a crash or power cut can never boot-loop.

use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Component, Path};

/// Default tmpfs resume file path read and unlinked once by a re-execed Stage 2 PID 1.
pub const REEXEC_RESUME_PATH: &str = "/run/mzd-boot-resume.toml";
/// Hard size limit for `/run/mzd-boot-resume.toml` (`4 KiB`).
pub const MAX_REEXEC_RESUME_BYTES: u64 = 4096;

/// Bundle source being resumed after an in-place Stage 2 self-reexec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReexecResumeSource {
    Usb,
    Staged,
}

impl ReexecResumeSource {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Usb => "usb",
            Self::Staged => "staged",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "usb" => Some(Self::Usb),
            "staged" => Some(Self::Staged),
            _ => None,
        }
    }
}

/// Confirmed mutating action being resumed after an in-place Stage 2 self-reexec.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReexecResumeAction {
    Install,
    Update,
}

impl ReexecResumeAction {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Install => "install",
            Self::Update => "update",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "install" => Some(Self::Install),
            "update" => Some(Self::Update),
            _ => None,
        }
    }
}

/// Validated tmpfs handoff payload carried across an event-driven Stage 2 PID-1 `execve`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReexecResumePlan {
    pub source: ReexecResumeSource,
    pub dev: Option<String>,
    pub bundle_rel: String,
    pub action: ReexecResumeAction,
    pub scratch_dev: Option<String>,
    pub lvds_awake: bool,
}

fn validate_sd_dev_path(raw: &str) -> Result<String, String> {
    if !mzd_boot_menu::diag_log::is_removable_sd_dev_path(raw) {
        return Err(format!("invalid removable block device path `{raw}`"));
    }
    Ok(raw.to_string())
}

fn validate_bundle_rel(raw: &str) -> Result<String, String> {
    if raw.is_empty() {
        return Ok(String::new());
    }
    if raw.len() > 256
        || raw.starts_with(' ')
        || raw.ends_with(' ')
        || raw.contains('"')
        || raw.contains('\\')
        || !raw.bytes().all(|b| (0x20..=0x7e).contains(&b))
    {
        return Err(format!("invalid bundle_rel `{raw}`"));
    }
    let mut parts = Vec::new();
    for comp in Path::new(raw).components() {
        match comp {
            Component::Normal(seg) => {
                let s = seg
                    .to_str()
                    .ok_or_else(|| format!("non-UTF-8 bundle_rel `{raw}`"))?;
                parts.push(s);
            }
            Component::CurDir => {}
            _ => {
                return Err(format!("refusing traversal or absolute bundle_rel `{raw}`"));
            }
        }
    }
    Ok(parts.join("/"))
}

/// Compute a validated relative subpath from `mount_root` to `bundle_dir` (`""` when equal).
pub fn compute_relative_bundle_subpath(
    mount_root: &Path,
    bundle_dir: &Path,
) -> Result<String, String> {
    let rel = bundle_dir.strip_prefix(mount_root).map_err(|_| {
        format!(
            "bundle_dir {} is not inside mount_root {}",
            bundle_dir.display(),
            mount_root.display()
        )
    })?;
    let rel_str = rel
        .to_str()
        .ok_or_else(|| format!("non-UTF-8 relative bundle path {}", rel.display()))?;
    validate_bundle_rel(rel_str)
}

/// Serialize a validated [`ReexecResumePlan`] into simple `key = "value"` lines.
pub fn serialize_reexec_resume(plan: &ReexecResumePlan) -> Result<String, String> {
    let rel = validate_bundle_rel(&plan.bundle_rel)?;
    let dev = match (plan.source, plan.dev.as_deref()) {
        (ReexecResumeSource::Usb, Some(d)) => Some(validate_sd_dev_path(d)?),
        (ReexecResumeSource::Usb, None) => {
            return Err("usb reexec resume plan requires dev".to_string());
        }
        (ReexecResumeSource::Staged, None) => None,
        (ReexecResumeSource::Staged, Some(d)) => {
            return Err(format!(
                "staged reexec resume plan must not specify dev `{d}`"
            ));
        }
    };
    let scratch = plan
        .scratch_dev
        .as_deref()
        .map(validate_sd_dev_path)
        .transpose()?;

    let mut out = String::new();
    out.push_str(&format!("source = \"{}\"\n", plan.source.as_str()));
    if let Some(d) = dev {
        out.push_str(&format!("dev = \"{d}\"\n"));
    }
    out.push_str(&format!("bundle_rel = \"{rel}\"\n"));
    out.push_str(&format!("action = \"{}\"\n", plan.action.as_str()));
    if let Some(sd) = scratch {
        out.push_str(&format!("scratch_dev = \"{sd}\"\n"));
    }
    out.push_str(&format!(
        "lvds_awake = {}\n",
        if plan.lvds_awake { "true" } else { "false" }
    ));
    Ok(out)
}

fn unquote_toml_str<'a>(raw: &'a str, key: &str) -> Result<&'a str, String> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        let inner = &trimmed[1..trimmed.len() - 1];
        if inner.contains('"') || inner.contains('\\') {
            return Err(format!("invalid characters in `{key}`"));
        }
        Ok(inner)
    } else {
        Err(format!("expected quoted string for `{key}`"))
    }
}

/// Strictly parse `/run/mzd-boot-resume.toml` text into a validated [`ReexecResumePlan`].
pub fn parse_reexec_resume(raw: &str) -> Result<ReexecResumePlan, String> {
    let mut source: Option<ReexecResumeSource> = None;
    let mut dev: Option<String> = None;
    let mut bundle_rel: Option<String> = None;
    let mut action: Option<ReexecResumeAction> = None;
    let mut scratch_dev: Option<String> = None;
    let mut lvds_awake = false;

    for (idx, line_raw) in raw.lines().enumerate() {
        let line = line_raw.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            return Err(format!("reexec resume line {} missing '='", idx + 1));
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "source" => {
                let s = unquote_toml_str(val, key)?;
                source = Some(
                    ReexecResumeSource::parse(s)
                        .ok_or_else(|| format!("unknown reexec resume source `{s}`"))?,
                );
            }
            "dev" => {
                let s = unquote_toml_str(val, key)?;
                dev = Some(validate_sd_dev_path(s)?);
            }
            "bundle_rel" => {
                let s = unquote_toml_str(val, key)?;
                bundle_rel = Some(validate_bundle_rel(s)?);
            }
            "action" => {
                let s = unquote_toml_str(val, key)?;
                action = Some(
                    ReexecResumeAction::parse(s)
                        .ok_or_else(|| format!("unknown reexec resume action `{s}`"))?,
                );
            }
            "scratch_dev" => {
                let s = unquote_toml_str(val, key)?;
                scratch_dev = Some(validate_sd_dev_path(s)?);
            }
            "lvds_awake" => {
                lvds_awake = match val {
                    "true" => true,
                    "false" => false,
                    _ => return Err(format!("invalid lvds_awake boolean `{val}`")),
                };
            }
            other => {
                return Err(format!(
                    "unknown key `{other}` in reexec resume line {}",
                    idx + 1
                ));
            }
        }
    }

    let source = source.ok_or_else(|| "reexec resume missing `source`".to_string())?;
    let action = action.ok_or_else(|| "reexec resume missing `action`".to_string())?;
    let bundle_rel = bundle_rel.unwrap_or_default();
    if source == ReexecResumeSource::Usb && dev.is_none() {
        return Err("usb reexec resume missing `dev`".to_string());
    }
    if source == ReexecResumeSource::Staged && dev.is_some() {
        return Err("staged reexec resume must not specify `dev`".to_string());
    }
    Ok(ReexecResumePlan {
        source,
        dev,
        bundle_rel,
        action,
        scratch_dev,
        lvds_awake,
    })
}

/// Atomically persist [`ReexecResumePlan`] to `path` (`O_NOFOLLOW | O_CLOEXEC`).
pub fn save_reexec_resume_atomic(path: &Path, plan: &ReexecResumePlan) -> Result<(), String> {
    let text = serialize_reexec_resume(plan)?;
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("mkdir {}: {e}", parent.display()))?;
    }
    if let Ok(m) = fs::symlink_metadata(path)
        && (m.file_type().is_symlink() || m.file_type().is_dir())
    {
        return Err(format!(
            "refusing symlink or directory resume target {}",
            path.display()
        ));
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let _ = fs::remove_file(&tmp);
    let mut f = OpenOptions::new()
        .write(true)
        .create_new(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(&tmp)
        .map_err(|e| format!("create {}: {e}", tmp.display()))?;
    if let Err(e) = f.write_all(text.as_bytes()).and_then(|()| f.sync_all()) {
        drop(f);
        let _ = fs::remove_file(&tmp);
        return Err(format!("write/sync {}: {e}", tmp.display()));
    }
    drop(f);
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(format!(
            "rename {} -> {}: {e}",
            tmp.display(),
            path.display()
        ));
    }
    Ok(())
}

/// Read and immediately unlink `path`. Returns `Ok(None)` when absent; fails closed on symlinks,
/// non-regular files, oversized payloads, or malformed TOML.
pub fn consume_reexec_resume(path: &Path) -> Result<Option<ReexecResumePlan>, String> {
    let meta = match fs::symlink_metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("lstat {}: {e}", path.display())),
    };
    if meta.file_type().is_symlink() || !meta.file_type().is_file() {
        return Err(format!(
            "refusing symlink or non-regular resume file {}",
            path.display()
        ));
    }
    if meta.len() > MAX_REEXEC_RESUME_BYTES {
        let _ = fs::remove_file(path);
        return Err(format!(
            "reexec resume file {} exceeds {MAX_REEXEC_RESUME_BYTES} bytes",
            path.display()
        ));
    }
    let open_res = OpenOptions::new()
        .read(true)
        .custom_flags(crate::os_o_nofollow() | crate::os_o_cloexec())
        .open(path);
    let _ = fs::remove_file(path);
    let file = open_res.map_err(|e| format!("open {}: {e}", path.display()))?;
    let mut buf = Vec::new();
    file.take(MAX_REEXEC_RESUME_BYTES + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("read {}: {e}", path.display()))?;
    if buf.len() as u64 > MAX_REEXEC_RESUME_BYTES {
        return Err(format!(
            "reexec resume file {} grew beyond {MAX_REEXEC_RESUME_BYTES} bytes",
            path.display()
        ));
    }
    let txt = std::str::from_utf8(&buf)
        .map_err(|e| format!("reexec resume file {} is not UTF-8: {e}", path.display()))?;
    parse_reexec_resume(txt).map(Some)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn reexec_resume_roundtrips_unlinks_and_rejects_traversal_and_symlinks() {
        let tmp = std::env::temp_dir().join(format!(
            "mzd-reexec-resume-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(&tmp).unwrap();

        let usb_plan = ReexecResumePlan {
            source: ReexecResumeSource::Usb,
            dev: Some("/dev/sda1".to_string()),
            bundle_rel: "My Car OS 2.0.mzd".to_string(),
            action: ReexecResumeAction::Update,
            scratch_dev: Some("/dev/sdb1".to_string()),
            lvds_awake: true,
        };
        let p = tmp.join("resume.toml");
        save_reexec_resume_atomic(&p, &usb_plan).unwrap();
        let loaded = consume_reexec_resume(&p).unwrap().expect("plan loaded");
        assert_eq!(loaded, usb_plan);
        assert!(!p.exists(), "consume_reexec_resume must unlink immediately");
        assert_eq!(consume_reexec_resume(&p).unwrap(), None);

        let staged_plan = ReexecResumePlan {
            source: ReexecResumeSource::Staged,
            dev: None,
            bundle_rel: "mzd-boot/staged-update.mzd".to_string(),
            action: ReexecResumeAction::Update,
            scratch_dev: None,
            lvds_awake: false,
        };
        save_reexec_resume_atomic(&p, &staged_plan).unwrap();
        assert_eq!(consume_reexec_resume(&p).unwrap(), Some(staged_plan));

        // Reject traversal, invalid device, leading/trailing spaces, quotes, and symlinks.
        assert!(validate_bundle_rel(" leading.mzd").is_err());
        assert!(validate_bundle_rel("trailing.mzd ").is_err());
        assert!(validate_bundle_rel("bad\"quote.mzd").is_err());
        assert!(validate_bundle_rel("bad\\slash.mzd").is_err());
        assert!(
            parse_reexec_resume(
                "source = \"usb\"\ndev = \"/dev/mmcblk0p4\"\naction = \"update\"\n"
            )
            .is_err()
        );
        assert!(
            parse_reexec_resume(
                "source = \"staged\"\nbundle_rel = \"../etc\"\naction = \"update\"\n"
            )
            .is_err()
        );
        assert!(
            compute_relative_bundle_subpath(Path::new("/mnt/usb"), Path::new("/mnt/usb/boot"))
                .unwrap()
                == "boot"
        );
        assert!(
            compute_relative_bundle_subpath(Path::new("/mnt/usb"), Path::new("/mnt/usb"))
                .unwrap()
                .is_empty()
        );

        let decoy = tmp.join("decoy");
        fs::write(&decoy, b"untouched").unwrap();
        let sym = tmp.join("sym.toml");
        symlink(&decoy, &sym).unwrap();
        assert!(save_reexec_resume_atomic(&sym, &usb_plan).is_err());
        assert!(consume_reexec_resume(&sym).is_err());
        assert_eq!(fs::read_to_string(&decoy).unwrap(), "untouched");

        let _ = fs::remove_dir_all(&tmp);
    }
}
