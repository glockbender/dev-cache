//! Removing Cargo and SwiftPM build folders that no build has used for a
//! while, and SwiftPM ones whose package is gone.
//!
//! `{workspace-path-hash}` gives every workspace (and every worktree) its own
//! folder `cargo-build/<2 hex>/<14 hex>`. Nothing in it records the
//! workspace's path, so a deleted workspace leaves its folder behind, and
//! only age can tell an abandoned folder. Age is the newest write inside the
//! folder: Cargo writes nothing there on a build without changes, so it is
//! the last compile, not the last use. A folder removed too early only costs
//! a full rebuild.
//!
//! SwiftPM's folders, `swiftpm/<16 hex>`, have their package recorded (see
//! `swiftpm`), so a folder whose package is gone, or whose `.build` is no
//! longer dev-cache's link, goes whatever its age. A package missing along
//! with the folder it was in may be on a disk that is not mounted: it
//! counts as gone only once it has been missing longer than the age limit,
//! and for at least 30 days.
//! One whose package still links it is emptied rather than removed: a link
//! to a folder that does not exist fails the next build.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::recovery::times;
use crate::swiftpm::{self, Found};
use crate::switch;
use crate::tools;
use crate::volume::{self, Volume};

pub mod local;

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
    /// A SwiftPM folder whose package is gone or no longer links it.
    pub package_gone: bool,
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
    /// Folders that could not be measured or removed, with the reason.
    pub failed: Vec<(PathBuf, String)>,
    /// Places left alone, with the reason.
    pub skipped: Vec<String>,
    /// Why the run stopped before the end, if it did.
    pub stopped: Option<String>,
}

impl Prune {
    /// A report with nothing done yet.
    #[must_use]
    pub const fn new(older_than_days: u64, dry_run: bool) -> Self {
        Self {
            dry_run,
            older_than_days,
            removed: Vec::new(),
            kept: 0,
            failed: Vec::new(),
            skipped: Vec::new(),
            stopped: None,
        }
    }

    /// Whether every folder was handled.
    #[must_use]
    pub const fn complete(&self) -> bool {
        self.failed.is_empty() && self.stopped.is_none()
    }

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
                    ("package_gone", Json::Bool(f.package_gone)),
                ])
            })
            .collect();
        let failed = self
            .failed
            .iter()
            .map(|(p, e)| {
                Json::obj([
                    ("path", Json::str(p.display().to_string())),
                    ("error", Json::str(e.clone())),
                ])
            })
            .collect();
        Json::obj([
            ("dry_run", Json::Bool(self.dry_run)),
            ("older_than_days", int(self.older_than_days)),
            ("removed", Json::Arr(removed)),
            ("kept", int(u64::try_from(self.kept).unwrap_or(u64::MAX))),
            ("freed_bytes", int(self.freed())),
            ("failed", Json::Arr(failed)),
            (
                "skipped",
                Json::Arr(self.skipped.iter().map(Json::str).collect()),
            ),
            ("stopped", Json::opt_str(self.stopped.clone())),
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
                    "{verb} {} ({}, {})",
                    f.path.display(),
                    size(f.bytes),
                    if f.package_gone {
                        "its package is gone or no longer links it".to_owned()
                    } else {
                        format!("last build {} days ago", f.idle_days)
                    }
                )
            })
            .collect();
        lines.extend(
            self.failed
                .iter()
                .map(|(p, e)| format!("could not handle {}: {e}", p.display())),
        );
        lines.extend(self.skipped.iter().map(|s| format!("skipped: {s}")));
        lines.extend(self.stopped.iter().cloned());
        lines.push(if self.removed.is_empty() && !self.complete() {
            format!("nothing removed; {} younger folders kept", self.kept)
        } else if self.removed.is_empty() {
            format!(
                "no build folder is older than {} days; {} kept",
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

/// Processes that write into Cargo's and SwiftPM's build folders.
fn cargo_writers() -> Vec<&'static str> {
    let mut names: Vec<&'static str> = [TOOL, swiftpm::TOOL]
        .iter()
        .filter_map(|id| tools::find(id))
        .flat_map(|t| t.writers.iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Removes the idle build folders of `cargo-build` and `swiftpm`, in the
/// local folder and on the volume if attached.
///
/// Idle: nothing written for `older_than_days`, or, for `swiftpm`, the
/// package is gone.
///
/// # Errors
/// When not set up, the lock is held too long, or Cargo or Swift builds run (unless
/// `dry_run`). Trouble during the run is in the report instead.
pub fn run(ctx: &Ctx<'_>, older_than_days: u64, dry_run: bool) -> Result<Prune> {
    let state = ctx.require_state()?;
    // A dry run only reads, so it does not hold up a switch.
    let _lock = if dry_run {
        None
    } else {
        Some(lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?)
    };
    if !dry_run {
        let busy = ctx.sys.processes_named(&cargo_writers())?;
        if !busy.is_empty() {
            return Err(Error::new(format!(
                "Cargo or SwiftPM builds are running ({}); prune again when they end",
                switch::describe_procs(&busy)
            )));
        }
    }
    let mut targets = vec![ctx.paths.local_target()];
    let mut skipped = Vec::new();
    if let Volume::Ready { mount, uuid } =
        volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref())
    {
        // A flag an eject removed before an unmount it did not see through
        // comes back first, if the disk left meanwhile.
        if !dry_run {
            switch::settle_cleared_flag(ctx, &mount, &uuid)?;
        }
        if owes_recovery(ctx, &mount)? {
            skipped.push(format!(
                "{} was not ejected cleanly and is not recovered yet; \
                 `dev-cache switch` recovers it",
                mount.display()
            ));
        } else {
            targets.push(Paths::external_target(&mount));
        }
    }
    let roots = |tool: &str| -> Vec<PathBuf> { targets.iter().map(|t| t.join(tool)).collect() };
    let mut prune = prune_roots(ctx, &roots(TOOL), older_than_days, dry_run);
    if prune.stopped.is_none() {
        prune_swiftpm(ctx, &roots(swiftpm::TOOL), &mut prune);
    }
    prune.skipped.splice(0..0, skipped);
    if !dry_run && (!prune.removed.is_empty() || !prune.complete()) {
        ctx.log(&format!(
            "pruned {} build folders older than {older_than_days} days or of packages gone ({}); {} failed{}",
            prune.removed.len(),
            size(prune.freed()),
            prune.failed.len(),
            prune
                .stopped
                .as_ref()
                .map_or(String::new(), |s| format!("; {s}"))
        ));
    }
    Ok(prune)
}

/// Whether the volume at `mount` still waits for recovery: its dirty flag
/// is set while the link points elsewhere. Its files are not to be trusted
/// or touched until then.
///
/// # Errors
/// When the link cannot be read.
pub fn owes_recovery(ctx: &Ctx<'_>, mount: &Path) -> Result<bool> {
    let on_volume =
        switch::current_link(ctx)?.as_deref() == Some(Paths::external_target(mount).as_path());
    Ok(!on_volume && ctx.fs.symlink_metadata(&switch::dirty_flag(mount)).is_ok())
}

/// Whether `path` is named like a `{workspace-path-hash}` part: `len`
/// lowercase hex digits.
fn hex_named(path: &Path, len: usize) -> bool {
    path.file_name().and_then(|n| n.to_str()).is_some_and(|n| {
        n.len() == len
            && n.chars()
                .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
    })
}

/// The work of [`run`] on the given `cargo-build` folders.
///
/// Only folders shaped `<2 hex>/<14 hex>` are considered, and a root that is
/// a symlink is not followed. A root or group that cannot be read is
/// reported and skipped; `ps` failing stops the run. Either way the report
/// keeps what was already removed.
#[must_use]
pub fn prune_roots(ctx: &Ctx<'_>, roots: &[PathBuf], older_than_days: u64, dry_run: bool) -> Prune {
    let now = ctx.sys.now();
    let limit = DAY.saturating_mul(u32::try_from(older_than_days).unwrap_or(u32::MAX));
    let mut prune = Prune::new(older_than_days, dry_run);
    // Taken before any root is walked: a disk can be pulled while an
    // earlier root is still being pruned.
    let found: Vec<_> = roots.iter().map(|r| ctx.fs.symlink_metadata(r)).collect();
    for (root, meta) in roots.iter().zip(found) {
        if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
            prune.skipped.push(format!(
                "{} is a symlink; prune does not follow it",
                root.display()
            ));
            continue;
        }
        let groups = match dirs(ctx, root) {
            Ok(g) => g,
            Err(e) => {
                prune.failed.push((root.clone(), e.message().to_owned()));
                continue;
            }
        };
        for group in groups.into_iter().filter(|g| hex_named(g, 2)) {
            let folders = match dirs(ctx, &group) {
                Ok(f) => f,
                Err(e) => {
                    prune.failed.push((group, e.message().to_owned()));
                    continue;
                }
            };
            for folder in folders.into_iter().filter(|f| hex_named(f, 14)) {
                let (newest, bytes) = match measure(ctx, &folder, now) {
                    Ok(Some(m)) => m,
                    Ok(None) => continue,
                    Err(e) => {
                        prune.failed.push((folder, e.message().to_owned()));
                        continue;
                    }
                };
                let idle = now.duration_since(newest).unwrap_or(Duration::ZERO);
                if idle < limit {
                    prune.kept += 1;
                    continue;
                }
                if !dry_run {
                    // A build can start in an old folder at any time.
                    match ctx.sys.processes_named(&cargo_writers()) {
                        Ok(busy) if busy.is_empty() => {}
                        Ok(busy) => {
                            prune.stopped = Some(format!(
                                "stopped: Cargo or SwiftPM builds started ({}); prune again when they end",
                                switch::describe_procs(&busy)
                            ));
                            return prune;
                        }
                        Err(e) => {
                            prune.stopped = Some(format!(
                                "stopped: cannot tell whether builds run ({}); prune again",
                                e.message()
                            ));
                            return prune;
                        }
                    }
                    match ctx.fs.remove_dir_all(&folder) {
                        Ok(()) => {}
                        // Gone already, or its volume is: nothing was freed.
                        Err(e) if e.kind() == ErrorKind::NotFound => continue,
                        Err(e) => {
                            let reason = Error::io("remove", &folder, &e).message().to_owned();
                            prune.failed.push((folder, reason));
                            continue;
                        }
                    }
                }
                prune.removed.push(Folder {
                    path: folder,
                    bytes,
                    idle_days: idle.as_secs() / DAY.as_secs(),
                    package_gone: false,
                });
            }
            // Only an empty group goes: never what Cargo just put in it.
            if !dry_run {
                match ctx.fs.remove_dir(&group) {
                    Err(e)
                        if !matches!(
                            e.kind(),
                            ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty
                        ) =>
                    {
                        let reason = Error::io("remove", &group, &e).message().to_owned();
                        prune.failed.push((group, reason));
                    }
                    _ => {}
                }
            }
        }
        // A pulled disk takes its mount point with it: every folder then
        // reads as gone, which must not pass for a finished run.
        if meta.is_ok() && ctx.fs.symlink_metadata(root).is_err() {
            prune.stopped = Some(format!(
                "stopped: {} disappeared during the run (disk disconnected?); \
                 prune again when it is back",
                root.display()
            ));
        }
    }
    prune
}

/// What a look at a recorded package found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Standing {
    /// A folder that is there, and does not say it is done with dev-cache.
    Present,
    /// Cannot be looked at (permission denied): only a clear sign removes a
    /// young folder.
    Unreadable,
    /// Gone from a folder that is still there, or its `.build` is no longer
    /// dev-cache's link (a build folder or another link took its place).
    Gone,
    /// Missing along with the folder it was in, as on a disk that is not
    /// mounted, or something other than a folder in its place.
    Away,
}

fn standing(ctx: &Ctx<'_>, package: &Path) -> Standing {
    match ctx.fs.symlink_metadata(package) {
        Err(e) if e.kind() == ErrorKind::NotFound => {
            let parent = package
                .parent()
                .is_some_and(|p| ctx.fs.symlink_metadata(p).is_ok_and(|m| m.is_dir()));
            if parent {
                Standing::Gone
            } else {
                Standing::Away
            }
        }
        Err(e) if e.kind() == ErrorKind::NotADirectory => Standing::Away,
        Err(_) => Standing::Unreadable,
        Ok(m) if m.is_dir() => {
            if matches!(swiftpm::look(ctx, package), Ok(Found::Left(_))) {
                Standing::Gone
            } else {
                Standing::Present
            }
        }
        Ok(_) => Standing::Away,
    }
}

/// Whether a recorded package still uses its folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// It does, or may.
    InUse,
    /// It does not: its folders go whatever their age.
    Gone,
    /// Missing for longer than the age limit and than [`MISSING_AT_LEAST`],
    /// with a folder that holds files written within the age limit: none of
    /// its folders goes yet. A build writes there only while the package is
    /// present, so a young folder means it was seen lately.
    /// [`settle_expired`] makes it [`Verdict::Gone`] once all are idle.
    Expired,
}

/// What [`judge`] made of the recorded packages.
struct Judged {
    /// Each package's verdict, in the record's order.
    verdicts: Vec<Verdict>,
    /// Packages found missing that had no time recorded yet.
    away_now: Vec<PathBuf>,
    /// Packages with a time recorded that were found.
    back: Vec<PathBuf>,
}

/// How long a package must have been missing, at the least, to count as
/// deleted, however few days `prune` is given: `--older-than 0` twice in a
/// row would otherwise forget every package on a disk that is not mounted.
/// Forgetting frees no space: idle folders are emptied by age anyway.
const MISSING_AT_LEAST: Duration = DAY.saturating_mul(30);

/// Looks at each recorded package once, before any folder goes: one away
/// has expired once the record says it has been missing since `limit`
/// before `now` or earlier ([`MISSING_AT_LEAST`] when that is longer), and
/// is then settled by [`settle_expired`].
fn judge(
    ctx: &Ctx<'_>,
    registry: &swiftpm::Registry,
    (now, limit): (i64, Duration),
    roots: &[PathBuf],
    failed: &mut Vec<(PathBuf, String)>,
) -> Judged {
    let missing = limit.max(MISSING_AT_LEAST);
    let secs = i64::try_from(missing.as_secs()).unwrap_or(i64::MAX);
    let mut judged = Judged {
        verdicts: Vec::new(),
        away_now: Vec::new(),
        back: Vec::new(),
    };
    for p in &registry.packages {
        let since = registry.missing_since(p);
        let verdict = match standing(ctx, p) {
            Standing::Gone => Verdict::Gone,
            Standing::Unreadable => Verdict::InUse,
            Standing::Present => {
                if since.is_some() {
                    judged.back.push(p.clone());
                }
                Verdict::InUse
            }
            Standing::Away => match since {
                None => {
                    judged.away_now.push(p.clone());
                    Verdict::InUse
                }
                Some(since) if now.saturating_sub(since) >= secs => Verdict::Expired,
                Some(_) => Verdict::InUse,
            },
        };
        judged.verdicts.push(verdict);
    }
    settle_expired(ctx, roots, registry, &mut judged.verdicts, limit, failed);
    judged
}

/// Settles each expired package across `roots`: gone once its folder in
/// every root holds no bytes or has been idle `limit`, else left whole. A
/// recent build in one root says the package was seen lately, and a folder
/// removed while the record stays would only be made again by the next
/// switch. An empty folder counts as idle however young: dev-cache makes
/// it so (`prune`, a switch, `prune --local`), and a build leaves files.
fn settle_expired(
    ctx: &Ctx<'_>,
    roots: &[PathBuf],
    registry: &swiftpm::Registry,
    verdicts: &mut [Verdict],
    limit: Duration,
    failed: &mut Vec<(PathBuf, String)>,
) {
    let now = ctx.sys.now();
    for (package, verdict) in registry.packages.iter().zip(verdicts.iter_mut()) {
        if *verdict != Verdict::Expired {
            continue;
        }
        let name = swiftpm::folder_name(package);
        let mut idle = true;
        // A symlinked root is skipped by the run as well.
        for root in roots.iter().filter(|r| {
            !ctx.fs
                .symlink_metadata(r)
                .is_ok_and(|m| m.file_type().is_symlink())
        }) {
            let folder = root.join(&name);
            match measure(ctx, &folder, now) {
                Ok(None | Some((_, 0))) => {}
                Ok(Some((newest, _))) => {
                    idle &= now.duration_since(newest).unwrap_or(Duration::ZERO) >= limit;
                }
                // Named here: the run leaves an expired package's folders
                // alone. The record stays.
                Err(e) => {
                    failed.push((folder, e.message().to_owned()));
                    idle = false;
                }
            }
        }
        if idle {
            *verdict = Verdict::Gone;
        }
    }
}

/// The work of [`run`] on the given `swiftpm` folders, added to `prune`.
///
/// `<16 hex>` folders whose recorded package is gone go whatever their
/// age, the others once idle for `prune.older_than_days`. A package missing
/// along with the folder it was in counts as gone once it has been missing
/// that long and at least 30 days, from the first prune that found it so,
/// and its folders in every root are empty or have been idle for
/// `prune.older_than_days`. The record keeps that time until a prune, a
/// sweep or `swiftpm link` finds it again. A removed folder whose package
/// still links it is made again, empty. Packages whose folder went are forgotten;
/// a dry run records and forgets nothing.
pub fn prune_swiftpm(ctx: &Ctx<'_>, roots: &[PathBuf], prune: &mut Prune) {
    let registry = match swiftpm::Registry::load(ctx.fs, &ctx.paths) {
        Ok(r) => r,
        Err(e) => {
            prune
                .failed
                .push((ctx.paths.swiftpm_file(), e.message().to_owned()));
            return;
        }
    };
    let limit = DAY.saturating_mul(u32::try_from(prune.older_than_days).unwrap_or(u32::MAX));
    let now = crate::events::secs(ctx.sys.now());
    let Judged {
        verdicts,
        away_now,
        back,
    } = judge(ctx, &registry, (now, limit), roots, &mut prune.failed);
    let mut forget: Vec<PathBuf> = Vec::new();
    let mut keep: Vec<PathBuf> = Vec::new();
    let found: Vec<_> = roots.iter().map(|r| ctx.fs.symlink_metadata(r)).collect();
    for (root, meta) in roots.iter().zip(found) {
        if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
            prune.skipped.push(format!(
                "{} is a symlink; prune does not follow it",
                root.display()
            ));
            continue;
        }
        let folders = match dirs(ctx, root) {
            Ok(f) => f,
            Err(e) => {
                prune.failed.push((root.clone(), e.message().to_owned()));
                continue;
            }
        };
        for folder in folders {
            let Some(name) = folder
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| swiftpm::is_folder_name(n))
            else {
                continue;
            };
            let found = registry
                .packages
                .iter()
                .zip(&verdicts)
                .find(|(p, _)| swiftpm::folder_name(p) == name);
            let verdict = found.map(|(_, v)| *v);
            let failures = prune.failed.len();
            let Some(gone) = swiftpm_folder(ctx, folder, verdict, limit, prune) else {
                break;
            };
            // Forgotten only once its folder went: one left behind, or the
            // folders of an expired package one of which is young, keep its
            // record, so the next prune still sees the package.
            if let Some((p, v)) = found {
                if gone && prune.failed.len() == failures {
                    forget.push(p.clone());
                } else if *v != Verdict::InUse {
                    keep.push(p.clone());
                }
            }
        }
        if prune.stopped.is_some() {
            break;
        }
        if meta.is_ok() && ctx.fs.symlink_metadata(root).is_err() {
            prune.stopped = Some(format!(
                "stopped: {} disappeared during the run (disk disconnected?); \
                 prune again when it is back",
                root.display()
            ));
            break;
        }
    }
    forget.retain(|p| !keep.contains(p));
    if prune.dry_run || (forget.is_empty() && away_now.is_empty() && back.is_empty()) {
        return;
    }
    // Read again: the record may have changed while folders were measured.
    let saved = swiftpm::Registry::load(ctx.fs, &ctx.paths).and_then(|mut r| {
        r.packages.retain(|p| !forget.contains(p));
        for p in &back {
            r.found(p);
        }
        for p in away_now {
            if r.missing_since(&p).is_none() {
                r.missing.push((p, now));
            }
        }
        r.save(ctx.fs, &ctx.paths)
    });
    if let Err(e) = saved {
        prune
            .failed
            .push((ctx.paths.swiftpm_file(), e.message().to_owned()));
    }
}

/// Prunes one `swiftpm` folder, given the verdict on its package if one is
/// recorded. Returns whether it went as its package's, which is then gone;
/// `None` when the run must stop (builds started, or `ps` failed), with
/// `prune.stopped` set.
fn swiftpm_folder(
    ctx: &Ctx<'_>,
    folder: PathBuf,
    verdict: Option<Verdict>,
    limit: Duration,
    prune: &mut Prune,
) -> Option<bool> {
    // Expired but written lately in some root: left whole until it is not.
    if verdict == Some(Verdict::Expired) {
        prune.kept += 1;
        return Some(false);
    }
    let now = ctx.sys.now();
    let (newest, bytes) = match measure(ctx, &folder, now) {
        Ok(Some(m)) => m,
        Ok(None) => return Some(verdict == Some(Verdict::Gone)),
        Err(e) => {
            prune.failed.push((folder, e.message().to_owned()));
            return Some(false);
        }
    };
    let idle = now.duration_since(newest).unwrap_or(Duration::ZERO);
    let gone = verdict == Some(Verdict::Gone);
    if !gone && idle < limit {
        prune.kept += 1;
        return Some(false);
    }
    if !prune.dry_run {
        match ctx.sys.processes_named(&cargo_writers()) {
            Ok(busy) if busy.is_empty() => {}
            Ok(busy) => {
                prune.stopped = Some(format!(
                    "stopped: Cargo or SwiftPM builds started ({}); prune again when they end",
                    switch::describe_procs(&busy)
                ));
                return None;
            }
            Err(e) => {
                prune.stopped = Some(format!(
                    "stopped: cannot tell whether builds run ({}); prune again",
                    e.message()
                ));
                return None;
            }
        }
        match ctx.fs.remove_dir_all(&folder) {
            Ok(()) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => return Some(gone),
            Err(e) => {
                let reason = Error::io("remove", &folder, &e).message().to_owned();
                prune.failed.push((folder, reason));
                return Some(false);
            }
        }
        // Still linked: the next build must find its folder.
        if verdict.is_some()
            && !gone
            && let Err(e) = ctx.fs.create_dir_all(&folder)
        {
            let reason = Error::io("create", &folder, &e).message().to_owned();
            prune.failed.push((folder.clone(), reason));
        }
    }
    prune.removed.push(Folder {
        path: folder,
        bytes,
        idle_days: idle.as_secs() / DAY.as_secs(),
        package_gone: gone,
    });
    Some(gone)
}

/// When a compile last wrote the file behind `meta`: its modification time
/// (mtime), except that an mtime later than the change time (ctime) was
/// stamped ahead, as a build script can do, and the ctime says when it was
/// written. Unlike recovery, prune does not judge by the ctime alone: a
/// change of metadata (a backup tool, `chmod -R`) is not a build and would
/// keep an abandoned folder young.
fn compiled(meta: &std::fs::Metadata, now: SystemTime) -> SystemTime {
    let (modified, changed) = times(meta);
    compiled_at(modified, changed, now)
}

/// See [`compiled`]. A ctime later than `now` means a clock set back; the
/// mtime is kept then.
fn compiled_at(modified: SystemTime, changed: Option<SystemTime>, now: SystemTime) -> SystemTime {
    match changed {
        Some(c) if modified > c && c <= now => c,
        _ => modified,
    }
}

/// The sub-folders of `dir`, symlinks excluded; none when it does not exist.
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

/// The newest write under `dir` (the folder itself included) and the bytes
/// of its files; `None` when `dir` is gone. Entries a running build deletes
/// meanwhile are skipped.
fn measure(ctx: &Ctx<'_>, dir: &Path, now: SystemTime) -> Result<Option<(SystemTime, u64)>> {
    let gone = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    let meta = match ctx.fs.symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if gone(&e) => return Ok(None),
        Err(e) => return Err(Error::io("inspect", dir, &e)),
    };
    let mut newest = compiled(&meta, now);
    let mut bytes = 0u64;
    let entries = match ctx.fs.read_dir(dir) {
        Ok(e) => e,
        Err(e) if gone(&e) => return Ok(None),
        Err(e) => return Err(Error::io("read", dir, &e)),
    };
    for path in entries {
        let meta = match ctx.fs.symlink_metadata(&path) {
            Ok(m) => m,
            Err(e) if gone(&e) => continue,
            Err(e) => return Err(Error::io("inspect", &path, &e)),
        };
        if meta.is_dir() {
            if let Some((n, b)) = measure(ctx, &path, now)? {
                newest = newest.max(n);
                bytes = bytes.saturating_add(b);
            }
        } else {
            newest = newest.max(compiled(&meta, now));
            bytes = bytes.saturating_add(meta.len());
        }
    }
    Ok(Some((newest, bytes)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fs, RealFs};
    use crate::sys::Proc;
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
    use std::fs::{self, File, FileTimes};
    use std::io;

    // Workspace folders as Cargo names them: <2 hex>/<14 hex>.
    const OLD: &str = "ab/00000000000001";
    const NEW: &str = "ab/00000000000002";
    const GONE: &str = "cd/00000000000003";
    const USED: &str = "ef/00000000000004";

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
        dir: TempDir,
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
                dir,
                sys,
                paths,
                local,
                external,
            }
        }
        fn ctx_with<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
            Ctx {
                paths: self.paths.clone(),
                fs,
                sys: &self.sys,
                exe: PathBuf::from("/x"),
            }
        }
        fn ctx(&self) -> Ctx<'_> {
            self.ctx_with(&RealFs)
        }
        fn prune(&self, dry_run: bool) -> Prune {
            let roots = [self.local.clone(), self.external.clone()];
            prune_roots(&self.ctx(), &roots, 30, dry_run)
        }
        fn now(&self) -> SystemTime {
            self.sys.now.get()
        }
    }

    fn days(n: u64) -> Duration {
        DAY * u32::try_from(n).unwrap()
    }

    fn paths_of(p: &Prune) -> Vec<PathBuf> {
        p.removed.iter().map(|f| f.path.clone()).collect()
    }

    #[test]
    fn removes_folders_idle_past_the_limit_in_both_places() {
        let w = World::new();
        let now = w.now();
        file(
            &w.external,
            &format!("{OLD}/debug/deps/liba.rlib"),
            days(45),
            now,
        );
        file(
            &w.external,
            &format!("{NEW}/debug/deps/libb.rlib"),
            days(2),
            now,
        );
        file(
            &w.local,
            &format!("{GONE}/debug/deps/libc.rlib"),
            days(31),
            now,
        );
        // Old units beside one recent rebuild: the folder is in use.
        file(
            &w.external,
            &format!("{USED}/debug/deps/libd.rlib"),
            days(90),
            now,
        );
        file(
            &w.external,
            &format!("{USED}/debug/deps/libe.rlib"),
            days(1),
            now,
        );

        let dry = w.prune(true);
        assert!(dry.dry_run && dry.complete());
        assert!(w.external.join(OLD).exists());
        assert!(dry.lines().last().unwrap().contains("dry run"));
        assert!(dry.lines()[0].starts_with("would remove"));

        let p = w.prune(false);
        assert_eq!(paths_of(&p), paths_of(&dry));
        assert_eq!(paths_of(&p), vec![w.local.join(GONE), w.external.join(OLD)]);
        assert_eq!(p.kept, 2);
        assert!(!w.external.join(OLD).exists());
        assert!(w.external.join(NEW).exists());
        assert!(w.external.join(USED).exists());
        // The emptied group goes; a group with a kept folder stays.
        assert!(!w.local.join("cd").exists());
        assert!(w.external.join("ab").exists());
        let old = &p.removed[1];
        assert_eq!((old.idle_days, old.bytes), (45, 10));
        assert_eq!(p.freed(), 20);
        assert!(
            p.lines()
                .last()
                .unwrap()
                .starts_with("freed 20 B in 2 folders; 2 younger")
        );
        let json = p.to_json();
        assert_eq!(json.get("freed_bytes"), Some(&Json::Int(20)));
        assert!(matches!(json.get("removed"), Some(Json::Arr(a)) if a.len() == 2));
        assert!(matches!(json.get("failed"), Some(Json::Arr(a)) if a.is_empty()));
    }

    #[test]
    fn leaves_other_names_symlinked_roots_and_stray_files_alone() {
        let w = World::new();
        let now = w.now();
        file(&w.local, "ab/not-a-hash/x", days(60), now);
        file(&w.local, "xyz/00000000000005/x", days(60), now);
        file(&w.local, "ab/00000000000007/x", days(60), now);
        fs::write(w.local.join("ab/.DS_Store"), "").unwrap();
        // The volume's cargo-build is a symlink to some other folder.
        let elsewhere = w.dir.path().join("elsewhere");
        file(&elsewhere, "ab/00000000000008/x", days(60), now);
        fs::create_dir_all(w.external.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &w.external).unwrap();

        let p = w.prune(false);
        assert_eq!(paths_of(&p), vec![w.local.join("ab/00000000000007")]);
        assert!(w.local.join("ab/not-a-hash").exists());
        assert!(w.local.join("xyz/00000000000005").exists());
        // The group keeps its stray file, so it stays.
        assert!(w.local.join("ab/.DS_Store").exists());
        assert!(elsewhere.join("ab/00000000000008").exists());
        assert_eq!(p.skipped.len(), 1);
        assert!(p.lines().iter().any(|l| l.contains("is a symlink")));
        assert!(p.complete());
    }

    /// Lists a file that is gone by the time it is inspected, as when a
    /// build deletes a temporary file mid-walk.
    #[derive(Debug)]
    struct VanishingFs {
        /// `remove_dir_all` finds the folder gone.
        remove_finds_nothing: bool,
        /// `remove_dir_all` takes this whole root away first, as a pulled
        /// disk does.
        pull: Option<PathBuf>,
    }

    impl Fs for VanishingFs {
        fn create_dir_all(&self, path: &Path) -> io::Result<()> {
            RealFs.create_dir_all(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
            RealFs.write_atomic(path, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, path: &Path) -> io::Result<()> {
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
            if let Some(root) = &self.pull {
                RealFs.remove_dir_all(root)?;
            }
            if self.remove_finds_nothing || self.pull.is_some() {
                return Err(ErrorKind::NotFound.into());
            }
            RealFs.remove_dir_all(path)
        }
        fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
            let mut entries = RealFs.read_dir(path)?;
            if path.ends_with("deps") {
                entries.push(path.join("rustc-tmp-gone"));
            }
            Ok(entries)
        }
    }

    #[test]
    fn files_that_vanish_mid_walk_do_not_stop_the_run() {
        let w = World::new();
        let now = w.now();
        file(
            &w.local,
            &format!("{OLD}/debug/deps/liba.rlib"),
            days(45),
            now,
        );
        file(
            &w.local,
            &format!("{NEW}/debug/deps/libb.rlib"),
            days(2),
            now,
        );
        let roots = [w.local.clone()];
        let fs = VanishingFs {
            remove_finds_nothing: false,
            pull: None,
        };
        let p = prune_roots(&w.ctx_with(&fs), &roots, 30, false);
        assert!(p.complete(), "{:?}", p.failed);
        assert_eq!(paths_of(&p), vec![w.local.join(OLD)]);
        assert_eq!(p.kept, 1);
    }

    #[test]
    fn a_folder_already_gone_at_removal_is_not_counted() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        let fs = VanishingFs {
            remove_finds_nothing: true,
            pull: None,
        };
        let p = prune_roots(&w.ctx_with(&fs), std::slice::from_ref(&w.local), 30, false);
        assert!(p.removed.is_empty());
        assert_eq!(p.freed(), 0);
        // The root is still there: someone else removed the folder.
        assert!(p.complete());
    }

    #[test]
    fn a_disk_pulled_mid_run_stops_it() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        file(&w.local, &format!("{GONE}/x"), days(45), now);
        let fs = VanishingFs {
            remove_finds_nothing: false,
            pull: Some(w.local.clone()),
        };
        let p = prune_roots(&w.ctx_with(&fs), std::slice::from_ref(&w.local), 30, false);
        assert!(p.removed.is_empty());
        assert!(!p.complete());
        assert!(p.stopped.as_deref().unwrap().contains("disappeared"));
        assert_eq!(
            p.lines().last().unwrap(),
            "nothing removed; 0 younger folders kept"
        );
        // A root that was never there is no news.
        let p = prune_roots(&w.ctx(), std::slice::from_ref(&w.local), 30, false);
        assert!(p.complete());
    }

    #[test]
    fn a_disk_pulled_while_an_earlier_root_is_pruned_stops_it() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        file(&w.external, &format!("{GONE}/x"), days(45), now);
        // Removing the local folder is when the volume goes.
        let fs = VanishingFs {
            remove_finds_nothing: false,
            pull: Some(w.external.clone()),
        };
        let roots = [w.local.clone(), w.external.clone()];
        let p = prune_roots(&w.ctx_with(&fs), &roots, 30, false);
        assert!(!p.complete());
        assert!(
            p.stopped
                .as_deref()
                .unwrap()
                .contains(&w.external.display().to_string())
        );
    }

    #[test]
    fn a_folder_that_cannot_be_removed_is_reported_and_the_rest_go_on() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        file(&w.local, &format!("{GONE}/x"), days(45), now);
        // A root-owned build is modelled by a group the user cannot change.
        let lock = |mode| {
            fs::set_permissions(w.local.join("ab"), fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        let p = w.prune(false);
        lock(0o755);
        assert!(!p.complete());
        assert_eq!(p.failed.len(), 1);
        assert_eq!(p.failed[0].0, w.local.join(OLD));
        assert_eq!(paths_of(&p), vec![w.local.join(GONE)]);
        assert!(p.lines().iter().any(|l| l.starts_with("could not handle")));
    }

    #[test]
    fn an_unreadable_root_keeps_the_report_of_what_was_removed() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        file(&w.external, &format!("{GONE}/x"), days(45), now);
        file(&w.external, "ef/00000000000004/x", days(45), now);
        let lock = |path: &Path, mode| {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        };
        // The volume's root cannot be read, and on the local side a group.
        fs::create_dir_all(w.local.join("cd")).unwrap();
        lock(&w.local.join("cd"), 0o000);
        lock(&w.external, 0o000);
        let p = w.prune(false);
        lock(&w.external, 0o755);
        lock(&w.local.join("cd"), 0o755);
        assert_eq!(paths_of(&p), vec![w.local.join(OLD)]);
        let failed: Vec<&PathBuf> = p.failed.iter().map(|(f, _)| f).collect();
        assert_eq!(failed, [&w.local.join("cd"), &w.external]);
        assert!(p.failed[1].1.starts_with("read "), "{:?}", p.failed);
        assert!(!p.complete());
        assert!(w.external.join(GONE).exists());
    }

    #[test]
    fn a_failing_ps_mid_run_keeps_the_report_of_what_was_removed() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        file(&w.local, &format!("{GONE}/x"), days(45), now);
        *w.sys.procs_error.borrow_mut() = Some((1, "ps: cannot run".into()));
        let p = w.prune(false);
        assert_eq!(paths_of(&p), vec![w.local.join(OLD)]);
        assert!(w.local.join(GONE).exists());
        assert!(!p.complete());
        assert!(
            p.stopped.as_deref().unwrap().contains("ps: cannot run"),
            "{:?}",
            p.stopped
        );
    }

    #[test]
    fn stops_when_a_build_starts() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 5,
            name: "cargo".into(),
        });
        let p = w.prune(false);
        assert!(p.removed.is_empty());
        assert!(w.local.join(OLD).exists());
        assert!(!p.complete());
        assert!(p.stopped.as_deref().unwrap().contains("cargo (5)"));
        assert_eq!(
            p.lines().last().unwrap(),
            "nothing removed; 0 younger folders kept"
        );
        // A dry run only reads.
        assert_eq!(w.prune(true).removed.len(), 1);
    }

    #[test]
    fn empty_groups_go_and_missing_roots_are_fine() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/debug/x"), days(60), now);
        let p = w.prune(false);
        assert_eq!(p.removed.len(), 1);
        assert!(!w.local.join("ab").exists());
        assert!(w.local.exists());
        let again = w.prune(false);
        assert!(again.removed.is_empty());
        assert_eq!(
            again.lines(),
            vec!["no build folder is older than 30 days; 0 kept".to_owned()]
        );
    }

    #[test]
    fn a_volume_owes_recovery_while_flagged_and_unlinked() {
        let w = World::new();
        let mount = w.dir.path().join("vol");
        fs::create_dir_all(&mount).unwrap();
        assert!(!owes_recovery(&w.ctx(), &mount).unwrap());
        fs::write(switch::dirty_flag(&mount), "x").unwrap();
        assert!(owes_recovery(&w.ctx(), &mount).unwrap());
        // In use through the link: the flag is the normal one.
        std::os::unix::fs::symlink(Paths::external_target(&mount), w.paths.link()).unwrap();
        assert!(!owes_recovery(&w.ctx(), &mount).unwrap());
    }

    #[test]
    fn age_follows_the_change_time_only_for_stamped_files() {
        let t = |h: u64| SystemTime::UNIX_EPOCH + Duration::from_hours(1000 + h);
        let now = t(48);
        // Ordinary writes, and copies that kept an older mtime: the mtime.
        assert_eq!(compiled_at(t(40), Some(t(40)), now), t(40));
        assert_eq!(compiled_at(t(10), Some(t(40)), now), t(10));
        assert_eq!(compiled_at(t(10), None, now), t(10));
        // Stamped a day ahead at hour 0: still ahead, or already passed.
        assert_eq!(compiled_at(t(24), Some(t(0)), t(12)), t(0));
        assert_eq!(compiled_at(t(24), Some(t(0)), now), t(0));
        // A clock set back behind the ctime: keep the mtime.
        assert_eq!(compiled_at(t(60), Some(t(50)), now), t(60));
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
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(60), now);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 4,
            name: "rustc".into(),
        });
        let err = run(&w.ctx(), 30, false).unwrap_err();
        assert!(err.message().contains("rustc (4)"));
        assert!(w.local.join(OLD).exists());
        assert_eq!(run(&w.ctx(), 30, true).unwrap().removed.len(), 1);
        w.sys.procs.borrow_mut().clear();
        assert_eq!(run(&w.ctx(), 30, false).unwrap().removed.len(), 1);
        assert!(!w.local.join("ab").exists());
    }
}
