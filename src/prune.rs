//! Removing Cargo build folders that no build has used for a while.
//!
//! `{workspace-path-hash}` gives every workspace (and every worktree) its own
//! folder `cargo-build/<2 hex>/<14 hex>`. Nothing in it records the
//! workspace's path, so a deleted workspace leaves its folder behind, and
//! only age can tell an abandoned folder. Age is the newest write inside the
//! folder: Cargo writes nothing there on a build without changes, so it is
//! the last compile, not the last use. A folder removed too early only costs
//! a full rebuild.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::recovery::written;
use crate::switch;
use crate::tools;
use crate::volume::{self, Volume};

/// The tool whose folders are pruned.
const TOOL: &str = "cargo-build";
const DAY: Duration = Duration::from_hours(24);

/// One workspace folder that was (or would be) removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The folder.
    pub path: PathBuf,
    /// Bytes of the files in it.
    pub bytes: u64,
    /// Whole days since the newest write in it.
    pub idle_days: u64,
}

/// What a prune did, or would do with `dry_run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Prune {
    /// Nothing was removed; `removed` lists what would be.
    pub dry_run: bool,
    /// The age limit in days.
    pub older_than_days: u64,
    /// Folders removed.
    pub removed: Vec<Folder>,
    /// Folders younger than the limit.
    pub kept: usize,
}

impl Prune {
    /// Bytes freed (or that would be freed).
    #[must_use]
    pub fn freed(&self) -> u64 {
        self.removed.iter().map(|f| f.bytes).sum()
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let removed = self
            .removed
            .iter()
            .map(|f| {
                Json::obj([
                    ("path", Json::str(f.path.display().to_string())),
                    ("bytes", int(f.bytes)),
                    ("idle_days", int(f.idle_days)),
                ])
            })
            .collect();
        Json::obj([
            ("dry_run", Json::Bool(self.dry_run)),
            ("older_than_days", int(self.older_than_days)),
            ("removed", Json::Arr(removed)),
            ("kept", int(u64::try_from(self.kept).unwrap_or(u64::MAX))),
            ("freed_bytes", int(self.freed())),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let verb = if self.dry_run {
            "would remove"
        } else {
            "removed"
        };
        let mut lines: Vec<String> = self
            .removed
            .iter()
            .map(|f| {
                format!(
                    "{verb} {} ({}, last build {} days ago)",
                    f.path.display(),
                    size(f.bytes),
                    f.idle_days
                )
            })
            .collect();
        lines.push(if self.removed.is_empty() {
            format!(
                "no Cargo build folder is older than {} days; {} kept",
                self.older_than_days, self.kept
            )
        } else {
            format!(
                "{} {} in {} folders; {} younger ones kept{}",
                if self.dry_run { "would free" } else { "freed" },
                size(self.freed()),
                self.removed.len(),
                self.kept,
                if self.dry_run {
                    " (dry run: nothing removed)"
                } else {
                    ""
                }
            )
        });
        lines
    }
}

fn int(n: u64) -> Json {
    Json::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// A size in the largest whole unit, with one decimal.
#[must_use]
pub fn size(bytes: u64) -> String {
    let units = [("GB", 1u64 << 30), ("MB", 1 << 20), ("KB", 1 << 10)];
    for (unit, scale) in units {
        if bytes >= scale {
            let tenths = bytes.saturating_mul(10) / scale;
            return format!("{}.{} {unit}", tenths / 10, tenths % 10);
        }
    }
    format!("{bytes} B")
}

/// Removes the workspace folders of `cargo-build` where nothing was written
/// for `older_than_days`, in the local folder and on the volume if attached.
///
/// # Errors
/// When not set up, the lock is held too long, Cargo builds run (unless
/// `dry_run`), or a folder cannot be read or removed.
pub fn run(ctx: &Ctx<'_>, older_than_days: u64, dry_run: bool) -> Result<Prune> {
    let state = ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    if !dry_run {
        // A build can start in an old folder; do not remove it underneath.
        let writers = tools::find(TOOL).map_or(&[][..], |t| t.writers);
        let busy = ctx.sys.processes_named(writers)?;
        if !busy.is_empty() {
            return Err(Error::new(format!(
                "Cargo builds are running ({}); prune again when they end",
                switch::describe_procs(&busy)
            )));
        }
    }
    let mut roots = vec![ctx.paths.local_target().join(TOOL)];
    if let Volume::Ready { mount, .. } =
        volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref())
    {
        roots.push(Paths::external_target(&mount).join(TOOL));
    }
    let prune = prune_roots(ctx, &roots, older_than_days, dry_run)?;
    if !dry_run && !prune.removed.is_empty() {
        ctx.log(&format!(
            "pruned {} Cargo build folders older than {older_than_days} days ({})",
            prune.removed.len(),
            size(prune.freed())
        ));
    }
    Ok(prune)
}

/// The work of [`run`] on the given `cargo-build` folders.
///
/// # Errors
/// When a folder cannot be read or removed.
pub fn prune_roots(
    ctx: &Ctx<'_>,
    roots: &[PathBuf],
    older_than_days: u64,
    dry_run: bool,
) -> Result<Prune> {
    let now = ctx.sys.now();
    let limit = DAY.saturating_mul(u32::try_from(older_than_days).unwrap_or(u32::MAX));
    let mut prune = Prune {
        dry_run,
        older_than_days,
        removed: Vec::new(),
        kept: 0,
    };
    for root in roots {
        for group in dirs(ctx, root)? {
            for folder in dirs(ctx, &group)? {
                let (newest, bytes) = measure(ctx, &folder, now)?;
                let idle = now.duration_since(newest).unwrap_or(Duration::ZERO);
                if idle < limit {
                    prune.kept += 1;
                    continue;
                }
                if !dry_run {
                    ctx.fs
                        .remove_dir_all(&folder)
                        .map_err(|e| Error::io("remove", &folder, &e))?;
                }
                prune.removed.push(Folder {
                    path: folder,
                    bytes,
                    idle_days: idle.as_secs() / DAY.as_secs(),
                });
            }
            if !dry_run && dirs(ctx, &group)?.is_empty() && is_empty(ctx, &group)? {
                ctx.fs
                    .remove_dir_all(&group)
                    .map_err(|e| Error::io("remove", &group, &e))?;
            }
        }
    }
    Ok(prune)
}

/// The sub-folders of `dir`; none when it does not exist.
fn dirs(ctx: &Ctx<'_>, dir: &Path) -> Result<Vec<PathBuf>> {
    let entries = match ctx.fs.read_dir(dir) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => return Err(Error::io("read", dir, &e)),
    };
    Ok(entries
        .into_iter()
        .filter(|p| ctx.fs.symlink_metadata(p).is_ok_and(|m| m.is_dir()))
        .collect())
}

fn is_empty(ctx: &Ctx<'_>, dir: &Path) -> Result<bool> {
    ctx.fs
        .read_dir(dir)
        .map(|e| e.is_empty())
        .map_err(|e| Error::io("read", dir, &e))
}

/// The newest write under `dir` (the folder itself included) and the bytes
/// of its files.
fn measure(ctx: &Ctx<'_>, dir: &Path, now: SystemTime) -> Result<(SystemTime, u64)> {
    let meta = ctx
        .fs
        .symlink_metadata(dir)
        .map_err(|e| Error::io("inspect", dir, &e))?;
    let mut newest = written(&meta, now);
    let mut bytes = 0u64;
    let entries = ctx
        .fs
        .read_dir(dir)
        .map_err(|e| Error::io("read", dir, &e))?;
    for path in entries {
        let meta = ctx
            .fs
            .symlink_metadata(&path)
            .map_err(|e| Error::io("inspect", &path, &e))?;
        if meta.is_dir() {
            let (n, b) = measure(ctx, &path, now)?;
            newest = newest.max(n);
            bytes = bytes.saturating_add(b);
        } else {
            newest = newest.max(written(&meta, now));
            bytes = bytes.saturating_add(meta.len());
        }
    }
    Ok((newest, bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
    use std::fs::{self, File, FileTimes};

    /// Writes `path` and dates it, and its folders up to `root`, `age` ago.
    fn file(root: &Path, rel: &str, age: Duration, now: SystemTime) {
        let path = root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, "0123456789").unwrap();
        let mut p = path.as_path();
        while p != root {
            File::open(p)
                .unwrap()
                .set_times(FileTimes::new().set_modified(now - age))
                .unwrap();
            p = p.parent().unwrap();
        }
    }

    struct World {
        _dir: TempDir,
        sys: FakeSys,
        paths: Paths,
        local: PathBuf,
        external: PathBuf,
    }

    impl World {
        fn new() -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            sys.now.set(SystemTime::now());
            let local = paths.local_target().join(TOOL);
            let external = Paths::external_target(&dir.path().join("vol")).join(TOOL);
            Self {
                _dir: dir,
                sys,
                paths,
                local,
                external,
            }
        }
        fn ctx(&self) -> Ctx<'_> {
            Ctx {
                paths: self.paths.clone(),
                fs: &RealFs,
                sys: &self.sys,
                exe: PathBuf::from("/x"),
            }
        }
        fn prune(&self, dry_run: bool) -> Prune {
            let roots = [self.local.clone(), self.external.clone()];
            prune_roots(&self.ctx(), &roots, 30, dry_run).unwrap()
        }
    }

    fn days(n: u64) -> Duration {
        DAY * u32::try_from(n).unwrap()
    }

    #[test]
    fn removes_folders_idle_past_the_limit_in_both_places() {
        let w = World::new();
        let now = w.sys.now.get();
        // Old on the volume; new on the volume; old locally; one folder
        // whose old units sit beside one recent rebuild.
        file(&w.external, "ab/old/debug/deps/liba.rlib", days(45), now);
        file(&w.external, "ab/new/debug/deps/libb.rlib", days(2), now);
        file(&w.local, "cd/gone/debug/deps/libc.rlib", days(31), now);
        file(&w.external, "ef/used/debug/deps/libd.rlib", days(90), now);
        file(&w.external, "ef/used/debug/deps/libe.rlib", days(1), now);

        let dry = w.prune(true);
        assert!(dry.dry_run);
        assert!(w.external.join("ab/old").exists());
        assert!(dry.lines().last().unwrap().contains("dry run"));
        assert!(dry.lines()[0].starts_with("would remove"));

        let p = w.prune(false);
        let gone: Vec<_> = p.removed.iter().map(|f| f.path.clone()).collect();
        let would: Vec<_> = dry.removed.iter().map(|f| f.path.clone()).collect();
        assert_eq!(gone, would);
        assert!(gone.contains(&w.external.join("ab/old")));
        assert!(gone.contains(&w.local.join("cd/gone")));
        assert_eq!(p.kept, 2);
        assert!(!w.external.join("ab/old").exists());
        assert!(w.external.join("ab/new").exists());
        assert!(w.external.join("ef/used").exists());
        assert!(!w.local.join("cd/gone").exists());
        let old = p
            .removed
            .iter()
            .find(|f| f.path.ends_with("ab/old"))
            .unwrap();
        assert_eq!(old.idle_days, 45);
        assert_eq!(old.bytes, 10);
        assert_eq!(p.freed(), 20);
        assert!(
            p.lines()
                .last()
                .unwrap()
                .starts_with("freed 20 B in 2 folders; 2 younger")
        );
        assert_eq!(p.to_json().get("freed_bytes"), Some(&Json::Int(20)));
        assert_eq!(
            p.to_json().get("removed").and_then(|r| match r {
                Json::Arr(a) => Some(a.len()),
                _ => None,
            }),
            Some(2)
        );
    }

    #[test]
    fn empty_groups_go_and_missing_roots_are_fine() {
        let w = World::new();
        let now = w.sys.now.get();
        file(&w.local, "aa/only/debug/x", days(60), now);
        let p = w.prune(false);
        assert_eq!(p.removed.len(), 1);
        assert!(!w.local.join("aa").exists());
        assert!(w.local.exists());
        let again = w.prune(false);
        assert!(again.removed.is_empty());
        assert_eq!(
            again.lines(),
            vec!["no Cargo build folder is older than 30 days; 0 kept".to_owned()]
        );
    }

    #[test]
    fn sizes_read_well() {
        assert_eq!(size(0), "0 B");
        assert_eq!(size(1023), "1023 B");
        assert_eq!(size(1536), "1.5 KB");
        assert_eq!(size(5 << 20), "5.0 MB");
        assert_eq!(size((3 << 30) + (1 << 29)), "3.5 GB");
    }

    #[test]
    fn run_needs_setup_and_refuses_while_cargo_builds() {
        let w = World::new();
        assert!(run(&w.ctx(), 30, false).is_err());
        crate::state::State::new("devcache".into())
            .save(&RealFs, &w.paths)
            .unwrap();
        let now = w.sys.now.get();
        file(&w.local, "aa/old/debug/x", days(60), now);
        w.sys.procs.borrow_mut().push(crate::sys::Proc {
            pid: 4,
            name: "rustc".into(),
        });
        let err = run(&w.ctx(), 30, false).unwrap_err();
        assert!(err.message().contains("rustc (4)"));
        assert!(w.local.join("aa/old").exists());
        // A dry run only reads, so it goes ahead.
        assert_eq!(run(&w.ctx(), 30, true).unwrap().removed.len(), 1);
        w.sys.procs.borrow_mut().clear();
        assert_eq!(run(&w.ctx(), 30, false).unwrap().removed.len(), 1);
        assert!(!w.local.join("aa").exists());
    }
}
