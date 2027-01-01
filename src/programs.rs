//! Programs dev-cache runs but does not ship (`go`, `cargo`, `rustup`,
//! `git`), found by looking at files, never by running anything.
//!
//! Agent Watch starts dev-cache with a `PATH` of its own, without
//! `~/.cargo/bin`, so a lookup by name alone would miss `cargo` and
//! `rustup`. `go env` is no way to ask either: it may download a toolchain
//! into `GOMODCACHE`, behind `~/dev-cache`.

use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Component, Path, PathBuf};

use crate::fs::{Fs, RealFs};

/// Where installers put these programs, searched after `PATH`.
const KNOWN_DIRS: [&str; 3] = ["/opt/homebrew/bin", "/usr/local/bin", "/usr/local/go/bin"];

/// The folders searched, in order: the absolute entries of `path`, then
/// Cargo's (`$CARGO_HOME/bin`, else `~/.cargo/bin`), then where installers
/// put these programs (Homebrew, `/usr/local`).
#[must_use]
pub fn search_dirs(path: Option<&str>, home: &Path, cargo_home: Option<&str>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = Vec::new();
    let cargo = cargo_home
        .filter(|c| Path::new(c).is_absolute())
        .map_or_else(|| home.join(".cargo"), PathBuf::from)
        .join("bin");
    let listed = path
        .unwrap_or_default()
        .split(':')
        .map(PathBuf::from)
        .filter(|d| d.is_absolute());
    for dir in listed
        .chain([cargo])
        .chain(KNOWN_DIRS.into_iter().map(PathBuf::from))
    {
        if !dirs.contains(&dir) {
            dirs.push(dir);
        }
    }
    dirs
}

/// The most links followed in one path, as macOS allows (`MAXSYMLINKS`).
const MAX_LINKS: usize = 32;

/// The first executable file named `name` in `dirs`. Nothing at or under
/// one of `avoid` is looked at, through a link either, nor told apart by
/// case: an APFS volume's names usually ignore it.
#[must_use]
pub fn find(fs: &dyn Fs, name: &str, dirs: &[PathBuf], avoid: &[&Path]) -> Option<PathBuf> {
    find_matching(fs, name, dirs, avoid, |_, _| true)
}

pub(crate) fn find_matching(
    fs: &dyn Fs,
    name: &str,
    dirs: &[PathBuf],
    avoid: &[&Path],
    accept: impl Fn(&Path, &std::fs::Metadata) -> bool,
) -> Option<PathBuf> {
    dirs.iter().map(|d| d.join(name)).find(|p| {
        resolve(fs, p, avoid).is_some_and(|real| {
            fs.symlink_metadata(&real).is_ok_and(|m| {
                m.is_file() && m.permissions().mode() & 0o111 != 0 && accept(&real, &m)
            })
        })
    })
}

/// `path` without links, read one name at a time with `lstat`, so that
/// nothing at or under one of `avoid` is touched; `None` when it leads
/// there, does not exist, or loops.
fn resolve(fs: &dyn Fs, path: &Path, avoid: &[&Path]) -> Option<PathBuf> {
    let mut done = PathBuf::from("/");
    // The names left, the next last.
    let mut todo: Vec<OsString> = names(path)?;
    todo.reverse();
    let mut links = 0;
    while let Some(name) = todo.pop() {
        if name == ".." {
            done.pop();
            continue;
        }
        let next = done.join(&name);
        if avoid.iter().any(|a| under(&next, a)) {
            return None;
        }
        let meta = fs.symlink_metadata(&next).ok()?;
        if !meta.file_type().is_symlink() {
            done = next;
            continue;
        }
        links += 1;
        if links > MAX_LINKS {
            return None;
        }
        let target = fs.read_link(&next).ok()?;
        if target.is_absolute() {
            done = PathBuf::from("/");
        }
        let mut more = names(&target)?;
        more.reverse();
        todo.extend(more);
    }
    Some(done)
}

/// The names of `path`, without `.`; `None` for a path with a prefix.
fn names(path: &Path) -> Option<Vec<OsString>> {
    path.components()
        .filter_map(|c| match c {
            Component::RootDir | Component::CurDir => None,
            Component::ParentDir => Some(Some(OsString::from(".."))),
            Component::Normal(n) => Some(Some(n.to_owned())),
            Component::Prefix(_) => Some(None),
        })
        .collect()
}

/// Whether `path` is `dir` or under it, ignoring case and the firmlink
/// that shows the data volume's folders, `/Volumes` among them, again
/// under `/System/Volumes/Data`.
fn under(path: &Path, dir: &Path) -> bool {
    let lower = |p: &Path| {
        let p = p.to_string_lossy().to_lowercase();
        p.strip_prefix("/system/volumes/data/")
            .map_or_else(|| p.clone(), |rest| format!("/{rest}"))
    };
    let (path, dir) = (lower(path), lower(dir));
    let dir = dir.trim_end_matches('/');
    path == dir || path.starts_with(&format!("{dir}/"))
}

/// `program` as a path to run: as given when it names a path, else where
/// [`find`] finds it from this process's environment, else the bare name.
#[must_use]
pub fn locate(program: &str) -> PathBuf {
    if program.contains('/') {
        return PathBuf::from(program);
    }
    let var = |k: &str| std::env::var(k).ok();
    let Some(home) = var("HOME") else {
        return PathBuf::from(program);
    };
    let dirs = search_dirs(
        var("PATH").as_deref(),
        Path::new(&home),
        var("CARGO_HOME").as_deref(),
    );
    find(&RealFs, program, &dirs, &[]).unwrap_or_else(|| PathBuf::from(program))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn path_comes_first_then_cargo_then_where_installers_put_them() {
        let home = Path::new("/Users/me");
        let dirs = search_dirs(Some("/a:rel:/opt/homebrew/bin::/b"), home, None);
        let want: Vec<PathBuf> = [
            "/a",
            "/opt/homebrew/bin",
            "/b",
            "/Users/me/.cargo/bin",
            "/usr/local/bin",
            "/usr/local/go/bin",
        ]
        .into_iter()
        .map(PathBuf::from)
        .collect();
        assert_eq!(dirs, want);
        let dirs = search_dirs(None, home, Some("/c"));
        assert_eq!(dirs[0], PathBuf::from("/c/bin"));
        // A relative CARGO_HOME is not where Cargo looks either.
        let dirs = search_dirs(None, home, Some("c"));
        assert_eq!(dirs[0], PathBuf::from("/Users/me/.cargo/bin"));
    }

    #[test]
    fn finds_an_executable_file_through_a_link_and_skips_what_it_must_not_touch() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let mk = |sub: &str, mode: u32| {
            let d = dir.path().join(sub);
            fs::create_dir_all(&d).unwrap();
            let p = d.join("go");
            fs::write(&p, "#!/bin/sh\n").unwrap();
            fs::set_permissions(&p, fs::Permissions::from_mode(mode)).unwrap();
            d
        };
        let plain = mk("plain", 0o644);
        let avoided = mk("vol/bin", 0o755);
        let cellar = mk("cellar", 0o755);
        let linked = dir.path().join("linked");
        fs::create_dir_all(&linked).unwrap();
        symlink(cellar.join("go"), linked.join("go")).unwrap();
        let folder = dir.path().join("folder");
        fs::create_dir_all(folder.join("go")).unwrap();
        let dirs = [plain, folder, avoided, linked.clone()];
        let vol = dir.path().join("vol");
        assert_eq!(
            find(&RealFs, "go", &dirs, &[vol.as_path()]),
            Some(linked.join("go"))
        );
        assert_eq!(find(&RealFs, "cargo", &dirs, &[]), None);
    }

    #[test]
    fn never_looks_at_or_through_what_it_must_not_touch() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let vol = dir.path().join("Volumes/devcache");
        let on_volume = vol.join("bin");
        fs::create_dir_all(&on_volume).unwrap();
        let go = on_volume.join("go");
        fs::write(&go, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&go, fs::Permissions::from_mode(0o755)).unwrap();
        // A program linked onto the volume, a folder linked onto it, and
        // the volume named in another case: none is followed there.
        let local = dir.path().join("local");
        fs::create_dir_all(&local).unwrap();
        symlink(&go, local.join("go")).unwrap();
        let folder = dir.path().join("folder");
        symlink(&on_volume, &folder).unwrap();
        let cased = PathBuf::from(
            on_volume
                .display()
                .to_string()
                .replace("/Volumes/", "/volumes/"),
        );
        let avoid = [dir.path().join("Volumes")];
        let guard = Untouched(avoid[0].clone());
        for d in [&local, &folder, &cased] {
            assert_eq!(
                find(&guard, "go", std::slice::from_ref(d), &[avoid[0].as_path()]),
                None,
                "{}",
                d.display()
            );
        }
        // A relative link, as Homebrew makes, and `..` in it.
        let cellar = dir.path().join("cellar/go/bin");
        fs::create_dir_all(&cellar).unwrap();
        fs::copy(&go, cellar.join("go")).unwrap();
        let brew = dir.path().join("brew/bin");
        fs::create_dir_all(&brew).unwrap();
        symlink("../../cellar/./go/bin/go", brew.join("go")).unwrap();
        assert_eq!(
            find(
                &guard,
                "go",
                std::slice::from_ref(&brew),
                &[avoid[0].as_path()]
            ),
            Some(brew.join("go"))
        );
        assert!(under(
            Path::new("/System/Volumes/Data/Volumes/devcache/bin"),
            Path::new("/Volumes")
        ));
        assert!(!under(Path::new("/Volumesx/bin"), Path::new("/Volumes")));
        // A loop ends.
        let looped = dir.path().join("loop");
        fs::create_dir_all(&looped).unwrap();
        symlink(looped.join("go"), looped.join("go")).unwrap();
        assert_eq!(find(&guard, "go", &[looped], &[]), None);
    }

    /// The real file system, which fails the test on any look at or under
    /// a folder, whatever the case.
    struct Untouched(PathBuf);

    impl Untouched {
        fn check(&self, path: &Path) {
            assert!(!under(path, &self.0), "touched {}", path.display());
        }
    }

    impl Fs for Untouched {
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            panic!("mkdir {}", path.display())
        }
        fn write_atomic(&self, path: &Path, _: &[u8]) -> std::io::Result<()> {
            panic!("write {}", path.display())
        }
        fn replace_symlink(&self, _: &Path, link: &Path) -> std::io::Result<()> {
            panic!("symlink {}", link.display())
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            panic!("rm {}", path.display())
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            panic!("rmdir {}", path.display())
        }
        fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
            self.check(path);
            RealFs.read_to_string(path)
        }
        fn read_link(&self, path: &Path) -> std::io::Result<PathBuf> {
            self.check(path);
            RealFs.read_link(path)
        }
        fn symlink_metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
            self.check(path);
            RealFs.symlink_metadata(path)
        }
        fn metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
            // Follows links: never safe here.
            panic!("stat {}", path.display())
        }
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<PathBuf>> {
            self.check(path);
            RealFs.read_dir(path)
        }
    }

    #[test]
    fn a_path_is_run_as_given() {
        assert_eq!(locate("/bin/ls"), PathBuf::from("/bin/ls"));
        assert_eq!(
            locate("no-such-program-anywhere"),
            PathBuf::from("no-such-program-anywhere")
        );
        assert!(locate("sh").is_absolute());
    }
}
