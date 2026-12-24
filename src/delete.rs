//! Deleting files and folders, and keeping the scanned tree in sync.
//!
//! After a delete we don't rescan everything: we take the entry out of its
//! folder and subtract its sizes from every folder above it. If a delete
//! only partly worked (say, a protected file inside), we rescan just that
//! one entry so the numbers stay true.
//!
//! Folders are removed by `remove_tree`, which never crosses into another
//! mounted filesystem.

use std::collections::HashMap;
use std::fs;
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use crate::mounts::{self, MountTable};
use crate::scan::{self, Entry, Kind, Progress, ScanOptions};
use crate::tree;

/// What a delete did, for the status message.
pub struct Outcome {
    /// Bytes on disk that left the tree.
    pub gone: u64,
    /// The part of `gone` that was shared with snapshots or copies, and
    /// stays on disk for them.
    pub shared: u64,
    /// Set when something could not be removed.
    pub error: Option<io::Error>,
}

/// Deletes the child at `index` of the folder reached through `trail`
/// (child indexes from `root` down, see app.rs), on disk and in the tree.
/// Pass the same `links` for every delete of a batch.
pub fn delete(
    root: &mut Entry,
    trail: &[usize],
    dir_path: &Path,
    index: usize,
    opts: &ScanOptions,
    links: &mut Links,
) -> Outcome {
    // Copy out what we need, so the tree is free to change afterwards.
    let (name, kind, before, shared_before) = {
        let entry = &tree::folder_mut(root, trail).children[index];
        (entry.name.clone(), entry.kind, entry.disk, entry.shared)
    };
    let path = dir_path.join(&name);

    let result = match kind {
        Kind::Dir => remove_tree(&path, &MountTable::load(), links),
        _ => remove_file(&path, links),
    };
    match result {
        Ok(()) => {
            tree::remove_child(root, trail, index);
            Outcome {
                gone: before,
                shared: shared_before,
                error: None,
            }
        }
        // Something is left (permissions, files in use...). Look again at
        // just this entry to learn what survived.
        Err(error) => {
            let (gone, shared) = match rescan(&path, &name, opts) {
                Some(survivor) => {
                    let (after, shared_after) = (survivor.disk, survivor.shared);
                    tree::replace_child(root, trail, index, survivor);
                    (
                        before.saturating_sub(after),
                        shared_before.saturating_sub(shared_after),
                    )
                }
                None => {
                    // It is gone after all.
                    tree::remove_child(root, trail, index);
                    (before, shared_before)
                }
            };
            Outcome {
                gone,
                shared: shared.min(gone),
                error: Some(error),
            }
        }
    }
}

/// Files with several hard links met while deleting. Their data is only
/// freed when the last link goes.
#[derive(Default)]
pub struct Links {
    /// (device, inode) -> (bytes on disk, links left outside).
    left: HashMap<(u64, u64), (u64, u64)>,
}

impl Links {
    /// Call after a link was removed, with what `stat` said before that.
    fn removed(&mut self, meta: &fs::Metadata) {
        if meta.nlink() > 1 || self.left.contains_key(&(meta.dev(), meta.ino())) {
            self.left.insert(
                (meta.dev(), meta.ino()),
                (meta.blocks() * 512, meta.nlink() - 1),
            );
        }
    }

    /// Bytes that stay on disk because a link outside what was deleted is left.
    pub fn still_used(&self) -> u64 {
        self.left
            .values()
            .filter(|(_, links)| *links > 0)
            .map(|(bytes, _)| bytes)
            .sum()
    }
}

/// Removes one file, or a symlink itself (never what it points to).
fn remove_file(path: &Path, links: &mut Links) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    fs::remove_file(path)?;
    links.removed(&meta);
    Ok(())
}

/// Removes a folder and everything in it, like `rm -rf`, with two
/// differences from `std::fs::remove_dir_all`:
///
/// - it keeps going after an error, so everything that *can* go, goes,
///   and reports the first error at the end;
/// - it never enters a mount point, so deleting a folder that has a USB
///   drive mounted inside cannot wipe that drive.
fn remove_tree(path: &Path, mounts: &MountTable, links: &mut Links) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() {
        return remove_file(path, links);
    }
    // The table catches old kernels, the kernel catches drives mounted
    // after the table was read.
    if mounts.at(path).is_some() || mounts::is_mount_root(path) == Some(true) {
        return Err(io::Error::other(format!(
            "{} is a mount point, left untouched",
            path.display()
        )));
    }
    let mut first_error = None;
    for item in fs::read_dir(path)? {
        let result = item.and_then(|item| remove_tree(&item.path(), mounts, links));
        if let Err(e) = result {
            first_error.get_or_insert(e);
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => fs::remove_dir(path),
    }
}

fn rescan(path: &Path, name: &std::ffi::OsStr, opts: &ScanOptions) -> Option<Entry> {
    let progress = Progress::default();
    let mut entry = scan::scan(path, opts.clone(), &progress).ok()??;
    crate::owners::assign(&mut entry, path);
    entry.name = name.to_owned();
    Some(entry)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deletes_real_files_and_folders() {
        let base = std::env::temp_dir().join(format!("nudu-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("keep")).unwrap();
        fs::create_dir_all(base.join("junk/deep")).unwrap();
        fs::write(base.join("junk/deep/file"), vec![0u8; 50_000]).unwrap();
        fs::write(base.join("keep/file"), vec![0u8; 10_000]).unwrap();

        let opts = ScanOptions {
            one_filesystem: true,
            include: Vec::new(),
            extents: true,
        };
        let progress = Progress::default();
        let mut root = scan::scan(&base, opts.clone(), &progress).unwrap().unwrap();
        let junk = root.children.iter().position(|c| c.name == "junk").unwrap();
        let junk_size = root.children[junk].disk;
        let total = root.disk;

        let outcome = delete(&mut root, &[], &base, junk, &opts, &mut Links::default());
        assert!(outcome.error.is_none());
        assert_eq!(outcome.gone, junk_size);
        assert_eq!(root.disk, total - junk_size);
        assert!(!base.join("junk").exists());
        assert!(base.join("keep/file").exists());

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn hard_linked_data_is_only_freed_with_its_last_link() {
        let base = std::env::temp_dir().join(format!("nudu-links-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("a")).unwrap();
        fs::create_dir_all(base.join("b")).unwrap();
        fs::write(base.join("a/one"), vec![1u8; 40_000]).unwrap();
        fs::hard_link(base.join("a/one"), base.join("a/two")).unwrap();
        fs::hard_link(base.join("a/one"), base.join("b/three")).unwrap();
        let data = fs::metadata(base.join("a/one")).unwrap().blocks() * 512;

        // Both links in `a` go, the one in `b` keeps the data alive.
        let mut links = Links::default();
        remove_tree(&base.join("a"), &MountTable::default(), &mut links).unwrap();
        assert_eq!(links.still_used(), data);

        // The last link frees it, also in the same batch.
        remove_tree(&base.join("b"), &MountTable::default(), &mut links).unwrap();
        assert_eq!(links.still_used(), 0);

        fs::remove_dir_all(&base).unwrap();
    }
}
