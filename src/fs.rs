//! File-system operations behind a trait so tests can inject failures.
//!
//! Only operations that change something count as steps for failure
//! injection; reads go straight to the real file system.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _, PermissionsExt as _, symlink};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// File-system access used by every command.
pub trait Fs {
    /// Creates a folder and its parents.
    ///
    /// # Errors
    /// Any I/O error.
    fn create_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Replaces `path` with `data` atomically (temporary file, `fsync`,
    /// rename). Keeps the permissions of an existing file.
    ///
    /// # Errors
    /// Any I/O error; `path` is then unchanged.
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()>;

    /// Points `link` at `target` atomically: a new symlink beside the old
    /// one, renamed over it.
    ///
    /// # Errors
    /// Any I/O error; `link` is then unchanged.
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()>;

    /// Creates the symlink `link` to `target`; fails with `AlreadyExists`
    /// when anything is at `link`, which it never replaces.
    ///
    /// # Errors
    /// Any I/O error.
    fn create_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        symlink(target, link)
    }

    /// Removes a file or a symlink.
    ///
    /// # Errors
    /// Any I/O error.
    fn remove_file(&self, path: &Path) -> io::Result<()>;

    /// Removes a folder tree, first making read-only folders writable (Go
    /// marks extracted modules read-only).
    ///
    /// # Errors
    /// Any I/O error.
    fn remove_dir_all(&self, path: &Path) -> io::Result<()>;

    /// Removes an empty folder.
    ///
    /// # Errors
    /// Any I/O error, including `DirectoryNotEmpty`.
    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        fs::remove_dir(path)
    }

    /// Gives the owner full access to the folder `path` if it lacks it (Go
    /// marks extracted modules read-only), never through a link: see
    /// [`make_writable`].
    ///
    /// # Errors
    /// Any I/O error, or `path` changed while it was opened.
    fn make_writable(&self, path: &Path) -> io::Result<()> {
        make_writable(path)
    }

    /// Renames `from` to `to`, replacing a file there.
    ///
    /// # Errors
    /// Any I/O error.
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        fs::rename(from, to)
    }

    /// Reads a whole file as UTF-8.
    ///
    /// # Errors
    /// Any I/O error, including `NotFound`.
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        fs::read_to_string(path)
    }

    /// Reads where a symlink points.
    ///
    /// # Errors
    /// Any I/O error, including `NotFound` and "not a symlink".
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        fs::read_link(path)
    }

    /// Metadata without following a final symlink.
    ///
    /// # Errors
    /// Any I/O error.
    fn symlink_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        fs::symlink_metadata(path)
    }

    /// Metadata, following symlinks.
    ///
    /// # Errors
    /// Any I/O error.
    fn metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        fs::metadata(path)
    }

    /// Reads the change time (ctime) of a file, if it has a readable one.
    /// Tests replace it to age files through their mtime: a real ctime
    /// cannot be set back. A plain function, so that recovery can hand it to
    /// the threads of its walk.
    fn change_time(&self) -> fn(&fs::Metadata) -> Option<SystemTime> {
        ctime
    }

    /// Entries of a folder, sorted.
    ///
    /// # Errors
    /// Any I/O error.
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        let mut entries = fs::read_dir(path)?
            .map(|e| e.map(|e| e.path()))
            .collect::<Result<Vec<_>, _>>()?;
        entries.sort();
        Ok(entries)
    }
}

/// The change time (ctime) of the file behind `meta`; `None` before 1970.
#[must_use]
pub fn ctime(meta: &fs::Metadata) -> Option<SystemTime> {
    let secs = u64::try_from(meta.ctime()).ok()?;
    let nanos = u32::try_from(meta.ctime_nsec()).ok()?;
    Some(SystemTime::UNIX_EPOCH + Duration::new(secs, nanos))
}

/// The real file system.
#[derive(Debug, Default, Clone, Copy)]
pub struct RealFs;

/// The process that writes `path`, when it is a staging file of
/// [`Fs::write_atomic`]: `.<name>.tmp-<pid>-<n>`. One left behind belongs
/// to a process that ended mid-write.
#[must_use]
pub fn staging_writer(path: &Path) -> Option<u32> {
    let name = path.file_name()?.to_str()?.strip_prefix('.')?;
    let (_, rest) = name.rsplit_once(".tmp-")?;
    let (pid, n) = rest.split_once('-')?;
    n.parse::<u64>().ok()?;
    pid.parse().ok()
}

fn tmp_sibling(path: &Path) -> io::Result<PathBuf> {
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "path has no file name"))?;
    let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut tmp_name = std::ffi::OsString::from(".");
    tmp_name.push(name);
    tmp_name.push(format!(".tmp-{}-{n}", std::process::id()));
    Ok(path.with_file_name(tmp_name))
}

impl Fs for RealFs {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        fs::create_dir_all(path)
    }

    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        let tmp = tmp_sibling(path)?;
        let result = (|| {
            let mut file = OpenOptions::new().write(true).create_new(true).open(&tmp)?;
            if let Ok(meta) = fs::metadata(path) {
                file.set_permissions(meta.permissions())?;
            }
            file.write_all(data)?;
            file.sync_all()?;
            fs::rename(&tmp, path)?;
            // Persist the rename itself; a failure here is not worth undoing it.
            if let Some(dir) = path.parent() {
                let _ = File::open(dir).and_then(|d| d.sync_all());
            }
            Ok(())
        })();
        if result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        result
    }

    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        let tmp = tmp_sibling(link)?;
        symlink(target, &tmp)?;
        fs::rename(&tmp, link).inspect_err(|_| {
            let _ = fs::remove_file(&tmp);
        })
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }

    /// std's removal works through file descriptors and removes a link
    /// swapped in as a link; only a tree it cannot remove for lack of
    /// permission is made writable, and removed again. The pass and the
    /// retry go on only while `path` is the folder it was when this began.
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        let seen = fs::symlink_metadata(path)?;
        match fs::remove_dir_all(path) {
            Err(e) if e.kind() == io::ErrorKind::PermissionDenied && seen.is_dir() => {
                let id = (seen.dev(), seen.ino());
                writable_tree(path, Some(id), &mut Vec::new())?;
                still(path, id)?;
                fs::remove_dir_all(path)
            }
            other => other,
        }
    }
}

/// `O_NOFOLLOW` of macOS's `<fcntl.h>`: opening a link fails. Other
/// systems use other values; this tool runs only on macOS.
#[cfg(target_os = "macos")]
pub(crate) const O_NOFOLLOW: i32 = 0x0100;

/// `O_DIRECTORY` of macOS's `<fcntl.h>`: opening anything but a folder
/// fails at once, so a named pipe swapped in cannot block the open.
#[cfg(target_os = "macos")]
const O_DIRECTORY: i32 = 0x0010_0000;

/// A folder's device and inode.
type Id = (u64, u64);

/// Gives the owner full access to the folder `path` if it lacks it.
///
/// The change goes through a handle opened without following a link and
/// checked to be the folder `path` named when looked at, so a folder
/// swapped for a link meanwhile is not changed, nor what the link leads
/// to. A link, a file, or nothing at `path` is left alone.
///
/// # Errors
/// Any I/O error, or `path` changed while it was opened.
pub fn make_writable(path: &Path) -> io::Result<()> {
    let meta = match fs::symlink_metadata(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        other => other?,
    };
    if !meta.is_dir() || meta.permissions().mode() & 0o700 == 0o700 {
        return Ok(());
    }
    writable_as_seen(path, &meta)
}

/// Gives the owner full access to the folder `path`, looked at as `seen`,
/// through a handle opened as a folder without following a link, once
/// that handle is checked to be the folder looked at.
///
/// # Errors
/// Any I/O error; `path` is a link, not a folder, or another folder than
/// `seen`.
fn writable_as_seen(path: &Path, seen: &fs::Metadata) -> io::Result<()> {
    let dir = OpenOptions::new()
        .read(true)
        .custom_flags(O_NOFOLLOW | O_DIRECTORY)
        .open(path)?;
    let now = dir.metadata()?;
    if (now.dev(), now.ino()) != (seen.dev(), seen.ino()) {
        return Err(changed(path));
    }
    dir.set_permissions(fs::Permissions::from_mode(
        seen.permissions().mode() | 0o700,
    ))
}

/// Checks that `path` is still the folder `id`, not swapped meanwhile.
fn still(path: &Path, id: Id) -> io::Result<()> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_dir() || (meta.dev(), meta.ino()) != id {
        return Err(changed(path));
    }
    Ok(())
}

fn changed(path: &Path) -> io::Error {
    io::Error::other(format!(
        "{} changed while it was made writable; left as it is",
        path.display()
    ))
}

/// Makes every folder of the tree at `path` writable for its owner, each
/// as [`make_writable`] does; `path` must be the folder `expected`, when
/// given. The tree is walked by name, and the folders above each one are
/// checked, right before it is looked at, to be those listed: a folder
/// swapped for a link or another folder meanwhile stops the walk. Only a
/// swap in the instant between that check and the change leads it outside,
/// where it makes a folder writable for its owner. Entries that vanish
/// meanwhile (a build deleting its temporary files) are skipped.
fn writable_tree(
    path: &Path,
    expected: Option<Id>,
    above: &mut Vec<(PathBuf, Id)>,
) -> io::Result<()> {
    let gone = |e: &io::Error| e.kind() == io::ErrorKind::NotFound;
    for (dir, id) in above.iter() {
        still(dir, *id)?;
    }
    let meta = match fs::symlink_metadata(path) {
        Err(e) if gone(&e) => return Ok(()),
        other => other?,
    };
    let id = (meta.dev(), meta.ino());
    if expected.is_some_and(|e| e != id) {
        return Err(changed(path));
    }
    if !meta.is_dir() {
        return Ok(());
    }
    if meta.permissions().mode() & 0o700 != 0o700 {
        writable_as_seen(path, &meta)?;
    }
    let entries = match fs::read_dir(path) {
        Err(e) if gone(&e) => return Ok(()),
        other => other?,
    };
    above.push((path.to_path_buf(), id));
    for entry in entries {
        writable_tree(&entry?.path(), None, above)?;
    }
    above.pop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{FailFs, Steps, TempDir};

    #[test]
    fn write_atomic_replaces_and_keeps_mode() {
        let dir = TempDir::new();
        let file = dir.path().join("f");
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o600)).unwrap();
        RealFs.write_atomic(&file, b"new").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "new");
        assert_eq!(
            fs::metadata(&file).unwrap().permissions().mode() & 0o777,
            0o600
        );
        assert_eq!(RealFs.read_dir(dir.path()).unwrap(), vec![file]);
    }

    #[test]
    fn a_staging_name_gives_its_writer() {
        let dir = Path::new("/d");
        let tmp = tmp_sibling(&dir.join("10-5.running")).unwrap();
        assert_eq!(staging_writer(&tmp), Some(std::process::id()));
        for other in [
            "10-5.running",
            ".x.tmp-1",
            ".x.tmp-a-1",
            "x.tmp-1-2",
            ".x.tmp-1-b",
        ] {
            assert_eq!(staging_writer(&dir.join(other)), None, "{other}");
        }
    }

    #[test]
    fn write_atomic_cleans_up_on_failure() {
        let dir = TempDir::new();
        let target = dir.path().join("sub");
        fs::create_dir(&target).unwrap();
        fs::write(target.join("x"), "").unwrap();
        // Renaming a file over a non-empty folder fails.
        assert!(RealFs.write_atomic(&target, b"data").is_err());
        assert_eq!(RealFs.read_dir(dir.path()).unwrap(), vec![target]);
        assert!(RealFs.write_atomic(Path::new("/"), b"x").is_err());
    }

    #[test]
    fn replace_symlink_flips_atomically() {
        let dir = TempDir::new();
        let link = dir.path().join("link");
        RealFs.replace_symlink(Path::new("/a"), &link).unwrap();
        RealFs.replace_symlink(Path::new("/b"), &link).unwrap();
        assert_eq!(RealFs.read_link(&link).unwrap(), PathBuf::from("/b"));
        assert_eq!(RealFs.read_dir(dir.path()).unwrap(), vec![link]);
    }

    #[test]
    fn replace_symlink_refuses_a_real_folder() {
        let dir = TempDir::new();
        let link = dir.path().join("link");
        fs::create_dir(&link).unwrap();
        fs::write(link.join("keep"), "").unwrap();
        assert!(RealFs.replace_symlink(Path::new("/a"), &link).is_err());
        assert!(link.join("keep").exists());
        assert_eq!(RealFs.read_dir(dir.path()).unwrap(), vec![link]);
    }

    #[test]
    fn remove_dir_all_handles_read_only_trees() {
        let dir = TempDir::new();
        let tree = dir.path().join("mod@v1");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::write(tree.join("sub/f"), "").unwrap();
        fs::set_permissions(tree.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
        fs::set_permissions(&tree, fs::Permissions::from_mode(0o555)).unwrap();
        RealFs.remove_dir_all(&tree).unwrap();
        assert!(!tree.exists());
    }

    #[test]
    fn remove_dir_all_removes_a_link_as_a_link() {
        let dir = TempDir::new();
        let kept = dir.path().join("kept");
        fs::create_dir_all(&kept).unwrap();
        fs::write(kept.join("f"), "").unwrap();
        let tree = dir.path().join("tree");
        fs::create_dir_all(&tree).unwrap();
        symlink(&kept, tree.join("link")).unwrap();
        RealFs.remove_dir_all(&tree).unwrap();
        assert!(kept.join("f").exists());
    }

    #[test]
    fn make_writable_changes_only_a_read_only_folder_itself() {
        let dir = TempDir::new();
        let folder = dir.path().join("ro");
        fs::create_dir_all(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o555)).unwrap();
        // A link to it is left alone, as is what it leads to.
        let link = dir.path().join("link");
        symlink(&folder, &link).unwrap();
        RealFs.make_writable(&link).unwrap();
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&folder), 0o555);
        RealFs.make_writable(&folder).unwrap();
        assert_eq!(mode(&folder), 0o755);
        // Nothing there is nothing to do.
        RealFs.make_writable(&dir.path().join("gone")).unwrap();
    }

    #[test]
    fn the_writable_pass_stops_when_a_folder_is_not_the_one_listed() {
        let dir = TempDir::new();
        let tree = dir.path().join("tree");
        fs::create_dir_all(tree.join("sub")).unwrap();
        fs::set_permissions(tree.join("sub"), fs::Permissions::from_mode(0o555)).unwrap();
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        // A folder above that is not the one listed.
        let other = dir.path().join("other");
        fs::create_dir_all(&other).unwrap();
        let err = writable_tree(&tree.join("sub"), None, &mut vec![(other, (0, 0))]).unwrap_err();
        assert!(err.to_string().contains("changed while"), "{err}");
        assert_eq!(mode(&tree.join("sub")), 0o555);
        // The tree itself not the folder expected.
        let err = writable_tree(&tree, Some((0, 0)), &mut Vec::new()).unwrap_err();
        assert!(err.to_string().contains("changed while"), "{err}");
        assert_eq!(mode(&tree.join("sub")), 0o555);
        writable_tree(&tree, None, &mut Vec::new()).unwrap();
        assert_eq!(mode(&tree.join("sub")), 0o755);
    }

    #[test]
    fn a_named_pipe_in_place_of_a_folder_fails_at_once() {
        let dir = TempDir::new();
        let folder = dir.path().join("a");
        fs::create_dir_all(&folder).unwrap();
        let seen = fs::symlink_metadata(&folder).unwrap();
        let pipe = dir.path().join("pipe");
        let made = std::process::Command::new("/usr/bin/mkfifo")
            .arg(&pipe)
            .status()
            .unwrap();
        assert!(made.success());
        let (tx, rx) = std::sync::mpsc::channel();
        let opened = pipe.clone();
        std::thread::spawn(move || tx.send(writable_as_seen(&opened, &seen).is_err()));
        let Ok(failed) = rx.recv_timeout(Duration::from_secs(5)) else {
            // Let the blocked open go, then fail.
            drop(OpenOptions::new().write(true).open(&pipe));
            panic!("opening a named pipe blocked");
        };
        assert!(failed);
    }

    #[test]
    fn a_folder_swapped_after_it_was_looked_at_is_left_as_it_is() {
        let dir = TempDir::new();
        let mode = |p: &Path| fs::symlink_metadata(p).unwrap().permissions().mode() & 0o777;
        let read_only = |name: &str| {
            let p = dir.path().join(name);
            fs::create_dir_all(&p).unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(0o555)).unwrap();
            p
        };
        // Now a link to the very folder looked at: not opened through it.
        let folder = read_only("a");
        let seen = fs::symlink_metadata(&folder).unwrap();
        let link = dir.path().join("link");
        symlink(&folder, &link).unwrap();
        assert!(writable_as_seen(&link, &seen).is_err());
        assert_eq!(mode(&folder), 0o555);
        // Now another folder: not the one looked at.
        let aside = dir.path().join("a.aside");
        fs::rename(&folder, &aside).unwrap();
        let other = read_only("a");
        let err = writable_as_seen(&other, &seen).unwrap_err();
        assert!(err.to_string().contains("changed while"), "{err}");
        assert_eq!(mode(&other), 0o555);
        assert_eq!(mode(&aside), 0o555);
    }

    #[test]
    fn fail_fs_fails_only_the_chosen_step() {
        let dir = TempDir::new();
        let steps = Steps::failing_at(1);
        let fs_ = FailFs(steps.clone());
        fs_.create_dir_all(&dir.path().join("a")).unwrap();
        assert!(fs_.write_atomic(&dir.path().join("a/f"), b"x").is_err());
        fs_.write_atomic(&dir.path().join("a/f"), b"x").unwrap();
        fs_.replace_symlink(Path::new("/x"), &dir.path().join("l"))
            .unwrap();
        fs_.remove_file(&dir.path().join("l")).unwrap();
        fs_.remove_dir_all(&dir.path().join("a")).unwrap();
        assert_eq!(steps.count(), 6);
    }
}
