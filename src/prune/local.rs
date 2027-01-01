//! `prune --local --all`: freeing the internal disk once the caches live on the
//! volume.
//!
//! What the local folder holds is used again only after a flip back to it,
//! and every tool rebuilds or downloads what it misses. Deleting it is safe
//! only while nothing works there: the link points to the volume, nothing
//! has a file open under the local folder, and no process of a set-up tool
//! that resolved the link before its last flip still runs. While the link
//! points to the local folder, [`super::all`] empties it as it does the
//! volume. tart's VMs are never deleted: nothing rebuilds them.
//!
//! Agent Watch's `adapter run prune-local` asks and deletes in two runs,
//! through `measured` and `locked`.

use std::io::{self, ErrorKind};
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use super::size;
use crate::adapter::state as adapter;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events;
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::state::State;
use crate::switch::{self, describe_procs, procs_json};
use crate::sys::Proc;
use crate::tools::{self, TOOLS};
use crate::volume::Volume;
use crate::watch;

/// The disk space one tool's local folder takes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Size {
    /// The tool.
    pub tool: &'static str,
    /// Bytes allocated before: tart's disk images are sparse.
    pub bytes: u64,
    /// Bytes freed, once deleted.
    pub freed: Option<u64>,
}

/// The tool whose folder is never emptied, and its process.
pub(super) const VMS: &str = "tart";

/// Agent Watch's action, as its state file records a prune.
pub(crate) const ACTION: &str = "prune-local";

/// What `prune --all` did to the caches on one disk, or would do with
/// `dry_run`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    /// The folder with the tools' folders.
    pub folder: PathBuf,
    /// Nothing was deleted, nor asked.
    pub dry_run: bool,
    /// The person said no.
    pub declined: bool,
    /// Each tool's folder.
    pub sizes: Vec<Size>,
    /// Processes of set-up tools, and of Go where a `go-tmp` is, that run
    /// while `~/dev-cache` points here.
    pub used_by: Vec<Proc>,
    /// What has files open under the folder.
    pub open_by: Vec<Proc>,
    /// Those that started no later than the last flip.
    pub before_flip: Vec<Proc>,
    /// Why open files could not be listed.
    pub lsof_failed: Option<String>,
    /// What was left alone, with the reason.
    pub skipped: Vec<String>,
    /// What could not be deleted, with the reason.
    pub failed: Vec<(PathBuf, String)>,
    /// `adapter cancel` stopped it: what was deleted stays deleted.
    pub cancelled: bool,
    /// Why it ended before all was deleted.
    pub stopped: Option<String>,
}

impl Cleared {
    /// Nothing looked at yet.
    #[must_use]
    pub const fn new(folder: PathBuf, dry_run: bool) -> Self {
        Self {
            folder,
            dry_run,
            declined: false,
            sizes: Vec::new(),
            used_by: Vec::new(),
            open_by: Vec::new(),
            before_flip: Vec::new(),
            lsof_failed: None,
            skipped: Vec::new(),
            failed: Vec::new(),
            cancelled: false,
            stopped: None,
        }
    }

    /// Bytes freed so far.
    #[must_use]
    pub fn freed(&self) -> u64 {
        self.sizes.iter().filter_map(|s| s.freed).sum()
    }

    /// Whether something keeps the folder from being deleted.
    #[must_use]
    pub const fn refused(&self) -> bool {
        !self.used_by.is_empty()
            || !self.open_by.is_empty()
            || !self.before_flip.is_empty()
            || self.lsof_failed.is_some()
    }

    /// Whether it deleted all it was to delete.
    #[must_use]
    pub const fn complete(&self) -> bool {
        !self.refused() && self.failed.is_empty() && !self.cancelled && self.stopped.is_none()
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let outcome = if self.cancelled {
            "cancelled"
        } else if self.refused() {
            "refused"
        } else if self.dry_run {
            "dry_run"
        } else if self.declined {
            "declined"
        } else if self.stopped.is_some() {
            "stopped"
        } else {
            "pruned"
        };
        Json::obj([
            ("outcome", Json::str(outcome)),
            ("folder", Json::str(self.folder.display().to_string())),
            (
                "tools",
                Json::Arr(
                    self.sizes
                        .iter()
                        .map(|s| {
                            Json::obj([
                                ("tool", Json::str(s.tool)),
                                ("bytes", Json::Int(int(s.bytes))),
                                ("freed", s.freed.map_or(Json::Null, |f| Json::Int(int(f)))),
                            ])
                        })
                        .collect(),
                ),
            ),
            ("used_by", procs_json(&self.used_by)),
            ("open_by", procs_json(&self.open_by)),
            ("before_flip", procs_json(&self.before_flip)),
            ("lsof_failed", Json::opt_str(self.lsof_failed.clone())),
            ("stopped", Json::opt_str(self.stopped.clone())),
            (
                "skipped",
                Json::Arr(self.skipped.iter().map(|s| Json::str(s.clone())).collect()),
            ),
            (
                "failed",
                Json::Arr(
                    self.failed
                        .iter()
                        .map(|(p, why)| {
                            Json::obj([
                                ("path", Json::str(p.display().to_string())),
                                ("error", Json::str(why.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        for s in &self.sizes {
            match s.freed {
                Some(freed) => lines.push(format!("{}: {} freed", s.tool, size(freed))),
                // A cancel cuts the count short.
                None if !self.cancelled => lines.push(format!("{}: {}", s.tool, size(s.bytes))),
                None => {}
            }
        }
        lines.extend(self.skipped.iter().map(|s| format!("left alone: {s}")));
        lines.extend(self.outcome_lines());
        lines
    }

    /// The [`lines`](Self::lines) that say how it ended, without each
    /// folder's: what could not be deleted, what kept it, and what it
    /// freed.
    #[must_use]
    pub(crate) fn outcome_lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .failed
            .iter()
            .map(|(p, why)| format!("not deleted: {}: {why}", p.display()))
            .collect();
        let folder = self.folder.display();
        if self.cancelled {
            let freed: u64 = self.sizes.iter().filter_map(|s| s.freed).sum();
            lines.push(format!(
                "cancelled: {} freed in {folder}; what was not deleted stays",
                size(freed)
            ));
            return lines;
        }
        if !self.used_by.is_empty() {
            lines.push(format!(
                "not pruned: {} run and use {folder}; prune again when they end",
                describe_procs(&self.used_by)
            ));
        }
        if !self.open_by.is_empty() {
            lines.push(format!(
                "not pruned: {} have files open under {folder}",
                describe_procs(&self.open_by)
            ));
        }
        if !self.before_flip.is_empty() {
            lines.push(format!(
                "not pruned: {} started before ~/dev-cache last moved to the volume, and may \
                 still work in {folder}; prune again when they end",
                describe_procs(&self.before_flip)
            ));
        }
        if let Some(e) = &self.lsof_failed {
            lines.push(format!(
                "not pruned: the files open under {folder} cannot be listed ({e})"
            ));
        }
        lines.extend(self.stopped.clone());
        if !self.refused() {
            let total: u64 = self.sizes.iter().map(|s| s.bytes).sum();
            lines.push(if self.dry_run {
                format!(
                    "would delete {} from {folder}; the tool folders stay",
                    size(total)
                )
            } else if self.declined {
                "nothing deleted".to_owned()
            } else {
                let freed: u64 = self.sizes.iter().filter_map(|s| s.freed).sum();
                format!("{} freed in {folder}; the tool folders stay", size(freed))
            });
        }
        lines
    }
}

fn int(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

/// Empties the local folder's tool folders `agreed` to, with the link at `on`
/// then as now, on the volume `probe` finds.
///
/// # Errors
/// When the lock is held too long, the link does not point to an attached,
/// marked and answering volume, or the folder cannot be read. Refusals and
/// what could not be deleted are in the report.
pub(super) fn agreed_to(
    ctx: &Ctx<'_>,
    state: &State,
    probe: &dyn Fn() -> Volume,
    on: &Path,
    agreed: &[&str],
) -> Result<Cleared> {
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    // Under the lock, all again. The disk may have gone while the person
    // read the list: with the link leading nowhere, the local folder is the
    // fallback.
    if on_volume(ctx, &probe())? != on {
        return Err(not("the volume changed meanwhile"));
    }
    locked(ctx, state, agreed)
}

/// Each tool folder's size, and what keeps them from being deleted, as
/// the question before a prune finds them. It changes nothing.
///
/// # Errors
/// When the local folder is a link or a file, or cannot be read, or `ps`
/// fails.
pub(crate) fn measured(ctx: &Ctx<'_>, state: &State, dry_run: bool) -> Result<Cleared> {
    let mut local = Cleared::new(ctx.paths.local_target(), dry_run);
    survey(ctx, &mut local)?;
    // Cancelled while it measured: no `lsof` or `ps` to wait for.
    local.cancelled = ctx.sys.cancelled();
    if !local.cancelled {
        check(ctx, state, &mut local)?;
        local.cancelled = ctx.sys.cancelled();
    }
    Ok(local)
}

/// With the lock held and the link found on the ready volume: empties the
/// folders of the tools `agreed` to, measured again, once the checks find
/// nothing that keeps them. Agent Watch's state file records it as its
/// action [`ACTION`], whoever runs it, at its start and its end.
///
/// # Errors
/// As [`measured`], and when the tool folders cannot be made again.
pub(crate) fn locked(ctx: &Ctx<'_>, state: &State, agreed: &[&str]) -> Result<Cleared> {
    let started_at = events::secs(ctx.sys.now());
    let action = |ended| adapter::Update {
        action: Some(adapter::Action {
            id: ACTION,
            started_at,
            ended,
        }),
        ..adapter::Update::default()
    };
    adapter::write(ctx, &action(None));
    let result = delete_agreed(ctx, state, agreed);
    let lines = |l: &Cleared| l.outcome_lines().join("; ");
    let (outcome, text) = match &result {
        Err(e) if ctx.sys.cancelled() => ("cancelled", e.message().to_owned()),
        Err(e) => ("failed", e.message().to_owned()),
        Ok(l) if l.cancelled => ("cancelled", lines(l)),
        Ok(l) if l.lsof_failed.is_some() => ("failed", lines(l)),
        Ok(l) if l.refused() => ("refused", lines(l)),
        Ok(l) if !l.failed.is_empty() => ("failed", lines(l)),
        Ok(l) => ("done", lines(l)),
    };
    let ended_at = events::secs(ctx.sys.now());
    adapter::write(ctx, &action(Some((ended_at, outcome, text))));
    result
}

/// [`locked`], unrecorded.
fn delete_agreed(ctx: &Ctx<'_>, state: &State, agreed: &[&str]) -> Result<Cleared> {
    let mut local = measured(ctx, state, false)?;
    // Cancelled while it measured: nothing is deleted.
    if local.cancelled {
        return Ok(local);
    }
    // A tool folder may be a link by now; only those agreed to go.
    for s in local.sizes.iter().filter(|s| !agreed.contains(&s.tool)) {
        let path = local.folder.join(s.tool);
        local
            .skipped
            .push(format!("{}: not on the list agreed to", path.display()));
    }
    local.sizes.retain(|s| agreed.contains(&s.tool));
    if local.refused() {
        return Ok(local);
    }
    delete(ctx, &mut local);
    local.cancelled = ctx.sys.cancelled();
    // As the fallback needs them, sub-folders included.
    switch::ensure_target(ctx, &local.folder, state)?;
    ctx.log(&format!(
        "prune --local --all freed {} in {}",
        size(local.sizes.iter().filter_map(|s| s.freed).sum()),
        local.folder.display()
    ));
    Ok(local)
}

fn not(why: &str) -> Error {
    Error::new(format!("not pruned: {why}"))
}

/// The volume's `dev-cache` folder, which the link must point to.
///
/// # Errors
/// When the volume is not ready, or the link points elsewhere.
fn on_volume(ctx: &Ctx<'_>, volume: &Volume) -> Result<PathBuf> {
    let Volume::Ready { mount, .. } = volume else {
        return Err(not(&format!(
            "{}; the local folder is pruned only while ~/dev-cache points to the volume",
            volume.describe()
        )));
    };
    let on = Paths::external_target(mount);
    let link = switch::current_link(ctx)?;
    if link.as_deref() != Some(on.as_path()) {
        return Err(not(&format!(
            "~/dev-cache points to {}, not to {}; `dev-cache switch --force` moves it",
            link.map_or_else(|| "nothing".to_owned(), |l| l.display().to_string()),
            on.display()
        )));
    }
    Ok(on)
}

/// Measures each known tool's folder, and names what is left alone: a
/// tool folder that is a link or holds VMs, and what is not a tool's folder.
///
/// # Errors
/// When the local folder is a link or a file, or cannot be read.
pub(super) fn survey(ctx: &Ctx<'_>, local: &mut Cleared) -> Result<()> {
    local.sizes.clear();
    local.skipped.clear();
    let entries = match list(ctx, &local.folder) {
        Ok((_, e)) => e,
        Err(e) if e.kind() == ErrorKind::NotFound => Vec::new(),
        Err(e) if e.kind() == ErrorKind::NotADirectory => {
            return Err(not(&format!("{} is not a folder", local.folder.display())));
        }
        Err(e) => return Err(Error::io("read", &local.folder, &e)),
    };
    // What an earlier prune renamed out of the way goes with the next.
    for path in entries.into_iter().filter(|p| !super::is_aside(p)) {
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let Some(tool) = TOOLS.iter().find(|t| t.id == name) else {
            local
                .skipped
                .push(format!("{}: not a tool's folder", path.display()));
            continue;
        };
        match ctx.fs.symlink_metadata(&path) {
            Ok(m) if m.is_dir() && tool.id == VMS => local.skipped.push(format!(
                "{}: VMs cannot be rebuilt; `tart delete` removes one",
                path.display()
            )),
            Ok(m) if m.is_dir() => {
                let mut vm = None;
                let bytes = allocated(ctx, &path, &mut vm);
                if let Some(disk) = vm {
                    local.skipped.push(super::vm_kept(&path, &disk));
                    continue;
                }
                local.sizes.push(Size {
                    tool: tool.id,
                    bytes,
                    freed: None,
                });
            }
            Ok(_) => local.skipped.push(format!(
                "{}: a link or a file, not followed",
                path.display()
            )),
            Err(e) => local.skipped.push(format!("{}: {e}", path.display())),
        }
    }
    Ok(())
}

/// Bytes allocated under `path`, links not followed; what cannot be read
/// counts as nothing, and so does what a cancel leaves unread. A VM's disk
/// image on the way is put into `vm`.
fn allocated(ctx: &Ctx<'_>, path: &Path, vm: &mut Option<PathBuf>) -> u64 {
    if super::is_vm_disk(path) {
        *vm = Some(path.to_path_buf());
    }
    let Ok(meta) = ctx.fs.symlink_metadata(path) else {
        return 0;
    };
    let mut bytes = meta.blocks().saturating_mul(512);
    // Cancelled, no folder more is read: the count is cut short.
    if meta.is_dir()
        && !ctx.sys.cancelled()
        && let Ok(entries) = ctx.fs.read_dir(path)
    {
        for entry in entries {
            bytes = bytes.saturating_add(allocated(ctx, &entry, vm));
        }
    }
    bytes
}

/// Looks for what keeps the folder from being deleted.
///
/// # Errors
/// When `ps` fails, or the link cannot be read.
fn check(ctx: &Ctx<'_>, state: &State, local: &mut Cleared) -> Result<()> {
    local.open_by.clear();
    local.before_flip.clear();
    local.lsof_failed = None;
    match ctx
        .sys
        .open_files_under(&[&local.folder], &[&local.folder.join(VMS)], &[])
    {
        Ok(open) => local.open_by = open,
        Err(e) => local.lsof_failed = Some(e.message().to_owned()),
    }
    let flipped = switch::flipped_at(ctx)?;
    let names = watched(ctx, state, &local.folder);
    local.before_flip = ctx
        .sys
        .process_table()?
        .iter()
        .filter(|p| names.contains(&p.name()) && p.started_at <= flipped)
        .map(|p| Proc {
            pid: p.pid,
            name: p.name().to_owned(),
        })
        .collect();
    Ok(())
}

/// The processes whose start before the last flip keeps the folder: the
/// set-up tools' writers, and uv. uv has no writers a switch waits for: it
/// renames what it downloaded into place. Deleting under an install started
/// before the flip could still take files from it. Not tart, whose folder
/// stays.
///
/// And Go wherever `folder` has a `go-tmp`, set up or not: a command that
/// started before `disable go-tmp` still works there.
pub(crate) fn watched(ctx: &Ctx<'_>, state: &State, folder: &Path) -> Vec<&'static str> {
    let mut names = switch::writers(state);
    names.retain(|n| *n != VMS);
    let go_tmp = ctx.fs.symlink_metadata(&folder.join(tools::GO_TMP));
    if !names.contains(&"go") && go_tmp.is_ok_and(|m| m.is_dir()) {
        names.push("go");
    }
    if state.tools.contains_key("uv") || state.tools.contains_key(tools::UV_ISOLATED) {
        names.extend(["uv", "uvx"]);
    }
    names
}

/// A folder's device and inode, from metadata taken without following a
/// link.
type Id = (u64, u64);

/// How a tool folder's contents split into units that std removes whole:
/// what lies `depth` levels below the tool folder, or, with `at`, a folder
/// before that whose name holds an `@`. One unit is the most the hang
/// watcher waits for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Units {
    depth: usize,
    at: bool,
}

/// The units of the tool `tool`'s folder: one cached thing each, never a
/// whole cache or workspace.
fn units(tool: &str) -> Units {
    match tool {
        // <2 hex>/<entry>: one cached output, or go-build<number>/<b001...>:
        // one package's work folder.
        "go-build" | tools::GO_TMP => Units {
            depth: 2,
            at: false,
        },
        // Cargo: <2 hex>/<14 hex>/[<target triple>/]<profile>/<deps, build,
        // incremental...>/<entry>: one crate's output or state, or its
        // parts. SwiftPM: <16 hex>/out/Intermediates.noindex/<project>.build/
        // <config>/<target>.build: one module's intermediates, as Swift
        // Build lays them out (Swift 6.4.2); shallower files go one by one.
        "cargo-build" | "swiftpm" => Units {
            depth: 6,
            at: false,
        },
        // Module paths vary in depth: a `<module>@<version>` folder, or the
        // `@v` folder of `cache/download/<module>`, holds one module.
        "go-mod" => Units { depth: 8, at: true },
        // tart's vms/<name>/<file>, Hugging Face's models--<id>/blobs/<file>,
        // uv's <bucket>/<index>/<package>.
        _ => Units {
            depth: 3,
            at: false,
        },
    }
}

/// Deletes what each measured tool folder holds, links as links.
fn delete(ctx: &Ctx<'_>, local: &mut Cleared) {
    let top = match id_of(ctx, &local.folder) {
        Ok(id) => vec![(local.folder.clone(), id)],
        Err(e) => {
            local.failed.push((local.folder.clone(), e.to_string()));
            return;
        }
    };
    for s in &mut local.sizes {
        let dir = local.folder.join(s.tool);
        empty(ctx, &top, &dir, units(s.tool), &mut local.failed);
        let left = allocated(ctx, &dir, &mut None);
        // Cancelled halfway, or while it measured: what was freed is not
        // known, and no walk of what is left holds the answer up.
        if ctx.sys.cancelled() {
            break;
        }
        s.freed = Some(s.bytes.saturating_sub(left));
    }
}

/// Empties the folder `dir`, the folders above it under the local folder
/// being `above`. Its units (see [`Units`]) are each removed whole by std,
/// whose `remove_dir_all` works through file descriptors and removes a
/// link as a link; the folders above them are listed, emptied and removed
/// in turn, each step checked by [`step`].
fn empty(
    ctx: &Ctx<'_>,
    above: &[(PathBuf, Id)],
    dir: &Path,
    units: Units,
    failed: &mut Vec<(PathBuf, String)>,
) {
    let (id, entries) = match list(ctx, dir) {
        Ok(listed) => listed,
        Err(e) if e.kind() == ErrorKind::NotFound => return,
        Err(e) => {
            failed.push((dir.to_path_buf(), e.to_string()));
            return;
        }
    };
    let mut chain = above.to_vec();
    chain.push((dir.to_path_buf(), id));
    // Its entries cannot be removed while it is read-only.
    if let Err(e) = step(ctx, above, || ctx.fs.make_writable(dir)) {
        failed.push((dir.to_path_buf(), e.to_string()));
        return;
    }
    // Moved there since the survey, minutes ago maybe, as may be one in a
    // unit below.
    if let Some(disk) = entries.iter().find(|e| super::is_vm_disk(e)) {
        failed.push((dir.to_path_buf(), super::vm_kept(dir, disk)));
        return;
    }
    for entry in entries {
        // Before each unit: what was deleted stays deleted.
        if ctx.sys.cancelled() {
            return;
        }
        let folder = ctx.fs.symlink_metadata(&entry).is_ok_and(|m| m.is_dir());
        let whole = units.depth <= 1
            || (units.at
                && entry
                    .file_name()
                    .is_some_and(|n| n.as_encoded_bytes().contains(&b'@')));
        let result = if folder && !whole {
            let before = failed.len();
            let below = Units {
                depth: units.depth - 1,
                ..units
            };
            empty(ctx, &chain, &entry, below, failed);
            if failed.len() > before || ctx.sys.cancelled() {
                continue;
            }
            step(ctx, &chain, || ctx.fs.remove_dir(&entry))
        } else {
            let mut vm = None;
            allocated(ctx, &entry, &mut vm);
            if let Some(disk) = vm {
                failed.push((entry.clone(), super::vm_kept(&entry, &disk)));
                continue;
            }
            // The look ends early then, maybe before a VM's disk.
            if ctx.sys.cancelled() {
                return;
            }
            step(ctx, &chain, || match ctx.fs.symlink_metadata(&entry) {
                Ok(m) if m.is_dir() => ctx.fs.remove_dir_all(&entry),
                Ok(_) => ctx.fs.remove_file(&entry),
                Err(e) => Err(e),
            })
        };
        if let Err(e) = result {
            failed.push((entry, e.to_string()));
        }
    }
}

/// Runs `f`, which removes or changes one thing, while the hang watcher
/// cannot take the process over, once the folders of `chain` are checked
/// to be those listed, not links swapped in; something gone meanwhile is
/// no error. A takeover thus waits for one unit at most: once it took
/// over, the link points to the local folder again, and nothing more is
/// deleted.
fn step(
    ctx: &Ctx<'_>,
    chain: &[(PathBuf, Id)],
    f: impl FnOnce() -> io::Result<()>,
) -> io::Result<()> {
    watch::guarded(|| {
        for (dir, id) in chain {
            if id_of(ctx, dir)? != *id {
                return Err(changed(dir));
            }
        }
        match f() {
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
            other => other,
        }
    })
}

/// The entries of the folder `dir`, with its identity, taken right
/// before it is read: `NotADirectory` for a link or a file. A folder
/// swapped for a link after that is listed through the link, but each
/// removal checks the identity again (see [`step`]).
fn list(ctx: &Ctx<'_>, dir: &Path) -> io::Result<(Id, Vec<PathBuf>)> {
    let id = id_of(ctx, dir)?;
    Ok((id, ctx.fs.read_dir(dir)?))
}

/// The identity of the folder `dir`: `NotADirectory` for a link or a file.
fn id_of(ctx: &Ctx<'_>, dir: &Path) -> io::Result<Id> {
    let meta = ctx.fs.symlink_metadata(dir)?;
    if !meta.is_dir() {
        return Err(io::Error::new(
            ErrorKind::NotADirectory,
            "a link or a file, not followed",
        ));
    }
    Ok((meta.dev(), meta.ino()))
}

fn changed(dir: &Path) -> io::Error {
    io::Error::other(format!(
        "{} changed while it was emptied; left alone",
        dir.display()
    ))
}

#[cfg(test)]
mod tests;
