//! Ends a run of the LaunchAgent that has nothing to do.
//!
//! `WatchPaths` on the volumes folder covers every write on a mounted
//! volume, so while a build runs there launchd starts the agent every ten
//! seconds. A full run leaves a record of what it found when all was in
//! order; one started soon after compares that with what it finds itself,
//! which starts no process and touches nothing on the volume, and ends when
//! nothing differs. Any doubt means a full run.

use std::fs::OpenOptions;
use std::io::{ErrorKind, Write as _};
use std::os::unix::fs::MetadataExt as _;
use std::path::Path;
use std::time::Duration;

use crate::app::Ctx;
use crate::events;
use crate::json::Json;
use crate::swiftpm;
use crate::switch;

/// How long a record holds. launchd seems to count the minute to its next
/// start from the last one, so full runs are up to a minute and this apart.
const HOLDS: Duration = Duration::from_secs(30);

/// What a run finds before it does anything.
pub struct Look {
    /// `None` when something could not be told.
    found: Option<String>,
    record: Option<Json>,
}

impl Look {
    /// Before the lock is taken: whoever takes it removes the record.
    #[must_use]
    pub fn now(ctx: &Ctx<'_>) -> Self {
        let text = ctx.fs.read_to_string(&ctx.paths.last_run_file()).ok();
        Self {
            found: found(ctx),
            record: text.and_then(|t| Json::parse(&t).ok()),
        }
    }

    fn number(&self, key: &str) -> Option<i64> {
        self.record.as_ref()?.get(key)?.as_i64()
    }

    /// Whether a full run would find all as the last one did.
    #[must_use]
    pub fn nothing_new(&self, ctx: &Ctx<'_>) -> bool {
        let holds = || {
            let record = self.record.as_ref()?;
            let age = events::secs(ctx.sys.now()).checked_sub(self.number("ended_at")?)?;
            let device = record.get("device")?.as_str()?;
            // The node is made anew when the disk is attached again and when
            // the Mac starts.
            let made = ctx.sys.node_made(device)?;
            Some(
                (0..HOLDS.as_secs()).contains(&u64::try_from(age).ok()?)
                    && self.number("made")? == i64::try_from(made).ok()?
                    && record.get("found")?.as_str()? == self.found.as_deref()?,
            )
        };
        holds() == Some(true)
    }

    /// Leaves the record of a full run that ended with the link where it was,
    /// on the volume at `mount`, and with nothing owed; under the lock.
    /// Nothing is recorded when what the run began with changed meanwhile:
    /// it may have looked before that.
    pub fn record(&self, ctx: &Ctx<'_>, mount: &Path) {
        // The attachment the run compared the disk with.
        let Some(attach) = switch::recorded_attachment(ctx, mount) else {
            return;
        };
        let mut parts = attach.rsplit('/');
        let (Some(made), Some(device)) = (parts.next().and_then(|m| m.parse().ok()), parts.next())
        else {
            return;
        };
        let Some(found) = found(ctx).filter(|f| Some(f) == self.found.as_ref()) else {
            return;
        };
        let count = ctx.paths.cheap_runs_file();
        let since = std::fs::metadata(&count).map_or(0, |m| m.len());
        let _ = ctx.fs.remove_file(&count);
        let total = self.number("cheap_runs").unwrap_or(0) + i64::try_from(since).unwrap_or(0);
        let json = Json::obj([
            ("ended_at", Json::Int(events::secs(ctx.sys.now()))),
            ("device", Json::str(device)),
            ("made", Json::Int(made)),
            ("found", Json::str(found)),
            ("cheap_runs", Json::Int(total)),
        ]);
        // Without a record the next run is a full one.
        let _ = ctx
            .fs
            .write_atomic(&ctx.paths.last_run_file(), json.to_pretty().as_bytes());
    }
}

/// Counts a run that ended at once, by a byte the next full run adds to its
/// record: rewriting that could bring back one a command just removed.
pub fn count(ctx: &Ctx<'_>) {
    let _ = OpenOptions::new()
        .create(true)
        .append(true)
        .open(ctx.paths.cheap_runs_file())
        .and_then(|mut f| f.write_all(b"."));
}

/// All a full run goes by that can be told from the internal disk without
/// starting a process, the disk's attachment aside.
fn found(ctx: &Ctx<'_>) -> Option<String> {
    let paths = &ctx.paths;
    let volumes = paths.volumes_dir();
    let link = ctx.fs.read_link(&paths.link()).ok()?;
    let mut mounts = ctx.fs.read_dir(volumes).ok()?;
    mounts.sort();
    let mut all = vec![format!("{link:?} {mounts:?} {:?}", ctx.exe)];
    for file in [
        &ctx.exe,
        &paths.state_file(),
        &paths.swiftpm_file(),
        &paths.access_file(),
    ] {
        all.push(stamp(ctx, file)?);
    }
    // git writes in a worktree's folder there until the checkout is done.
    for folder in swiftpm::watched(ctx.fs, paths) {
        if folder.starts_with(volumes) {
            return None;
        }
        all.push(stamp(ctx, &folder)?);
        let mut inside = match ctx.fs.read_dir(&folder) {
            Err(e) if e.kind() == ErrorKind::NotFound => continue,
            entries => entries.ok()?,
        };
        inside.sort();
        for entry in inside {
            all.push(format!("{} {}", entry.display(), stamp(ctx, &entry)?));
        }
    }
    Some(all.join("\n"))
}

/// What tells one state of the file or folder at `path` from another.
fn stamp(ctx: &Ctx<'_>, path: &Path) -> Option<String> {
    match ctx.fs.symlink_metadata(path) {
        Ok(m) => Some(format!(
            "{} {} {}.{}",
            m.ino(),
            m.len(),
            m.ctime(),
            m.ctime_nsec()
        )),
        Err(e) if e.kind() == ErrorKind::NotFound => Some("none".to_owned()),
        Err(_) => None,
    }
}

#[cfg(test)]
mod tests;
