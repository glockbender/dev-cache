//! Cleanup before flipping back to a volume that was pulled out mid-write.
//!
//! APFS keeps the file system consistent, but the last seconds of writes may
//! be lost or files left partial. Only rebuildable data lives there, so the
//! cleanup errs towards deleting: files written in the last minutes before
//! the disconnect, half-extracted Go modules and leftover temporary files.

use std::fs::{self, Metadata};
use std::io::ErrorKind;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::slice;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::fs::ctime;
use crate::json::Json;
use crate::paths::{DIRTY_NAME, Paths};
use crate::recovering;
use crate::tools::TOOLS;

/// Files written this long before the end of the window, the newest write or
/// the last sighting of the volume in use, are treated as suspect.
pub const RECENT_WINDOW: Duration = Duration::from_mins(10);

/// What ends the window of recent files, besides the writes themselves.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Bounds {
    /// When the volume was last seen in use, from its dirty flag.
    pub seen: Option<SystemTime>,
    /// When the disk was first found attached again since the flag was
    /// written: the earliest attachment known since then.
    pub attached: Option<SystemTime>,
    /// Whether the flag records, for the next recovery, that no later write
    /// ends its window. Only then may an eject end this one while it deletes.
    pub recorded: bool,
}

/// What the cleanup removed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    /// Files deleted because they were written just before the disconnect.
    pub recent: usize,
    /// Leftover lock and temporary files deleted.
    pub leftovers: usize,
    /// Half-extracted Go modules removed.
    pub partial_modules: usize,
}

impl Report {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let n = |v: usize| Json::Int(i64::try_from(v).unwrap_or(i64::MAX));
        Json::obj([
            ("recent_files_deleted", n(self.recent)),
            ("leftovers_deleted", n(self.leftovers)),
            ("partial_modules_removed", n(self.partial_modules)),
        ])
    }

    /// One line for people.
    #[must_use]
    pub fn describe(&self) -> String {
        format!(
            "recovery: deleted {} recently written files, {} leftover files, {} half-extracted Go modules",
            self.recent, self.leftovers, self.partial_modules
        )
    }
}

/// The modification time (mtime) and change time (ctime) of `meta`'s file.
#[must_use]
pub(crate) fn times(meta: &Metadata) -> (SystemTime, Option<SystemTime>) {
    let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
    (modified, ctime(meta))
}

/// When a file was last written, as far as recovery can tell.
///
/// The kernel sets the change time (ctime) to the current time on every
/// write and every change of a file's metadata, and no build tool sets it.
/// The modification time (mtime) can be set to anything: a build script
/// stamps a file ahead, `cp -p`, `tar` and rustc's incremental cache keep an
/// older one on a fresh copy, Cargo dates dep-info files to the start of the
/// build. So the ctime is the latest a write can have been. A metadata-only
/// change (`chmod`, a new hard link) also moves it, which only makes a file
/// look recent: for a cache that costs a rebuild. A ctime later than the
/// clock (a clock set back since) is still the better time: the mtime of a
/// copy would be older still. [`cut_short`] keeps such times from ending the
/// window. The mtime is used only when there is no ctime.
fn written_at(modified: SystemTime, changed: Option<SystemTime>) -> SystemTime {
    changed.unwrap_or(modified)
}

/// The files of `files` (with their write times) written in the last
/// [`RECENT_WINDOW`] before the disconnect. The newest write up to `now`
/// ends the window; later times (see [`written_at`]) cannot push it past the
/// real last writes, but count when they fall inside it. If every time is
/// later than `now`, the newest of them ends it.
///
/// `attached`, when the disk was attached again before any run of the
/// LaunchAgent noticed it gone (the first such attachment, if there were
/// more), keeps the writes since from ending the
/// window in the same way: the link still led to the volume, so builds went
/// on writing there, and a long one would push the end past the disconnect
/// and keep what it cut short. They count when they fall inside the window,
/// which ends no earlier than the disconnect, so they go too. The device
/// node's time is in whole seconds, so writes in the second of the attach
/// count as before it. If no write is that old, the newest up to `now` ends
/// the window as before.
///
/// `seen`, when the volume was last seen in use, moves the end later. Writes
/// stop by the disconnect, and the volume was seen at most about a minute and
/// a half before it while the Mac was awake (no writes happen during sleep), so a
/// write well before the sighting was not cut short, however old. A missed
/// sighting only leaves the end earlier, and the window wider. A sighting
/// later than `now` is not trusted: like a write time, it may come from a
/// clock that was wrong, and one after the disconnect would hide its
/// writes.
fn cut_short(files: &[(PathBuf, SystemTime)], now: SystemTime, bounds: Bounds) -> Vec<&Path> {
    let times = || files.iter().map(|(_, t)| *t);
    let before = bounds
        .attached
        .and_then(|a| a.checked_add(Duration::from_secs(1)))
        .map_or(now, |a| a.min(now));
    let Some(newest) = times()
        .filter(|t| *t <= before)
        .max()
        .or_else(|| times().filter(|t| *t <= now).max())
        .or_else(|| times().max())
    else {
        return Vec::new();
    };
    let end = bounds
        .seen
        .filter(|s| *s <= now)
        .map_or(newest, |s| newest.max(s));
    let cutoff = end
        .checked_sub(RECENT_WINDOW)
        .unwrap_or(SystemTime::UNIX_EPOCH);
    files
        .iter()
        .filter(|(_, t)| *t >= cutoff)
        .map(|(p, _)| p.as_path())
        .collect()
}

/// How many folders [`walk`] reads at once.
const WALKERS: usize = 8;

/// How often [`walk`] looks for a waiting eject while it reads.
const LOOK_EVERY: Duration = Duration::from_millis(100);

/// What [`list`] found.
#[derive(Debug, Default)]
struct Found {
    files: Vec<(PathBuf, SystemTime)>,
    dirs: Vec<PathBuf>,
}

/// What [`walk`] found, in one or more folders.
#[derive(Debug, Default)]
struct Walked {
    /// Regular files with their write times, in no particular order.
    files: Vec<(PathBuf, SystemTime)>,
    /// Each folder a walk started from.
    starts: Vec<Start>,
}

/// A folder a walk starts from, as it was then.
#[derive(Debug)]
struct Start {
    path: PathBuf,
    real: PathBuf,
    /// The device it is on: once a disk is gone, a plain folder can take the
    /// place of its mount point.
    dev: u64,
}

impl Start {
    fn at(path: &Path) -> std::io::Result<Self> {
        let real = fs::canonicalize(path)?;
        let dev = fs::metadata(&real)?.dev();
        Ok(Self {
            path: path.to_path_buf(),
            real,
            dev,
        })
    }

    fn check_unmoved(&self) -> Result<()> {
        check_unmoved(slice::from_ref(self), &self.path)
    }
}

impl Walked {
    /// [`remove`], for one of the files, found perhaps minutes ago.
    fn remove(&self, ctx: &Ctx<'_>, path: &Path) -> Result<bool> {
        if let Some(dir) = path.parent() {
            check_unmoved(&self.starts, dir)?;
        }
        remove(ctx, path)
    }
}

/// Adds the regular files under `dir` (symlinks in it are not followed or
/// returned) to `out`. A missing `dir` holds none, while `volume`, the mount
/// point, is as it was; a folder in it that is gone by the time it is read
/// fails the walk, since the whole disk may be.
///
/// The tree is read level by level, up to [`WALKERS`] folders at once: a
/// volume holds millions of files, and one after another they take minutes.
/// The threads go through `std`, since `ctx` cannot be shared between them,
/// and all have ended when this returns, also for an eject that waits: it
/// unmounts the volume next.
fn walk(
    ctx: &Ctx<'_>,
    run: &recovering::Run<'_>,
    volume: &Start,
    dir: &Path,
    out: &mut Walked,
) -> Result<()> {
    let change_time = ctx.fs.change_time();
    let start = Start::at(dir);
    // After the look at `dir`: what was found there was on the volume.
    volume.check_unmoved()?;
    match start {
        Ok(start) => out.starts.push(start),
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read", dir, &e)),
    }
    let Walked { files, starts } = out;
    let starts = starts.as_slice();
    let mut level = vec![dir.to_path_buf()];
    while !level.is_empty() {
        run.look()?;
        let mut looked = Instant::now();
        let next = AtomicUsize::new(0);
        let stop = AtomicBool::new(false);
        let read = || -> Result<Found> {
            let mut found = Found::default();
            while let Some(dir) = level.get(next.fetch_add(1, Ordering::Relaxed)) {
                if stop.load(Ordering::Relaxed) {
                    break;
                }
                list(starts, dir, change_time, &stop, &mut found)?;
            }
            Ok(found)
        };
        let mut below = Vec::new();
        thread::scope(|s| {
            let (sender, parts) = mpsc::channel();
            for _ in 0..WALKERS.min(level.len()) {
                let sender = sender.clone();
                let read = &read;
                s.spawn(move || sender.send(read()));
            }
            drop(sender);
            let mut result = Ok(());
            loop {
                let mut part = match parts.recv_timeout(LOOK_EVERY.saturating_sub(looked.elapsed()))
                {
                    Ok(part) => part.map(|found| {
                        files.extend(found.files);
                        below.extend(found.dirs);
                    }),
                    Err(RecvTimeoutError::Timeout) => Ok(()),
                    Err(RecvTimeoutError::Disconnected) => break,
                };
                if looked.elapsed() >= LOOK_EVERY {
                    part = part.and_then(|()| run.look());
                    looked = Instant::now();
                }
                if part.is_err() {
                    stop.store(true, Ordering::Relaxed);
                    // The first error is the one to tell.
                    result = result.and(part);
                }
            }
            result
        })?;
        level = below;
    }
    Ok(())
}

/// Adds the regular files and the folders in `dir` to `found`, until `stop`.
fn list(
    starts: &[Start],
    dir: &Path,
    change_time: fn(&Metadata) -> Option<SystemTime>,
    stop: &AtomicBool,
    found: &mut Found,
) -> Result<()> {
    // It may have waited its turn for a while.
    check_unmoved(starts, dir)?;
    let entries = fs::read_dir(dir).map_err(|e| Error::io("read", dir, &e))?;
    for entry in entries {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        let entry = entry.map_err(|e| Error::io("read", dir, &e))?;
        let path = entry.path();
        // Does not follow a symlink.
        let meta = entry
            .metadata()
            .map_err(|e| Error::io("inspect", &path, &e))?;
        if meta.is_dir() {
            found.dirs.push(path);
        } else if meta.is_file() {
            let modified = meta.modified().unwrap_or(SystemTime::UNIX_EPOCH);
            let written = written_at(modified, change_time(&meta));
            found.files.push((path, written));
        }
    }
    Ok(())
}

/// Fails when `dir`, a folder found in a walk from one of `starts`, is gone,
/// or when it or a folder above it leads elsewhere since, or is on another
/// disk: what is there now may lie outside the caches. The next recovery goes
/// by what it finds then.
fn check_unmoved(starts: &[Start], dir: &Path) -> Result<()> {
    let now = Start::at(dir).map_err(|e| Error::io("inspect", dir, &e))?;
    let start = starts.iter().find(|start| {
        dir.strip_prefix(&start.path)
            .is_ok_and(|below| now.real == start.real.join(below))
    });
    let Some(start) = start else {
        return Err(Error::new(format!(
            "{} leads to {} since the recovery found it",
            dir.display(),
            now.real.display()
        )));
    };
    if start.dev == now.dev {
        return Ok(());
    }
    Err(Error::new(format!(
        "{} is on another disk since the recovery found it",
        dir.display()
    )))
}

fn remove(ctx: &Ctx<'_>, path: &Path) -> Result<bool> {
    match ctx.fs.remove_file(path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(Error::io("remove", path, &e)),
    }
}

/// The extracted folder a `.partial` marker guards:
/// `cache/download/<module>/@v/<version>.partial` → `<module>@<version>`.
#[must_use]
pub fn partial_module_dir(modcache: &Path, marker: &Path) -> Option<PathBuf> {
    let rel = marker
        .strip_prefix(modcache.join("cache/download"))
        .ok()?
        .to_str()?;
    let rel = rel.strip_suffix(".partial")?;
    let (module, version) = rel.rsplit_once("/@v/")?;
    (!module.is_empty() && !version.is_empty() && !version.contains('/'))
        .then(|| modcache.join(format!("{module}@{version}")))
}

fn remove_partial_modules(
    ctx: &Ctx<'_>,
    run: &recovering::Run<'_>,
    volume: &Start,
    modcache: &Path,
) -> Result<usize> {
    let cache = match Start::at(modcache) {
        Ok(cache) => cache,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(Error::io("read", modcache, &e)),
    };
    let mut found = Walked::default();
    walk(
        ctx,
        run,
        volume,
        &modcache.join("cache/download"),
        &mut found,
    )?;
    let mut removed = 0;
    for (marker, _) in &found.files {
        let Some(dir) = partial_module_dir(modcache, marker) else {
            continue;
        };
        // Before a module, never between its folder and its marker.
        run.look()?;
        // A folder of the cache that is a link would take the deletion
        // elsewhere, or lead to a disk that is away. A marker without its
        // folder is harmless, so whatever cannot be told for sure keeps it:
        // by it Go extracts the module anew.
        let above = dir.parent().unwrap_or(modcache);
        if let Err(e) = check_unmoved(slice::from_ref(&cache), above) {
            ctx.log(&format!("recovery: kept {}: {e}", dir.display()));
            continue;
        }
        // Folder first: without its marker Go would trust it.
        match ctx.fs.remove_dir_all(&dir) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            Err(e) => return Err(Error::io("remove", &dir, &e)),
        }
        found.remove(ctx, marker)?;
    }
    Ok(removed)
}

/// Removes the temporary files of the dirty flag at the volume root: the
/// agent rewrites the flag every minute, and a pull in the middle of that
/// leaves one behind.
fn remove_flag_temporaries(ctx: &Ctx<'_>, mount: &Path) -> Result<usize> {
    let prefix = format!(".{DIRTY_NAME}.tmp-");
    let entries = match ctx.fs.read_dir(mount) {
        Ok(e) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(0),
        Err(e) => return Err(Error::io("read", mount, &e)),
    };
    let mut removed = 0;
    for path in entries {
        let ours = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with(&prefix));
        if ours && remove(ctx, &path)? {
            removed += 1;
        }
    }
    Ok(removed)
}

/// Verifies the volume and cleans every tool folder on it.
///
/// `bounds.seen` is when the volume was last seen in use, from its dirty
/// flag: when later than the newest write, it ends the window of recent
/// files instead. Writes after `bounds.attached` do not end it.
///
/// An eject that waits ends it early (see [`crate::recovering`]), at any
/// point but the check: whatever was deleted by then, a recovery from the
/// start deletes all of the rest.
///
/// # Errors
/// When `diskutil verifyVolume` reports a problem (nothing is deleted then),
/// a file cannot be removed, or an eject waits.
pub fn run(ctx: &Ctx<'_>, mount: &Path, bounds: Bounds) -> Result<Report> {
    let mut progress = recovering::Run::start(ctx, mount)?;
    let mut report = Report::default();
    let cleaned = check_and_clean(ctx, mount, bounds, &mut progress, &mut report);
    match cleaned {
        Ok(()) => {
            progress.done();
            ctx.log(&report.describe());
            Ok(report)
        }
        Err(e) => {
            if report != Report::default() {
                ctx.log(&format!("{}, before it ended early", report.describe()));
            }
            Err(e)
        }
    }
}

/// [`run`], counting in `report` what is deleted as it goes.
fn check_and_clean(
    ctx: &Ctx<'_>,
    mount: &Path,
    bounds: Bounds,
    progress: &mut recovering::Run<'_>,
    report: &mut Report,
) -> Result<()> {
    if let Err(e) = ctx.sys.verify_volume(mount) {
        let e = Error::new(format!(
            "{} failed verification, so dev-cache stays on the local folder; \
             repair it with Disk Utility First Aid, then run `dev-cache switch`: {e}",
            mount.display()
        ));
        progress.failed(mount, &e);
        return Err(e);
    }
    progress.clean()?;
    // After the check, which may mount the volume anew.
    let volume = Start::at(mount).map_err(|e| Error::io("read", mount, &e))?;
    if !bounds.recorded {
        progress.go_to_the_end();
    }
    let progress = &*progress;
    let root = Paths::external_target(mount);

    for tool in TOOLS.iter().filter(|t| t.recovery.go_partial) {
        report.partial_modules +=
            remove_partial_modules(ctx, progress, &volume, &root.join(tool.id))?;
    }

    volume.check_unmoved()?;
    report.leftovers += remove_flag_temporaries(ctx, mount)?;

    let now = ctx.sys.now();
    if bounds.seen.is_some_and(|s| s > now) {
        ctx.log(
            "the dirty flag says the volume was last seen in use later than the clock, \
             so the newest write alone ends the window of recent files",
        );
    }
    let mut recent = Walked::default();
    for tool in TOOLS {
        for sub in tool.recovery.recent {
            walk(
                ctx,
                progress,
                &volume,
                &root.join(tool.id).join(sub),
                &mut recent,
            )?;
        }
    }
    // Newest first, for a recovery that ends halfway: the next one finds the
    // end of its window among the files left. With the last writes gone but
    // one before the disconnect kept, that end only moves back, and the
    // window still holds every file this one would have deleted.
    // By name among equals: the walk returns them in no order.
    recent
        .files
        .sort_unstable_by(|(a, a_written), (b, b_written)| {
            b_written.cmp(a_written).then_with(|| a.cmp(b))
        });
    // A marker still there is one whose module was kept (see
    // `remove_partial_modules`): Go would trust the module without it.
    let kept = |path: &Path| {
        TOOLS
            .iter()
            .filter(|t| t.recovery.go_partial)
            .any(|t| partial_module_dir(&root.join(t.id), path).is_some())
    };
    for path in cut_short(&recent.files, now, bounds) {
        progress.tick()?;
        if kept(path) {
            continue;
        }
        if recent.remove(ctx, path)? {
            report.recent += 1;
        }
    }

    for tool in TOOLS {
        for (sub, suffix) in tool.recovery.leftovers {
            let mut found = Walked::default();
            walk(
                ctx,
                progress,
                &volume,
                &root.join(tool.id).join(sub),
                &mut found,
            )?;
            for (path, _) in &found.files {
                progress.tick()?;
                let matches = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| n.ends_with(suffix));
                if matches && found.remove(ctx, path)? {
                    report.leftovers += 1;
                }
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, MtimeOnly, Steps, TempDir, test_paths};
    use std::fs::{self, File, FileTimes, Metadata};
    use std::os::unix::fs::PermissionsExt as _;

    fn seen(at: SystemTime) -> Bounds {
        Bounds {
            seen: Some(at),
            attached: None,
            recorded: true,
        }
    }

    /// The volume is gone from the moment its root is listed.
    struct VolumeGoes;
    impl crate::fs::Fs for VolumeGoes {
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.create_dir_all(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
            RealFs.write_atomic(path, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_dir_all(path)
        }
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<PathBuf>> {
            fs::remove_dir(path)?;
            Ok(Vec::new())
        }
    }

    /// Notes the names of the files deleted.
    struct Order(std::cell::RefCell<Vec<String>>);
    impl crate::fs::Fs for Order {
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.create_dir_all(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
            RealFs.write_atomic(path, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            let name = path.file_name().unwrap().to_string_lossy().into_owned();
            self.0.borrow_mut().push(name);
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_dir_all(path)
        }
        fn change_time(&self) -> fn(&Metadata) -> Option<SystemTime> {
            |_| None
        }
    }

    #[test]
    fn a_recovery_deletes_the_newest_first() {
        // Ended after some, writes since the reattach would end the window
        // of the next one if they were all that is left.
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let mount = dir.path().join("vol");
        let build = Paths::external_target(&mount).join("go-build/00");
        fs::create_dir_all(&build).unwrap();
        let t = |m: u64| SystemTime::UNIX_EPOCH + Duration::from_mins(100_000 + m);
        for (name, at) in [("a", t(58)), ("b", t(70)), ("c", t(125))] {
            fs::write(build.join(name), "x").unwrap();
            File::options()
                .write(true)
                .open(build.join(name))
                .unwrap()
                .set_times(FileTimes::new().set_modified(at))
                .unwrap();
        }
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.now.set(t(130));
        let fs = Order(std::cell::RefCell::default());
        let ctx = Ctx {
            paths,
            fs: &fs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let bounds = Bounds {
            seen: Some(t(60)),
            attached: Some(t(61)),
            recorded: true,
        };
        assert_eq!(run(&ctx, &mount, bounds).unwrap().recent, 3);
        assert_eq!(*fs.0.borrow(), ["c", "b", "a"]);
    }

    #[test]
    fn writes_since_an_unnoticed_reattach_do_not_end_the_window() {
        let t = |m: u64| SystemTime::UNIX_EPOCH + Duration::from_mins(100_000 + m);
        let names =
            |v: Vec<&Path>| -> Vec<String> { v.iter().map(|p| p.display().to_string()).collect() };
        let files = |times: &[(&str, SystemTime)]| -> Vec<(PathBuf, SystemTime)> {
            times
                .iter()
                .map(|(p, at)| (PathBuf::from(p), *at))
                .collect()
        };
        // Seen at minute 60, cut short at 58, attached again at 61 before any
        // run noticed; builds wrote there until 125.
        let f = files(&[
            ("old", t(40)),
            ("cut", t(58)),
            ("after", t(70)),
            ("later", t(125)),
        ]);
        let bounds = Bounds {
            seen: Some(t(60)),
            attached: Some(t(61)),
            recorded: true,
        };
        assert_eq!(
            names(cut_short(&f, t(126), bounds)),
            ["cut", "after", "later"]
        );
        // Without the attach time the last build ends the window.
        assert_eq!(names(cut_short(&f, t(126), seen(t(60)))), ["later"]);
        // Without a sighting the newest write before the attach ends it.
        let unseen = Bounds {
            seen: None,
            ..bounds
        };
        assert_eq!(
            names(cut_short(&f, t(126), unseen)),
            ["cut", "after", "later"]
        );
        // A write in the second of the attach counts as before it.
        let same_second = files(&[
            ("old", t(40)),
            ("tail", t(61) + Duration::from_millis(500)),
            ("later", t(125)),
        ]);
        assert_eq!(
            names(cut_short(&same_second, t(126), unseen)),
            ["tail", "later"]
        );
        // No write before the attach: the newest up to now ends the window,
        // not one stamped ahead of the clock.
        let f = files(&[("after", t(70)), ("later", t(125)), ("future", t(300))]);
        assert_eq!(names(cut_short(&f, t(126), unseen)), ["later", "future"]);
        // An attach later than the clock bounds nothing past the clock: a
        // write between the clock and the attach does not end the window.
        let f = files(&[
            ("old", t(40)),
            ("cut", t(58)),
            ("between", t(150)),
            ("ahead", t(300)),
        ]);
        let ahead = Bounds {
            seen: None,
            attached: Some(t(200)),
            recorded: true,
        };
        assert_eq!(
            names(cut_short(&f, t(126), ahead)),
            ["cut", "between", "ahead"]
        );
    }

    fn touch(path: &Path, age: Duration, now: SystemTime) {
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
        let t = now - age;
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(t))
            .unwrap();
    }

    #[test]
    fn a_walk_finds_every_file_at_every_depth_and_follows_no_link() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let root = dir.path().join("cache");
        let now = SystemTime::now();
        let mut expected = Vec::new();
        // More folders than walkers, side by side and inside one another.
        for i in 0..3 * WALKERS {
            for sub in ["", "deps", "deps/deeper"] {
                let file = root.join(format!("{i:02}")).join(sub).join("f");
                touch(&file, Duration::from_mins(5), now);
                expected.push(file);
            }
        }
        fs::create_dir_all(root.join("empty")).unwrap();
        std::os::unix::fs::symlink(root.join("00"), root.join("link-to-folder")).unwrap();
        std::os::unix::fs::symlink(root.join("00/f"), root.join("link-to-file")).unwrap();

        let ctx = Ctx {
            paths: test_paths(&dir),
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::new(),
        };
        let run = recovering::Run::start(&ctx, dir.path()).unwrap();
        let mut walked = Walked::default();
        walk(
            &ctx,
            &run,
            &Start::at(dir.path()).unwrap(),
            &root,
            &mut walked,
        )
        .unwrap();
        let mut found = walked.files;
        found.sort();
        expected.sort();
        assert_eq!(
            found.iter().map(|(p, _)| p).collect::<Vec<_>>(),
            expected.iter().collect::<Vec<_>>()
        );
        let newest = now - Duration::from_mins(5);
        assert!(found.iter().all(|(_, t)| *t == newest));
        // A folder that is not there holds nothing.
        let mut walked = Walked::default();
        walk(
            &ctx,
            &run,
            &Start::at(dir.path()).unwrap(),
            &root.join("gone"),
            &mut walked,
        )
        .unwrap();
        assert!(walked.files.is_empty());
    }

    #[test]
    fn a_folder_that_is_gone_or_became_a_link_is_neither_read_nor_deleted_from() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let ctx = Ctx {
            paths: test_paths(&dir),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::new(),
        };
        let letter = dir.path().join("documents/00/letter");
        touch(&letter, Duration::ZERO, SystemTime::now());
        let cache = dir.path().join("cache");
        let folder = cache.join("00");
        let found = folder.join("letter");
        fs::create_dir(&cache).unwrap();
        let walked = Walked {
            files: Vec::new(),
            starts: vec![Start::at(&cache).unwrap()],
        };
        fs::remove_dir(&cache).unwrap();
        let fails = |start: &str| {
            let mut files = Found::default();
            let read = list(
                &walked.starts,
                &folder,
                ctime,
                &AtomicBool::new(false),
                &mut files,
            );
            assert!(files.files.is_empty() && files.dirs.is_empty());
            for err in [read.unwrap_err(), walked.remove(&ctx, &found).unwrap_err()] {
                assert!(err.message().starts_with(start), "{err}");
            }
        };
        // As when the disk was pulled: not an empty folder.
        fails(&format!("inspect {}: ", folder.display()));
        // The folder above it, so that the last part is a real folder.
        std::os::unix::fs::symlink(dir.path().join("documents"), &cache).unwrap();
        fails(&format!("{} leads to ", folder.display()));
        // The folder itself.
        fs::remove_file(&cache).unwrap();
        fs::create_dir(&cache).unwrap();
        std::os::unix::fs::symlink(letter.parent().unwrap(), &folder).unwrap();
        fails(&format!("{} leads to ", folder.display()));
        assert!(letter.exists());
        // The same path on another disk, as when a plain folder takes the
        // place of the mount point.
        fs::remove_file(&folder).unwrap();
        fs::create_dir(&folder).unwrap();
        let mut start = Start::at(&cache).unwrap();
        start.dev += 1;
        let err = check_unmoved(&[start], &folder).unwrap_err();
        let disk = format!("{} is on another disk", folder.display());
        assert!(err.message().starts_with(&disk), "{err}");
    }

    #[test]
    fn a_disk_that_leaves_during_the_recovery_is_not_taken_for_empty_caches() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let ctx = Ctx {
            paths: test_paths(&dir),
            fs: &VolumeGoes,
            sys: &sys,
            exe: PathBuf::new(),
        };
        let mount = dir.path().join("vol");
        fs::create_dir(&mount).unwrap();
        let err = run(&ctx, &mount, Bounds::default()).unwrap_err();
        let start = format!("inspect {}: ", mount.display());
        assert!(err.message().starts_with(&start), "{err}");
    }

    #[test]
    fn a_half_extracted_module_behind_a_link_is_kept_with_its_marker() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now + Duration::from_hours(1));
        let ctx = Ctx {
            paths: test_paths(&dir),
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::new(),
        };
        let mount = dir.path().join("vol");
        let modcache = Paths::external_target(&mount).join("go-mod");
        let old = Duration::from_hours(2);
        let elsewhere = dir.path().join("documents");
        let kept = elsewhere.join("m@v1/letter");
        touch(&kept, old, now);
        fs::create_dir_all(&modcache).unwrap();
        std::os::unix::fs::symlink(&elsewhere, modcache.join("example.com")).unwrap();
        // As recent as can be: the deletion of recent files spares it too.
        let marker = modcache.join("cache/download/example.com/m/@v/v1.partial");
        touch(&marker, Duration::ZERO, now);
        // The same with the disk behind the link away.
        let away = dir.path().join("away");
        std::os::unix::fs::symlink(&away, modcache.join("example.org")).unwrap();
        let other = modcache.join("cache/download/example.org/m/@v/v1.partial");
        touch(&other, old, now);
        let report = run(&ctx, &mount, Bounds::default()).unwrap();
        assert_eq!(report.partial_modules, 0);
        assert!(kept.exists() && marker.exists() && other.exists());
    }

    #[test]
    fn a_cache_folder_that_is_a_link_is_cleaned_where_it_leads_only_while_it_does() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now);
        let ctx = Ctx {
            paths: test_paths(&dir),
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::new(),
        };
        let mount = dir.path().join("vol");
        let modcache = Paths::external_target(&mount).join("go-mod");
        // The module goes with its marker, found through the link.
        let elsewhere = dir.path().join("elsewhere");
        let marker = elsewhere.join("x/@v/v1.partial");
        touch(&marker, Duration::ZERO, now);
        touch(&modcache.join("x@v1/go.mod"), Duration::ZERO, now);
        fs::create_dir_all(modcache.join("cache")).unwrap();
        let download = modcache.join("cache/download");
        std::os::unix::fs::symlink(&elsewhere, &download).unwrap();
        let report = run(&ctx, &mount, Bounds::default()).unwrap();
        assert_eq!(report.partial_modules, 1);
        assert!(!marker.exists() && !modcache.join("x@v1").exists());

        // The link is replaced between the walk and the deletion.
        let kept = elsewhere.join("x/@v/v2.zip");
        touch(&kept, Duration::ZERO, now);
        let progress = recovering::Run::start(&ctx, &mount).unwrap();
        let mut walked = Walked::default();
        walk(
            &ctx,
            &progress,
            &Start::at(&mount).unwrap(),
            &download,
            &mut walked,
        )
        .unwrap();
        let found = download.join("x/@v/v2.zip");
        assert_eq!(walked.files, [(found.clone(), now)]);
        fs::remove_file(&download).unwrap();
        touch(&found, Duration::ZERO, now);
        walked.remove(&ctx, &found).unwrap_err();
        assert!(kept.exists() && found.exists());
    }

    /// The wish [`eject_comes`] leaves, and how many files it has dated.
    static WISH: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    static DATED: AtomicUsize = AtomicUsize::new(0);

    /// An eject comes to wait at the first file; each takes a while.
    fn eject_comes(_: &Metadata) -> Option<SystemTime> {
        if DATED.fetch_add(1, Ordering::Relaxed) == 0 {
            let wish = WISH.get().unwrap();
            fs::create_dir_all(wish.parent().unwrap()).unwrap();
            fs::write(wish, "").unwrap();
        }
        thread::sleep(Duration::from_millis(10));
        None
    }

    #[test]
    fn an_eject_stops_a_walk_inside_a_folder_and_no_thread_reads_on() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now);
        let paths = test_paths(&dir);
        let until = crate::events::secs(now) + 60;
        WISH.set(paths.eject_wanted_dir().join(format!("until-{until}")))
            .unwrap();
        for i in 0..1_000 {
            // One folder, so that no result comes before its end.
            let file = dir.path().join(format!("cache/00/{i}"));
            touch(&file, Duration::ZERO, now);
        }
        let ctx = Ctx {
            paths,
            fs: &Dated(eject_comes),
            sys: &sys,
            exe: PathBuf::new(),
        };
        let run = recovering::Run::start(&ctx, dir.path()).unwrap();
        let err = walk(
            &ctx,
            &run,
            &Start::at(dir.path()).unwrap(),
            &dir.path().join("cache"),
            &mut Walked::default(),
        )
        .unwrap_err();
        assert!(err.is_for_eject(), "{err}");
        let dated = DATED.load(Ordering::Relaxed);
        assert!(dated < 1_000, "{dated}");
        thread::sleep(Duration::from_millis(100));
        assert_eq!(DATED.load(Ordering::Relaxed), dated);
    }

    /// How many threads have come to [`meet`].
    static CAME: AtomicUsize = AtomicUsize::new(0);

    /// Waits for a second thread; the file is dated only when one comes.
    fn meet(_: &Metadata) -> Option<SystemTime> {
        CAME.fetch_add(1, Ordering::Relaxed);
        for _ in 0..12_000 {
            if CAME.load(Ordering::Relaxed) >= 2 {
                return Some(SystemTime::UNIX_EPOCH);
            }
            thread::sleep(Duration::from_millis(5));
        }
        None
    }

    /// Dates files with the function it holds; a walk changes nothing.
    struct Dated(fn(&Metadata) -> Option<SystemTime>);

    impl crate::fs::Fs for Dated {
        fn create_dir_all(&self, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn write_atomic(&self, _: &Path, _: &[u8]) -> std::io::Result<()> {
            unreachable!()
        }
        fn replace_symlink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn remove_file(&self, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn remove_dir_all(&self, _: &Path) -> std::io::Result<()> {
            unreachable!()
        }
        fn change_time(&self) -> fn(&Metadata) -> Option<SystemTime> {
            self.0
        }
    }

    #[test]
    fn a_walk_reads_several_folders_at_once() {
        let dir = TempDir::new();
        let sys = FakeSys::new(dir.path(), Steps::none());
        let now = SystemTime::now();
        touch(&dir.path().join("cache/00/a"), Duration::ZERO, now);
        touch(&dir.path().join("cache/01/b"), Duration::ZERO, now);
        let ctx = Ctx {
            paths: test_paths(&dir),
            fs: &Dated(meet),
            sys: &sys,
            exe: PathBuf::new(),
        };
        let run = recovering::Run::start(&ctx, dir.path()).unwrap();
        let mut walked = Walked::default();
        walk(
            &ctx,
            &run,
            &Start::at(dir.path()).unwrap(),
            &dir.path().join("cache"),
            &mut walked,
        )
        .unwrap();
        let found = walked.files;
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|(_, t)| *t == SystemTime::UNIX_EPOCH));
    }

    #[test]
    fn a_folder_that_cannot_be_read_fails_the_recovery_before_it_deletes() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now);
        let mount = dir.path().join("vol");
        let gb = Paths::external_target(&mount).join("go-build");
        for i in 0..2 * WALKERS {
            touch(&gb.join(format!("{i:02}/new-a")), Duration::ZERO, now);
        }
        let locked = gb.join("07");
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        let ctx = Ctx {
            paths,
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::new(),
        };
        let err = run(&ctx, &mount, Bounds::default()).unwrap_err();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
        assert!(
            err.message()
                .starts_with(&format!("read {}: ", locked.display())),
            "{err}"
        );
        for i in 0..2 * WALKERS {
            assert!(gb.join(format!("{i:02}/new-a")).exists());
        }
    }

    #[test]
    fn maps_partial_markers_to_module_folders() {
        let m = Path::new("/c/go-mod");
        assert_eq!(
            partial_module_dir(
                m,
                Path::new("/c/go-mod/cache/download/github.com/!foo/bar/@v/v1.2.3.partial")
            ),
            Some(PathBuf::from("/c/go-mod/github.com/!foo/bar@v1.2.3"))
        );
        assert_eq!(
            partial_module_dir(m, Path::new("/c/go-mod/cache/download/x/@v/v1.zip")),
            None
        );
        assert_eq!(
            partial_module_dir(m, Path::new("/c/go-mod/cache/download/@v/v1.partial")),
            None
        );
        assert_eq!(
            partial_module_dir(m, Path::new("/other/x/@v/v1.partial")),
            None
        );
    }

    #[test]
    fn written_time_is_the_change_time() {
        let t = |h: u64| SystemTime::UNIX_EPOCH + Duration::from_hours(1000 + h);
        // Ordinary writes: both times agree.
        assert_eq!(written_at(t(40), Some(t(40))), t(40));
        // A copy that kept an older mtime (`cp -p`, `tar`) was written when
        // it was copied.
        assert_eq!(written_at(t(10), Some(t(40))), t(40));
        // Stamped a day ahead: before and after the stamp's time, the later
        // of the two times would take the stamp.
        assert_eq!(written_at(t(24), Some(t(0))), t(0));
        // No change time: the mtime is all there is.
        assert_eq!(written_at(t(10), None), t(10));
    }

    #[test]
    fn the_window_ends_at_the_newest_write_up_to_now() {
        let t = |m: u64| SystemTime::UNIX_EPOCH + Duration::from_mins(100_000 + m);
        let files = |times: &[(&str, u64)]| -> Vec<(PathBuf, SystemTime)> {
            times
                .iter()
                .map(|(p, m)| (PathBuf::from(p), t(*m)))
                .collect()
        };
        let names =
            |v: Vec<&Path>| -> Vec<String> { v.iter().map(|p| p.display().to_string()).collect() };
        // The volume comes back an hour after the last write at minute 60.
        let f = files(&[("old", 49), ("edge", 50), ("new", 55), ("last", 60)]);
        assert_eq!(
            names(cut_short(&f, t(120), Bounds::default())),
            ["edge", "new", "last"]
        );
        // A time in the future does not end the window.
        let f = files(&[("old", 40), ("new", 55), ("last", 60), ("ahead", 500)]);
        assert_eq!(
            names(cut_short(&f, t(120), Bounds::default())),
            ["new", "last", "ahead"]
        );
        // A clock behind every write: the newest of them ends it.
        let f = files(&[("old", 40), ("new", 55), ("last", 60)]);
        assert_eq!(
            names(cut_short(&f, t(0), Bounds::default())),
            ["new", "last"]
        );
        assert!(cut_short(&[], t(0), Bounds::default()).is_empty());
    }

    #[test]
    fn a_sighting_moves_the_end_of_the_window_later() {
        let t = |m: u64| SystemTime::UNIX_EPOCH + Duration::from_mins(100_000 + m);
        let f: Vec<(PathBuf, SystemTime)> = [("old", 40), ("edge", 50), ("new", 55), ("last", 60)]
            .iter()
            .map(|(p, m)| (PathBuf::from(p), t(*m)))
            .collect();
        let names =
            |v: Vec<&Path>| -> Vec<String> { v.iter().map(|p| p.display().to_string()).collect() };
        // Seen 40 minutes after the last write: none was cut short.
        assert!(cut_short(&f, t(120), seen(t(100))).is_empty());
        // Seen 5 minutes after it: the window reaches back from the sighting.
        assert_eq!(names(cut_short(&f, t(120), seen(t(65)))), ["new", "last"]);
        // Seen before the last write: the write ends the window.
        assert_eq!(
            names(cut_short(&f, t(120), seen(t(30)))),
            ["edge", "new", "last"]
        );
        // Seen later than the clock: not trusted.
        assert_eq!(
            names(cut_short(&f, t(120), seen(t(121)))),
            ["edge", "new", "last"]
        );
        // A clock behind every write: a sighting up to it changes nothing.
        assert_eq!(
            names(cut_short(&f, t(0), seen(t(0)))),
            ["edge", "new", "last"]
        );
        // A sighting only ever keeps more than the newest write alone.
        for now in [0, 45, 58, 120] {
            let alone = cut_short(&f, t(now), Bounds::default());
            for at in [0, 30, 45, 52, 58, 65, 100, 200] {
                let with = cut_short(&f, t(now), seen(t(at)));
                assert!(
                    with.iter().all(|p| alone.contains(p)),
                    "now {now}, seen {at}"
                );
            }
        }
    }

    #[test]
    fn a_stamp_whose_time_has_passed_does_not_move_the_window() {
        // Written now (real time, so ctime is now); one file was stamped an
        // hour ahead. The volume comes back two hours later, after the
        // stamp's time: the stamp must not become the newest write, or the
        // window would end an hour after the real writes and miss them.
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let real = SystemTime::now();
        sys.now.set(real + Duration::from_hours(2));
        let mount = dir.path().join("vol");
        let gb = Paths::external_target(&mount).join("go-build");
        let out = Paths::external_target(&mount).join("cargo-build/ab/cdef/debug/build/x/out");
        let min = |m: u64| Duration::from_secs(m * 60);
        touch(&gb.join("01/new"), min(5), real);
        touch(&gb.join("02/newest"), min(1), real);
        touch(
            &out.join("stamped.rs"),
            Duration::ZERO,
            real + Duration::from_hours(1),
        );
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(run(&ctx, &mount, Bounds::default()).unwrap().recent, 3);
        assert!(!gb.join("01/new").exists());
        assert!(!gb.join("02/newest").exists());
        assert!(!out.join("stamped.rs").exists());
    }

    #[test]
    fn a_clock_behind_every_write_still_counts_them_all() {
        // Every write is later than the clock: the newest of them ends the
        // window.
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now - Duration::from_hours(2));
        let mount = dir.path().join("vol");
        let gb = Paths::external_target(&mount).join("go-build");
        let min = |m: u64| Duration::from_secs(m * 60);
        touch(&gb.join("00/old"), min(60), now);
        touch(&gb.join("01/new"), min(5), now);
        touch(&gb.join("02/newest"), min(1), now);
        let ctx = Ctx {
            paths,
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(run(&ctx, &mount, Bounds::default()).unwrap().recent, 2);
        assert!(gb.join("00/old").exists());
        assert!(!gb.join("01/new").exists());
        assert!(!gb.join("02/newest").exists());
    }

    #[test]
    fn cleans_recent_files_partial_modules_and_leftovers() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        // File times are the mtimes set here (see `MtimeOnly`); the volume
        // comes back an hour after the last write.
        let now = SystemTime::now();
        sys.now.set(now + Duration::from_hours(1));
        let mount = dir.path().join("vol");
        let root = Paths::external_target(&mount);
        let gb = root.join("go-build");
        let gm = root.join("go-mod");
        let min = |m: u64| Duration::from_secs(m * 60);

        touch(&gb.join("00/old-a"), min(60), now);
        touch(&gb.join("01/new-a"), min(5), now);
        touch(&gb.join("02/newest-d"), min(1), now);
        // Half-extracted module: marker plus a read-only folder.
        let marker = gm.join("cache/download/example.com/m/@v/v1.0.0.partial");
        touch(&marker, min(120), now);
        let module = gm.join("example.com/m@v1.0.0");
        touch(&module.join("go.mod"), min(120), now);
        touch(&module.join("Cargo.lock"), min(120), now);
        fs::set_permissions(&module, fs::Permissions::from_mode(0o555)).unwrap();
        // A complete module keeps its own lock file.
        touch(&gm.join("example.com/ok@v1.0.0/Cargo.lock"), min(120), now);
        touch(
            &gm.join("cache/download/example.com/ok/@v/v1.0.0.lock"),
            min(120),
            now,
        );
        touch(
            &gm.join("cache/download/example.com/ok/@v/v1.0.0.zip123.tmp"),
            min(120),
            now,
        );
        touch(
            &gm.join("cache/download/example.com/ok/@v/v1.0.0.zip"),
            min(120),
            now,
        );
        // Hugging Face: incomplete blob, stale lock, snapshot symlink named *.lock.
        let hf = root.join("huggingface/hub");
        touch(&hf.join("models--a/blobs/abc.incomplete"), min(120), now);
        touch(&hf.join(".locks/models--a/abc.lock"), min(120), now);
        touch(&hf.join("models--a/blobs/def"), min(120), now);
        fs::create_dir_all(hf.join("models--a/snapshots/s")).unwrap();
        std::os::unix::fs::symlink(
            "../../blobs/def",
            hf.join("models--a/snapshots/s/poetry.lock"),
        )
        .unwrap();
        // Cargo: old units stay, recent ones go. A build script stamped one
        // file a day ahead; the window still ends at the current time.
        let cb = root.join("cargo-build/ab/cdef/debug");
        touch(&cb.join("deps/libold.rlib"), min(60), now);
        touch(&cb.join("deps/libnew.rlib"), min(2), now);
        touch(
            &cb.join("build/x/out/stamped"),
            Duration::ZERO,
            now + Duration::from_hours(24),
        );
        // tart is never cleaned.
        touch(&root.join("tart/vms/a/disk.img"), min(0), now);

        let ctx = Ctx {
            paths,
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        let report = run(&ctx, &mount, Bounds::default()).unwrap();
        assert_eq!(
            report,
            Report {
                recent: 4,
                leftovers: 4,
                partial_modules: 1
            }
        );
        assert!(gb.join("00/old-a").exists());
        assert!(!gb.join("01/new-a").exists());
        assert!(!gb.join("02/newest-d").exists());
        assert!(cb.join("deps/libold.rlib").exists());
        assert!(!cb.join("deps/libnew.rlib").exists());
        assert!(!cb.join("build/x/out/stamped").exists());
        assert!(!module.exists());
        assert!(!marker.exists());
        assert!(gm.join("example.com/ok@v1.0.0/Cargo.lock").exists());
        assert!(
            gm.join("cache/download/example.com/ok/@v/v1.0.0.zip")
                .exists()
        );
        assert!(
            !gm.join("cache/download/example.com/ok/@v/v1.0.0.lock")
                .exists()
        );
        assert!(
            hf.join("models--a/snapshots/s/poetry.lock")
                .symlink_metadata()
                .is_ok()
        );
        assert!(hf.join("models--a/blobs/def").exists());
        assert!(root.join("tart/vms/a/disk.img").exists());
        assert!(report.describe().contains("4 recently written"));
        assert_eq!(
            report.to_json().get("leftovers_deleted").unwrap().as_i64(),
            Some(4)
        );

        // A second run finds nothing left to do.
        let again = run(&ctx, &mount, Bounds::default()).unwrap();
        assert_eq!(again.partial_modules, 0);
    }

    #[test]
    fn hugging_face_files_written_just_before_go_and_links_stay() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now + Duration::from_hours(1));
        let mount = dir.path().join("vol");
        let hf = Paths::external_target(&mount).join("huggingface/hub");
        let min = |m: u64| Duration::from_secs(m * 60);
        // A model fetched long ago, and one whose blob (in the shared blob
        // store of huggingface_hub 2.8) and ref were written just before the
        // disconnect.
        touch(&hf.join("models--a/blobs/old"), min(120), now);
        touch(&hf.join("blobs/12/1234"), min(3), now);
        touch(&hf.join("models--b/refs/main"), min(3), now);
        let snapshot = hf.join("models--b/snapshots/s");
        fs::create_dir_all(&snapshot).unwrap();
        std::os::unix::fs::symlink("../../../blobs/12/1234", snapshot.join("model.safetensors"))
            .unwrap();
        let ctx = Ctx {
            paths,
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(run(&ctx, &mount, Bounds::default()).unwrap().recent, 2);
        assert!(hf.join("models--a/blobs/old").exists());
        assert!(!hf.join("blobs/12/1234").exists());
        assert!(!hf.join("models--b/refs/main").exists());
        // The link stays and dangles, so the hub downloads the file again.
        assert!(
            snapshot
                .join("model.safetensors")
                .symlink_metadata()
                .is_ok()
        );
    }

    #[test]
    fn stale_go_module_locks_older_than_the_window_go_too() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now);
        let mount = dir.path().join("vol");
        let gm = Paths::external_target(&mount).join("go-mod");
        let ok = gm.join("cache/download/example.com/ok/@v");
        let min = |m: u64| Duration::from_secs(m * 60);
        for name in ["v1.0.0.lock", "v1.0.0.zip123.tmp", "v1.0.0.zip"] {
            touch(&ok.join(name), min(120), now);
        }
        let info = gm.join("cache/download/example.com/new/@v/v2.0.0.info");
        touch(&info, min(1), now);

        let ctx = Ctx {
            paths,
            fs: &MtimeOnly,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(
            run(&ctx, &mount, Bounds::default()).unwrap(),
            Report {
                recent: 1,
                leftovers: 2,
                partial_modules: 0
            }
        );
        assert!(!info.exists());
        assert!(!ok.join("v1.0.0.lock").exists());
        assert!(!ok.join("v1.0.0.zip123.tmp").exists());
        assert!(ok.join("v1.0.0.zip").exists());
    }

    #[test]
    fn a_copy_that_kept_an_older_mtime_counts_as_written_when_copied() {
        // `cp -p` writes the data, then sets the old mtime: the ctime is the
        // copy time. Cut short now, it must go with the other recent writes.
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let now = SystemTime::now();
        sys.now.set(now + Duration::from_mins(1));
        let mount = dir.path().join("vol");
        let cb = Paths::external_target(&mount).join("cargo-build/ab/cdef/debug");
        touch(&cb.join("deps/libnew.rlib"), Duration::ZERO, now);
        touch(
            &cb.join("build/x/out/copied.rs"),
            Duration::from_hours(2),
            now,
        );
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(run(&ctx, &mount, Bounds::default()).unwrap().recent, 2);
        assert!(!cb.join("build/x/out/copied.rs").exists());
    }

    #[test]
    fn after_the_clock_went_back_a_copy_still_counts_as_written_when_copied() {
        // Both files were written just now (their ctime), one as a `cp -p`
        // copy with an mtime three hours old; then the clock went back an
        // hour. Every ctime is ahead of the clock, and still the time to go
        // by: the mtimes would end the window two hours ago and keep the copy.
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let real = SystemTime::now();
        sys.now.set(real - Duration::from_hours(1));
        let mount = dir.path().join("vol");
        let cb = Paths::external_target(&mount).join("cargo-build/ab/cdef/debug");
        touch(&cb.join("deps/libnew.rlib"), Duration::from_hours(2), real);
        touch(
            &cb.join("build/x/out/copied.rs"),
            Duration::from_hours(3),
            real,
        );
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(run(&ctx, &mount, Bounds::default()).unwrap().recent, 2);
        assert!(!cb.join("build/x/out/copied.rs").exists());
    }

    #[test]
    fn failed_verification_deletes_nothing() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        *sys.verify_error.borrow_mut() = Some("invalid b-tree".into());
        let mount = dir.path().join("vol");
        let file = Paths::external_target(&mount).join("go-build/00/x");
        touch(&file, Duration::ZERO, SystemTime::now());
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        let err = run(&ctx, &mount, Bounds::default()).unwrap_err();
        assert!(err.message().contains("First Aid"), "{err}");
        assert!(file.exists());
    }

    #[test]
    fn removes_temporary_flag_files_a_pull_left_at_the_root() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mount = dir.path().join("vol");
        fs::create_dir_all(&mount).unwrap();
        let tmp = mount.join("..dev-cache-dirty.tmp-123-0");
        let keep = [
            mount.join(".dev-cache-dirty"),
            mount.join(".other.tmp-123-0"),
            mount.join("..dev-cache-dirty"),
        ];
        for f in keep.iter().chain([&tmp]) {
            fs::write(f, "x").unwrap();
        }
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        assert_eq!(run(&ctx, &mount, Bounds::default()).unwrap().leftovers, 1);
        assert!(!tmp.exists());
        for f in &keep {
            assert!(f.exists(), "{}", f.display());
        }
    }

    #[test]
    fn empty_volume_is_fine() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        let mount = dir.path().join("vol");
        fs::create_dir(&mount).unwrap();
        assert_eq!(
            run(&ctx, &mount, Bounds::default()).unwrap(),
            Report::default()
        );
    }
}
