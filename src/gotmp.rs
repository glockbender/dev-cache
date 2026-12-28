//! Go's temporary folders (`go-tmp`, `GOTMPDIR`): each Go command makes one
//! work folder there, runs its test programs from it, and removes it at its
//! end.
//!
//! The path of a work folder leads through `~/dev-cache`, so a run is lost
//! when the link moves under it. The move onto the volume therefore leaves
//! bridges ([`flip_bridged`]), and [`sweep`] clears what killed commands and
//! bridged runs leave behind.

use std::ffi::{OsStr, OsString};
use std::io::{self, ErrorKind};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::Ctx;
use crate::error::Result;
use crate::json::Json;
use crate::paths::Paths;
use crate::prune::size;
use crate::state::State;
use crate::switch;
use crate::sys::CommandLine;
use crate::tools::GO_TMP;
use crate::volume::Volume;

/// How long an entry must be unchanged before it may be abandoned.
pub const IDLE: Duration = Duration::from_mins(30);

/// A sweep holds the lock, which a switch waits for: after this long it
/// looks into no further entry and, counted anew, removes no further one.
/// It does at least one of each, so that every run gets on.
const STEP_LIMIT: Duration = Duration::from_secs(5);

/// Whether `state` has the tool set up, its setting maybe half applied.
fn set_up(state: &State) -> bool {
    state.tools.contains_key(GO_TMP)
}

/// Moves the link off the local folder onto `target`, on the volume, whose
/// `go-tmp` folder exists.
///
/// Go commands run on across it: each entry of the local `go-tmp` gets a link of its name on the volume that leads back to
/// it, so that the path a command keeps goes on leading to its work folder.
/// Once before the move, and once after it for a folder made in between.
///
/// # Errors
/// When the link cannot be moved. A bridge that cannot be made fails
/// nothing: its command then fails once, as without bridges.
pub fn flip_bridged(ctx: &Ctx<'_>, state: &State, target: &Path) -> Result<()> {
    let bridges =
        set_up(state).then(|| (ctx.paths.local_target().join(GO_TMP), target.join(GO_TMP)));
    let lay = || {
        if let Some((local, volume)) = &bridges {
            bridge(ctx, local, volume);
        }
    };
    lay();
    switch::flip(ctx, target)?;
    lay();
    Ok(())
}

fn bridge(ctx: &Ctx<'_>, local: &Path, volume: &Path) {
    let entries = match ctx.fs.read_dir(local) {
        Ok(entries) => entries,
        Err(e) => {
            ctx.log(&format!("no bridges for Go's work folders: {e}"));
            return;
        }
    };
    let mut made = 0_usize;
    for entry in entries {
        let Some(name) = entry.file_name() else {
            continue;
        };
        // Go makes no links there.
        if ctx
            .fs
            .symlink_metadata(&entry)
            .map_or(true, |m| m.file_type().is_symlink())
        {
            continue;
        }
        match ctx.fs.create_symlink(&entry, &volume.join(name)) {
            Ok(()) => made += 1,
            Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
            Err(e) => {
                // The next would fail the same way.
                ctx.log(&format!("no bridge for {}: {e}", entry.display()));
                break;
            }
        }
    }
    if made > 0 {
        ctx.log(&format!(
            "{made} of Go's work folders stay in the local folder, bridged from the volume"
        ));
    }
}

/// What a [`sweep`] did.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Swept {
    /// Abandoned entries removed.
    pub removed: usize,
    /// The disk space they took.
    pub bytes: u64,
    /// Bridges removed, their folder gone.
    pub bridges: usize,
    /// What could not be read or removed, and why.
    pub failed: Vec<(PathBuf, String)>,
    /// Why entries old enough were left without a closer look.
    pub skipped: Option<String>,
}

impl Swept {
    /// What was removed, for people; nothing when nothing was.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        if self.removed == 0 {
            return Vec::new();
        }
        vec![format!(
            "{GO_TMP}: removed {} abandoned by Go commands ({})",
            self.removed,
            size(self.bytes)
        )]
    }

    /// What failed, for people. It stays the same from run to run: see
    /// [`crate::swiftpm::changed_failures`].
    #[must_use]
    pub fn failures(&self) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(why) = &self.skipped {
            out.push(format!("{GO_TMP}: nothing cleared: {why}"));
        }
        out.extend(
            self.failed
                .iter()
                .map(|(p, why)| format!("{GO_TMP}: {}: {why}", p.display())),
        );
        out
    }

    /// The same for machines.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let count = |n: usize| Json::Int(i64::try_from(n).unwrap_or(i64::MAX));
        Json::obj([
            ("removed", count(self.removed)),
            (
                "bytes",
                Json::Int(i64::try_from(self.bytes).unwrap_or(i64::MAX)),
            ),
            ("bridges", count(self.bridges)),
            (
                "failed",
                Json::Arr(
                    self.failed
                        .iter()
                        .map(|(p, why)| Json::str(format!("{}: {why}", p.display())))
                        .collect(),
                ),
            ),
            (
                "skipped",
                self.skipped.as_ref().map_or(Json::Null, Json::str),
            ),
        ])
    }
}

/// An entry of a `go-tmp` folder that nothing changed for long enough.
struct Entry {
    path: PathBuf,
    name: OsString,
    /// When it was made, in seconds since 1970, rounded down as `ps` rounds
    /// a start.
    made: i64,
    bytes: u64,
}

/// Clears `go-tmp` in the local folder and on `volume`, when that is ready,
/// of what no live run uses.
///
/// Only Go's own work folders go (see `is_work_folder`), and each only when
/// nothing in it changed for [`IDLE`], no command line names it, no Go
/// command runs that started before it was made (see `builds`), and nothing
/// is open in it. A `ps` or `lsof` that fails removes nothing. Never fails
/// the run.
#[must_use]
pub fn sweep(ctx: &Ctx<'_>, state: &State, volume: &Volume) -> Swept {
    let mut swept = Swept::default();
    if !set_up(state) {
        return swept;
    }
    let local = ctx.paths.local_target().join(GO_TMP);
    let external = match volume {
        Volume::Ready { mount, .. } => Some(Paths::external_target(mount).join(GO_TMP)),
        _ => None,
    };
    let folders: Vec<&Path> = std::iter::once(&local)
        .chain(external.as_ref())
        .map(PathBuf::as_path)
        .collect();
    clear(ctx, &folders, &mut swept);
    // After the folders: a bridge to one just removed goes with it.
    if let Some(external) = &external {
        for (link, _) in entries(ctx, external, &mut swept)
            .into_iter()
            .filter(|(path, _)| bridged(ctx, path, &local).is_some_and(|to| gone(ctx, &to)))
        {
            match ctx.fs.remove_file(&link) {
                Ok(()) => swept.bridges += 1,
                Err(e) => swept.failed.push((link, e.to_string())),
            }
        }
    }
    swept
}

fn clear(ctx: &Ctx<'_>, folders: &[&Path], swept: &mut Swept) {
    let now = ctx.sys.now();
    let idle = ctx.sys.go_tmp_idle();
    let mut old: Vec<Entry> = Vec::new();
    for folder in folders {
        for (path, meta) in entries(ctx, folder, swept) {
            let (Some(name), Some(made)) = (path.file_name(), meta.created().ok().and_then(secs))
            else {
                continue;
            };
            if is_work_folder(name, &meta) && is_old(ctx, &meta, now, idle) {
                old.push(Entry {
                    name: name.to_owned(),
                    path,
                    made,
                    bytes: 0,
                });
            }
        }
    }
    if old.is_empty() {
        return;
    }
    let running = match ctx.sys.command_lines() {
        Ok(running) => running,
        Err(e) => {
            swept.skipped = Some(e.message().to_owned());
            return;
        }
    };
    let builders: Vec<&CommandLine> = running
        .iter()
        .filter(|p| builds(p, &running, now, idle))
        .collect();
    old.retain(|e| {
        let name = e.name.to_string_lossy();
        !running.iter().any(|p| p.line.contains(name.as_ref()))
            && !builders.iter().any(|p| p.started_at <= e.made)
    });
    let late = |since: SystemTime| {
        let spent = ctx.sys.now().duration_since(since);
        spent.is_ok_and(|d| d >= STEP_LIMIT)
    };
    let looking = ctx.sys.now();
    old.retain_mut(|e| {
        if late(looking) {
            return false;
        }
        match idle_bytes(ctx, &e.path, now, idle) {
            Ok(Some(bytes)) => {
                e.bytes = bytes;
                true
            }
            Ok(None) => false,
            Err(why) if why.kind() == ErrorKind::NotFound => false,
            Err(why) => {
                swept.failed.push((e.path.clone(), why.to_string()));
                false
            }
        }
    });
    if old.is_empty() {
        return;
    }
    let open = match ctx.sys.open_entries(folders) {
        Ok(open) => open,
        Err(e) => {
            swept.skipped = Some(e.message().to_owned());
            return;
        }
    };
    let removing = ctx.sys.now();
    for e in old.into_iter().filter(|e| !open.contains(&e.name)) {
        if late(removing) {
            return;
        }
        match ctx.fs.remove_dir_all(&e.path) {
            Ok(()) => {
                swept.removed += 1;
                swept.bytes = swept.bytes.saturating_add(e.bytes);
            }
            Err(why) if why.kind() == ErrorKind::NotFound => {}
            Err(why) => swept.failed.push((e.path, why.to_string())),
        }
    }
}

/// Whether this is a work folder as Go names them, `go-build<number>`.
///
/// Anything else is left alone: with `GOTMPDIR` in its environment a test
/// keeps its own temporary folders here, and `ps` does not tell which
/// process is a test (`go test -c -o e2e`).
fn is_work_folder(name: &OsStr, meta: &std::fs::Metadata) -> bool {
    meta.is_dir()
        && name
            .to_str()
            .and_then(|n| n.strip_prefix("go-build"))
            .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
}

/// Whether `p` is a `go` command (a copy may be named `go1.27`) that may
/// still use a work folder made after it started.
///
/// A `go run` or `go tool` whose program has run for `idle` is past its
/// build, and may serve for days. Its program is the child run from the
/// build cache or the work folder; others, such as `git` fetching a module
/// or a `GOCACHEPROG`, run while it builds.
fn builds(p: &CommandLine, running: &[CommandLine], now: SystemTime, idle: Duration) -> bool {
    if p.name != "go" && !p.name.starts_with("go1.") {
        return false;
    }
    let program = |c: &CommandLine| {
        c.line
            .split_whitespace()
            .next()
            .is_some_and(|path| path.contains("/go-build"))
    };
    let long_ago = secs(now).unwrap_or(0) - i64::try_from(idle.as_secs()).unwrap_or(i64::MAX);
    let serves = matches!(p.line.split_whitespace().nth(1), Some("run" | "tool"))
        && running
            .iter()
            .any(|c| c.ppid == p.pid && program(c) && c.started_at <= long_ago);
    !serves
}

/// The entries of `folder` with their metadata, links not followed. No
/// entries for a folder that is missing or is no folder itself.
fn entries(ctx: &Ctx<'_>, folder: &Path, swept: &mut Swept) -> Vec<(PathBuf, std::fs::Metadata)> {
    let listed = match ctx.fs.symlink_metadata(folder) {
        Ok(m) if m.is_dir() => ctx.fs.read_dir(folder),
        Ok(_) => Err(io::Error::from(ErrorKind::NotADirectory)),
        Err(e) => Err(e),
    };
    match listed {
        Ok(paths) => paths
            .into_iter()
            .filter_map(|p| Some((ctx.fs.symlink_metadata(&p).ok()?, p)))
            .map(|(m, p)| (p, m))
            .collect(),
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) => {
            let known = swept.failed.iter().any(|(p, _)| p == folder);
            if !known {
                swept.failed.push((folder.to_path_buf(), e.to_string()));
            }
            Vec::new()
        }
    }
}

/// Where `path` leads when it is a bridge: a link to an entry of `local`.
fn bridged(ctx: &Ctx<'_>, path: &Path, local: &Path) -> Option<PathBuf> {
    ctx.fs
        .read_link(path)
        .ok()
        .filter(|to| to.parent() == Some(local))
}

fn gone(ctx: &Ctx<'_>, path: &Path) -> bool {
    matches!(ctx.fs.symlink_metadata(path), Err(e) if e.kind() == ErrorKind::NotFound)
}

fn secs(t: SystemTime) -> Option<i64> {
    i64::try_from(t.duration_since(UNIX_EPOCH).ok()?.as_secs()).ok()
}

/// Whether the file behind `meta` was made and last changed at least
/// `idle` before `now`; a time ahead of the clock counts as now.
fn is_old(ctx: &Ctx<'_>, meta: &std::fs::Metadata, now: SystemTime, idle: Duration) -> bool {
    [
        meta.created().ok(),
        meta.modified().ok(),
        ctx.fs.change_time()(meta),
    ]
    .into_iter()
    .flatten()
    .all(|t| now.duration_since(t).is_ok_and(|age| age >= idle))
}

/// The disk space `path` takes when nothing in it changed for `idle`;
/// `None` when something did.
fn idle_bytes(
    ctx: &Ctx<'_>,
    path: &Path,
    now: SystemTime,
    idle: Duration,
) -> io::Result<Option<u64>> {
    use std::os::unix::fs::MetadataExt as _;
    let meta = ctx.fs.symlink_metadata(path)?;
    if !is_old(ctx, &meta, now, idle) {
        return Ok(None);
    }
    let mut bytes = meta.blocks().saturating_mul(512);
    if meta.is_dir() {
        for entry in ctx.fs.read_dir(path)? {
            match idle_bytes(ctx, &entry, now, idle)? {
                Some(b) => bytes = bytes.saturating_add(b),
                None => return Ok(None),
            }
        }
    }
    Ok(Some(bytes))
}

#[cfg(test)]
mod tests;
