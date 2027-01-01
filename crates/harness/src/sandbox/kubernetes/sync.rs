//! Copies a workspace between the host and a pod.
//!
//! A pod runs on another machine, so the session's directory cannot be
//! mounted as the Docker driver mounts it. It is copied into the pod when
//! the session starts and copied back when it ends, as one tar stream each
//! way.
//!
//! What comes back was written by the model. It is unpacked entry by entry:
//! only files, directories and links, never through a link that leads out
//! of the workspace, and never to a path with `..` in it. A file the
//! session removed is removed on the host only when this driver copied it
//! in itself.

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};

use tar::{Archive, Builder, EntryType, HeaderMode};

/// What was copied into a pod, as paths under the workspace.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Files and links.
    pub files: BTreeSet<PathBuf>,
    pub dirs: BTreeSet<PathBuf>,
}

/// What came back from a pod.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Unpacked {
    /// Every path the archive named, under the workspace.
    pub seen: BTreeSet<PathBuf>,
    /// Entries that were not written, each with the reason.
    pub skipped: Vec<String>,
}

/// Writes everything under `root` to `out` as a tar stream. Links are
/// written as links, not as what they point at. Sockets, pipes and devices
/// are left out.
pub fn pack(root: &Path, out: impl Write) -> io::Result<Manifest> {
    let mut builder = Builder::new(out);
    builder.follow_symlinks(false);
    builder.mode(HeaderMode::Complete);
    let mut manifest = Manifest::default();
    let mut waiting = vec![PathBuf::new()];
    while let Some(relative) = waiting.pop() {
        let mut entries: Vec<_> = fs::read_dir(root.join(&relative))?.collect::<io::Result<_>>()?;
        entries.sort_by_key(|entry| entry.file_name());
        for entry in entries {
            let path = relative.join(entry.file_name());
            let kind = entry.file_type()?;
            if kind.is_dir() {
                builder.append_dir(&path, entry.path())?;
                manifest.dirs.insert(path.clone());
                waiting.push(path);
            } else if kind.is_file() || kind.is_symlink() {
                builder.append_path_with_name(entry.path(), &path)?;
                manifest.files.insert(path);
            }
        }
    }
    builder.into_inner()?.flush()?;
    Ok(manifest)
}

/// A path from an archive as a path under the workspace. `None` when it
/// has a `..` or starts at the root.
fn inside(path: &Path) -> Option<PathBuf> {
    let mut clean = PathBuf::new();
    for part in path.components() {
        match part {
            Component::Normal(name) => clean.push(name),
            Component::CurDir => {}
            _ => return None,
        }
    }
    Some(clean)
}

/// Unpacks a tar stream from a pod into `root`.
///
/// An entry that cannot be written is left out and named in the answer;
/// the rest is still unpacked. An error is returned only when the stream
/// itself cannot be read.
pub fn unpack(reader: impl Read, root: &Path) -> io::Result<Unpacked> {
    let mut archive = Archive::new(reader);
    let mut unpacked = Unpacked::default();
    for entry in archive.entries()? {
        let mut entry = entry?;
        let named = entry.path()?.into_owned();
        let Some(path) = inside(&named) else {
            unpacked
                .skipped
                .push(format!("{}: leads out of the workspace", named.display()));
            continue;
        };
        if path.as_os_str().is_empty() {
            // The workspace directory itself.
            continue;
        }
        let kind = entry.header().entry_type();
        let wanted = matches!(
            kind,
            EntryType::Regular | EntryType::Directory | EntryType::Symlink | EntryType::Link
        );
        if !wanted {
            unpacked
                .skipped
                .push(format!("{}: not a file, directory or link", path.display()));
            continue;
        }
        entry.set_preserve_permissions(true);
        // The library refuses a path that passes through a link to
        // somewhere outside `root`, and a hard link to a file outside it.
        match entry.unpack_in(root) {
            Ok(true) => {
                unpacked.seen.insert(path);
            }
            Ok(false) => unpacked
                .skipped
                .push(format!("{}: leads out of the workspace", path.display())),
            Err(error) => unpacked
                .skipped
                .push(format!("{}: {error}", path.display())),
        }
    }
    Ok(unpacked)
}

/// Removes from `root` what was copied into the pod and did not come back:
/// the session removed it. Returns how many files went.
///
/// Only paths in `manifest` are touched, and only while their directory is
/// still inside `root` once every link is followed: the session may have
/// put a link where a directory was.
pub fn remove_gone(root: &Path, manifest: &Manifest, seen: &BTreeSet<PathBuf>) -> io::Result<u64> {
    let root = root.canonicalize()?;
    let still_inside = |path: &Path| {
        path.parent()
            .and_then(|parent| root.join(parent).canonicalize().ok())
            .is_some_and(|parent| parent.starts_with(&root))
    };
    let mut removed = 0;
    for file in manifest.files.difference(seen) {
        if still_inside(file) && fs::remove_file(root.join(file)).is_ok() {
            removed += 1;
        }
    }
    // Deepest first. A directory that still holds something stays.
    for dir in manifest
        .dirs
        .iter()
        .rev()
        .filter(|dir| !seen.contains(*dir))
    {
        let path = root.join(dir);
        let real_dir = fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_dir());
        if real_dir && still_inside(dir) {
            let _ = fs::remove_dir(path);
        }
    }
    Ok(removed)
}
