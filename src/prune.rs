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
//! Builds run on this Mac almost without pause, so a Cargo folder is judged
//! by itself: it goes when no build holds its lock and no program started
//! from it runs, whatever is built elsewhere. Cargo holds that lock only
//! while it compiles, not while `cargo test` or `cargo run` runs what it
//! built, hence the look at the running programs. The folder is renamed
//! before it is deleted: a build that waited for the lock starts afresh.
//!
//! dev-cache's own lock is taken for one folder at a time, so that a switch
//! or an eject waits for one removal at most, and what a removal relies on
//! is looked at again under it (see `InUse::still`).
//!
//! SwiftPM's folders, `swiftpm/<16 hex>`, have their package recorded (see
//! `swiftpm`), so a folder whose package is gone, or whose `.build` is no
//! longer dev-cache's link, goes whatever its age. A package missing along
//! with the folder it was in may be on a disk that is not mounted: it
//! counts as gone only once it has been missing longer than the age limit,
//! and for at least 30 days.
//! One whose package still links it is emptied rather than removed: a link
//! to a folder that does not exist fails the next build.

use std::fs::{File, TryLockError};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock::{self, Lock};
use crate::paths::Paths;
use crate::recovery::times;
use crate::state::State;
use crate::swiftpm::{self, Found};
use crate::switch;
use crate::sys::Proc;
use crate::tools;
use crate::volume::{self, Volume};

pub mod all;
pub mod auto;
pub mod local;

/// The tool whose folders are pruned.
const TOOL: &str = "cargo-build";
const DAY: Duration = Duration::from_hours(24);

/// How a folder is named once it is on its way out, before the name it had
/// (see [`is_aside`]). A prune that was cut short leaves it; the next one
/// removes it.
const ASIDE: &str = ".pruned-";

/// Cargo's lock files in a build folder, in `<profile>` or
/// `<target triple>/<profile>`: the first since the build folder has a lock
/// of its own, the second before that.
const CARGO_LOCKS: [&str; 2] = [".cargo-build-lock", ".cargo-lock"];

/// One of the two disks caches live on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Disk {
    /// The local folder, on the internal disk.
    Local,
    /// The volume.
    External,
}

impl Disk {
    /// Which disk `path` is on.
    fn of(ctx: &Ctx<'_>, path: &Path) -> Self {
        if path.starts_with(ctx.paths.local_target()) {
            Self::Local
        } else {
            Self::External
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::External => "external",
        }
    }
}

/// After how many days without a build a folder goes, on each disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ages {
    /// In the local folder.
    pub local: u64,
    /// On the volume.
    pub external: u64,
}

impl Default for Ages {
    /// The internal disk is the one that fills up, and its folders are made
    /// only while the volume is away.
    fn default() -> Self {
        Self {
            local: 1,
            external: 7,
        }
    }
}

impl Ages {
    /// The same age on both disks.
    #[must_use]
    pub const fn same(days: u64) -> Self {
        Self {
            local: days,
            external: days,
        }
    }

    fn limit(self, disk: Disk) -> Duration {
        let days = match disk {
            Disk::Local => self.local,
            Disk::External => self.external,
        };
        DAY.saturating_mul(u32::try_from(days).unwrap_or(u32::MAX))
    }

    fn describe(self, only: Option<Disk>) -> String {
        match only {
            _ if self.local == self.external => format!("{} days", self.local),
            Some(Disk::Local) => format!("{} days", self.local),
            Some(Disk::External) => format!("{} days", self.external),
            None => format!(
                "{} days on the volume, {} days in the local folder",
                self.external, self.local
            ),
        }
    }
}

/// Takes dev-cache's lock before something under a path is removed, and
/// checks that it may still be.
pub type Enter<'a> = dyn Fn(&Path) -> Result<Option<Lock>> + 'a;

/// One workspace folder that was (or would be) removed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// The folder.
    pub path: PathBuf,
    /// The disk it is on.
    pub disk: Disk,
    /// The tool it is of.
    pub tool: &'static str,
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
    /// The only disk pruned; `None`: both.
    pub only: Option<Disk>,
    /// The age limits.
    pub ages: Ages,
    /// Folders removed.
    pub removed: Vec<Folder>,
    /// Folders younger than the limit.
    pub kept: usize,
    /// Folders past the limit that are in use, with by what.
    pub in_use: Vec<(PathBuf, String)>,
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
    pub const fn new(ages: Ages, dry_run: bool) -> Self {
        Self {
            dry_run,
            only: None,
            ages,
            removed: Vec::new(),
            kept: 0,
            in_use: Vec::new(),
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
                    ("disk", Json::str(f.disk.as_str())),
                    ("tool", Json::str(f.tool)),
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
            (
                "older_than_days",
                Json::obj([
                    ("local", int(self.ages.local)),
                    ("external", int(self.ages.external)),
                ]),
            ),
            (
                "only",
                Json::opt_str(self.only.map(|p| p.as_str().to_owned())),
            ),
            ("removed", Json::Arr(removed)),
            ("kept", int(u64::try_from(self.kept).unwrap_or(u64::MAX))),
            (
                "in_use",
                Json::Arr(
                    self.in_use
                        .iter()
                        .map(|(p, why)| {
                            Json::obj([
                                ("path", Json::str(p.display().to_string())),
                                ("by", Json::str(why.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("freed_bytes", int(self.freed())),
            ("failed", Json::Arr(failed)),
            (
                "skipped",
                Json::Arr(self.skipped.iter().map(Json::str).collect()),
            ),
            ("stopped", Json::opt_str(self.stopped.clone())),
        ])
    }

    /// The folders in use, those kept for the same reason in one line.
    fn in_use_lines(&self) -> Vec<String> {
        let mut reasons: Vec<(&str, Vec<&Path>)> = Vec::new();
        for (path, why) in &self.in_use {
            match reasons.iter_mut().find(|(r, _)| r == why) {
                Some((_, paths)) => paths.push(path),
                None => reasons.push((why, vec![path])),
            }
        }
        reasons
            .into_iter()
            .map(|(why, paths)| match paths[..] {
                [path] => format!("in use, kept: {}: {why}", path.display()),
                _ => format!("in use, kept: {} folders: {why}", paths.len()),
            })
            .collect()
    }

    /// What each tool's folders take on each disk, when more than one adds
    /// to the total.
    fn subtotals(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for (disk, on) in [
            (Disk::External, "on the volume"),
            (Disk::Local, "in the local folder"),
        ] {
            for tool in [TOOL, swiftpm::TOOL] {
                let of: Vec<u64> = self
                    .removed
                    .iter()
                    .filter(|f| f.disk == disk && f.tool == tool)
                    .map(|f| f.bytes)
                    .collect();
                if !of.is_empty() {
                    lines.push(format!(
                        "{tool} {on}: {} in {} folders",
                        size(of.iter().sum()),
                        of.len()
                    ));
                }
            }
        }
        if lines.len() < 2 {
            lines.clear();
        }
        lines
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
        lines.extend(self.in_use_lines());
        lines.extend(
            self.failed
                .iter()
                .map(|(p, e)| format!("could not handle {}: {e}", p.display())),
        );
        lines.extend(self.skipped.iter().map(|s| format!("skipped: {s}")));
        lines.extend(self.stopped.iter().cloned());
        lines.extend(self.subtotals());
        lines.push(self.summary());
        lines
    }

    /// All of it in one line, for a record: what went, what is in use, what
    /// was skipped, and the first thing that went wrong.
    #[must_use]
    pub fn account(&self) -> String {
        let mut parts = vec![self.summary()];
        if !self.in_use.is_empty() {
            parts.push(format!("{} in use", self.in_use.len()));
        }
        parts.extend(self.skipped.iter().map(|s| format!("skipped: {s}")));
        parts.extend(self.stopped.clone());
        if let Some((path, why)) = self.failed.first() {
            parts.push(format!(
                "{} not handled, first {}: {why}",
                self.failed.len(),
                path.display()
            ));
        }
        parts.join("; ")
    }

    /// The line that says how much went and how much stayed.
    #[must_use]
    pub fn summary(&self) -> String {
        if self.removed.is_empty() && !self.complete() {
            format!("nothing removed; {} younger folders kept", self.kept)
        } else if self.removed.is_empty() {
            format!(
                "no unused build folder is older than {}; {} younger ones kept",
                self.ages.describe(self.only),
                self.kept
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
        }
    }
}

fn int(n: u64) -> Json {
    Json::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// A size in the largest whole unit, with one decimal.
#[must_use]
pub fn size(bytes: u64) -> String {
    let units = [("GiB", 1u64 << 30), ("MiB", 1 << 20), ("KiB", 1 << 10)];
    for (unit, scale) in units {
        if bytes >= scale {
            let tenths = bytes.saturating_mul(10) / scale;
            return format!("{}.{} {unit}", tenths / 10, tenths % 10);
        }
    }
    format!("{bytes} B")
}

/// The names of `procs`, each once: many of a kind run at a time, and come
/// and go from one folder to the next.
fn names(procs: &[Proc]) -> String {
    let mut names: Vec<&str> = procs.iter().map(|p| p.name.as_str()).collect();
    names.sort_unstable();
    names.dedup();
    names.join(", ")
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

/// The volume a prune works on, as it found it.
struct InUse {
    mount: PathBuf,
    uuid: String,
    /// Where `~/dev-cache` pointed.
    link: Option<PathBuf>,
    /// Which attachment of its disk it was, if that could be told.
    attachment: Option<String>,
}

impl InUse {
    /// The volume at `mount`, as it is now.
    fn found(ctx: &Ctx<'_>, mount: PathBuf, uuid: String) -> Result<Self> {
        Ok(Self {
            link: switch::current_link(ctx)?,
            attachment: switch::attachment(ctx, &mount).map(|a| a.id()),
            mount,
            uuid,
        })
    }

    /// Why the volume is no longer as the prune found it: gone, moved,
    /// attached again, waiting for its recovery, or the link flipped (an
    /// eject began, say).
    fn still(&self, ctx: &Ctx<'_>, state: &State) -> Result<()> {
        let changed = |why: &str| {
            Err(Error::new(format!(
                "{} {why}; prune again when it is back in use",
                self.mount.display()
            )))
        };
        let found = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
        if !matches!(&found, Volume::Ready { mount, uuid } if *mount == self.mount && *uuid == self.uuid)
        {
            return changed("is no longer attached and answering");
        }
        if switch::current_link(ctx)? != self.link {
            return changed("was left or joined by ~/dev-cache meanwhile");
        }
        if switch::attachment(ctx, &self.mount).map(|a| a.id()) != self.attachment {
            return changed("was detached and attached again");
        }
        if unrecovered(ctx, &self.mount, &self.uuid)? {
            return changed("waits for its recovery");
        }
        Ok(())
    }
}

/// Whether the volume `uuid` at `mount` waits for a recovery: [`owes_recovery`]
/// says so, or its disk was detached and attached again unnoticed, by the
/// flag on it or by the one an eject that was cut off took from it.
fn unrecovered(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<bool> {
    if owes_recovery(ctx, mount)? {
        return Ok(true);
    }
    let current = switch::attachment(ctx, mount);
    if ctx.fs.symlink_metadata(&switch::dirty_flag(mount)).is_ok() {
        return Ok(switch::reattached_since_flag(ctx, mount, current.as_ref()) == Some(true));
    }
    Ok(match switch::saved_flag(ctx, uuid) {
        switch::Saved::Mine(flag) => !switch::stayed_attached(&flag, current.as_ref()),
        switch::Saved::Damaged(_) => true,
        switch::Saved::None | switch::Saved::Other(_) => false,
    })
}

/// What a run does not decide itself.
struct Terms<'a> {
    /// The volume, looked for once, with the lock held unless it only looks.
    probe: &'a dyn Fn(&State) -> Volume,
    /// Asked before each removal: an error ends the run.
    wanted: &'a dyn Fn() -> Result<()>,
}

/// Removes the idle build folders of `cargo-build` and `swiftpm`, in the
/// local folder and on the volume if attached, or on the `only` one.
///
/// Idle: nothing written for as long as `ages` says, or, for `swiftpm`, the
/// package is gone.
///
/// # Errors
/// When not set up, the lock is held too long, or `only` names the volume
/// and it is not ready. Trouble during the run is in the report instead.
pub fn run(ctx: &Ctx<'_>, only: Option<Disk>, ages: Ages, dry_run: bool) -> Result<Prune> {
    let terms = Terms {
        probe: &|state| volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref()),
        wanted: &|| Ok(()),
    };
    run_on(ctx, only, ages, dry_run, &terms)
}

/// [`run`], on `terms`.
fn run_on(
    ctx: &Ctx<'_>,
    only: Option<Disk>,
    ages: Ages,
    dry_run: bool,
    terms: &Terms<'_>,
) -> Result<Prune> {
    let state = ctx.require_state()?;
    let mut targets = vec![ctx.paths.local_target()];
    let mut prune = Prune::new(ages, dry_run);
    prune.only = only;
    let mut volume = None;
    {
        // A dry run only reads, so it does not hold up a switch.
        let _lock = if dry_run {
            None
        } else {
            Some(lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?)
        };
        let found = (terms.probe)(&state);
        if let Volume::Ready { mount, uuid } = found {
            // A flag an eject removed before an unmount it did not see
            // through comes back first, if the disk left meanwhile.
            if !dry_run {
                switch::settle_cleared_flag(ctx, &mount, &uuid)?;
            }
            if unrecovered(ctx, &mount, &uuid)? {
                let why = format!(
                    "{} was not ejected cleanly and is not recovered yet; \
                     `dev-cache switch` recovers it",
                    mount.display()
                );
                if only == Some(Disk::External) {
                    return Err(Error::new(format!("not pruned: {why}")));
                }
                prune.skipped.push(why);
            } else {
                targets.push(Paths::external_target(&mount));
                volume = Some(InUse::found(ctx, mount, uuid)?);
            }
        } else if only == Some(Disk::External) {
            return Err(Error::new(format!("not pruned: {}", found.describe())));
        }
    }
    // The caches' folder itself, not only a tool's: what lies behind a link
    // there may be anybody's.
    targets.retain(|t| {
        let link = ctx
            .fs
            .symlink_metadata(t)
            .is_ok_and(|m| m.file_type().is_symlink());
        if link && only.is_none_or(|only| only == Disk::of(ctx, t)) {
            prune.skipped.push(not_followed(t));
        }
        !link
    });
    let enter = |path: &Path| -> Result<Option<Lock>> {
        let lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
        // Uninstalled since the run began: nothing here is dev-cache's.
        ctx.require_state()?;
        (terms.wanted)()?;
        if let Some(v) = &volume
            && path.starts_with(&v.mount)
        {
            v.still(ctx, &state)?;
        }
        Ok(Some(lock))
    };
    let roots = |tool: &str| -> Vec<PathBuf> { targets.iter().map(|t| t.join(tool)).collect() };
    prune_roots(ctx, &roots(TOOL), &mut prune, &enter);
    if prune.stopped.is_none() {
        prune_swiftpm(ctx, &roots(swiftpm::TOOL), &mut prune, &enter);
    }
    if !dry_run && (!prune.removed.is_empty() || !prune.complete()) {
        ctx.log(&format!(
            "pruned {} build folders older than {} or of packages gone ({}); {} in use, {} failed{}",
            prune.removed.len(),
            ages.describe(only),
            size(prune.freed()),
            prune.in_use.len(),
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

/// The locks Cargo keeps in the build folder `folder`, taken so that no build
/// starts there; `Err` with why it is in use. None when it has none (an older
/// Cargo, or a build cut short): it cannot be told then whether a build is
/// about to use it.
fn cargo_locks(ctx: &Ctx<'_>, folder: &Path) -> Result<std::result::Result<Vec<File>, String>> {
    let mut held = Vec::new();
    let profiles = dirs(ctx, folder)?;
    let mut places = profiles.clone();
    for p in &profiles {
        places.extend(dirs(ctx, p)?);
    }
    for path in places
        .iter()
        .flat_map(|p| CARGO_LOCKS.iter().map(move |name| p.join(name)))
    {
        let file = match File::open(&path) {
            Ok(f) => f,
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            Err(e) => return Err(Error::io("open", &path, &e)),
        };
        match file.try_lock() {
            Ok(()) => held.push(file),
            Err(TryLockError::WouldBlock) => return Ok(Err("a Cargo build runs in it".to_owned())),
            Err(TryLockError::Error(e)) => return Err(Error::io("lock", &path, &e)),
        }
    }
    Ok(Ok(held))
}

/// The last `n` parts of `path`.
fn tail(path: &Path, n: usize) -> String {
    let skipped = path.components().count().saturating_sub(n);
    let tail: PathBuf = path.components().skip(skipped).collect();
    tail.display().to_string()
}

/// The running programs started from the build folder `folder`, a test binary
/// say. Matched by the end of the folder's path: `ps` gives the path a
/// program was started by, through `~/dev-cache` or not.
fn running_from(ctx: &Ctx<'_>, folder: &Path) -> Result<Option<String>> {
    let part = format!("/{}/", tail(folder, 3));
    let procs: Vec<Proc> = ctx
        .sys
        .process_table()?
        .iter()
        .filter(|p| p.path.contains(&part))
        .map(|p| Proc {
            pid: p.pid,
            name: p.name().to_owned(),
        })
        .collect();
    Ok((!procs.is_empty()).then(|| {
        format!(
            "programs built in it run: {}",
            switch::describe_procs(&procs)
        )
    }))
}

/// What became of one folder.
enum Removal {
    /// Renamed to this path, its locks held, to be deleted.
    Aside(PathBuf, Vec<File>),
    /// Gone already, or its volume is: nothing was freed.
    Vanished,
    /// A build wrote there since it was measured.
    Young,
    InUse(String),
    /// `ps` failed: it would for every other folder too.
    Unknown(String),
}

/// The processes that use the Cargo folder `folder`, if any do: programs
/// started from it, and any build when it has no lock (`locked`) to tell.
fn cargo_used(ctx: &Ctx<'_>, folder: &Path, locked: bool) -> Option<Removal> {
    let unknown = |e: &Error| {
        Some(Removal::Unknown(format!(
            "cannot tell whether builds run ({}); prune again",
            e.message()
        )))
    };
    if !locked {
        match ctx.sys.processes_named(&cargo_writers()) {
            Ok(busy) if busy.is_empty() => {}
            Ok(busy) => {
                return Some(Removal::InUse(format!(
                    "it has no lock to tell whether the builds that run use it ({})",
                    names(&busy)
                )));
            }
            Err(e) => return unknown(&e),
        }
    }
    match running_from(ctx, folder) {
        Ok(by) => by.map(Removal::InUse),
        Err(e) => unknown(&e),
    }
}

/// Renames the Cargo folder `folder` of `root` out of the way if nothing uses
/// it and nothing was written there since its newest write, `newest`, both
/// looked at with its locks held: a build that comes meanwhile waits, and
/// finds the folder gone. One for a profile the folder did not have takes a
/// lock not held here, but makes its folder first: looked for once more at the
/// end, since the walk through a large folder takes seconds.
fn set_aside(ctx: &Ctx<'_>, root: &Path, folder: &Path, newest: SystemTime) -> Result<Removal> {
    let locks = match cargo_locks(ctx, folder)? {
        Ok(locks) => locks,
        Err(by) => return Ok(Removal::InUse(by)),
    };
    match measure(ctx, folder, ctx.sys.now())? {
        None => return Ok(Removal::Vanished),
        Some(now) if now.newest > newest => return Ok(Removal::Young),
        Some(_) => {}
    }
    for dir in std::iter::once(folder.to_path_buf()).chain(dirs(ctx, folder)?) {
        let made = ctx
            .fs
            .symlink_metadata(&dir)
            .is_ok_and(|m| compiled(&m, ctx.sys.now()) > newest);
        if made {
            return Ok(Removal::Young);
        }
    }
    // After the walk: a program needs no lock to start from the folder.
    if let Some(kept) = cargo_used(ctx, folder, !locks.is_empty()) {
        return Ok(kept);
    }
    let aside = root.join(format!("{ASIDE}{}", tail(folder, 2).replace('/', "")));
    match ctx.fs.rename(folder, &aside) {
        Ok(()) => Ok(Removal::Aside(aside, locks)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Removal::Vanished),
        Err(e) => Err(Error::io("rename", folder, &e)),
    }
}

/// Deletes the folder `path`, renamed out of the way, without dev-cache's
/// lock: it can hold millions of files. Entries go one at a time, with a look
/// at the link before each: an eject moves the link, then waits for the files
/// open on the volume. Whatever else deletes it at the same time is another
/// prune. Returns whether it is gone; `false` once `go_on` says to stop, and
/// the next prune removes the rest.
fn discard(ctx: &Ctx<'_>, path: &Path, go_on: &dyn Fn() -> bool) -> Result<bool> {
    // Go leaves extracted modules read-only.
    let entries = match ctx
        .fs
        .make_writable(path)
        .and_then(|()| ctx.fs.read_dir(path))
    {
        Ok(entries) => entries,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(true),
        Err(e) => return Err(Error::io("read", path, &e)),
    };
    // Moved there since the folder was measured, or into a leftover: its
    // folder stays whole.
    if let Some(disk) = entries.iter().find(|e| is_vm_disk(e)) {
        return Err(Error::new(vm_kept(path, disk)));
    }
    for entry in entries {
        if !go_on() {
            return Ok(false);
        }
        if ctx.fs.symlink_metadata(&entry).is_ok_and(|m| m.is_dir()) {
            if !discard(ctx, &entry, go_on)? {
                return Ok(false);
            }
        } else {
            match ctx.fs.remove_file(&entry) {
                Err(e) if e.kind() != ErrorKind::NotFound => {
                    return Err(Error::io("remove", &entry, &e));
                }
                _ => {}
            }
        }
    }
    if !go_on() {
        return Ok(false);
    }
    match ctx.fs.remove_dir(path) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", path, &e)),
        _ => Ok(true),
    }
}

/// Whether work on `disk` may go on: on the volume, only while `~/dev-cache`
/// points where it did at the start, at `link`, and no eject runs: one that
/// finds the link on the local folder does not move it. In the local folder,
/// unless the link is gone, as an uninstall leaves it.
fn unmoved(ctx: &Ctx<'_>, disk: Disk, link: Option<&Path>) -> bool {
    switch::current_link(ctx).is_ok_and(|now| match disk {
        Disk::Local => link.is_none() || now.is_some(),
        Disk::External => now.as_deref() == link && !eject_runs(ctx),
    })
}

/// Whether an eject holds dev-cache's lock. Asked before each entry, so `ps`
/// confirms the record only when it names one.
fn eject_runs(ctx: &Ctx<'_>) -> bool {
    std::fs::read_to_string(ctx.paths.lock_holder_file()).is_ok_and(|t| t.contains("\"eject"))
        && lock::holder(&ctx.paths, ctx.sys)
            .is_some_and(|h| h.args.iter().any(|a| a.starts_with("eject")))
}

/// Why a run ends when [`unmoved`] says so.
const MOVED: &str = "stopped: an eject or an uninstall began, or ~/dev-cache moved, during the run; what was \
                     left is removed by the next prune";

fn not_followed(path: &Path) -> String {
    format!("{} is a symlink; prune does not follow it", path.display())
}

/// Removes what prunes that were cut short left in `dir`, unless that is a
/// link by now; `may` is asked before each. Fails with why the run stops
/// before the end (see [`discard`]).
fn sweep_aside(
    ctx: &Ctx<'_>,
    dir: &Path,
    failed: &mut Vec<(PathBuf, String)>,
    may: &dyn Fn(&Path) -> Result<()>,
    go_on: &dyn Fn() -> bool,
) -> std::result::Result<(), String> {
    if !ctx.fs.symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    // A folder that cannot be read is reported by the run itself.
    let left = dirs(ctx, dir).unwrap_or_default();
    for path in left.into_iter().filter(|p| is_aside(p)) {
        may(&path).map_err(|e| stopped(e.message()))?;
        match discard(ctx, &path, go_on) {
            Ok(true) => {}
            Ok(false) => return Err(MOVED.to_owned()),
            Err(e) => failed.push((path, e.message().to_owned())),
        }
    }
    Ok(())
}

/// Whether `path` is a folder a prune renamed out of the way: a build folder,
/// named by its 16 hex digits, or a tool's whole folder, by the tool and the
/// process that did it. Anything else of that prefix is somebody else's.
fn is_aside(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.strip_prefix(ASIDE))
        .is_some_and(|n| {
            hex_named(Path::new(n), 16)
                || n.rsplit_once('-').is_some_and(|(tool, pid)| {
                    tool != local::VMS && tools::find(tool).is_some() && pid.parse::<u32>().is_ok()
                })
        })
}

fn stopped(why: &str) -> String {
    format!("stopped: {why}")
}

/// The work of [`run`] on the given `cargo-build` folders, added to `prune`.
///
/// Only folders shaped `<2 hex>/<14 hex>` are considered, and a root that is
/// a symlink is not followed. A root or group that cannot be read is
/// reported and skipped; `ps` failing, and `enter` refusing, stop the run.
/// Either way the report keeps what was already removed.
pub fn prune_roots(ctx: &Ctx<'_>, roots: &[PathBuf], prune: &mut Prune, enter: &Enter<'_>) {
    let link = switch::current_link(ctx).ok().flatten();
    // Taken before any root is walked: a disk can be pulled while an
    // earlier root is still being pruned.
    let found: Vec<_> = roots.iter().map(|r| ctx.fs.symlink_metadata(r)).collect();
    for (root, meta) in roots.iter().zip(found) {
        let disk = Disk::of(ctx, root);
        if prune.only.is_some_and(|only| only != disk) {
            continue;
        }
        if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
            prune.skipped.push(not_followed(root));
            continue;
        }
        let groups = match dirs(ctx, root) {
            Ok(g) => g,
            Err(e) => {
                prune.failed.push((root.clone(), e.message().to_owned()));
                continue;
            }
        };
        let go_on = || unmoved(ctx, disk, link.as_deref());
        let may = |path: &Path| enter(path).map(drop);
        // `prune --all` leaves its own beside the tools' folders.
        for dir in root.parent().into_iter().chain([root.as_path()]) {
            if !prune.dry_run
                && let Err(why) = sweep_aside(ctx, dir, &mut prune.failed, &may, &go_on)
            {
                prune.stopped = Some(why);
                return;
            }
        }
        for group in groups.into_iter().filter(|g| hex_named(g, 2)) {
            prune_group(ctx, (root, &group), prune, enter, &go_on);
            if prune.stopped.is_some() {
                return;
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
            return;
        }
    }
}

/// [`prune_roots`] on one `<2 hex>` folder of `root`.
fn prune_group(
    ctx: &Ctx<'_>,
    (root, group): (&Path, &Path),
    prune: &mut Prune,
    enter: &Enter<'_>,
    go_on: &dyn Fn() -> bool,
) {
    let limit = prune.ages.limit(Disk::of(ctx, root));
    let folders = match dirs(ctx, group) {
        Ok(f) => f,
        Err(e) => {
            prune
                .failed
                .push((group.to_path_buf(), e.message().to_owned()));
            return;
        }
    };
    let mut emptied = false;
    for folder in folders.into_iter().filter(|f| hex_named(f, 14)) {
        // Before it is measured too: an eject waits for what is open there.
        if !go_on() {
            prune.stopped = Some(MOVED.to_owned());
            return;
        }
        let now = ctx.sys.now();
        let Walked { newest, bytes, vm } = match measure(ctx, &folder, now) {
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
        if let Some(disk) = vm {
            prune.skipped.push(vm_kept(&folder, &disk));
            continue;
        }
        let ended = if prune.dry_run {
            // The locks are let go at once: a build starts as it would.
            cargo_locks(ctx, &folder).map(|found| match found {
                Ok(locks) => cargo_used(ctx, &folder, !locks.is_empty())
                    .unwrap_or_else(|| Removal::Aside(folder.clone(), locks)),
                Err(by) => Removal::InUse(by),
            })
        } else {
            match enter(&folder) {
                Ok(_lock) => set_aside(ctx, root, &folder, newest),
                Err(e) => {
                    prune.stopped = Some(stopped(e.message()));
                    return;
                }
            }
        };
        match ended {
            Ok(Removal::Aside(aside, _locks)) => {
                if !prune.dry_run {
                    emptied = true;
                    match discard(ctx, &aside, go_on) {
                        // A pulled disk reads as deleted; the caller says so.
                        Ok(true) if ctx.fs.symlink_metadata(root).is_err() => return,
                        Ok(true) => {}
                        Ok(false) => {
                            prune.stopped = Some(MOVED.to_owned());
                            return;
                        }
                        Err(e) => {
                            prune.failed.push((folder, e.message().to_owned()));
                            continue;
                        }
                    }
                }
                prune.removed.push(Folder {
                    path: folder,
                    disk: Disk::of(ctx, root),
                    tool: TOOL,
                    bytes,
                    idle_days: idle.as_secs() / DAY.as_secs(),
                    package_gone: false,
                });
            }
            Ok(Removal::Vanished) => {}
            Ok(Removal::Young) => prune.kept += 1,
            Ok(Removal::InUse(by)) => prune.in_use.push((folder, by)),
            Ok(Removal::Unknown(why)) => {
                prune.stopped = Some(stopped(&why));
                return;
            }
            Err(e) => prune.failed.push((folder, e.message().to_owned())),
        }
    }
    // Only an empty group goes: never what Cargo just put in it.
    if emptied {
        match ctx.fs.remove_dir(group) {
            Err(e) if !matches!(e.kind(), ErrorKind::NotFound | ErrorKind::DirectoryNotEmpty) => {
                let reason = Error::io("remove", group, &e).message().to_owned();
                prune.failed.push((group.to_path_buf(), reason));
            }
            _ => {}
        }
    }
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
    (now, ages): (i64, Ages),
    roots: &[PathBuf],
    failed: &mut Vec<(PathBuf, String)>,
) -> Judged {
    let missing = ages
        .limit(Disk::Local)
        .max(ages.limit(Disk::External))
        .max(MISSING_AT_LEAST);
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
    settle_expired(ctx, roots, registry, &mut judged.verdicts, ages, failed);
    judged
}

/// Settles each expired package across `roots`: gone once its folder in
/// every root holds no bytes or has been idle `limit`, else left whole. A
/// recent build in one root says the package was seen lately, and a folder
/// removed while the record stays would only be made again by the next
/// switch. An empty folder counts as idle however young: dev-cache makes
/// it so (`prune`, a switch, `prune --all`), and a build leaves files.
fn settle_expired(
    ctx: &Ctx<'_>,
    roots: &[PathBuf],
    registry: &swiftpm::Registry,
    verdicts: &mut [Verdict],
    ages: Ages,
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
                Ok(None | Some(Walked { bytes: 0, .. })) => {}
                Ok(Some(Walked { newest, .. })) => {
                    idle &= now.duration_since(newest).unwrap_or(Duration::ZERO)
                        >= ages.limit(Disk::of(ctx, root));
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
/// age, the others once idle for the age for its disk. A package missing
/// along with the folder it was in counts as gone once it has been missing
/// that long and at least 30 days, from the first prune that found it so,
/// and its folders in every root are empty or have been idle for
/// the age for its disk. The record keeps that time until a prune, a
/// sweep or `swiftpm link` finds it again. A removed folder whose package
/// still links it is made again, empty. Packages whose folder went are forgotten;
/// a dry run records and forgets nothing.
///
/// `roots` are those on both disks even when only one is pruned: whether a
/// package is gone for good is judged by its folders on both.
pub fn prune_swiftpm(ctx: &Ctx<'_>, roots: &[PathBuf], prune: &mut Prune, enter: &Enter<'_>) {
    let registry = match swiftpm::Registry::load(ctx.fs, &ctx.paths) {
        Ok(r) => r,
        Err(e) => {
            prune
                .failed
                .push((ctx.paths.swiftpm_file(), e.message().to_owned()));
            return;
        }
    };
    let now = crate::events::secs(ctx.sys.now());
    let Judged {
        verdicts,
        away_now,
        back,
    } = judge(ctx, &registry, (now, prune.ages), roots, &mut prune.failed);
    let link = switch::current_link(ctx).ok().flatten();
    let mut forget: Vec<PathBuf> = Vec::new();
    let mut keep: Vec<PathBuf> = Vec::new();
    let found: Vec<_> = roots.iter().map(|r| ctx.fs.symlink_metadata(r)).collect();
    for (root, meta) in roots.iter().zip(found) {
        let disk = Disk::of(ctx, root);
        if prune.only.is_some_and(|only| only != disk) {
            // Its folder there stays, so its record does.
            keep.extend(
                registry
                    .packages
                    .iter()
                    .filter(|p| {
                        let folder = root.join(swiftpm::folder_name(p));
                        ctx.fs.symlink_metadata(&folder).is_ok()
                    })
                    .cloned(),
            );
            continue;
        }
        if meta.as_ref().is_ok_and(|m| m.file_type().is_symlink()) {
            prune.skipped.push(not_followed(root));
            continue;
        }
        let folders = match dirs(ctx, root) {
            Ok(f) => f,
            Err(e) => {
                prune.failed.push((root.clone(), e.message().to_owned()));
                continue;
            }
        };
        let go_on = || unmoved(ctx, disk, link.as_deref());
        let may = |path: &Path| enter(path).map(drop);
        if !prune.dry_run
            && let Err(why) = sweep_aside(ctx, root, &mut prune.failed, &may, &go_on)
        {
            prune.stopped = Some(why);
            break;
        }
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
            let left = prune.failed.len() + prune.in_use.len();
            let judged = found.map(|(p, v)| (p.as_path(), *v));
            let Some(gone) = swiftpm_folder(ctx, folder, judged, prune, enter, &go_on) else {
                break;
            };
            // Forgotten only once its folder went: one left behind, or the
            // folders of an expired package one of which is young, keep its
            // record, so the next prune still sees the package.
            if let Some((p, v)) = found {
                if gone && prune.failed.len() + prune.in_use.len() == left {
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
    if !prune.dry_run
        && let Err(e) = record(ctx, now, &forget, &away_now, &back, enter)
    {
        prune
            .failed
            .push((ctx.paths.swiftpm_file(), e.message().to_owned()));
    }
}

/// Writes what a prune at `now` learned to the record of packages: those to
/// `forget`, those missing since now, and those that are `back`. The record
/// is read again: it may have changed while folders were measured.
fn record(
    ctx: &Ctx<'_>,
    now: i64,
    forget: &[PathBuf],
    away_now: &[PathBuf],
    back: &[PathBuf],
    enter: &Enter<'_>,
) -> Result<()> {
    if forget.is_empty() && away_now.is_empty() && back.is_empty() {
        return Ok(());
    }
    let _lock = enter(&ctx.paths.swiftpm_file())?;
    let mut r = swiftpm::Registry::load(ctx.fs, &ctx.paths)?;
    // One that came back since its folder went keeps its record: the next
    // switch makes the folder again.
    r.packages.retain(|p| {
        !forget.contains(p) || matches!(standing(ctx, p), Standing::Present | Standing::Unreadable)
    });
    for p in back {
        r.found(p);
    }
    for p in away_now {
        if r.missing_since(p).is_none() {
            r.missing.push((p.clone(), now));
        }
    }
    r.save(ctx.fs, &ctx.paths)
}

/// What uses the `swiftpm` folder `folder`, if anything does. SwiftPM's own
/// lock is not held while it builds, so any build may. What runs without one,
/// a built program or an editor's sourcekit-lsp, has a file open there: `ps`
/// shows a program by its path through the package's `.build`.
fn package_used(ctx: &Ctx<'_>, folder: &Path) -> Option<Removal> {
    let unknown = |e: &Error| {
        Some(Removal::Unknown(format!(
            "cannot tell whether {} is in use ({}); prune again",
            folder.display(),
            e.message()
        )))
    };
    match ctx.sys.open_files_under(&[folder], &[], &[]) {
        Ok(open) if open.is_empty() => {}
        Ok(open) => {
            return Some(Removal::InUse(format!(
                "files open in it ({})",
                names(&open)
            )));
        }
        Err(e) => return unknown(&e),
    }
    match ctx.sys.processes_named(&cargo_writers()) {
        Ok(busy) if busy.is_empty() => None,
        Ok(busy) => Some(Removal::InUse(format!("builds run ({})", names(&busy)))),
        Err(e) => unknown(&e),
    }
}

/// Renames the `swiftpm` folder `folder` out of the way, with dev-cache's
/// lock held, unless something changed since it was judged by its newest
/// write, `newest`, and by its package, `judged`: a build that ended while
/// this run waited for the lock, or a `swiftpm link`.
fn set_package_aside(
    ctx: &Ctx<'_>,
    folder: &Path,
    judged: Option<(&Path, Verdict)>,
    newest: SystemTime,
) -> Result<Removal> {
    let name = tail(folder, 1);
    let recorded = swiftpm::Registry::load(ctx.fs, &ctx.paths)?
        .packages
        .into_iter()
        .find(|p| swiftpm::folder_name(p) == name);
    let same = recorded.as_deref() == judged.map(|(p, _)| p)
        && judged.is_none_or(|(p, v)| {
            v != Verdict::Gone || matches!(standing(ctx, p), Standing::Gone | Standing::Away)
        });
    match measure(ctx, folder, ctx.sys.now())? {
        None => return Ok(Removal::Vanished),
        Some(now) if !same || now.newest > newest => return Ok(Removal::Young),
        Some(_) => {}
    }
    // Last: a build may have started while the folder was measured.
    if let Some(kept) = package_used(ctx, folder) {
        return Ok(kept);
    }
    let aside = folder.with_file_name(format!("{ASIDE}{name}"));
    match ctx.fs.rename(folder, &aside) {
        Ok(()) => Ok(Removal::Aside(aside, Vec::new())),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(Removal::Vanished),
        Err(e) => Err(Error::io("rename", folder, &e)),
    }
}

/// Prunes one `swiftpm` folder, given its package and the verdict on it if
/// one is recorded. Returns whether it went as its package's, which is then gone;
/// `None` when the run must stop (`ps` failed, `enter` refused, or `go_on`
/// says so), with `prune.stopped` set.
fn swiftpm_folder(
    ctx: &Ctx<'_>,
    folder: PathBuf,
    judged: Option<(&Path, Verdict)>,
    prune: &mut Prune,
    enter: &Enter<'_>,
    go_on: &dyn Fn() -> bool,
) -> Option<bool> {
    let verdict = judged.map(|(_, v)| v);
    let limit = prune.ages.limit(Disk::of(ctx, &folder));
    // Expired but written lately in some root: left whole until it is not.
    if verdict == Some(Verdict::Expired) {
        prune.kept += 1;
        return Some(false);
    }
    let now = ctx.sys.now();
    let Walked { newest, bytes, vm } = match measure(ctx, &folder, now) {
        Ok(Some(m)) => m,
        Ok(None) => return Some(verdict == Some(Verdict::Gone)),
        Err(e) => {
            prune.failed.push((folder, e.message().to_owned()));
            return Some(false);
        }
    };
    let idle = now.duration_since(newest).unwrap_or(Duration::ZERO);
    let gone = verdict == Some(Verdict::Gone);
    // dev-cache makes a linked package's folder on both disks: an empty one
    // frees nothing, and would only be made again.
    if !gone && (idle < limit || (verdict.is_some() && bytes == 0)) {
        prune.kept += 1;
        return Some(false);
    }
    if let Some(disk) = vm {
        prune.skipped.push(vm_kept(&folder, &disk));
        return Some(false);
    }
    let lock = if prune.dry_run {
        None
    } else {
        match enter(&folder) {
            Ok(lock) => lock,
            Err(e) => {
                prune.stopped = Some(stopped(e.message()));
                return None;
            }
        }
    };
    let ended =
        if prune.dry_run {
            Ok(package_used(ctx, &folder)
                .unwrap_or_else(|| Removal::Aside(folder.clone(), Vec::new())))
        } else {
            set_package_aside(ctx, &folder, judged, newest)
        };
    let aside = match ended {
        Ok(Removal::Aside(aside, _)) => aside,
        Ok(Removal::Vanished) => return Some(gone),
        Ok(Removal::Young) => {
            prune.kept += 1;
            return Some(false);
        }
        Ok(Removal::InUse(by)) => {
            prune.in_use.push((folder, by));
            return Some(false);
        }
        Ok(Removal::Unknown(why)) => {
            prune.stopped = Some(stopped(&why));
            return None;
        }
        Err(e) => {
            prune.failed.push((folder, e.message().to_owned()));
            return Some(false);
        }
    };
    if !prune.dry_run {
        // Still linked: the next build must find its folder.
        if verdict.is_some()
            && !gone
            && let Err(e) = ctx.fs.create_dir_all(&folder)
        {
            let reason = Error::io("create", &folder, &e).message().to_owned();
            prune.failed.push((folder.clone(), reason));
        }
        drop(lock);
        match discard(ctx, &aside, go_on) {
            // A pulled disk reads as deleted; the caller says so.
            Ok(true)
                if folder
                    .parent()
                    .is_none_or(|r| ctx.fs.symlink_metadata(r).is_err()) =>
            {
                return Some(false);
            }
            Ok(true) => {}
            Ok(false) => {
                prune.stopped = Some(MOVED.to_owned());
                return None;
            }
            Err(e) => {
                prune.failed.push((folder, e.message().to_owned()));
                return Some(false);
            }
        }
    }
    prune.removed.push(Folder {
        disk: Disk::of(ctx, &folder),
        tool: swiftpm::TOOL,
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

/// What [`measure`] found under a folder.
#[derive(Debug)]
struct Walked {
    /// The newest write, to the folder itself included.
    newest: SystemTime,
    /// The bytes of its files.
    bytes: u64,
    /// A VM's disk image.
    vm: Option<PathBuf>,
}

/// Whether `path` is named as tart names a VM's disk image. Nothing rebuilds
/// one, so a cache with one in it, moved there by hand and maybe linked from
/// tart's folder, stays. By the name alone: a file that cannot be inspected
/// may be one, and a link is part of a VM too.
fn is_vm_disk(path: &Path) -> bool {
    path.file_name().is_some_and(|n| n == "disk.img")
}

/// Says that `folder` stays for the VM's disk image `disk`.
fn vm_kept(folder: &Path, disk: &Path) -> String {
    format!(
        "{}: kept, it holds a VM's disk image, {}",
        folder.display(),
        disk.display()
    )
}

/// Walks `dir`; `None` when it is gone. Entries a running build deletes
/// meanwhile are skipped.
fn measure(ctx: &Ctx<'_>, dir: &Path, now: SystemTime) -> Result<Option<Walked>> {
    let gone = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    let meta = match ctx.fs.symlink_metadata(dir) {
        Ok(m) => m,
        Err(e) if gone(&e) => return Ok(None),
        Err(e) => return Err(Error::io("inspect", dir, &e)),
    };
    let mut found = Walked {
        newest: compiled(&meta, now),
        bytes: 0,
        vm: None,
    };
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
            if let Some(below) = measure(ctx, &path, now)? {
                found.newest = found.newest.max(below.newest);
                found.bytes = found.bytes.saturating_add(below.bytes);
                found.vm = found.vm.or(below.vm);
            }
        } else {
            found.newest = found.newest.max(compiled(&meta, now));
            found.bytes = found.bytes.saturating_add(meta.len());
        }
        if is_vm_disk(&path) {
            found.vm = Some(path);
        }
    }
    Ok(Some(found))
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

    pub(super) struct World {
        dir: TempDir,
        pub(super) sys: FakeSys,
        pub(super) paths: Paths,
        local: PathBuf,
        external: PathBuf,
    }

    impl World {
        pub(super) fn new() -> Self {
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
        pub(super) fn ctx_with<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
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
            roots_pruned(&self.ctx(), &roots, Ages::same(30), dry_run)
        }
        fn now(&self) -> SystemTime {
            self.sys.now.get()
        }
    }

    fn roots_pruned(ctx: &Ctx<'_>, roots: &[PathBuf], ages: Ages, dry_run: bool) -> Prune {
        let mut prune = Prune::new(ages, dry_run);
        prune_roots(ctx, roots, &mut prune, &|_| Ok(None));
        prune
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
        let lines = p.lines();
        assert_eq!(
            lines[lines.len() - 3..lines.len() - 1],
            [
                "cargo-build on the volume: 10 B in 1 folders",
                "cargo-build in the local folder: 10 B in 1 folders"
            ]
        );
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
        /// `rename` finds the folder gone.
        rename_finds_nothing: bool,
        /// `rename` takes this whole root away first, as a pulled disk does.
        pull: Option<PathBuf>,
        /// The first removal of a file does.
        pull_late: Option<PathBuf>,
        /// The first removal of a file moves this link there, as an eject.
        flip: Option<(PathBuf, PathBuf)>,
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
            if let Some(root) = &self.pull_late {
                RealFs.remove_dir_all(root)?;
            }
            RealFs.remove_file(path)?;
            if let Some((target, link)) = &self.flip {
                RealFs.replace_symlink(target, link)?;
            }
            Ok(())
        }
        fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
            RealFs.remove_dir_all(path)
        }
        fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
            if let Some(root) = &self.pull {
                RealFs.remove_dir_all(root)?;
            }
            if self.rename_finds_nothing || self.pull.is_some() {
                return Err(ErrorKind::NotFound.into());
            }
            RealFs.rename(from, to)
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
            rename_finds_nothing: false,
            pull: None,
            pull_late: None,
            flip: None,
        };
        let p = roots_pruned(&w.ctx_with(&fs), &roots, Ages::same(30), false);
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
            rename_finds_nothing: true,
            pull: None,
            pull_late: None,
            flip: None,
        };
        let p = roots_pruned(
            &w.ctx_with(&fs),
            std::slice::from_ref(&w.local),
            Ages::same(30),
            false,
        );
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
            rename_finds_nothing: false,
            pull: Some(w.local.clone()),
            pull_late: None,
            flip: None,
        };
        let p = roots_pruned(
            &w.ctx_with(&fs),
            std::slice::from_ref(&w.local),
            Ages::same(30),
            false,
        );
        assert!(p.removed.is_empty());
        assert!(!p.complete());
        assert!(p.stopped.as_deref().unwrap().contains("disappeared"));
        assert_eq!(
            p.lines().last().unwrap(),
            "nothing removed; 0 younger folders kept"
        );
        // A root that was never there is no news.
        let p = roots_pruned(
            &w.ctx(),
            std::slice::from_ref(&w.local),
            Ages::same(30),
            false,
        );
        assert!(p.complete());
    }

    #[test]
    fn a_disk_pulled_during_a_deletion_frees_nothing() {
        let w = World::new();
        file(&w.local, &format!("{OLD}/x"), days(45), w.now());
        let fs = VanishingFs {
            rename_finds_nothing: false,
            pull: None,
            pull_late: Some(w.local.clone()),
            flip: None,
        };
        let roots = std::slice::from_ref(&w.local);
        let p = roots_pruned(&w.ctx_with(&fs), roots, Ages::same(30), false);
        assert!(p.removed.is_empty(), "{p:?}");
        assert!(p.stopped.as_deref().unwrap().contains("disappeared"));
    }

    #[test]
    fn a_disk_pulled_while_an_earlier_root_is_pruned_stops_it() {
        let w = World::new();
        let now = w.now();
        file(&w.local, &format!("{OLD}/x"), days(45), now);
        file(&w.external, &format!("{GONE}/x"), days(45), now);
        // Removing the local folder is when the volume goes.
        let fs = VanishingFs {
            rename_finds_nothing: false,
            pull: Some(w.external.clone()),
            pull_late: None,
            flip: None,
        };
        let roots = [w.local.clone(), w.external.clone()];
        let p = roots_pruned(&w.ctx_with(&fs), &roots, Ages::same(30), false);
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

    /// Gives the folder `rel` of `root` a Cargo lock file as old as the rest.
    fn lock_file(root: &Path, rel: &str, w: &World) -> PathBuf {
        file(
            root,
            &format!("{rel}/debug/.cargo-build-lock"),
            days(45),
            w.now(),
        );
        root.join(rel).join("debug/.cargo-build-lock")
    }

    fn run_build(w: &World) {
        w.sys.procs.borrow_mut().push(Proc {
            pid: 5,
            name: "cargo".into(),
        });
    }

    #[test]
    fn builds_elsewhere_do_not_keep_a_folder_that_no_build_holds() {
        let w = World::new();
        lock_file(&w.local, OLD, &w);
        run_build(&w);
        assert_eq!(paths_of(&w.prune(true)), [w.local.join(OLD)]);
        let p = w.prune(false);
        assert!(p.complete() && p.in_use.is_empty(), "{p:?}");
        assert_eq!(paths_of(&p), [w.local.join(OLD)]);
        assert!(!w.local.join(OLD).exists());
    }

    #[test]
    fn a_folder_whose_lock_a_build_holds_stays_and_the_rest_go() {
        let w = World::new();
        let held = File::open(lock_file(&w.local, OLD, &w)).unwrap();
        held.lock().unwrap();
        // A lock one level down, as with a target triple.
        file(
            &w.local,
            &format!("{USED}/aarch64-apple-darwin/release/.cargo-lock"),
            days(45),
            w.now(),
        );
        let deep = File::open(
            w.local
                .join(USED)
                .join("aarch64-apple-darwin/release/.cargo-lock"),
        )
        .unwrap();
        deep.lock_shared().unwrap();
        lock_file(&w.local, GONE, &w);
        for dry_run in [true, false] {
            let p = w.prune(dry_run);
            assert_eq!(paths_of(&p), [w.local.join(GONE)]);
            let kept: Vec<_> = p.in_use.iter().map(|(f, _)| f.clone()).collect();
            assert_eq!(kept, [w.local.join(OLD), w.local.join(USED)]);
            assert!(p.complete(), "in use is no failure");
            assert!(
                p.lines()
                    .iter()
                    .any(|l| l == "in use, kept: 2 folders: a Cargo build runs in it")
            );
        }
        assert!(w.local.join(OLD).exists() && w.local.join(USED).exists());
    }

    #[test]
    fn a_folder_with_no_lock_stays_while_any_build_runs() {
        let w = World::new();
        file(&w.local, &format!("{OLD}/x"), days(45), w.now());
        run_build(&w);
        let p = w.prune(false);
        assert!(p.removed.is_empty() && p.complete());
        assert!(p.in_use[0].1.contains("(cargo)"), "{:?}", p.in_use);
        assert!(w.local.join(OLD).exists());
    }

    #[test]
    fn a_folder_a_running_program_was_started_from_stays() {
        let w = World::new();
        lock_file(&w.external, OLD, &w);
        lock_file(&w.external, GONE, &w);
        // Started through the link: another path to the same folder.
        w.sys.run_proc(
            77,
            1,
            &format!("/Users/x/dev-cache/cargo-build/{OLD}/debug/deps/tests-1"),
        );
        let p = w.prune(false);
        assert_eq!(paths_of(&p), [w.external.join(GONE)]);
        assert!(p.in_use[0].1.contains("tests-1 (77)"), "{:?}", p.in_use);
        // Without `ps` nothing can be told: the run stops.
        *w.sys.table_error.borrow_mut() = Some("ps: cannot run".into());
        let p = w.prune(false);
        assert!(p.stopped.unwrap().contains("ps: cannot run"));
        assert!(w.external.join(OLD).exists());
    }

    #[test]
    fn each_disk_has_its_own_age_and_can_be_pruned_alone() {
        let w = World::new();
        for root in [&w.local, &w.external] {
            file(root, &format!("{OLD}/x"), days(3), w.now());
            file(root, &format!("{GONE}/x"), days(9), w.now());
        }
        let roots = [w.local.clone(), w.external.clone()];
        let dry = roots_pruned(&w.ctx(), &roots, Ages::default(), true);
        assert_eq!(
            paths_of(&dry),
            [w.local.join(OLD), w.local.join(GONE), w.external.join(GONE)]
        );
        for (only, root) in [(Disk::Local, &w.local), (Disk::External, &w.external)] {
            let mut p = Prune::new(Ages::same(0), true);
            p.only = Some(only);
            prune_roots(&w.ctx(), &roots, &mut p, &|_| Ok(None));
            assert_eq!(paths_of(&p), [root.join(OLD), root.join(GONE)]);
        }
    }

    #[test]
    fn a_build_that_wrote_after_the_measuring_keeps_its_folder() {
        let w = World::new();
        lock_file(&w.local, OLD, &w);
        let root = w.local.clone();
        let mut p = Prune::new(Ages::same(30), false);
        let enter = |folder: &Path| {
            fs::write(folder.join("debug/new.rlib"), "x").unwrap();
            Ok(None)
        };
        prune_roots(&w.ctx(), &[root], &mut p, &enter);
        assert_eq!((p.removed.len(), p.kept), (0, 1));
        assert!(w.local.join(OLD).join("debug/new.rlib").exists());
    }

    #[test]
    fn what_a_prune_cut_short_left_goes_with_the_next() {
        let w = World::new();
        let left = w.local.join(format!("{ASIDE}ab00000000000001"));
        fs::create_dir_all(left.join("debug")).unwrap();
        assert!(w.prune(true).removed.is_empty());
        assert!(left.exists(), "a dry run removes nothing");
        assert!(w.prune(false).complete());
        assert!(!left.exists());
    }

    #[test]
    fn a_refusal_before_a_removal_stops_the_run() {
        let w = World::new();
        lock_file(&w.local, OLD, &w);
        let mut p = Prune::new(Ages::same(30), false);
        let enter = |_: &Path| Err(Error::new("the volume is no longer attached"));
        prune_roots(&w.ctx(), std::slice::from_ref(&w.local), &mut p, &enter);
        assert!(p.stopped.unwrap().contains("no longer attached"));
        assert!(w.local.join(OLD).exists());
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
            vec!["no unused build folder is older than 30 days; 0 younger ones kept".to_owned()]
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
        assert_eq!(size(1536), "1.5 KiB");
        assert_eq!(size(5 << 20), "5.0 MiB");
        assert_eq!(size((3 << 30) + (1 << 29)), "3.5 GiB");
    }

    #[test]
    fn run_needs_setup_and_the_volume_when_asked_for_it() {
        let w = World::new();
        let run_all = |dry_run| run(&w.ctx(), None, Ages::same(30), dry_run);
        assert!(run_all(false).is_err());
        State::new("devcache".into())
            .save(&RealFs, &w.paths)
            .unwrap();
        lock_file(&w.local, OLD, &w);
        run_build(&w);
        assert_eq!(run_all(true).unwrap().removed.len(), 1);
        // The volume is not attached.
        let err = run(&w.ctx(), Some(Disk::External), Ages::same(30), false).unwrap_err();
        assert!(err.message().starts_with("not pruned: "), "{err}");
        assert_eq!(run_all(false).unwrap().removed.len(), 1);
        assert!(!w.local.join("ab").exists());
    }

    /// An old folder with a lock on the internal disk.
    pub(super) fn old_folders(w: &World) {
        lock_file(&w.local, OLD, w);
    }

    /// The volume attached, set up and in use, one old folder on each disk.
    pub(super) fn with_volume(w: &World) -> (crate::testutil::Mounted, PathBuf) {
        State::new("devcache".into())
            .save(&RealFs, &w.paths)
            .unwrap();
        let mount = w.paths.volumes_dir().join("devcache");
        let target = Paths::external_target(&mount);
        fs::create_dir_all(&target).unwrap();
        fs::write(
            mount.join(crate::paths::MARKER_NAME),
            volume::marker_text("U"),
        )
        .unwrap();
        w.sys.uuids.borrow_mut().insert(mount.clone(), "U".into());
        RealFs.replace_symlink(&target, &w.paths.link()).unwrap();
        switch::mark_dirty(&w.ctx(), &mount, "U").unwrap();
        lock_file(&w.local, OLD, w);
        lock_file(&target.join(TOOL), OLD, w);
        (crate::testutil::Mounted(mount), target.join(TOOL))
    }

    #[test]
    fn run_prunes_the_volume_in_use_and_the_local_folder() {
        let w = World::new();
        let (mounted, external) = with_volume(&w);
        let ctx = w.ctx_with(&mounted);
        let p = run(&ctx, Some(Disk::External), Ages::default(), false).unwrap();
        assert_eq!(paths_of(&p), [external.join(OLD)]);
        assert!(p.complete() && w.local.join(OLD).exists(), "{p:?}");
        let p = run(&ctx, None, Ages::default(), false).unwrap();
        assert_eq!(paths_of(&p), [w.local.join(OLD)]);
        // The lock is free again.
        let free = File::open(w.paths.lock_file()).unwrap();
        free.try_lock().unwrap();
    }

    #[test]
    fn an_eject_stops_a_deletion_after_one_file_and_the_next_prune_ends_it() {
        let w = World::new();
        let external = w.paths.volumes_dir().join("devcache/dev-cache").join(TOOL);
        for n in 0..4 {
            let old = format!("{OLD}/debug/deps/{n}");
            file(&external, &old, days(45), w.now());
        }
        let link = w.paths.link();
        let target = external.parent().unwrap();
        RealFs.replace_symlink(target, &link).unwrap();
        let fs = VanishingFs {
            rename_finds_nothing: false,
            pull: None,
            pull_late: None,
            flip: Some((w.paths.local_target(), link.clone())),
        };
        let roots = std::slice::from_ref(&external);
        let p = roots_pruned(&w.ctx_with(&fs), roots, Ages::same(30), false);
        assert_eq!(p.stopped.as_deref(), Some(MOVED));
        assert!(p.removed.is_empty() && !external.join(OLD).exists());
        let aside = dirs(&w.ctx(), &external).unwrap();
        let aside = aside.iter().find(|d| is_aside(d)).unwrap();
        let deps = RealFs.read_dir(&aside.join("debug/deps")).unwrap();
        assert_eq!(deps.len(), 3, "one file went");
        RealFs.replace_symlink(target, &link).unwrap();
        let p = roots_pruned(&w.ctx(), roots, Ages::same(30), false);
        assert!(p.complete() && !aside.exists(), "{p:?}");
    }

    #[test]
    fn only_folders_a_prune_renamed_count_as_its_leftovers() {
        let w = World::new();
        let ours = [".pruned-0123456789abcdef", ".pruned-go-build-42"];
        let others = [
            ".pruned-backup",
            ".pruned-0123",
            ".pruned-tart-42",
            ".pruned-go-build-old",
            "pruned-go-build-42",
        ];
        for name in ours.iter().chain(&others) {
            file(&w.local, &format!("{name}/f"), days(1), w.now());
        }
        let p = roots_pruned(
            &w.ctx(),
            std::slice::from_ref(&w.local),
            Ages::same(30),
            false,
        );
        assert!(p.complete(), "{p:?}");
        assert!(ours.iter().all(|n| !w.local.join(n).exists()));
        assert!(others.iter().all(|n| w.local.join(n).join("f").exists()));
    }

    #[test]
    fn read_only_folders_are_deleted_too() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        let aside = w.local.join(".pruned-go-mod-1/example.com/a/b@v1/deep");
        fs::create_dir_all(&aside).unwrap();
        fs::write(aside.join("f"), "x").unwrap();
        for dir in [aside.as_path(), aside.parent().unwrap()] {
            fs::set_permissions(dir, fs::Permissions::from_mode(0o555)).unwrap();
        }
        let root = w.local.join(".pruned-go-mod-1");
        assert!(discard(&w.ctx(), &root, &|| true).unwrap());
        assert!(!root.exists());
    }

    #[test]
    fn an_uninstall_and_a_withdrawn_wish_end_a_run() {
        let w = World::new();
        let (mounted, _) = with_volume(&w);
        let ctx = w.ctx_with(&mounted);
        let probe =
            |s: &State| volume::probe(ctx.fs, ctx.sys, &ctx.paths, s.volume_uuid.as_deref());
        let terms = Terms {
            probe: &probe,
            wanted: &|| Err(Error::new("turned off")),
        };
        let p = run_on(&ctx, None, Ages::default(), false, &terms).unwrap();
        assert!(p.removed.is_empty() && p.stopped.unwrap().contains("turned off"));
        let terms = Terms {
            probe: &probe,
            wanted: &|| Ok(()),
        };
        // Uninstalled right after the run looked at the volume.
        let gone = |s: &State| {
            let found = probe(s);
            State::remove(ctx.fs, &ctx.paths).unwrap();
            found
        };
        let terms = Terms {
            probe: &gone,
            ..terms
        };
        let p = run_on(&ctx, None, Ages::default(), false, &terms).unwrap();
        assert!(p.removed.is_empty() && p.stopped.is_some(), "{p:?}");
        let link = switch::current_link(&ctx).unwrap();
        assert!(unmoved(&ctx, Disk::Local, link.as_deref()));
        fs::remove_file(w.paths.link()).unwrap();
        assert!(!unmoved(&ctx, Disk::Local, link.as_deref()));
    }

    #[test]
    fn leftovers_stay_once_the_run_is_not_wanted_any_more() {
        let w = World::new();
        let (mounted, external) = with_volume(&w);
        let ctx = w.ctx_with(&mounted);
        let left = external.join(".pruned-0123456789abcdef/f");
        fs::create_dir_all(&left).unwrap();
        let terms = Terms {
            probe: &|s| volume::probe(ctx.fs, ctx.sys, &ctx.paths, s.volume_uuid.as_deref()),
            wanted: &|| Err(Error::new("turned off")),
        };
        let p = run_on(&ctx, Some(Disk::External), Ages::default(), false, &terms).unwrap();
        assert!(p.stopped.unwrap().contains("turned off"));
        assert!(left.exists());
    }

    #[test]
    fn caches_behind_a_link_are_not_followed() {
        let w = World::new();
        let (mounted, _) = with_volume(&w);
        let local = w.paths.local_target();
        let elsewhere = w.paths.home().join("elsewhere");
        fs::create_dir_all(local.join(".pruned-go-build-42/f")).unwrap();
        fs::rename(&local, &elsewhere).unwrap();
        std::os::unix::fs::symlink(&elsewhere, &local).unwrap();
        let ctx = w.ctx_with(&mounted);
        let p = run(&ctx, Some(Disk::Local), Ages::default(), false).unwrap();
        assert!(p.removed.is_empty(), "{p:?}");
        assert!(p.skipped[0].contains("is a symlink"), "{p:?}");
        assert!(elsewhere.join(TOOL).join(OLD).exists());
        assert!(elsewhere.join(".pruned-go-build-42/f").exists());
        // Not of the disk that was asked for.
        let p = run(&ctx, Some(Disk::External), Ages::default(), false).unwrap();
        assert!(p.skipped.is_empty() && p.removed.len() == 1, "{p:?}");
    }

    #[test]
    fn a_running_eject_stops_a_deletion_though_the_link_is_local_already() {
        let w = World::new();
        let (mounted, _) = with_volume(&w);
        let ctx = w.ctx_with(&mounted);
        RealFs
            .replace_symlink(&w.paths.local_target(), &w.paths.link())
            .unwrap();
        let link = switch::current_link(&ctx).unwrap();
        assert!(unmoved(&ctx, Disk::External, link.as_deref()));
        let pid = w.sys.own_pid.get();
        let started = ctx.sys.started_at(pid).unwrap();
        let held_by = |command: &str, started: i64| {
            let text = format!(
                r#"{{"pid": {pid}, "started_at": {started}, "command": [{command}], "since": 1}}"#
            );
            fs::write(w.paths.lock_holder_file(), text).unwrap();
            unmoved(&ctx, Disk::External, link.as_deref())
        };
        assert!(!held_by(r#""eject", "--force""#, started));
        assert!(!held_by(r#""adapter", "run", "eject""#, started));
        assert!(unmoved(&ctx, Disk::Local, link.as_deref()));
        assert!(held_by(r#""agent""#, started));
        assert!(held_by(r#""eject""#, started - 5), "of a process long gone");
    }

    #[test]
    fn a_folder_a_new_profile_was_built_in_since_it_was_measured_stays() {
        let w = World::new();
        lock_file(&w.local, OLD, &w);
        let folder = w.local.join(OLD);
        let ctx = w.ctx();
        let newest = measure(&ctx, &folder, w.now()).unwrap().unwrap().newest;
        file(&folder, "release/deps/a", days(0), w.now());
        let kept = set_aside(&ctx, &w.local, &folder, newest).unwrap();
        assert!(matches!(kept, Removal::Young));
        assert!(folder.join("release/deps/a").exists());
    }

    #[test]
    fn a_program_started_while_the_folder_is_walked_keeps_it() {
        /// Starts a test program from the folder once its `deps` is listed:
        /// by the walk, not by the look for locks.
        struct Starts<'a>(&'a World, PathBuf);
        impl Fs for Starts<'_> {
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
                RealFs.remove_dir_all(path)
            }
            fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
                if path.ends_with("deps") {
                    let path = self.1.join("debug/deps/tests-1").display().to_string();
                    let mut table = self.0.sys.table.borrow_mut();
                    let own = table[0].clone();
                    table.push(crate::sys::ProcInfo {
                        pid: 77,
                        path,
                        ..own
                    });
                }
                RealFs.read_dir(path)
            }
        }
        let w = World::new();
        lock_file(&w.local, OLD, &w);
        let folder = w.local.join(OLD);
        file(&folder, "debug/deps/tests-1", days(45), w.now());
        let newest = measure(&w.ctx(), &folder, w.now()).unwrap().unwrap().newest;
        let fs = Starts(&w, folder.clone());
        let kept = set_aside(&w.ctx_with(&fs), &w.local, &folder, newest).unwrap();
        assert!(matches!(kept, Removal::InUse(by) if by.contains("tests-1 (77)")));
        assert!(folder.exists());
    }

    #[test]
    fn a_stale_folder_with_a_vms_disk_stays_and_is_named() {
        let w = World::new();
        let (mounted, external) = with_volume(&w);
        let disk = format!("{OLD}/vm/disk.img");
        file(&external, &disk, days(45), w.now());
        let left = external.join(".pruned-0123456789abcdef/vm/disk.img");
        fs::create_dir_all(left.parent().unwrap()).unwrap();
        fs::write(&left, "x").unwrap();
        let swiftpm = external.with_file_name("swiftpm");
        let package = swiftpm.join("0123456789abcdef/vm/disk.img");
        file(&swiftpm, "0123456789abcdef/vm/disk.img", days(45), w.now());
        let only = Some(Disk::External);
        for dry_run in [true, false] {
            let p = run(&w.ctx_with(&mounted), only, Ages::default(), dry_run).unwrap();
            assert!(p.removed.is_empty(), "{p:?}");
            let told = p.lines().join("\n");
            assert!(
                told.contains(&external.join(&disk).display().to_string()),
                "{told}"
            );
            assert!(told.contains(&package.display().to_string()), "{told}");
        }
        assert!(external.join(&disk).exists() && left.exists());
        assert!(package.exists());
    }

    #[test]
    fn a_flag_an_eject_took_and_never_gave_back_still_owes_a_recovery() {
        let w = World::new();
        let (mounted, _) = with_volume(&w);
        let ctx = w.ctx_with(&mounted);
        let mount = w.paths.volumes_dir().join("devcache");
        let flag = fs::read_to_string(switch::dirty_flag(&mount)).unwrap();
        fs::remove_file(switch::dirty_flag(&mount)).unwrap();
        fs::write(w.paths.cleared_flag(), format!("U\n{flag}")).unwrap();
        assert!(!unrecovered(&ctx, &mount, "U").unwrap());
        w.sys.attachment.borrow_mut().as_mut().unwrap().since += 9;
        assert!(unrecovered(&ctx, &mount, "U").unwrap());
        assert!(!unrecovered(&ctx, &mount, "other").unwrap());
        let all = all::run(&ctx, None, false, &|_| Ok(true)).unwrap();
        assert!(all.skipped[0].contains("not recovered yet"), "{all:?}");
        fs::write(w.paths.cleared_flag(), "damaged").unwrap();
        assert!(unrecovered(&ctx, &mount, "U").unwrap());
    }

    #[test]
    fn a_volume_that_changed_during_the_run_loses_nothing_more() {
        type Change = fn(&World, &Path);
        let changes: [(Change, &str); 4] = [
            (
                |w, _| w.sys.attachment.borrow_mut().as_mut().unwrap().since += 9,
                "was detached and attached again",
            ),
            (
                |w, _| {
                    let local = w.paths.local_target();
                    RealFs.replace_symlink(&local, &w.paths.link()).unwrap();
                },
                "was left or joined",
            ),
            (
                |_, mount| fs::remove_file(mount.join(crate::paths::MARKER_NAME)).unwrap(),
                "is no longer attached",
            ),
            (
                |w, mount| {
                    w.sys.uuids.borrow_mut().insert(mount.into(), "V".into());
                },
                "is no longer attached",
            ),
        ];
        for (change, why) in changes {
            let w = World::new();
            let (mounted, external) = with_volume(&w);
            let ctx = w.ctx_with(&mounted);
            // Right before the first removal.
            let terms = Terms {
                probe: &|s| volume::probe(ctx.fs, ctx.sys, &ctx.paths, s.volume_uuid.as_deref()),
                wanted: &|| {
                    change(&w, &mounted.0);
                    Ok(())
                },
            };
            let p = run_on(&ctx, Some(Disk::External), Ages::default(), false, &terms).unwrap();
            assert!(p.removed.is_empty(), "{p:?}");
            assert!(p.stopped.as_ref().unwrap().contains(why), "{p:?}");
            assert!(external.join(OLD).exists());
        }
    }

    #[test]
    fn a_disk_attached_again_unnoticed_is_left_for_its_recovery() {
        let w = World::new();
        let (mounted, external) = with_volume(&w);
        w.sys.attachment.borrow_mut().as_mut().unwrap().since += 9;
        let p = run(&w.ctx_with(&mounted), None, Ages::default(), false).unwrap();
        assert_eq!(paths_of(&p), [w.local.join(OLD)]);
        assert!(p.skipped[0].contains("not recovered yet"), "{p:?}");
        let only = Some(Disk::External);
        let err = run(&w.ctx_with(&mounted), only, Ages::default(), false).unwrap_err();
        assert!(err.message().contains("not recovered yet"), "{err}");
        assert!(external.join(OLD).exists());
    }
}
