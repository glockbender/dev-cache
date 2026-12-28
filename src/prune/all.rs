//! `prune --all`: everything the caches hold on one disk or both, except
//! tart's VMs, after one question.
//!
//! The local folder is emptied by [`super::local`] while `~/dev-cache`
//! points to the volume. The disk the link points to, and the volume
//! whenever it is attached, are emptied here. Nothing may use them: no
//! process of a set-up tool runs, and no file is open there. Each tool's
//! folder is then renamed out of the way and made again, empty, under
//! dev-cache's lock; a build that starts later finds an empty cache, never a
//! half-deleted one. What was renamed is deleted without the lock: a Go
//! build cache holds millions of files, and an eject must not wait for them.

use std::path::{Path, PathBuf};

use super::local::{self, Cleared, VMS};
use super::{ASIDE, Disk, InUse, MOVED, discard, size, sweep_aside, unmoved, unrecovered};
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::state::State;
use crate::switch;
use crate::volume::{self, Volume};

/// What it did, or would do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct All {
    /// Each disk's caches.
    pub disks: Vec<Cleared>,
    /// The disk left alone though it was to be emptied, with the reason.
    pub skipped: Vec<String>,
}

/// Asks whether to delete what the listed disks hold; those refused are
/// listed too, and stay.
pub type Ask<'a> = &'a dyn Fn(&[Cleared]) -> Result<bool>;

impl All {
    /// Whether it deleted all it was to delete.
    #[must_use]
    pub fn complete(&self) -> bool {
        self.disks.iter().all(Cleared::complete)
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            (
                "disks",
                Json::Arr(self.disks.iter().map(Cleared::to_json).collect()),
            ),
            (
                "skipped",
                Json::Arr(self.skipped.iter().map(Json::str).collect()),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let skipped = self.skipped.iter().map(|s| format!("skipped: {s}"));
        skipped
            .chain(self.disks.iter().flat_map(Cleared::lines))
            .collect()
    }
}

/// The volume, as the run found it, and where the link pointed.
struct Start {
    volume: Option<InUse>,
    link: Option<PathBuf>,
}

/// Empties the caches on the `only` disk, or on both, once `ask` agrees.
///
/// # Errors
/// When not set up, `only` names the volume and it is not ready or waits for
/// its recovery, or a folder cannot be read. Refusals, what changed while the
/// question was open and what could not be deleted are in the
/// report.
pub fn run(ctx: &Ctx<'_>, only: Option<Disk>, dry_run: bool, ask: Ask<'_>) -> Result<All> {
    let state = ctx.require_state()?;
    let found = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    let mut start = Start {
        volume: None,
        link: switch::current_link(ctx)?,
    };
    let mut all = All {
        disks: Vec::new(),
        skipped: Vec::new(),
    };
    let away = match found {
        Volume::Ready { mount, uuid } => {
            if unrecovered(ctx, &mount, &uuid)? {
                Some(format!(
                    "{} was not ejected cleanly and is not recovered yet; `dev-cache switch` \
                     recovers it",
                    mount.display()
                ))
            } else {
                start.volume = Some(InUse::found(ctx, mount, uuid)?);
                None
            }
        }
        other => Some(other.describe()),
    };
    if only != Some(Disk::External) {
        all.disks
            .push(look(ctx, &state, &start, Disk::Local, dry_run)?);
    }
    if only != Some(Disk::Local) {
        match away {
            Some(why) if only.is_some() => {
                return Err(Error::new(format!("not pruned: {why}")));
            }
            Some(why) => all.skipped.push(why),
            None => all
                .disks
                .push(look(ctx, &state, &start, Disk::External, dry_run)?),
        }
    }
    if dry_run || all.disks.iter().all(Cleared::refused) {
        return Ok(all);
    }
    // Asked before the lock: a question left open holds up no switch.
    let agreed = ask(&all.disks)?;
    for d in all.disks.iter_mut().filter(|d| !d.refused()) {
        if !agreed {
            d.declined = true;
            continue;
        }
        match clear(ctx, &state, &start, d) {
            Ok(done) => *d = done,
            // In the report, which names what the other disk lost.
            Err(e) => d.stopped = Some(e.message().to_owned()),
        }
    }
    Ok(all)
}

/// Whether the disk `folder` is on is emptied by [`local`]: the internal
/// one, while the link points to the volume.
fn at_rest(ctx: &Ctx<'_>, start: &Start, folder: &Path) -> bool {
    Disk::of(ctx, folder) == Disk::Local
        && start
            .volume
            .as_ref()
            .is_some_and(|v| start.link.as_ref() == Some(&Paths::external_target(&v.mount)))
}

/// What `disk` holds, or what keeps it. Looked at first: measuring takes
/// minutes on a large cache, and a refusal need not wait for it.
fn look(ctx: &Ctx<'_>, state: &State, start: &Start, disk: Disk, dry_run: bool) -> Result<Cleared> {
    let folder = match (disk, &start.volume) {
        (Disk::External, Some(v)) => Paths::external_target(&v.mount),
        _ => ctx.paths.local_target(),
    };
    if at_rest(ctx, start, &folder) {
        return local::measured(ctx, state, dry_run);
    }
    let mut c = Cleared::new(folder, dry_run);
    check(ctx, state, &mut c)?;
    if !c.refused() {
        local::survey(ctx, &mut c)?;
    }
    Ok(c)
}

/// Looks for what uses the folder. Processes last: what starts while `lsof`
/// runs, for seconds, is seen.
fn check(ctx: &Ctx<'_>, state: &State, c: &mut Cleared) -> Result<()> {
    match ctx
        .sys
        .open_files_under(&[&c.folder], &[&c.folder.join(VMS)], &[])
    {
        Ok(open) => c.open_by = open,
        Err(e) => c.lsof_failed = Some(e.message().to_owned()),
    }
    c.used_by = ctx.sys.processes_named(&local::watched(state))?;
    Ok(())
}

/// Empties what `seen` lists, agreed to.
fn clear(ctx: &Ctx<'_>, state: &State, start: &Start, seen: &Cleared) -> Result<Cleared> {
    if let Some(on) = start
        .link
        .as_deref()
        .filter(|_| at_rest(ctx, start, &seen.folder))
    {
        let probe = || volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
        let agreed: Vec<&str> = seen.sizes.iter().map(|s| s.tool).collect();
        let mut c = local::agreed_to(ctx, state, &probe, on, &agreed)?;
        if !c.refused() {
            let go_on = || unmoved(ctx, Disk::Local, Some(on));
            c.stopped = sweep_aside(ctx, &seen.folder, &mut c.failed, &|_| Ok(()), &go_on).err();
        }
        return Ok(c);
    }
    let mut c = seen.clone();
    let disk = Disk::of(ctx, &c.folder);
    let same = || match &start.volume {
        Some(v) if disk == Disk::External => v.still(ctx, state),
        _ if switch::current_link(ctx)? != start.link => {
            Err(Error::new("not pruned: ~/dev-cache moved meanwhile"))
        }
        _ => Ok(()),
    };
    let aside = {
        let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
        same()?;
        // Something may have started while the person read the list.
        check(ctx, state, &mut c)?;
        if c.refused() {
            return Ok(c);
        }
        // `lsof` took seconds: another disk may have taken the place.
        same()?;
        let aside = set_aside(ctx, &mut c);
        // As the tools need them, sub-folders included.
        switch::ensure_target(ctx, &c.folder, state)?;
        aside
    };
    let go_on = || unmoved(ctx, disk, start.link.as_deref());
    for (tool, path) in aside {
        match discard(ctx, &path, &go_on) {
            // A pulled disk reads as deleted.
            Ok(true) if ctx.fs.symlink_metadata(&c.folder).is_err() => {
                c.stopped = Some(format!(
                    "stopped: {} disappeared during the run (disk disconnected?)",
                    c.folder.display()
                ));
                break;
            }
            Ok(true) => {
                for s in c.sizes.iter_mut().filter(|s| s.tool == tool) {
                    s.freed = Some(s.bytes);
                }
            }
            Ok(false) => {
                c.stopped = Some(MOVED.to_owned());
                break;
            }
            Err(e) => c.failed.push((path, e.message().to_owned())),
        }
    }
    if c.stopped.is_none() {
        c.stopped = sweep_aside(ctx, &c.folder, &mut c.failed, &|_| same(), &go_on).err();
    }
    ctx.log(&format!(
        "prune --all freed {} in {}",
        size(c.freed()),
        c.folder.display()
    ));
    Ok(c)
}

/// Renames each measured tool's folder out of the way and makes it again,
/// empty; returns where each tool's went.
fn set_aside(ctx: &Ctx<'_>, c: &mut Cleared) -> Vec<(&'static str, PathBuf)> {
    let mut aside = Vec::new();
    let is_dir = |path: &Path| ctx.fs.symlink_metadata(path).is_ok_and(|m| m.is_dir());
    for s in &c.sizes {
        let dir = c.folder.join(s.tool);
        // A link swapped in meanwhile, for the tool's folder or for the one
        // it is in, leads who knows where.
        if !is_dir(&c.folder) || !is_dir(&dir) {
            c.failed.push((dir, "no longer a folder".to_owned()));
            continue;
        }
        // Linked meanwhile.
        if local::holds_vms(&c.folder, &dir) {
            c.failed.push((dir, local::HOLDS_VMS.to_owned()));
            continue;
        }
        let to = c
            .folder
            .join(format!("{ASIDE}{}-{}", s.tool, ctx.sys.own_pid()));
        // What was there before is not this folder: it stays.
        if let Err(e) = ctx.fs.rename(&dir, &to) {
            c.failed.push((dir, e.to_string()));
            continue;
        }
        aside.push((s.tool, to));
        if let Err(e) = ctx.fs.create_dir_all(&dir) {
            c.failed.push((dir, e.to_string()));
        }
    }
    aside
}

#[cfg(test)]
mod tests;
