//! Programs dev-cache runs but does not ship (`go`, `cargo`, `rustup`),
//! found by looking at files, never by running anything.
//!
//! Agent Watch starts dev-cache with a `PATH` of its own, without
//! `~/.cargo/bin`, so a lookup by name alone would miss `cargo` and
//! `rustup`. `go env` is no way to ask either: it may download a toolchain
//! into `GOMODCACHE`, behind `~/dev-cache`.

use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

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

/// The first executable file named `name` in `dirs`, skipping every
/// folder under one of `avoid`.
#[must_use]
pub fn find(fs: &dyn Fs, name: &str, dirs: &[PathBuf], avoid: &[&Path]) -> Option<PathBuf> {
    dirs.iter()
        .filter(|d| !avoid.iter().any(|a| d.starts_with(a)))
        .map(|d| d.join(name))
        .find(|p| {
            fs.metadata(p)
                .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
        })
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
    fn a_path_is_run_as_given() {
        assert_eq!(locate("/bin/ls"), PathBuf::from("/bin/ls"));
        assert_eq!(
            locate("no-such-program-anywhere"),
            PathBuf::from("no-such-program-anywhere")
        );
        assert!(locate("sh").is_absolute());
    }
}
