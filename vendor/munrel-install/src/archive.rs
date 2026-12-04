// SPDX-License-Identifier: AGPL-3.0-only OR LicenseRef-Munrel-Commercial
//! Archive extraction with a hard containment guarantee.
//!
//! Every entry path is re-derived from scratch and validated before a single
//! byte is written: absolute paths, `..` components and Windows prefixes are
//! refused, the *parent directory* of every entry is canonicalized and checked
//! against the destination root once it exists, and the refusal fails the
//! whole step (a "zip slip" archive never gets a partial install committed,
//! because the commit directory is thrown away on error).
//!
//! **Links are refused outright.** A symlink or hard link inside an archive
//! has no legitimate use in an installable resource, and it is the one entry kind
//! that can turn a later, perfectly valid entry into a write outside the
//! destination: `a/x -> ..` followed by `a/x/y` writes `y` next to the root.
//! Rather than reason about the ordering, the extractor fails on the link.
//! After the extraction the whole tree is walked with `symlink_metadata` and
//! any link found — however it got there — fails the step too.
//!
//! Extraction is bounded: [`ArchiveLimits`] caps the entry count and the total
//! decompressed size (a "zip bomb" cannot fill the disk), and a zip that
//! declares more uncompressed bytes than the volume has free is refused
//! before the first entry.
//!
//! Extraction is CPU- and IO-bound, so it always runs on `spawn_blocking`,
//! polling the installation's cancellation token between entries.

use std::io::Read;
use std::path::{Component, Path, PathBuf};

use tokio_util::sync::CancellationToken;

use crate::{paths, ArchiveFormat, InstallError};

/// Callback receiving the intra-step percentage, when the entry count is
/// known up-front (zip). Tar streams do not know their length.
pub(crate) type EntryProgress = Box<dyn Fn(f32) + Send + 'static>;

/// What a single extraction is allowed to cost.
///
/// Both bounds exist to stop a malicious archive, not to constrain a real
/// one: a typical resource is a few gigabytes in a few thousand files, well
/// below either limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ArchiveLimits {
    /// Entries read before the extraction is abandoned.
    pub max_entries: usize,
    /// Decompressed bytes written before the extraction is abandoned.
    pub max_total_bytes: u64,
}

impl ArchiveLimits {
    pub const DEFAULT_MAX_ENTRIES: usize = 200_000;
    pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024 * 1024;
}

impl Default for ArchiveLimits {
    fn default() -> Self {
        Self {
            max_entries: Self::DEFAULT_MAX_ENTRIES,
            max_total_bytes: Self::DEFAULT_MAX_TOTAL_BYTES,
        }
    }
}

// ---------------------------------------------------------------------------
// Format detection
// ---------------------------------------------------------------------------

/// The format an archive's first bytes actually declare.
fn magic_format(path: &Path) -> Option<ArchiveFormat> {
    let mut file = std::fs::File::open(path).ok()?;
    // 257 + 5 covers the `ustar` magic, which lives at offset 257.
    let mut head = [0u8; 262];
    let mut filled = 0usize;
    while filled < head.len() {
        match file.read(&mut head[filled..]) {
            Ok(0) => break,
            Ok(read) => filled += read,
            Err(_) => return None,
        }
    }
    if filled >= 4 && &head[..4] == b"PK\x03\x04" {
        return Some(ArchiveFormat::Zip);
    }
    if filled >= 2 && head[0] == 0x1f && head[1] == 0x8b {
        return Some(ArchiveFormat::TarGz);
    }
    if filled >= 262 && &head[257..262] == b"ustar" {
        return Some(ArchiveFormat::Tar);
    }
    None
}

/// Resolve the format from the file's own bytes.
///
/// [`ArchiveFormat::Auto`] is decided by the magic bytes alone — a file name
/// is attacker-controlled data in a catalog row, the first bytes of the file
/// are not. When the descriptor *declares* a format, the magic must agree:
/// a "`Zip`" that is really a gzip stream means the row and the bytes come
/// from different places, and that is a failure, not something to work around.
pub(crate) fn resolve_format(
    format: ArchiveFormat,
    path: &Path,
) -> Result<ArchiveFormat, InstallError> {
    let magic = magic_format(path);
    if format == ArchiveFormat::Auto {
        return magic.ok_or_else(|| {
            InstallError::Archive(format!(
                "cannot recognize '{}' as a zip, tar or tar.gz archive",
                path.display()
            ))
        });
    }
    match magic {
        // A `.tar.gz` declared as `TarGz` reads as gzip; a plain `.tar`
        // declared as `Tar` reads as ustar. Anything else is a mismatch.
        Some(found) if found == format => Ok(format),
        Some(found) => Err(InstallError::Archive(format!(
            "'{}' declares the format {format:?} but its bytes are {found:?}",
            path.display()
        ))),
        // Some legitimate tars (GNU old-style, empty archives) carry no
        // recognizable magic; only refuse when the bytes say something else.
        None => Ok(format),
    }
}

// ---------------------------------------------------------------------------
// Entry paths
// ---------------------------------------------------------------------------

/// Validate an archive entry path and apply `strip_components`.
///
/// `Ok(None)` = the entry is entirely consumed by the strip (the archive's
/// own root directory, typically) and must be skipped.
fn sanitize_entry(raw: &Path, strip: u32) -> Result<Option<PathBuf>, InstallError> {
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for component in raw.components() {
        match component {
            Component::Normal(part) => {
                if part.to_str().is_some_and(|s| s.contains('\\')) {
                    return Err(InstallError::Archive(format!(
                        "archive entry '{}' contains a backslash",
                        raw.display()
                    )));
                }
                parts.push(part);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(InstallError::Archive(format!(
                    "archive entry '{}' escapes the destination",
                    raw.display()
                )))
            }
        }
    }
    let strip = strip as usize;
    if parts.len() <= strip {
        return Ok(None);
    }
    let mut out = PathBuf::new();
    for part in &parts[strip..] {
        out.push(part);
    }
    Ok(Some(out))
}

/// Create the parent directory of `out` and prove it is still inside `root`.
///
/// This is the check `sanitize_entry` cannot do: a lexically clean entry can
/// still land outside the destination when one of its ancestors is a symlink.
/// `root` is canonicalized here (it always exists — the extractor creates it
/// first), and so is the parent, once `create_dir_all` has produced it.
fn prepare_parent(root: &Path, out: &Path) -> Result<(), InstallError> {
    let Some(parent) = out.parent() else {
        return Ok(());
    };
    std::fs::create_dir_all(parent)
        .map_err(|e| InstallError::Archive(format!("create {}: {e}", parent.display())))?;
    paths::ensure_inside(root, parent).map_err(|_| {
        InstallError::Archive(format!(
            "archive entry '{}' resolves outside the destination",
            out.display()
        ))
    })
}

fn link_entry_refused(raw: &Path) -> InstallError {
    InstallError::Archive(format!(
        "archive entry '{}' is a symbolic or hard link; links are not allowed in an installable \
         archive",
        raw.display()
    ))
}

fn cancelled() -> InstallError {
    InstallError::Cancelled
}

/// Refuse a tree containing any symlink, whatever produced it.
fn assert_no_links(root: &Path) -> Result<(), InstallError> {
    fn walk(path: &Path) -> Result<(), InstallError> {
        let meta = std::fs::symlink_metadata(path)
            .map_err(|e| InstallError::Archive(format!("stat {}: {e}", path.display())))?;
        if meta.file_type().is_symlink() {
            return Err(InstallError::Archive(format!(
                "the extracted tree contains a symbolic link at '{}'",
                path.display()
            )));
        }
        if meta.is_dir() {
            let entries = std::fs::read_dir(path)
                .map_err(|e| InstallError::Archive(format!("read {}: {e}", path.display())))?;
            for entry in entries {
                let entry =
                    entry.map_err(|e| InstallError::Archive(format!("read an entry: {e}")))?;
                walk(&entry.path())?;
            }
        }
        Ok(())
    }
    walk(root)
}

// ---------------------------------------------------------------------------
// Modes
// ---------------------------------------------------------------------------

/// Apply an archive's mode, masked to something a resource may legitimately
/// need: owner read/write, and the execute bit shared with group and other
/// when the archive marked the entry executable. **Group and other write bits
/// are never honoured** — an installed resource that anyone on the machine can
/// rewrite is a code-execution primitive, not a feature of the archive.
#[cfg(unix)]
fn apply_mode(path: &Path, mode: Option<u32>) {
    use std::os::unix::fs::PermissionsExt;
    let Some(mode) = mode else { return };
    let executable = mode & 0o111 != 0;
    let masked = if executable { 0o755 } else { 0o644 };
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(masked));
}

#[cfg(not(unix))]
fn apply_mode(_path: &Path, _mode: Option<u32>) {}

#[cfg(unix)]
fn apply_dir_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755));
}

#[cfg(not(unix))]
fn apply_dir_mode(_path: &Path) {}

// ---------------------------------------------------------------------------
// Budgets
// ---------------------------------------------------------------------------

/// Running totals, so one bomb cannot exhaust the disk before we notice.
struct Budget {
    limits: ArchiveLimits,
    entries: usize,
    bytes: u64,
}

impl Budget {
    fn new(limits: ArchiveLimits) -> Self {
        Self {
            limits,
            entries: 0,
            bytes: 0,
        }
    }

    fn entry(&mut self) -> Result<(), InstallError> {
        self.entries += 1;
        if self.entries > self.limits.max_entries {
            return Err(InstallError::Archive(format!(
                "the archive has more than {} entries",
                self.limits.max_entries
            )));
        }
        Ok(())
    }

    fn written(&mut self, bytes: u64) -> Result<(), InstallError> {
        self.bytes = self.bytes.saturating_add(bytes);
        if self.bytes > self.limits.max_total_bytes {
            return Err(InstallError::Archive(format!(
                "the archive decompresses to more than {} bytes",
                self.limits.max_total_bytes
            )));
        }
        Ok(())
    }
}

/// Copy an entry's bytes, counting them against the budget as they land.
fn copy_bounded<R: Read>(
    reader: &mut R,
    out: &Path,
    budget: &mut Budget,
) -> Result<(), InstallError> {
    // `create_new`: the destination tree was wiped before extraction, so an
    // entry landing on an existing path is either a duplicate archive entry
    // or a symlink planted at the leaf — both refused rather than written
    // through.
    let mut target = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(|e| InstallError::Archive(format!("create {}: {e}", out.display())))?;
    let mut buffer = vec![0u8; 64 * 1024];
    loop {
        let read = reader
            .read(&mut buffer)
            .map_err(|e| InstallError::Archive(format!("read {}: {e}", out.display())))?;
        if read == 0 {
            break;
        }
        budget.written(read as u64)?;
        std::io::Write::write_all(&mut target, &buffer[..read])
            .map_err(|e| InstallError::Archive(format!("write {}: {e}", out.display())))?;
    }
    Ok(())
}

/// Refuse before the first entry when the volume provably cannot hold the
/// archive's own declared uncompressed size.
fn preflight_space(into: &Path, needed: u64) -> Result<(), InstallError> {
    if needed == 0 {
        return Ok(());
    }
    let probe = paths::canonical_existing_ancestor(into).unwrap_or_else(|| into.to_path_buf());
    // A volume that cannot answer is not a reason to refuse the extraction.
    let Ok(available) = fs4::available_space(&probe) else {
        return Ok(());
    };
    if available < needed {
        return Err(InstallError::Archive(format!(
            "insufficient disk space: {needed} bytes needed, {available} available at {}",
            probe.display()
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Zip
// ---------------------------------------------------------------------------

fn extract_zip_blocking(
    archive: &Path,
    into: &Path,
    strip: u32,
    limits: ArchiveLimits,
    cancel: &CancellationToken,
    progress: &EntryProgress,
) -> Result<(), InstallError> {
    let file = std::fs::File::open(archive)
        .map_err(|e| InstallError::Archive(format!("open {}: {e}", archive.display())))?;
    let mut zip = zip::ZipArchive::new(std::io::BufReader::new(file))
        .map_err(|e| InstallError::Archive(format!("read {}: {e}", archive.display())))?;
    let count = zip.len();
    if count > limits.max_entries {
        return Err(InstallError::Archive(format!(
            "the archive has {count} entries, more than the {} allowed",
            limits.max_entries
        )));
    }
    std::fs::create_dir_all(into)
        .map_err(|e| InstallError::Archive(format!("create {}: {e}", into.display())))?;

    // The central directory declares every entry's uncompressed size, so a
    // zip is the one format whose cost is knowable before extracting it.
    let declared: u64 = (0..count)
        .filter_map(|index| zip.by_index_raw(index).ok().map(|e| e.size()))
        .fold(0u64, |total, size| total.saturating_add(size));
    if declared > limits.max_total_bytes {
        return Err(InstallError::Archive(format!(
            "the archive declares {declared} decompressed bytes, more than the {} allowed",
            limits.max_total_bytes
        )));
    }
    preflight_space(into, declared)?;

    let root = into
        .canonicalize()
        .map_err(|e| InstallError::Archive(format!("canonicalize {}: {e}", into.display())))?;
    let mut budget = Budget::new(limits);

    for index in 0..count {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let mut entry = zip
            .by_index(index)
            .map_err(|e| InstallError::Archive(format!("entry {index}: {e}")))?;
        budget.entry()?;
        let raw = entry.enclosed_name().ok_or_else(|| {
            InstallError::Archive(format!(
                "archive entry '{}' escapes the destination",
                entry.name().as_deref().unwrap_or("<undecodable name>")
            ))
        })?;
        // A zip stores a symlink as a regular member whose unix mode carries
        // `S_IFLNK`. Extracting it as a file would be harmless, but the entry
        // has no business being in an installable archive either way.
        if entry
            .unix_mode()
            .is_some_and(|mode| mode & 0o170000 == 0o120000)
        {
            return Err(link_entry_refused(&raw));
        }
        let Some(relative) = sanitize_entry(&raw, strip)? else {
            continue;
        };
        let out = into.join(&relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&out)
                .map_err(|e| InstallError::Archive(format!("create {}: {e}", out.display())))?;
            paths::ensure_inside(&root, &out).map_err(|_| {
                InstallError::Archive(format!(
                    "archive entry '{}' resolves outside the destination",
                    raw.display()
                ))
            })?;
            apply_dir_mode(&out);
        } else {
            prepare_parent(&root, &out)?;
            copy_bounded(&mut entry, &out, &mut budget)?;
            apply_mode(&out, entry.unix_mode());
        }
        progress((index + 1) as f32 / count.max(1) as f32 * 100.0);
    }
    assert_no_links(&root)
}

// ---------------------------------------------------------------------------
// Tar
// ---------------------------------------------------------------------------

fn extract_tar_entries<R: std::io::Read>(
    reader: R,
    into: &Path,
    strip: u32,
    limits: ArchiveLimits,
    cancel: &CancellationToken,
) -> Result<(), InstallError> {
    let mut archive = tar::Archive::new(reader);
    archive.set_preserve_permissions(false);
    archive.set_unpack_xattrs(false);
    std::fs::create_dir_all(into)
        .map_err(|e| InstallError::Archive(format!("create {}: {e}", into.display())))?;
    let root = into
        .canonicalize()
        .map_err(|e| InstallError::Archive(format!("canonicalize {}: {e}", into.display())))?;
    let mut budget = Budget::new(limits);

    let entries = archive
        .entries()
        .map_err(|e| InstallError::Archive(format!("read entries: {e}")))?;
    for entry in entries {
        if cancel.is_cancelled() {
            return Err(cancelled());
        }
        let mut entry = entry.map_err(|e| InstallError::Archive(format!("read entry: {e}")))?;
        budget.entry()?;
        let raw = entry
            .path()
            .map_err(|e| InstallError::Archive(format!("entry path: {e}")))?
            .into_owned();
        let kind = entry.header().entry_type();

        // Refused before `sanitize_entry` so that even a link the strip would
        // have dropped is reported rather than silently skipped.
        if kind.is_symlink() || kind.is_hard_link() {
            return Err(link_entry_refused(&raw));
        }

        let Some(relative) = sanitize_entry(&raw, strip)? else {
            continue;
        };
        let out = into.join(&relative);
        let mode = entry.header().mode().ok();

        if kind.is_dir() {
            std::fs::create_dir_all(&out)
                .map_err(|e| InstallError::Archive(format!("create {}: {e}", out.display())))?;
            paths::ensure_inside(&root, &out).map_err(|_| {
                InstallError::Archive(format!(
                    "archive entry '{}' resolves outside the destination",
                    raw.display()
                ))
            })?;
            apply_dir_mode(&out);
            continue;
        }
        if !kind.is_file() {
            tracing::debug!(entry = %raw.display(), "skipping unsupported tar entry type");
            continue;
        }
        prepare_parent(&root, &out)?;
        copy_bounded(&mut entry, &out, &mut budget)?;
        apply_mode(&out, mode);
    }
    assert_no_links(&root)
}

fn extract_tar_blocking(
    archive: &Path,
    into: &Path,
    strip: u32,
    gzip: bool,
    limits: ArchiveLimits,
    cancel: &CancellationToken,
) -> Result<(), InstallError> {
    let file = std::fs::File::open(archive)
        .map_err(|e| InstallError::Archive(format!("open {}: {e}", archive.display())))?;
    let reader = std::io::BufReader::new(file);
    if gzip {
        extract_tar_entries(
            flate2::read::GzDecoder::new(reader),
            into,
            strip,
            limits,
            cancel,
        )
    } else {
        extract_tar_entries(reader, into, strip, limits, cancel)
    }
}

/// Unpack `archive` into `into`, dropping `strip_components` leading path
/// components from every entry.
pub(crate) async fn extract(
    archive: &Path,
    into: &Path,
    format: ArchiveFormat,
    strip_components: u32,
    cancel: CancellationToken,
    progress: EntryProgress,
) -> Result<(), InstallError> {
    let format = resolve_format(format, archive)?;
    let limits = ArchiveLimits::default();
    let (archive, into) = (archive.to_path_buf(), into.to_path_buf());
    tokio::task::spawn_blocking(move || match format {
        ArchiveFormat::Zip => extract_zip_blocking(
            &archive,
            &into,
            strip_components,
            limits,
            &cancel,
            &progress,
        ),
        ArchiveFormat::Tar => {
            extract_tar_blocking(&archive, &into, strip_components, false, limits, &cancel)
        }
        ArchiveFormat::TarGz => {
            extract_tar_blocking(&archive, &into, strip_components, true, limits, &cancel)
        }
        ArchiveFormat::Auto => Err(InstallError::Archive("unresolved archive format".into())),
    })
    .await
    .map_err(|e| InstallError::Archive(format!("extraction task failed: {e}")))?
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_tar(path: &Path, build: impl FnOnce(&mut tar::Builder<std::fs::File>)) {
        let file = std::fs::File::create(path).expect("create tar");
        let mut builder = tar::Builder::new(file);
        build(&mut builder);
        builder.finish().expect("finish tar");
    }

    #[test]
    fn the_format_comes_from_the_magic_bytes_not_the_file_name() {
        let tmp = tempfile::tempdir().unwrap();
        let tar = tmp.path().join("bundle.bin");
        write_tar(&tar, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_size(1);
            header.set_mode(0o644);
            header.set_cksum();
            b.append_data(&mut header, "a.txt", &b"x"[..]).unwrap();
        });
        // The extension says nothing; the bytes say `tar`.
        assert_eq!(
            resolve_format(ArchiveFormat::Auto, &tar).expect("auto"),
            ArchiveFormat::Tar
        );
        // A declared format that the bytes contradict is a failure.
        assert!(resolve_format(ArchiveFormat::Zip, &tar).is_err());
        assert!(resolve_format(ArchiveFormat::TarGz, &tar).is_err());
        assert_eq!(
            resolve_format(ArchiveFormat::Tar, &tar).expect("declared"),
            ArchiveFormat::Tar
        );

        let unknown = tmp.path().join("thing.zip");
        std::fs::write(&unknown, b"not an archive at all").unwrap();
        assert!(resolve_format(ArchiveFormat::Auto, &unknown).is_err());
    }

    #[test]
    fn sanitize_rejects_traversal_and_applies_strip_components() {
        assert_eq!(
            sanitize_entry(Path::new("root/sub/file.txt"), 1).expect("ok"),
            Some(PathBuf::from("sub/file.txt"))
        );
        assert_eq!(sanitize_entry(Path::new("root"), 1).expect("ok"), None);
        assert_eq!(
            sanitize_entry(Path::new("./a/./b"), 0).expect("ok"),
            Some(PathBuf::from("a/b"))
        );
        assert!(sanitize_entry(Path::new("../escape"), 0).is_err());
        assert!(sanitize_entry(Path::new("a/../../escape"), 0).is_err());
        assert!(sanitize_entry(Path::new("/etc/passwd"), 0).is_err());
    }

    /// `a/x -> ..` followed by `a/x/y`: the link makes a later, perfectly
    /// legal-looking entry write next to the destination instead of inside it.
    #[tokio::test]
    async fn a_tar_chaining_a_symlink_into_a_regular_file_fails_the_extraction() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("evil.tar");
        write_tar(&archive, |builder| {
            let mut link = tar::Header::new_gnu();
            link.set_size(0);
            link.set_mode(0o777);
            link.set_entry_type(tar::EntryType::Symlink);
            builder
                .append_link(&mut link, "a/x", "..")
                .expect("symlink entry");

            let payload = b"pwned";
            let mut file = tar::Header::new_gnu();
            file.set_size(payload.len() as u64);
            file.set_mode(0o644);
            file.set_cksum();
            builder
                .append_data(&mut file, "a/x/y", &payload[..])
                .expect("file entry");
        });

        let into = tmp.path().join("dest");
        let error = extract(
            &archive,
            &into,
            ArchiveFormat::Tar,
            0,
            CancellationToken::new(),
            Box::new(|_| {}),
        )
        .await
        .expect_err("the link entry must fail the extraction");
        assert!(
            matches!(&error, InstallError::Archive(message) if message.contains("link")),
            "unexpected error: {error}"
        );
        assert!(
            !tmp.path().join("y").exists(),
            "nothing may be written next to the destination"
        );
        assert!(!into.join("x").exists());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_pre_existing_symlink_in_the_destination_fails_the_post_walk() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("plain.tar");
        write_tar(&archive, |b| {
            let mut header = tar::Header::new_gnu();
            header.set_size(2);
            header.set_mode(0o644);
            header.set_cksum();
            b.append_data(&mut header, "ok.txt", &b"hi"[..]).unwrap();
        });
        let into = tmp.path().join("dest");
        std::fs::create_dir_all(&into).unwrap();
        std::os::unix::fs::symlink(tmp.path(), into.join("sneaky")).unwrap();

        let error = extract(
            &archive,
            &into,
            ArchiveFormat::Tar,
            0,
            CancellationToken::new(),
            Box::new(|_| {}),
        )
        .await
        .expect_err("a symlink anywhere in the tree fails the step");
        assert!(matches!(&error, InstallError::Archive(m) if m.contains("symbolic link")));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn extracted_modes_are_never_group_or_other_writable() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("modes.tar");
        write_tar(&archive, |b| {
            for (name, mode) in [("wide-open.txt", 0o777u32), ("data.bin", 0o666)] {
                let mut header = tar::Header::new_gnu();
                header.set_size(1);
                header.set_mode(mode);
                header.set_cksum();
                b.append_data(&mut header, name, &b"x"[..]).unwrap();
            }
        });
        let into = tmp.path().join("dest");
        extract(
            &archive,
            &into,
            ArchiveFormat::Tar,
            0,
            CancellationToken::new(),
            Box::new(|_| {}),
        )
        .await
        .expect("extract");

        let executable = std::fs::metadata(into.join("wide-open.txt"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        let data = std::fs::metadata(into.join("data.bin"))
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(executable, 0o755, "an executable stays owner-only writable");
        assert_eq!(data, 0o644);
    }

    #[tokio::test]
    async fn an_archive_over_the_entry_budget_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("many.tar");
        write_tar(&archive, |b| {
            for index in 0..12 {
                let mut header = tar::Header::new_gnu();
                header.set_size(1);
                header.set_mode(0o644);
                header.set_cksum();
                b.append_data(&mut header, format!("f{index}.txt"), &b"x"[..])
                    .unwrap();
            }
        });
        let into = tmp.path().join("dest");
        std::fs::create_dir_all(&into).unwrap();
        let error = extract_tar_blocking(
            &archive,
            &into,
            0,
            false,
            ArchiveLimits {
                max_entries: 5,
                max_total_bytes: ArchiveLimits::DEFAULT_MAX_TOTAL_BYTES,
            },
            &CancellationToken::new(),
        )
        .expect_err("the entry budget must stop it");
        assert!(matches!(&error, InstallError::Archive(m) if m.contains("entries")));
    }

    #[tokio::test]
    async fn an_archive_over_the_byte_budget_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let archive = tmp.path().join("big.tar");
        write_tar(&archive, |b| {
            let payload = vec![0u8; 4_096];
            let mut header = tar::Header::new_gnu();
            header.set_size(payload.len() as u64);
            header.set_mode(0o644);
            header.set_cksum();
            b.append_data(&mut header, "big.bin", &payload[..]).unwrap();
        });
        let into = tmp.path().join("dest");
        std::fs::create_dir_all(&into).unwrap();
        let error = extract_tar_blocking(
            &archive,
            &into,
            0,
            false,
            ArchiveLimits {
                max_entries: ArchiveLimits::DEFAULT_MAX_ENTRIES,
                max_total_bytes: 100,
            },
            &CancellationToken::new(),
        )
        .expect_err("the byte budget must stop it");
        assert!(matches!(&error, InstallError::Archive(m) if m.contains("decompresses")));
    }
}
