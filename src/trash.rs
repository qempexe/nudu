//! Moving things to the Trash instead of deleting them.
//!
//! Follows the freedesktop.org Trash specification, so whatever nudu puts
//! there shows up in Nautilus, Dolphin or `gio trash`, and can be restored
//! from them. A trash folder holds two folders:
//!
//! ```text
//! Trash/files/report.pdf              the thing itself, moved here
//! Trash/info/report.pdf.trashinfo     where it came from, and when
//! ```
//!
//! nudu only ever *renames* into the Trash, which is instant and can't
//! fail halfway. A rename can't leave its filesystem, so other drives use
//! their own trash folder: `.Trash-1000` at the top of the drive.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::os::unix::fs::{DirBuilderExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::mounts::{self, MountTable};

/// Moves `path` to the Trash and returns where it is now.
pub fn put(path: &Path, mounts: &MountTable) -> io::Result<PathBuf> {
    if mounts.any_inside(path) || mounts::is_mount_root(path) == Some(true) {
        return Err(io::Error::other("a drive is mounted in it"));
    }
    let dev = fs::symlink_metadata(path)?.dev();

    // The Trash in the home folder, for everything on the same filesystem.
    let home = home_trash();
    if let Some(trash) = &home
        && let Some(data) = trash.parent()
        && fs::metadata(data).is_ok_and(|m| m.dev() == dev)
    {
        return put_in(path, trash, path);
    }

    // Any other drive: a trash folder at its top, with paths relative to it.
    let top = mounts
        .containing(path)
        .map(|m| m.point.clone())
        .ok_or_else(|| io::Error::other("can't tell which drive it is on"))?;
    let trash = top.join(format!(".Trash-{}", rustix::process::getuid().as_raw()));
    let relative = path.strip_prefix(&top).unwrap_or(path);
    put_in(path, &trash, relative)
}

/// `~/.local/share/Trash`, or its place under `$XDG_DATA_HOME`.
fn home_trash() -> Option<PathBuf> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| crate::privilege::user_home().map(|home| home.join(".local/share")))?;
    // Resolved, because the paths nudu compares it with are resolved too.
    Some(data.canonicalize().unwrap_or(data).join("Trash"))
}

/// Moves `path` into `trash`. `original` is the path to write down for
/// restoring: absolute for the home trash, relative on other drives.
fn put_in(path: &Path, trash: &Path, original: &Path) -> io::Result<PathBuf> {
    if path.starts_with(trash) {
        return Err(io::Error::other(
            "it is already in the Trash, d deletes it for good",
        ));
    }
    if trash.starts_with(path) {
        return Err(io::Error::other("the Trash itself is in it"));
    }
    let (files, info) = (trash.join("files"), trash.join("info"));
    for dir in [trash, &files, &info] {
        private_dir(dir)?;
    }

    let name = path
        .file_name()
        .ok_or_else(|| io::Error::other("it has no name"))?;
    let base = shorten(name.as_bytes());
    for n in 1u32..10_000 {
        // `report.pdf`, then `report.pdf.2`, `report.pdf.3`...
        let mut name = base.to_vec();
        if n > 1 {
            name.extend(format!(".{n}").bytes());
        }
        let target = files.join(OsString::from_vec(name.clone()));
        if fs::symlink_metadata(&target).is_ok() {
            continue;
        }
        name.extend(b".trashinfo");
        let note = info.join(OsString::from_vec(name));
        // create_new: fails if the name is taken, so two programs using the
        // Trash at the same moment can never get the same one.
        let mut file = match fs::File::create_new(&note) {
            Ok(file) => file,
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        };
        let moved = file
            .write_all(trash_info(original, &local_time()).as_bytes())
            .and_then(|()| fs::rename(path, &target));
        return match moved {
            Ok(()) => Ok(target),
            Err(e) => {
                // Nothing moved: don't leave a note about it behind.
                let _ = fs::remove_file(&note);
                Err(e)
            }
        };
    }
    Err(io::Error::other(
        "the Trash has too many files of that name",
    ))
}

/// Creates a folder only the user can open, or checks the one that exists:
/// on a shared drive somebody else could have put a link in its place.
fn private_dir(dir: &Path) -> io::Result<()> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    let meta = fs::symlink_metadata(dir)?;
    if meta.is_dir() && meta.uid() == rustix::process::geteuid().as_raw() {
        Ok(())
    } else {
        Err(io::Error::other(format!(
            "{} is not your own folder",
            dir.display()
        )))
    }
}

/// File names can be 255 bytes; leave room for `.9999.trashinfo`.
fn shorten(name: &[u8]) -> &[u8] {
    let mut end = name.len().min(240);
    // Don't cut a UTF-8 character in half.
    while end < name.len() && end > 0 && name[end] & 0xC0 == 0x80 {
        end -= 1;
    }
    &name[..end]
}

fn trash_info(original: &Path, when: &str) -> String {
    format!(
        "[Trash Info]\nPath={}\nDeletionDate={when}\n",
        percent_encode(original.as_os_str().as_bytes())
    )
}

/// Encodes a path like in a URL: `my file` becomes `my%20file`.
fn percent_encode(path: &[u8]) -> String {
    let mut out = String::with_capacity(path.len());
    for &b in path {
        if b.is_ascii_alphanumeric() || b"/-_.~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// The local date and time, like `2026-12-24T20:15:00`.
fn local_time() -> String {
    let now = crate::age::clock() as libc::time_t;
    // SAFETY: `tm` is plain numbers and a pointer, for which all zeroes is a
    // valid value. localtime_r only writes to it, and both pointers are
    // valid for the whole call.
    let tm = unsafe {
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        tm
    };
    format!(
        "{:04}-{:02}-{:02}T{:02}:{:02}:{:02}",
        tm.tm_year + 1900,
        tm.tm_mon + 1,
        tm.tm_mday,
        tm.tm_hour,
        tm.tm_min,
        tm.tm_sec
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn moves_files_with_a_note_to_restore_them() {
        let base = std::env::temp_dir().join(format!("nudu-trash-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("docs")).unwrap();
        let trash = base.join("Trash");
        let file = base.join("docs/my file.txt");

        fs::write(&file, "one").unwrap();
        let first = put_in(&file, &trash, &file).unwrap();
        assert_eq!(first, trash.join("files/my file.txt"));
        assert!(!file.exists());
        let note = fs::read_to_string(trash.join("info/my file.txt.trashinfo")).unwrap();
        assert!(note.starts_with("[Trash Info]\nPath=/"));
        assert!(note.contains("/docs/my%20file.txt\nDeletionDate=20"));

        // The same name again must not replace the first one.
        fs::write(&file, "two").unwrap();
        let second = put_in(&file, &trash, &file).unwrap();
        assert_eq!(second, trash.join("files/my file.txt.2"));
        assert_eq!(fs::read_to_string(&first).unwrap(), "one");
        assert_eq!(fs::read_to_string(&second).unwrap(), "two");

        // Not from the Trash into the Trash, and not the Trash itself.
        assert!(put_in(&first, &trash, &first).is_err());
        assert!(put_in(&base, &trash, &base).is_err());
        assert!(first.exists());

        // A move that fails leaves no note behind.
        assert!(put_in(&base.join("nope"), &trash, Path::new("nope")).is_err());
        assert!(!trash.join("info/nope.trashinfo").exists());

        fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn long_names_are_cut_between_characters() {
        assert_eq!(shorten(b"short.txt"), b"short.txt");
        let long = "é".repeat(127); // 254 bytes
        let cut = shorten(long.as_bytes());
        assert_eq!(cut.len(), 240);
        let odd = format!("x{long}");
        assert!(std::str::from_utf8(shorten(odd.as_bytes())).is_ok());
    }
}
