// SPDX-License-Identifier: GPL-3.0-or-later
//! Filesystem extraction and verify-only sinks for streaming SVR4 `newc`/`crc` CPIO archives,
//! with hardlink 1-inode preservation, strict `/dev` allowlisting, and incremental writeback.

#![forbid(unsafe_code)]

use super::cpio_reader::{BoundedCpioReader, ProgressTracker};
use super::cpio_zst::CpioHeader;
use super::extract::open_extracted_file;
use super::tree::{
    ensure_verified_parent_dir, validate_extract_relpath, validate_symlink_for_policy,
};
use super::writeback::WritebackPacer;
use super::{IO_CHUNK, MAX_LONG_NAME_BYTES, TarTreePolicy};
use crate::OptionA2Error;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Component, Path, PathBuf};

const S_IFMT: u32 = 0o170_000;
const S_IFCHR: u32 = 0o020_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;

fn is_allowed_benign_dev_node(rel: &Path, hdr: &CpioHeader) -> bool {
    if hdr.filesize != 0 {
        return false;
    }
    (rel == Path::new("dev/console") && hdr.rdevmajor == 5 && hdr.rdevminor == 1)
        || (rel == Path::new("dev/null") && hdr.rdevmajor == 1 && hdr.rdevminor == 3)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VirtualKind {
    Dir,
    File,
    Symlink,
}

#[derive(Default)]
pub(super) struct VerifySink {
    entries: HashMap<PathBuf, VirtualKind>,
    hardlinks: HashMap<(u32, u32, u32), PathBuf>,
    io_buf: Vec<u8>,
    extracted_files: u64,
    extracted_bytes: u64,
    hardlinks_linked: u64,
}

impl VerifySink {
    fn ensure_virtual_parent_dirs(&mut self, rel: &Path) -> Result<(), OptionA2Error> {
        let Some(parent) = rel.parent() else {
            return Ok(());
        };
        let mut prefix = PathBuf::new();
        for comp in parent.components() {
            if let Component::Normal(seg) = comp {
                prefix.push(seg);
                match self.entries.get(&prefix) {
                    Some(VirtualKind::Dir) => {}
                    Some(VirtualKind::Symlink) => {
                        return Err(OptionA2Error::InvalidInput(format!(
                            "refusing extraction through symlinked parent directory `{}`",
                            prefix.display()
                        )));
                    }
                    Some(VirtualKind::File) => {
                        return Err(OptionA2Error::InvalidInput(format!(
                            "refusing extraction through non-directory parent `{}`",
                            prefix.display()
                        )));
                    }
                    None => {
                        self.entries.insert(prefix.clone(), VirtualKind::Dir);
                    }
                }
            }
        }
        Ok(())
    }

    fn verify_directory(&mut self, rel: &Path) -> Result<(), OptionA2Error> {
        self.ensure_virtual_parent_dirs(rel)?;
        match self.entries.get(rel) {
            Some(VirtualKind::File | VirtualKind::Symlink) => {
                Err(OptionA2Error::InvalidInput(format!(
                    "refusing directory extraction over non-directory `{}`",
                    rel.display()
                )))
            }
            _ => {
                self.entries.insert(rel.to_path_buf(), VirtualKind::Dir);
                Ok(())
            }
        }
    }

    fn verify_symlink(&mut self, rel: &Path) -> Result<(), OptionA2Error> {
        self.ensure_virtual_parent_dirs(rel)?;
        if matches!(self.entries.get(rel), Some(VirtualKind::Dir)) {
            return Err(OptionA2Error::InvalidInput(format!(
                "refusing symlink extraction over existing directory `{}`",
                rel.display()
            )));
        }
        self.entries.insert(rel.to_path_buf(), VirtualKind::Symlink);
        Ok(())
    }

    fn verify_regular_file<R: Read>(
        &mut self,
        reader: &mut BoundedCpioReader<'_, R>,
        hdr: &CpioHeader,
        rel: PathBuf,
    ) -> Result<(), OptionA2Error> {
        self.ensure_virtual_parent_dirs(&rel)?;
        if matches!(self.entries.get(&rel), Some(VirtualKind::Dir)) {
            return Err(OptionA2Error::InvalidInput(format!(
                "refusing regular file extraction over existing directory `{}`",
                rel.display()
            )));
        }
        let key = (hdr.devmajor, hdr.devminor, hdr.ino);
        if hdr.nlink >= 2 {
            match self.hardlinks.get(&key) {
                Some(first_path) => {
                    if self.entries.get(first_path) != Some(&VirtualKind::File) {
                        return Err(OptionA2Error::InvalidInput(format!(
                            "CPIO hardlink target `{}` is not a regular file",
                            first_path.display()
                        )));
                    }
                    if rel != *first_path {
                        self.hardlinks_linked = self.hardlinks_linked.saturating_add(1);
                    }
                }
                None => {
                    self.hardlinks.insert(key, rel.clone());
                }
            }
        }
        self.drain_payload(reader, hdr.filesize)?;
        self.entries.insert(rel, VirtualKind::File);
        self.extracted_files = self.extracted_files.saturating_add(1);
        Ok(())
    }

    fn drain_payload<R: Read>(
        &mut self,
        reader: &mut BoundedCpioReader<'_, R>,
        filesize: u64,
    ) -> Result<(), OptionA2Error> {
        if self.io_buf.is_empty() {
            self.io_buf = vec![0u8; IO_CHUNK];
        }
        let mut rem = filesize;
        while rem > 0 {
            let want = rem.min(self.io_buf.len() as u64) as usize;
            reader.read_exact_required(&mut self.io_buf[..want], "regular payload")?;
            rem -= want as u64;
            self.extracted_bytes = self.extracted_bytes.saturating_add(want as u64);
        }
        reader.skip_align4(filesize as usize)?;
        Ok(())
    }
}

pub(super) struct DiskExtractor<'a> {
    dst_dir: &'a Path,
    pacer: &'a mut Option<WritebackPacer>,
    io_buf: Vec<u8>,
    deferred_dir_modes: BTreeMap<PathBuf, u32>,
    deferred_file_modes: BTreeMap<PathBuf, u32>,
    verified_dirs: HashSet<PathBuf>,
    hardlinks: HashMap<(u32, u32, u32), PathBuf>,
    verified_preserved_mode_bits: u32,
    extracted_files: u64,
    extracted_bytes: u64,
    hardlinks_linked: u64,
}

struct FileStreamSpec<'a> {
    target_path: &'a Path,
    filesize: u64,
    desired_mode: u32,
    force_chmod: bool,
}

impl<'a> DiskExtractor<'a> {
    pub(super) fn new(
        dst_dir: &'a Path,
        _total_archive_bytes: u64,
        pacer: &'a mut Option<WritebackPacer>,
    ) -> Self {
        Self {
            dst_dir,
            pacer,
            io_buf: vec![0u8; IO_CHUNK],
            deferred_dir_modes: BTreeMap::new(),
            deferred_file_modes: BTreeMap::new(),
            verified_dirs: HashSet::new(),
            hardlinks: HashMap::new(),
            verified_preserved_mode_bits: 0,
            extracted_files: 0,
            extracted_bytes: 0,
            hardlinks_linked: 0,
        }
    }

    fn extract_directory(
        &mut self,
        rel: &Path,
        target_path: PathBuf,
        perm_mode: u32,
    ) -> Result<(), OptionA2Error> {
        if !self.verified_dirs.contains(rel) {
            if let Ok(meta) = fs::symlink_metadata(&target_path)
                && (meta.file_type().is_symlink() || !meta.file_type().is_dir())
            {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing directory extraction over non-directory `{}`",
                    target_path.display()
                )));
            }
            fs::create_dir_all(&target_path)
                .map_err(|e| OptionA2Error::Io(format!("mkdir {}: {e}", target_path.display())))?;
            self.verified_dirs.insert(rel.to_path_buf());
        }
        self.deferred_dir_modes.insert(target_path, perm_mode);
        Ok(())
    }

    fn extract_symlink(
        &mut self,
        rel: &Path,
        target_path: &Path,
        link_target: &str,
    ) -> Result<(), OptionA2Error> {
        self.verified_dirs.retain(|d| !d.starts_with(rel));
        self.deferred_file_modes.remove(target_path);
        if let Ok(existing) = fs::symlink_metadata(target_path) {
            if existing.file_type().is_dir() {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing symlink extraction over existing directory `{}`",
                    target_path.display()
                )));
            }
            fs::remove_file(target_path)
                .map_err(|e| OptionA2Error::Io(format!("unlink {}: {e}", target_path.display())))?;
        }
        symlink(link_target, target_path).map_err(|e| {
            OptionA2Error::Io(format!(
                "symlink {} -> {link_target}: {e}",
                target_path.display()
            ))
        })
    }

    fn stream_payload_into_file<R: Read, F: FnMut(u64, u64)>(
        &mut self,
        reader: &mut BoundedCpioReader<'_, R>,
        mut out_f: File,
        spec: FileStreamSpec<'_>,
        progress: &mut ProgressTracker<'_, F>,
    ) -> Result<(), OptionA2Error> {
        let mut rem = spec.filesize;
        let mut file_kicked_end = 0u64;
        let mut file_pending_tail = 0u64;
        let mut file_midfile_inflight: Option<(u64, u64)> = None;
        while rem > 0 {
            let want = rem.min(self.io_buf.len() as u64) as usize;
            reader.read_exact_required(&mut self.io_buf[..want], "file payload")?;
            out_f.write_all(&self.io_buf[..want]).map_err(|e| {
                OptionA2Error::Io(format!("write {}: {e}", spec.target_path.display()))
            })?;
            rem -= want as u64;
            self.extracted_bytes = self.extracted_bytes.saturating_add(want as u64);
            if let Some(p) = self.pacer.as_mut() {
                p.note_midfile_written(want as u64);
                file_pending_tail = file_pending_tail.saturating_add(want as u64);
                if file_pending_tail >= p.batch_bytes() {
                    let waited = p.on_midfile_chunk_ready(
                        &out_f,
                        file_kicked_end,
                        file_pending_tail,
                        &mut file_midfile_inflight,
                    );
                    file_kicked_end = file_kicked_end.saturating_add(file_pending_tail);
                    file_pending_tail = 0;
                    if waited {
                        progress.emit_midstream();
                    }
                }
            } else {
                progress.emit_midstream();
            }
        }
        reader.skip_align4(spec.filesize as usize)?;
        if spec.force_chmod || (spec.desired_mode & !self.verified_preserved_mode_bits) != 0 {
            if let Ok(m) = out_f.metadata() {
                let actual = m.mode() & 0o777;
                if !spec.force_chmod {
                    self.verified_preserved_mode_bits |= actual;
                }
                if actual != spec.desired_mode {
                    let _ = fs::set_permissions(
                        spec.target_path,
                        fs::Permissions::from_mode(spec.desired_mode),
                    );
                }
            } else {
                let _ = fs::set_permissions(
                    spec.target_path,
                    fs::Permissions::from_mode(spec.desired_mode),
                );
            }
        }
        if let Some(p) = self.pacer.as_mut() {
            let _ = p.finish_file(
                out_f,
                file_kicked_end,
                file_pending_tail,
                file_midfile_inflight,
            );
        }
        Ok(())
    }

    fn extract_regular_file<R: Read, F: FnMut(u64, u64)>(
        &mut self,
        reader: &mut BoundedCpioReader<'_, R>,
        hdr: &CpioHeader,
        rel: &Path,
        target_path: PathBuf,
        progress: &mut ProgressTracker<'_, F>,
    ) -> Result<(), OptionA2Error> {
        let perm_mode = hdr.mode & 0o777;
        self.verified_dirs.retain(|d| !d.starts_with(rel));
        self.deferred_file_modes.remove(&target_path);
        if matches!(fs::symlink_metadata(&target_path), Ok(m) if m.file_type().is_dir()) {
            return Err(OptionA2Error::InvalidInput(format!(
                "refusing regular file extraction over existing directory `{}`",
                target_path.display()
            )));
        }

        let ino_key = (hdr.devmajor, hdr.devminor, hdr.ino);
        if hdr.nlink >= 2
            && let Some(first_path) = self.hardlinks.get(&ino_key).cloned()
        {
            return self.extract_hardlink_sibling(
                reader,
                &first_path,
                &target_path,
                hdr.filesize,
                perm_mode,
                progress,
            );
        }

        let defer_ro = hdr.nlink >= 2 && hdr.filesize == 0 && (perm_mode & 0o200) == 0;
        let open_mode = if defer_ro {
            perm_mode | 0o200
        } else {
            perm_mode
        };
        let out_f = open_extracted_file(&target_path, open_mode)?;
        self.stream_payload_into_file(
            reader,
            out_f,
            FileStreamSpec {
                target_path: &target_path,
                filesize: hdr.filesize,
                desired_mode: open_mode,
                force_chmod: false,
            },
            progress,
        )?;
        if defer_ro {
            self.deferred_file_modes
                .insert(target_path.clone(), perm_mode);
        }
        if hdr.nlink >= 2 {
            self.hardlinks.insert(ino_key, target_path);
        }
        self.extracted_files = self.extracted_files.saturating_add(1);
        progress.emit_midstream();
        Ok(())
    }

    fn extract_hardlink_sibling<R: Read, F: FnMut(u64, u64)>(
        &mut self,
        reader: &mut BoundedCpioReader<'_, R>,
        first_path: &Path,
        target_path: &Path,
        filesize: u64,
        perm_mode: u32,
        progress: &mut ProgressTracker<'_, F>,
    ) -> Result<(), OptionA2Error> {
        let first_meta = fs::symlink_metadata(first_path).map_err(|e| {
            OptionA2Error::InvalidInput(format!(
                "CPIO hardlink target `{}` missing: {e}",
                first_path.display()
            ))
        })?;
        if first_meta.file_type().is_symlink() || !first_meta.file_type().is_file() {
            return Err(OptionA2Error::InvalidInput(format!(
                "CPIO hardlink target `{}` is not a regular file",
                first_path.display()
            )));
        }
        if target_path != first_path {
            if fs::symlink_metadata(target_path).is_ok() {
                fs::remove_file(target_path).map_err(|e| {
                    OptionA2Error::Io(format!("unlink {}: {e}", target_path.display()))
                })?;
            }
            fs::hard_link(first_path, target_path).map_err(|e| {
                OptionA2Error::Io(format!(
                    "hard_link {} -> {}: {e}",
                    target_path.display(),
                    first_path.display()
                ))
            })?;
            self.hardlinks_linked = self.hardlinks_linked.saturating_add(1);
        }
        if filesize > 0 {
            self.deferred_file_modes.remove(first_path);
            if (first_meta.mode() & 0o200) == 0 {
                fs::set_permissions(target_path, fs::Permissions::from_mode(perm_mode | 0o200))
                    .map_err(|e| {
                        OptionA2Error::Io(format!("chmod {}: {e}", target_path.display()))
                    })?;
            }
            let out_f = OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(target_path)
                .map_err(|e| {
                    OptionA2Error::Io(format!("open hardlink {}: {e}", target_path.display()))
                })?;
            self.stream_payload_into_file(
                reader,
                out_f,
                FileStreamSpec {
                    target_path,
                    filesize,
                    desired_mode: perm_mode,
                    force_chmod: true,
                },
                progress,
            )?;
        }
        self.extracted_files = self.extracted_files.saturating_add(1);
        progress.emit_midstream();
        Ok(())
    }

    fn finish_disk<F: FnMut(u64, u64)>(&mut self, progress: &mut ProgressTracker<'_, F>) {
        if let Some(p) = self.pacer.as_mut() {
            p.finish_with_progress(|_pending| {
                progress.emit_midstream();
            });
        }
        for (file_path, mode) in std::mem::take(&mut self.deferred_file_modes) {
            let _ = fs::set_permissions(&file_path, fs::Permissions::from_mode(mode));
        }
        for (dir_path, mode) in std::mem::take(&mut self.deferred_dir_modes)
            .into_iter()
            .rev()
        {
            let _ = fs::set_permissions(&dir_path, fs::Permissions::from_mode(mode));
        }
    }
}

pub(super) enum CpioSink<'a> {
    Disk(DiskExtractor<'a>),
    VerifyOnly(VerifySink),
}

impl CpioSink<'_> {
    pub(super) fn on_trailer(&mut self) {
        match self {
            Self::Disk(d) => d.hardlinks.clear(),
            Self::VerifyOnly(v) => v.hardlinks.clear(),
        }
    }

    pub(super) fn apply_entry<R: Read, F: FnMut(u64, u64)>(
        &mut self,
        reader: &mut BoundedCpioReader<'_, R>,
        hdr: &CpioHeader,
        raw_name: &str,
        progress: &mut ProgressTracker<'_, F>,
    ) -> Result<(), OptionA2Error> {
        let rel = validate_extract_relpath(raw_name)?;
        let ftype = hdr.mode & S_IFMT;
        if rel.as_os_str().is_empty() {
            if ftype != S_IFDIR || hdr.filesize != 0 {
                return Err(OptionA2Error::InvalidInput(format!(
                    "CPIO root entry `{raw_name}` must be an empty directory"
                )));
            }
            return Ok(());
        }
        match ftype {
            S_IFDIR => {
                if hdr.filesize != 0 {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "CPIO directory `{raw_name}` has non-zero payload size {}",
                        hdr.filesize
                    )));
                }
                match self {
                    Self::Disk(d) => {
                        ensure_verified_parent_dir(d.dst_dir, &rel, &mut d.verified_dirs)?;
                        let target_path = d.dst_dir.join(&rel);
                        d.extract_directory(&rel, target_path, hdr.mode & 0o777)?;
                    }
                    Self::VerifyOnly(v) => v.verify_directory(&rel)?,
                }
            }
            S_IFLNK => {
                if hdr.filesize == 0 || hdr.filesize > MAX_LONG_NAME_BYTES as u64 {
                    return Err(OptionA2Error::InvalidInput(format!(
                        "CPIO symlink `{raw_name}` target length {} out of bounds",
                        hdr.filesize
                    )));
                }
                let mut raw_target = vec![0u8; hdr.filesize as usize];
                reader.read_exact_required(&mut raw_target, "symlink target")?;
                reader.skip_align4(hdr.filesize as usize)?;
                let target_str = std::str::from_utf8(&raw_target).map_err(|_| {
                    OptionA2Error::InvalidInput(format!(
                        "non-UTF-8 CPIO symlink target for `{raw_name}`"
                    ))
                })?;
                validate_symlink_for_policy(&rel, target_str, TarTreePolicy::OsRootfs)?;
                match self {
                    Self::Disk(d) => {
                        ensure_verified_parent_dir(d.dst_dir, &rel, &mut d.verified_dirs)?;
                        let target_path = d.dst_dir.join(&rel);
                        d.extract_symlink(&rel, &target_path, target_str)?;
                    }
                    Self::VerifyOnly(v) => v.verify_symlink(&rel)?,
                }
            }
            S_IFREG => match self {
                Self::Disk(d) => {
                    ensure_verified_parent_dir(d.dst_dir, &rel, &mut d.verified_dirs)?;
                    let target_path = d.dst_dir.join(&rel);
                    d.extract_regular_file(reader, hdr, &rel, target_path, progress)?;
                }
                Self::VerifyOnly(v) => v.verify_regular_file(reader, hdr, rel)?,
            },
            S_IFCHR if is_allowed_benign_dev_node(&rel, hdr) => match self {
                Self::Disk(d) => ensure_verified_parent_dir(d.dst_dir, &rel, &mut d.verified_dirs)?,
                Self::VerifyOnly(v) => v.ensure_virtual_parent_dirs(&rel)?,
            },
            _ => {
                return Err(OptionA2Error::InvalidInput(format!(
                    "refusing unsupported CPIO entry `{raw_name}` (mode=0o{:o}, rdev={}:{})",
                    hdr.mode, hdr.rdevmajor, hdr.rdevminor
                )));
            }
        }
        Ok(())
    }

    pub(super) fn finish<F: FnMut(u64, u64)>(
        &mut self,
        progress: &mut ProgressTracker<'_, F>,
    ) -> (u64, u64, u64) {
        match self {
            Self::Disk(d) => {
                d.finish_disk(progress);
                (d.extracted_files, d.extracted_bytes, d.hardlinks_linked)
            }
            Self::VerifyOnly(v) => (v.extracted_files, v.extracted_bytes, v.hardlinks_linked),
        }
    }
}
