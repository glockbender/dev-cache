//! Choosing the target and flipping `~/dev-cache` atomically.
//!
//! A path is resolved on every file operation, so a tool that writes a
//! temporary file and renames it can fail if the link flips in between:
//! - volume gone → flip to local at once (nothing left to protect);
//! - volume back → flip only when no Cargo, tart or SwiftPM process runs
//!   (see [`awaited_writers`]) and nothing is open under the local target
//!   outside Go's caches; until then work continues locally. Go commands run
//!   on across the flip, and the switch names those that did (see
//!   [`Crossed`]);
//! - volume back before any run saw it gone (the dirty flag names another
//!   attachment of the disk) → once no Cargo or Swift build runs, flip to
//!   local and go on as above, also waiting for files open for writing in
//!   the volume's dev-cache folder, since the recovery deletes recent ones;
//! - `switch --force` → flip now, stopping what holds the flip once a person
//!   agrees (see [`forced`]).

use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::access::{self, Gate};
use crate::adapter::state as adapter;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::{self, Events, Hang, Kind};
use crate::json::Json;
use crate::lock;
use crate::paths::{DIRTY_NAME, Paths};
use crate::recovering;
use crate::recovery;
use crate::state::State;
use crate::sys::{Attachment, Proc, ProcInfo};
use crate::tools::{self, Tool};
use crate::volume::{self, Volume};
use crate::watch;

pub mod forced;

/// How long `switch` waits for the lock.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(2);
const BUILD_POLL: Duration = Duration::from_secs(1);

/// What a switch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The link already pointed at the right target.
    Unchanged,
    /// The link now points at the right target.
    Flipped,
    /// The volume is back but these processes are busy, and the link stays
    /// where `to` says: local, or on the volume while Cargo or Swift builds started
    /// there before a run noticed its disk was attached again.
    Deferred(Vec<Proc>),
}

/// The result of a switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    /// What happened.
    pub outcome: Outcome,
    /// Where the link pointed before.
    pub from: Option<PathBuf>,
    /// Where the link points now.
    pub to: PathBuf,
    /// What was found where the volume should be.
    pub volume: Volume,
    /// Cleanup done before flipping back to a dirty volume.
    pub recovery: Option<recovery::Report>,
    /// The link was on the volume, but its disk had been detached and
    /// attached again before any run noticed.
    pub reattached: bool,
    /// Deferred because `lsof` failed: what has files open is not known.
    pub lsof_failed: Option<String>,
    /// Deferred with a recovery owed: of a volume not ejected cleanly, which
    /// the flip waits to recover, or of a disk attached again unnoticed.
    pub recovery_waits: bool,
    /// What `switch --force` did; `None` for a switch that waits.
    pub forced: Option<forced::Forced>,
    /// The Go commands that ran across a flip onto the volume from the
    /// local folder; `None` when the switch made no such flip, or no tool
    /// whose commands run on across it is set up.
    pub crossed: Option<Crossed>,
}

/// The Go commands that ran across a flip onto the volume.
///
/// They are those of the set-up tools the switch does not wait for (see
/// [`crate::tools::Tool::switch_waits`]). One the flip caught may have
/// failed once, with an error of its own (`package fmt is not in std`, a
/// file not found under `~/dev-cache`); run again, it passes. When the link
/// left the volume earlier in the same run (for the recovery of a disk
/// attached again unnoticed, or for an eject that then did not unmount),
/// those that ran across that move are named too.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Crossed {
    /// When the link moved, in whole seconds since 1970, rounded up as
    /// `flipped_at` gives it.
    pub at: i64,
    /// When the link left the volume earlier in the same run, as `at`.
    pub left_at: Option<i64>,
    /// What ran then, oldest first.
    pub ran: Vec<ProcInfo>,
    /// Why what ran is not known: a look failed, and none found a command.
    /// One the failed look would have seen may have failed.
    pub unknown: Option<String>,
    /// `at` on this Mac's clock, `HH:MM:SS`, for people. Not in the JSON:
    /// whoever reads the record back asks the clock again.
    pub clock: Option<String>,
}

/// The move off the volume earlier in a run that then moves the link back:
/// when, and what the look right before it saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Departure {
    /// As [`Crossed::at`].
    pub at: i64,
    /// The Go commands the look right before it found, or why `ps` could
    /// not list them.
    pub ran: Seen,
}

impl Departure {
    /// The record of this move alone, for one no move back follows.
    fn crossed(&self) -> Crossed {
        let (mut ran, unknown) = match &self.ran {
            Ok(ran) => (ran.clone(), None),
            Err(e) => (Vec::new(), Some(e.clone())),
        };
        ran.sort_by_key(|p| (p.started_at, p.pid));
        Crossed {
            at: self.at,
            left_at: None,
            ran,
            unknown,
            clock: None,
        }
    }
}

/// Why a look that only names Go commands was skipped: once cancelled, no
/// `ps` is waited for that nothing depends on.
pub(crate) const CANCELLED_LOOK: &str = "cancelled";

/// What a look for the Go commands around a flip saw: those running, or
/// why `ps` failed.
pub type Seen = std::result::Result<Vec<ProcInfo>, String>;

/// How many commands an event's text names: it is shown as a
/// notification, and agent sessions can run a dozen at once.
const NAMED: usize = 5;

impl Crossed {
    /// The JSON form, as the switch, eject, the event file and `status`
    /// give it: `{at, left_at, processes, error}`, the processes `null` and
    /// `error` saying why when what ran is not known.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("at", Json::Int(self.at)),
            ("left_at", self.left_at.map_or(Json::Null, Json::Int)),
            (
                "processes",
                if self.unknown.is_some() {
                    Json::Null
                } else {
                    Json::Arr(
                        self.ran
                            .iter()
                            .map(|p| {
                                Json::obj([
                                    ("pid", Json::Int(i64::from(p.pid))),
                                    ("name", Json::str(p.name())),
                                    ("started_at", Json::Int(p.started_at)),
                                ])
                            })
                            .collect(),
                    )
                },
            ),
            ("error", Json::opt_str(self.unknown.clone())),
        ])
    }

    /// Reads [`Self::to_json`] back; `None` for anything else.
    #[must_use]
    pub fn from_json(json: &Json) -> Option<Self> {
        let at = json.get("at")?.as_i64()?;
        let left_at = json.get("left_at").and_then(Json::as_i64);
        let (ran, unknown) = match json.get("processes")? {
            Json::Null => (
                Vec::new(),
                Some(
                    json.get("error")
                        .and_then(Json::as_str)
                        .unwrap_or("ps failed")
                        .to_owned(),
                ),
            ),
            list => (
                list.as_array()?
                    .iter()
                    .map(|p| {
                        Some(ProcInfo {
                            pid: u32::try_from(p.get("pid")?.as_i64()?).ok()?,
                            ppid: 0,
                            uid: 0,
                            started_at: p.get("started_at")?.as_i64()?,
                            path: p.get("name")?.as_str()?.to_owned(),
                        })
                    })
                    .collect::<Option<Vec<_>>>()?,
                None,
            ),
        };
        Some(Self {
            at,
            left_at,
            ran,
            unknown,
            clock: None,
        })
    }

    /// The commands as `name (pid)`, at most `max` of them, the rest
    /// counted.
    fn named(procs: &[ProcInfo], max: usize) -> String {
        let mut list: Vec<String> = procs
            .iter()
            .take(max)
            .map(|p| format!("{} ({})", p.name(), p.pid))
            .collect();
        if procs.len() > max {
            list.push(format!("and {} more", procs.len() - max));
        }
        list.join(", ")
    }

    /// The line for people that follows `lead`, the move and its time:
    /// when the link left the volume first, and what ran.
    #[must_use]
    pub fn line(&self, lead: &str) -> String {
        let after = self.left_at.map_or_else(String::new, |left| {
            let secs = (self.at - left).max(0);
            let span = if secs < 120 {
                format!("{secs} s")
            } else {
                format!("{} min", secs / 60)
            };
            format!(", {span} after leaving the volume")
        });
        match (&self.unknown, self.ran.is_empty()) {
            (Some(e), _) => format!(
                "{lead}{after}; dev-cache could not list the Go commands running then ({e}); one \
                 that failed then can simply be rerun"
            ),
            (None, true) => format!("{lead}{after}; no Go command ran then"),
            (None, false) => format!(
                "{lead}{after}{} while these Go commands ran: {}; one that failed then can \
                 simply be rerun",
                if after.is_empty() { "" } else { "," },
                Self::named(&self.ran, usize::MAX)
            ),
        }
    }

    /// Whether a line names a command, or says what ran is not known.
    #[must_use]
    pub const fn tells(&self) -> bool {
        !self.ran.is_empty() || self.unknown.is_some()
    }

    /// The sentence the `attached` event adds; `None` when nothing ran.
    fn event_text(&self) -> Option<String> {
        let moves = if self.left_at.is_some() {
            "moves"
        } else {
            "move"
        };
        if self.unknown.is_some() {
            return Some(format!(
                "A Go command running across the {moves} may fail once; rerun it."
            ));
        }
        (!self.ran.is_empty()).then(|| {
            format!(
                "Go commands that ran across the {moves} may fail once; rerun them: {}.",
                Self::named(&self.ran, NAMED)
            )
        })
    }
}

impl Switch {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let (outcome, busy) = match &self.outcome {
            Outcome::Unchanged => ("unchanged", Vec::new()),
            Outcome::Flipped => ("flipped", Vec::new()),
            Outcome::Deferred(busy) => ("deferred", busy.clone()),
        };
        let mut json = Json::obj([
            ("outcome", Json::str(outcome)),
            (
                "from",
                Json::opt_str(self.from.as_ref().map(|p| p.display().to_string())),
            ),
            ("to", Json::str(self.to.display().to_string())),
            ("volume", self.volume.to_json()),
            ("busy", procs_json(&busy)),
            (
                "recovery",
                self.recovery
                    .as_ref()
                    .map_or(Json::Null, recovery::Report::to_json),
            ),
            ("reattached_unnoticed", Json::Bool(self.reattached)),
            ("lsof_failed", Json::opt_str(self.lsof_failed.clone())),
            (
                "crossed",
                self.crossed.as_ref().map_or(Json::Null, Crossed::to_json),
            ),
        ]);
        if let (Some(f), Json::Obj(pairs)) = (&self.forced, &mut json) {
            pairs.extend(f.json_fields(matches!(self.outcome, Outcome::Deferred(_))));
        }
        json
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        // Deferred with the link still on the volume: Cargo or Swift builds
        // started there hold the recovery.
        let held_on_volume = matches!(&self.volume, Volume::Ready { mount, .. }
            if Paths::external_target(mount) == self.to);
        if self.reattached {
            lines.push(match &self.outcome {
                Outcome::Deferred(busy) if held_on_volume => format!(
                    "the disk was detached and attached again before dev-cache noticed; \
                     its recovery waits for {}, and deletes what they write there meanwhile too",
                    describe_procs(busy)
                ),
                // Pulled again while the run waited to leave it.
                _ if self.volume == Volume::Absent => {
                    "the disk was detached and attached again before dev-cache noticed, then \
                     detached once more; it is recovered when attached again"
                        .to_owned()
                }
                _ => "the disk was detached and attached again before dev-cache noticed; \
                      it is recovered as on any reattach"
                    .to_owned(),
            });
        }
        if let Some(r) = &self.recovery {
            lines.push(r.describe());
        }
        if let Some(f) = &self.forced {
            lines.extend(f.lines());
        }
        lines.push(match &self.outcome {
            Outcome::Unchanged => format!("~/dev-cache already points to {}", self.to.display()),
            Outcome::Flipped => format!("~/dev-cache now points to {}", self.to.display()),
            Outcome::Deferred(_) if held_on_volume => {
                format!("~/dev-cache still points to {}", self.to.display())
            }
            Outcome::Deferred(busy) => {
                let mut what = Vec::new();
                if !busy.is_empty() {
                    what.push(describe_procs(busy));
                }
                if let Some(e) = &self.lsof_failed {
                    what.push(format!("a list of open files ({e})"));
                }
                format!(
                    "volume is back, but waiting for {} before switching; still using {}",
                    what.join(" and "),
                    self.to.display()
                )
            }
        });
        lines.extend(self.forced.as_ref().and_then(|f| f.eject_note.clone()));
        if let Some(c) = &self.crossed
            && c.tells()
        {
            lines.push(
                c.line(
                    &c.clock
                        .as_ref()
                        .map_or_else(|| "moved".to_owned(), |clock| format!("moved at {clock}")),
                ),
            );
        }
        lines.push(format!("volume: {}", self.volume.describe()));
        lines
    }
}

/// `name (pid)` list for messages.
#[must_use]
pub fn describe_procs(procs: &[Proc]) -> String {
    procs
        .iter()
        .map(|p| format!("{} ({})", p.name, p.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Processes as JSON.
#[must_use]
pub fn procs_json(procs: &[Proc]) -> Json {
    Json::Arr(
        procs
            .iter()
            .map(|p| {
                Json::obj([
                    ("pid", Json::Int(i64::from(p.pid))),
                    ("name", Json::str(p.name.clone())),
                ])
            })
            .collect(),
    )
}

/// Where `~/dev-cache` points; `None` when it does not exist.
///
/// # Errors
/// When `~/dev-cache` exists but is not a symlink: the tool never replaces
/// real data.
pub fn current_link(ctx: &Ctx<'_>) -> Result<Option<PathBuf>> {
    let link = ctx.paths.link();
    match ctx.fs.symlink_metadata(&link) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("inspect", &link, &e)),
        Ok(m) if !m.file_type().is_symlink() => Err(Error::new(format!(
            "{} exists and is not a symlink; move it away first, dev-cache never replaces it",
            link.display()
        ))),
        Ok(_) => ctx
            .fs
            .read_link(&link)
            .map(Some)
            .map_err(|e| Error::io("read", &link, &e)),
    }
}

/// When the link last flipped, in whole seconds since 1970, rounded up (see
/// [`seconds_up`]). Every flip creates the link anew, so its own time is
/// the flip's, a few microseconds early.
///
/// # Errors
/// When the link cannot be inspected.
pub(crate) fn flipped_at(ctx: &Ctx<'_>) -> Result<i64> {
    let link = ctx.paths.link();
    Ok(ctx
        .fs
        .symlink_metadata(&link)
        .and_then(|m| m.modified())
        .map_err(|e| Error::io("inspect", &link, &e))?
        .duration_since(UNIX_EPOCH)
        .map_or(0, seconds_up))
}

/// `d` in whole seconds, rounded up, to compare with process starts from
/// `ps`, which are whole seconds: a process started in the flip's second
/// counts as started before it.
fn seconds_up(d: Duration) -> i64 {
    i64::try_from(d.as_secs())
        .unwrap_or(i64::MAX)
        .saturating_add(i64::from(d.subsec_nanos() > 0))
}

/// The target the link should point at for `volume`.
#[must_use]
pub fn desired_target(paths: &Paths, volume: &Volume) -> PathBuf {
    match volume {
        Volume::Ready { mount, .. } => Paths::external_target(mount),
        _ => paths.local_target(),
    }
}

/// Creates `target` and the folder of every managed tool in it, and of
/// every package whose `.build` is linked there.
///
/// # Errors
/// When a folder cannot be created.
pub fn ensure_target(ctx: &Ctx<'_>, target: &Path, state: &State) -> Result<()> {
    ctx.mkdir(target)?;
    for id in state.tools.keys() {
        ctx.mkdir(&target.join(id))?;
    }
    // A link to a folder that does not exist fails every Swift build.
    crate::swiftpm::ensure_folders(ctx, target, state)
}

/// Points the link at `target` atomically.
///
/// # Errors
/// When the symlink cannot be replaced.
pub fn flip(ctx: &Ctx<'_>, target: &Path) -> Result<()> {
    let link = ctx.paths.link();
    // Noted before the flip: should the flip fail, the link still points
    // there, which a takeover counts the same.
    if let Some(from) = ctx
        .fs
        .read_link(&link)
        .ok()
        .and_then(|t| ctx.paths.mount_of(&t))
        && ctx.paths.mount_of(target).as_ref() != Some(&from)
    {
        watch::WATCH.leaving(&from);
    }
    if let Some(mount) = ctx.paths.mount_of(target)
        && !volume::listed(ctx.fs, &ctx.paths, &mount)
    {
        return Err(Error::new("disk disappeared before the switch; retry"));
    }
    watch::guarded(|| {
        let guard = crate::detach::serialize(&ctx.paths)?;
        crate::detach::check(&ctx.paths)?;
        ctx.fs
            .replace_symlink(target, &link)
            .map_err(|e| Error::io("update", &link, &e))?;
        drop(guard);
        ctx.log(&format!(
            "flipped {} -> {}",
            link.display(),
            target.display()
        ));
        Ok(())
    })
}

/// The dirty flag on a mounted volume.
#[must_use]
pub fn dirty_flag(mount: &Path) -> PathBuf {
    mount.join(DIRTY_NAME)
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The dirty flag's text, `key value` parts on one line: since when the
/// volume is in use and when it was last seen in use, in seconds since 1970,
/// and which attachment of its disk that was (see [`Attachment`]). A run
/// that finds the disk attached again adds a part (see [`with_reattached`]).
fn flag_text(since: u64, seen: u64, attach: Option<&str>) -> String {
    let attach = attach.map(|a| format!("attach {a}; ")).unwrap_or_default();
    format!("in use since {since}; seen {seen}; {attach}cleared by `dev-cache eject`\n")
}

/// The flag's `text` with `reattached <at>` added before its closing words:
/// when the attachment a run first found in place of the recorded one was
/// made. Every other part stays as it was.
fn with_reattached(text: &str, at: u64) -> String {
    let field = format!("reattached {at}");
    let mut parts: Vec<&str> = text
        .lines()
        .next()
        .unwrap_or_default()
        .split("; ")
        .collect();
    let end = parts
        .iter()
        .position(|p| p.starts_with("cleared by"))
        .unwrap_or(parts.len());
    parts.insert(end, &field);
    format!("{}\n", parts.join("; "))
}

/// What the dirty flag records under `key` (`in use since`, `seen`, `attach`
/// or `reattached`); `None` when it records nothing there: older versions
/// wrote no `seen` or `attach`, and a damaged or hand-edited flag may hold
/// anything.
fn flag_field<'a>(text: &'a str, key: &str) -> Option<&'a str> {
    text.lines()
        .next()?
        .split("; ")
        .find_map(|part| part.strip_prefix(key)?.strip_prefix(' '))
        .filter(|v| !v.is_empty())
}

fn flag_time(text: &str, key: &str) -> Option<u64> {
    flag_field(text, key)?.parse().ok()
}

fn write_flag(
    ctx: &Ctx<'_>,
    flag: &Path,
    since: u64,
    seen: u64,
    attach: Option<&str>,
) -> Result<()> {
    // A sighting after a pull could exclude interrupted writes from recovery.
    crate::detach::check(&ctx.paths)?;
    ctx.fs
        .write_atomic(flag, flag_text(since, seen, attach).as_bytes())
        .map_err(|e| Error::io("write", flag, &e))
}

/// Which attachment of its disk the volume at `mount` is; `None`, with a
/// line in the log, when that cannot be read.
pub(crate) fn attachment(ctx: &Ctx<'_>, mount: &Path) -> Option<Attachment> {
    ctx.sys
        .attachment(mount)
        .map_err(|e| {
            ctx.log(&format!(
                "cannot tell whether the disk of {} was detached since it was last seen in use: {}",
                mount.display(),
                e.message()
            ));
        })
        .ok()
}

/// The attachment the dirty flag on `mount` records; `None` without a flag
/// or when it records none.
pub(crate) fn recorded_attachment(ctx: &Ctx<'_>, mount: &Path) -> Option<String> {
    let text = ctx.fs.read_to_string(&dirty_flag(mount)).ok()?;
    flag_field(&text, "attach").map(str::to_owned)
}

/// Whether the dirty flag on `mount` says that its disk was detached and
/// attached again since the flag was written, `current` being the attachment
/// now: it records when a run first found that, or names another attachment.
/// `None` when that cannot be told: no flag, one that names no attachment,
/// or `current` unknown.
pub(crate) fn reattached_since_flag(
    ctx: &Ctx<'_>,
    mount: &Path,
    current: Option<&Attachment>,
) -> Option<bool> {
    let text = ctx.fs.read_to_string(&dirty_flag(mount)).ok()?;
    if flag_field(&text, "reattached").is_some() {
        return Some(true);
    }
    let recorded = flag_field(&text, "attach")?;
    current.map(|c| c.id() != recorded)
}

/// What `cleared-flag` holds for the volume `uuid`: the dirty flag an eject
/// cleared on a volume before an unmount it has not seen through (see
/// [`settle_cleared_flag`]). The file's first line is that volume's UUID, the
/// rest the flag as it was.
pub(crate) enum Saved {
    /// No file.
    None,
    /// The flag of the volume with this UUID, another one.
    Other(String),
    /// The flag of this volume.
    Mine(String),
    /// A file that cannot be read, or names no volume, and why: it counts as
    /// this volume's flag, recording nothing, so a recovery runs.
    Damaged(String),
}

/// Whether `s` can be a volume UUID: letters, digits and dashes. A flag
/// line, which an earlier format put first, cannot.
fn uuid_shaped(s: &str) -> bool {
    !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// Reads what `cleared-flag` holds for the volume `uuid`, without a line in
/// the log.
pub(crate) fn saved_flag(ctx: &Ctx<'_>, uuid: &str) -> Saved {
    match ctx.fs.read_to_string(&ctx.paths.cleared_flag()) {
        Err(e) if e.kind() == ErrorKind::NotFound => Saved::None,
        Err(e) => Saved::Damaged(e.to_string()),
        Ok(text) => match text.split_once('\n') {
            Some((saved, flag)) if uuid_shaped(saved) && saved == uuid => {
                Saved::Mine(flag.to_owned())
            }
            Some((saved, _)) if uuid_shaped(saved) => Saved::Other(saved.to_owned()),
            _ => Saved::Damaged("it names no volume".to_owned()),
        },
    }
}

/// The flag eject cleared on the volume `uuid`, as it saved it; `None` when
/// it saved none for this volume.
pub(crate) fn cleared_flag(ctx: &Ctx<'_>, uuid: &str) -> Option<String> {
    match saved_flag(ctx, uuid) {
        Saved::Mine(flag) => Some(flag),
        Saved::Damaged(why) => {
            ctx.log(&format!(
                "cannot read {}: {why}; taken as a dirty flag that records nothing",
                ctx.paths.cleared_flag().display()
            ));
            Some(String::new())
        }
        Saved::None | Saved::Other(_) => None,
    }
}

/// Drops what eject saved of the flag it cleared on the volume `uuid`; one
/// of another volume stays. A failure only logs: the next run with the
/// volume ready drops it again (see [`settle_cleared_flag`]).
pub(crate) fn drop_cleared_flag(ctx: &Ctx<'_>, uuid: &str) {
    if matches!(saved_flag(ctx, uuid), Saved::None | Saved::Other(_)) {
        return;
    }
    let file = ctx.paths.cleared_flag();
    if let Err(e) = ctx.fs.remove_file(&file) {
        ctx.log(&format!("could not remove {}: {e}", file.display()));
    }
}

/// Writes `text`, the flag eject cleared on the volume `uuid`, back on it at
/// `mount`, unless a flag is there; from then on that flag carries whatever
/// recovery is owed. Returns whether it wrote it.
fn restore_cleared_flag(ctx: &Ctx<'_>, mount: &Path, uuid: &str, text: &str) -> Result<bool> {
    let flag = dirty_flag(mount);
    let absent = ctx.fs.symlink_metadata(&flag).is_err();
    if absent {
        ctx.fs
            .write_atomic(&flag, text.as_bytes())
            .map_err(|e| Error::io("write", &flag, &e))?;
    }
    drop_cleared_flag(ctx, uuid);
    Ok(absent)
}

/// Puts the flag eject cleared on the volume `uuid`, ready at `mount`, back
/// as it was, whatever the attachment: for `uninstall`, after which no run
/// tells whether the disk left. The next `init` finds the link off the
/// volume and the flag on it, and recovers it once.
///
/// # Errors
/// When the flag cannot be written back.
pub(crate) fn put_back_cleared_flag(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<()> {
    if let Some(text) = cleared_flag(ctx, uuid) {
        restore_cleared_flag(ctx, mount, uuid, &text)?;
    }
    Ok(())
}

/// Whether the disk is still in the attachment the flag `text` names;
/// `false` when either cannot be told.
pub(crate) fn stayed_attached(text: &str, current: Option<&Attachment>) -> bool {
    flag_field(text, "attach")
        .zip(current)
        .is_some_and(|(recorded, current)| current.id() == recorded)
}

/// Deals with the dirty flag an eject cleared before an unmount it did not
/// see through (taken over or killed in between), for the volume `uuid`,
/// ready at `mount`. Something `lsof` missed may have written there since,
/// and the disk may have been pulled.
///
/// The flag comes back at once when the disk was attached again since, or
/// that cannot be told, so that this run recovers it. While the disk stays
/// attached nothing was cut, and it comes back when a run sets the flag
/// again (see [`set_flag`]), naming the attachment it named: a disk pulled
/// in between is then still found attached again. A flag in place makes
/// what eject saved moot.
///
/// What eject saved names its volume's UUID: another disk of the same name
/// never takes it, and the volume takes it back wherever it is mounted. It
/// is kept apart from the event file, whose damage would lose it.
///
/// # Errors
/// When the flag cannot be written back.
pub(crate) fn settle_cleared_flag(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<()> {
    let Some(text) = cleared_flag(ctx, uuid) else {
        return Ok(());
    };
    let absent = ctx.fs.symlink_metadata(&dirty_flag(mount)).is_err();
    if absent && stayed_attached(&text, attachment(ctx, mount).as_ref()) {
        return Ok(());
    }
    if restore_cleared_flag(ctx, mount, uuid, &text)? {
        ctx.log(&format!(
            "an eject of {} ended before its unmount, and the disk was attached again since \
             (or that cannot be told): its dirty flag is back",
            mount.display()
        ));
    }
    Ok(())
}

/// Writes a new dirty flag: in use from now, in this attachment of the disk.
/// An attachment that cannot be read is left out; the next sighting adds it.
///
/// The flag an eject cleared comes back instead (see
/// [`settle_cleared_flag`]).
fn set_flag(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<()> {
    if let Some(text) = cleared_flag(ctx, uuid) {
        return restore_cleared_flag(ctx, mount, uuid, &text).map(|_| ());
    }
    let now = secs(ctx.sys.now());
    let attach = attachment(ctx, mount).map(|a| a.id());
    write_flag(ctx, &dirty_flag(mount), now, now, attach.as_deref())
}

/// Sets the dirty flag: the volume is in use and not cleanly ejected. An
/// existing flag stays as it is: it may await a recovery.
///
/// # Errors
/// When the flag cannot be written.
pub fn mark_dirty(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<()> {
    if ctx.fs.symlink_metadata(&dirty_flag(mount)).is_ok() {
        return Ok(());
    }
    set_flag(ctx, mount, uuid)
}

/// Adds to the dirty flag on `mount` when `current`, an attachment other
/// than the one it names, was made, unless it already records one: the
/// first found counts (see [`mark_seen`]). Nothing without `current`; a
/// failure only logs, and the window then goes by the attachment found at
/// the recovery.
pub(crate) fn record_reattached(ctx: &Ctx<'_>, mount: &Path, current: Option<&Attachment>) {
    if let Some(current) = current {
        record_last_write(ctx, mount, current.since);
    }
}

/// Adds `reattached <at>` to the dirty flag on `mount`, unless it has one:
/// no write made since `at` ends the window of a recovery. Returns whether
/// the flag has one now; a failure is logged.
fn record_last_write(ctx: &Ctx<'_>, mount: &Path, at: u64) -> bool {
    let flag = dirty_flag(mount);
    let Ok(text) = ctx.fs.read_to_string(&flag) else {
        return false;
    };
    if flag_field(&text, "reattached").is_some() {
        return true;
    }
    if let Err(e) = ctx
        .fs
        .write_atomic(&flag, with_reattached(&text, at).as_bytes())
    {
        ctx.log(&format!(
            "could not record when the disk was attached again: {e}"
        ));
        return false;
    }
    true
}

/// Records on the dirty flag that the volume is in use now, for a volume
/// the link already points at, unless the disk was detached and attached
/// again since the flag was written: then the flag stays for the recovery
/// that is owed, and the result is `true`.
///
/// Writes reach the volume only through the link, and the LaunchAgent comes
/// by every minute while the Mac is awake, so the last sighting before an
/// unclean disconnect is at most about a minute before it; recovery's
/// window then reaches back from there (see `recovery::run`). Anywhere else
/// the flag may await a recovery, and a newer sighting would hide the
/// disconnect. So would one made after a disconnect no run noticed (the
/// disk back at the same path before the next run): the attachment the flag
/// records tells that apart. Without the current attachment, or the flag's
/// (an older version wrote none), nothing can be told: the first leaves the
/// sighting as it was, which only widens a recovery; the second records
/// this attachment from now on.
///
/// The first run that finds another attachment also records when it was
/// made, and no later run changes that while the recovery is owed: Cargo
/// or Swift builds may hold the recovery for hours, writing to the volume, and the
/// disk may be attached once more meanwhile (eject keeps the flag, a restart,
/// a pull the agent notices), so the attachment found at the recovery would
/// let those writes end its window.
///
/// # Errors
/// When there was no flag and it cannot be written. Rewriting an existing
/// one only logs a failure: an older sighting only widens a recovery, and
/// an error would fail every run of the agent, and `enable` with it.
fn mark_seen(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<bool> {
    let now = secs(ctx.sys.now());
    let flag = dirty_flag(mount);
    let Ok(text) = ctx.fs.read_to_string(&flag) else {
        mark_dirty(ctx, mount, uuid)?;
        return Ok(false);
    };
    let current = attachment(ctx, mount);
    if reattached_since_flag(ctx, mount, current.as_ref()) == Some(true) {
        ctx.log(&format!(
            "the disk of {} was detached and attached again since it was last seen in use \
             ({}, now {}); recovering it",
            mount.display(),
            flag_field(&text, "attach").unwrap_or("?"),
            current
                .as_ref()
                .map_or_else(|| "unknown".to_owned(), Attachment::id)
        ));
        record_reattached(ctx, mount, current.as_ref());
        return Ok(true);
    }
    let Some(current) = current.map(|a| a.id()) else {
        return Ok(false);
    };
    let since = flag_time(&text, "in use since").unwrap_or(now);
    if let Err(e) = write_flag(ctx, &flag, since, now, Some(&current)) {
        ctx.log(&format!(
            "could not record the volume as seen in use: {}",
            e.message()
        ));
    }
    Ok(false)
}

/// What ends the window of a recovery, from the dirty flag's `text`.
fn bounds(ctx: &Ctx<'_>, mount: &Path, text: &str) -> recovery::Bounds {
    // Only a disk attached again since the flag was written has writes that
    // came after the disconnect; for one that never left (a recovery after
    // eject gave up), every write of this attachment may have been cut. The
    // earliest attachment known since counts: the one a run recorded when it
    // first found it (see `mark_seen`), or the current one.
    let recorded =
        flag_time(text, "reattached").and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
    let current = flag_field(text, "attach").and_then(|recorded| {
        attachment(ctx, mount)
            .filter(|current| current.id() != recorded)
            .and_then(|current| current.time())
    });
    let attached = recorded.into_iter().chain(current).min();
    recovery::Bounds {
        seen: last_seen(ctx, text),
        attached,
        recorded: false,
    }
}

/// When the dirty flag's `text` says the volume was last seen in use;
/// `None`, with a log line, when it does not say.
fn last_seen(ctx: &Ctx<'_>, text: &str) -> Option<SystemTime> {
    // A time past what SystemTime holds is no sighting: adding it would panic
    // on every run while the recovery is owed.
    let seen = flag_time(text, "seen").and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
    if seen.is_none() {
        ctx.log(
            "the dirty flag records no time the volume was last seen in use, \
             so the newest write alone ends the window of recent files",
        );
    }
    seen
}

/// Process names of the set-up tools that may write through the link, in
/// any status: a tool being disabled can still be writing.
#[must_use]
pub fn writers(state: &State) -> Vec<&'static str> {
    names(state, |_| true)
}

/// The writers whose build must not see the folder change halfway.
#[must_use]
pub fn unmixable_writers(state: &State) -> Vec<&'static str> {
    names(state, |t| t.unsafe_to_mix)
}

/// The writers that hold a forced switch: those whose processes may not
/// run on across a flip.
#[must_use]
pub fn holding_writers(state: &State) -> Vec<&'static str> {
    names(state, |t| !t.crosses_flip)
}

/// The writers the switch onto the volume waits for (see
/// [`crate::tools::Tool::switch_waits`]): Cargo's, tart's and SwiftPM's.
#[must_use]
pub fn awaited_writers(state: &State) -> Vec<&'static str> {
    names(state, |t| t.switch_waits)
}

/// The writers that run on across the switch onto the volume, Go's: it
/// names those that ran across its flip.
#[must_use]
pub fn crossing_writers(state: &State) -> Vec<&'static str> {
    names(state, |t| !t.switch_waits)
}

/// The folders under `local` where an open file holds no switch onto the
/// volume: those of the tools whose commands run on across it, Go's
/// content-addressed caches. A `go run` program run again is mapped from
/// the build cache, and lives as long as it serves.
fn crossing_folders(local: &Path) -> Vec<PathBuf> {
    tools::TOOLS
        .iter()
        .filter(|t| !t.switch_waits)
        .map(|t| local.join(t.id))
        .collect()
}

fn names(state: &State, keep: impl Fn(&Tool) -> bool) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = state
        .tools
        .keys()
        .filter_map(|id| tools::find(id))
        .filter(|t| keep(t))
        .flat_map(|t| t.writers.iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// How a wait for builds ended.
#[derive(Debug)]
pub enum Builds {
    /// None runs.
    Done,
    /// These still run at the deadline.
    Running(Vec<Proc>),
    /// The volume disappeared meanwhile.
    VolumeGone,
}

/// Waits until `deadline` for the processes `names` to end, watching that
/// the volume (its `external` target) stays.
///
/// # Errors
/// When `ps` fails.
pub fn wait_for_builds(
    ctx: &Ctx<'_>,
    names: &[&str],
    external: &Path,
    deadline: SystemTime,
) -> Result<Builds> {
    watch_builds(ctx, names, external, deadline, &mut |_| {})
}

/// [`wait_for_builds`], showing `seen` the builds each time it goes on
/// waiting for them.
///
/// # Errors
/// When `ps` fails.
pub(crate) fn watch_builds(
    ctx: &Ctx<'_>,
    names: &[&str],
    external: &Path,
    deadline: SystemTime,
    seen: &mut dyn FnMut(&[Proc]),
) -> Result<Builds> {
    loop {
        // A pulled disk takes the folder with it. Only "not found" counts:
        // a flip to local on a passing error would leave the flag behind
        // as if the volume had been lost.
        if matches!(ctx.fs.symlink_metadata(external), Err(e) if e.kind() == ErrorKind::NotFound) {
            return Ok(Builds::VolumeGone);
        }
        let busy = ctx.sys.processes_named(names)?;
        if busy.is_empty() {
            return Ok(Builds::Done);
        }
        // A cancelled command waits no longer, as at the deadline.
        if ctx.sys.now() >= deadline || ctx.sys.cancelled() {
            return Ok(Builds::Running(busy));
        }
        seen(&busy);
        ctx.sys.sleep(BUILD_POLL);
    }
}

/// Moves the link to `local`, off a volume whose disk was attached again
/// before any run noticed, so that it is recovered as on any reattach.
/// Cargo and Swift builds that started since get up to `wait` to end first: like
/// eject, this never moves the link under them, since a build that sees its
/// folder change halfway can link outputs from both. Go builds may go on:
/// Go's caches are content-addressed, and with the link local a Go command
/// reaches the volume only through a file it already holds open, which the
/// wait that follows looks for before the recovery. Returns the move, for
/// the move back to name the Go commands that ran across it; when the link
/// did not move, `None`, with the outcome set.
fn leave_volume(
    ctx: &Ctx<'_>,
    state: &State,
    result: &mut Switch,
    local: &Path,
    wait: Duration,
) -> Result<Option<Departure>> {
    let names = unmixable_writers(state);
    let held = |result: &mut Switch, busy: Vec<Proc>| {
        ctx.log(&format!(
            "the recovery of a disk attached again waits for {}",
            describe_procs(&busy)
        ));
        result.outcome = Outcome::Deferred(busy);
        result.recovery_waits = true;
    };
    if !names.is_empty() {
        match wait_for_builds(ctx, &names, &result.to, ctx.sys.now() + wait)? {
            Builds::Done => {}
            Builds::Running(busy) => {
                held(result, busy);
                return Ok(None);
            }
            Builds::VolumeGone => {
                flip(ctx, local)?;
                result.to = local.to_path_buf();
                result.outcome = Outcome::Flipped;
                // Found ready, and pulled since: recorded as a detach.
                result.volume = Volume::Absent;
                return Ok(None);
            }
        }
    }
    let ran = match look(ctx, &crossing_writers(state), &names)? {
        Looked::Held(busy) => {
            held(result, busy);
            return Ok(None);
        }
        Looked::Clear(ran) => ran,
    };
    flip(ctx, local)?;
    Ok(Some(Departure {
        at: flip_time(ctx),
        ran,
    }))
}

/// What the look right before a flip found.
pub(crate) enum Looked {
    /// Nothing that holds the flip; these commands run on across it, or
    /// why `ps` could not list them.
    Clear(Seen),
    /// These hold the flip: they started after the wait for them ended.
    Held(Vec<Proc>),
}

/// Looks at the processes right before a flip of the link, for those named
/// `crossing`, which run on across it (Go's: the move names them), and
/// those named `holders`, which hold it. Reading the table for the first
/// takes time, up to `ps`'s timeout, and a holder that starts meanwhile,
/// after the wait for holders ended, would see its folder change halfway:
/// so they are looked for after it, as the waits look for them. Between
/// that and the flip come only making the target folder, writing the dirty
/// flag, which reads the disk's attachment first, and writing the link. With
/// nothing to name it reads nothing. A table that cannot be read is logged
/// and fails nothing: it only names.
///
/// # Errors
/// When `ps` fails for the holders: the flip waits for a look that works,
/// as it waits for a wait that works.
pub(crate) fn look(ctx: &Ctx<'_>, crossing: &[&str], holders: &[&str]) -> Result<Looked> {
    if crossing.is_empty() {
        return Ok(Looked::Clear(Ok(Vec::new())));
    }
    let table = ctx.sys.process_table().map_err(|e| {
        ctx.log(&format!(
            "could not list the Go commands running before the move: {e}"
        ));
        e.message().to_owned()
    });
    if !holders.is_empty() {
        let mut held = ctx.sys.processes_named(holders)?;
        if !held.is_empty() {
            held.sort();
            return Ok(Looked::Held(held));
        }
    }
    Ok(Looked::Clear(table.map(|t| {
        t.into_iter()
            .filter(|p| crossing.contains(&p.name()))
            .collect()
    })))
}

/// When the link last moved, as `flipped_at` gives it, or now when its
/// time cannot be read.
pub(crate) fn flip_time(ctx: &Ctx<'_>) -> i64 {
    flipped_at(ctx).unwrap_or_else(|_| {
        seconds_up(
            ctx.sys
                .now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or(Duration::ZERO),
        )
    })
}

/// What keeps a flip to the volume waiting: processes, or an `lsof` that
/// failed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Busy {
    /// Processes that may write where the flip or a recovery would harm.
    pub procs: Vec<Proc>,
    /// Why `lsof` failed. What it would have listed is not known, so it
    /// holds the flip as a process would, until a run where it works.
    pub lsof_failed: Option<String>,
}

impl Busy {
    /// Nothing keeps the flip waiting.
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.procs.is_empty() && self.lsof_failed.is_none()
    }
}

/// What keeps a flip to the volume waiting.
///
/// These are the processes of set-up tools other than Go (see
/// [`awaited_writers`]), files open under the local target outside Go's
/// caches and, when the volume at `recovering` is about to be recovered,
/// files open for writing in its `dev-cache` folder, which the recovery
/// could delete while they are written (a disk attached again before any
/// run noticed may have them). Not those in `go-tmp`: it deletes nothing
/// there, and a test that serves for hours keeps its log open. The others
/// count whoever holds them, Go included: with the link local, as it is
/// throughout a recovery, a Go command reaches the volume only through a
/// file it already holds open. A reader there is
/// no harm: it keeps a deleted file it holds. The dirty flag's temporary
/// files at the volume root are written only by dev-cache itself, under the
/// lock that this switch holds.
///
/// A failed `lsof` is one of them, never "nothing open".
///
/// # Errors
/// When `ps` fails.
pub fn busy(ctx: &Ctx<'_>, state: &State, local: &Path, recovering: Option<&Path>) -> Result<Busy> {
    let mut procs = ctx.sys.processes_named(&awaited_writers(state))?;
    let written = recovering.map(Paths::external_target);
    let written: Vec<&Path> = written.iter().map(PathBuf::as_path).collect();
    let mut crossing = crossing_folders(local);
    crossing.extend(written.first().map(|w| w.join(tools::GO_TMP)));
    let crossing: Vec<&Path> = crossing.iter().map(PathBuf::as_path).collect();
    let lsof_failed = match ctx.sys.open_files_under(&[local], &crossing, &written) {
        Ok(open) => {
            for p in open {
                if !procs.contains(&p) {
                    procs.push(p);
                }
            }
            None
        }
        Err(e) => Some(e.message().to_owned()),
    };
    procs.sort();
    Ok(Busy { procs, lsof_failed })
}

/// Takes the lock and switches.
///
/// # Errors
/// When not set up, the lock is held too long, or a step fails.
pub fn run(ctx: &Ctx<'_>, wait: Duration) -> Result<Switch> {
    ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, LOCK_TIMEOUT)?;
    let (state, ctx) = &ctx.reloaded()?;
    run_locked(ctx, state, wait)
}

/// Who switches.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum By {
    /// The LaunchAgent, which macOS asks about in dev-cache's own name.
    Agent,
    /// A command run from a terminal (`switch`, `init`, `doctor --fix`), or
    /// by Agent Watch, which macOS asks about in that program's name.
    Terminal,
}

/// Switches with the lock already held, as a command run from a terminal,
/// and records and shows what changed. Without access (see
/// [`crate::access`]) it refuses, changing nothing.
///
/// # Errors
/// When a step fails; recovery failure leaves the link on the local target.
pub fn run_locked(ctx: &Ctx<'_>, state: &State, wait: Duration) -> Result<Switch> {
    run_as(ctx, state, wait, By::Terminal)
}

/// [`run_locked`] for the LaunchAgent, which waits for no process: without
/// access it moves the link to the local folder, touching nothing of the
/// volume.
///
/// # Errors
/// As [`run_locked`], and when access cannot be told.
pub fn run_for_agent(ctx: &Ctx<'_>, state: &State) -> Result<Switch> {
    run_as(ctx, state, Duration::ZERO, By::Agent)
}

fn run_as(ctx: &Ctx<'_>, state: &State, wait: Duration, by: By) -> Result<Switch> {
    if by == By::Terminal {
        recovering::moved_on(ctx);
    }
    let switched = reach(ctx, state, by).and_then(|volume| apply(ctx, state, volume, wait));
    record(ctx, state, &switched, by);
    switched
}

/// Records a switch in the event file and, whoever switched (the
/// LaunchAgent, `switch`, `init` or `doctor --fix`), in Agent Watch's state
/// file.
fn record(ctx: &Ctx<'_>, state: &State, switched: &Result<Switch>, by: By) {
    if let Ok(s) = switched {
        note(ctx, s, by);
    }
    adapter::write(ctx, &recorded(ctx, state, switched));
}

/// What Agent Watch's state file records of a switch: what holds the
/// volume now, whoever switched (the LaunchAgent, `switch`, `init` or
/// `doctor --fix`), and why it failed.
fn recorded(ctx: &Ctx<'_>, state: &State, switched: &Result<Switch>) -> adapter::Update {
    let held = switched.as_ref().map_or_else(
        |_| adapter::held_now(ctx, state),
        |s| adapter::held_after(ctx, state, s),
    );
    adapter::Update {
        held_by: Some(held),
        switch_error: switched
            .as_ref()
            .err()
            .filter(|e| !e.is_for_eject())
            .map(|e| e.message().to_owned()),
        ..adapter::Update::default()
    }
}

/// The volume as a switch `by` may find it, as [`crate::access::gate`]
/// says.
fn reach(ctx: &Ctx<'_>, state: &State, by: By) -> Result<Volume> {
    let left = "~/dev-cache is left as it is";
    match access::gate(ctx) {
        Gate::Open => {
            // The hang watcher looks from now on, whatever the gate says
            // later in this run: a binary replaced meanwhile, or codesign
            // failing, must not keep it from leaving a volume this run
            // may block on.
            watch::WATCH.may_reach();
            Ok(volume::probe_to_switch(ctx, state.volume_uuid.as_deref()))
        }
        // macOS would ask the LaunchAgent, maybe with nobody at the Mac:
        // nothing of the volume is touched, and the link goes local.
        Gate::Closed(_) if by == By::Agent => Ok(volume::untouched(ctx.fs, &ctx.paths)),
        // macOS asks a terminal in its own name, but the LaunchAgent's next
        // run would undo a move to the volume, with a recovery on each
        // return; and this may be another build, which would move the link
        // off a volume the LaunchAgent may reach.
        Gate::Closed(why) => {
            // Told now: the line says why the switch failed, not that
            // access cannot be checked.
            note_unknown(ctx, None);
            Err(Error::new(format!(
                "{why}; {left}. `dev-cache adapter grant-access --json --contract 1`, run by \
                 the installed dev-cache, or Agent Watch asks for access"
            )))
        }
        // Leaving the volume would cost a recovery on the way back, and
        // builds running would go on without the caches they had: a failed
        // run costs nothing, and the next one looks again.
        Gate::Unknown(why) => {
            note_unknown(ctx, Some(&why));
            Err(Error::new(format!(
                "{why}; {left}, and the LaunchAgent's next run looks again"
            )))
        }
    }
}

/// Records in the event file since when, and why, a switch could not tell
/// whether it may reach the volume; with `None`, that it can tell again.
fn note_unknown(ctx: &Ctx<'_>, why: Option<&str>) {
    watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        if ev.from_newer_version() || (why.is_none() && ev.access_unknown.is_none()) {
            return;
        }
        let since = ev
            .access_unknown
            .as_ref()
            .and_then(|u| u.get("since"))
            .and_then(Json::as_i64)
            .unwrap_or_else(|| events::secs(ctx.sys.now()));
        ev.access_unknown =
            why.map(|why| Json::obj([("since", Json::Int(since)), ("text", Json::str(why))]));
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!("could not record that access cannot be told: {e}"));
        }
    });
}

/// Processes with how long each has run, for notifications.
fn holders(ctx: &Ctx<'_>, procs: &[Proc]) -> String {
    procs
        .iter()
        .map(|p| match ctx.sys.process_age(p.pid) {
            Some(age) if age.as_secs() >= 2 * 3600 => {
                format!("{} ({}, running {} h)", p.name, p.pid, age.as_secs() / 3600)
            }
            Some(age) => format!("{} ({}, running {} min)", p.name, p.pid, age.as_secs() / 60),
            None => format!("{} ({})", p.name, p.pid),
        })
        .collect::<Vec<_>>()
        .join(", ")
}

/// Records in the event file what the switch `s` changed, and shows it as
/// a notification.
///
/// A repeat of the last situation (a switch still deferred
/// a minute later, a volume still not answering) is not an event. Failures
/// are logged: the switch itself is done.
pub fn note(ctx: &Ctx<'_>, s: &Switch, by: By) {
    if matches!(s.volume, Volume::Cancelled { .. }) {
        // Nothing changed: no event, and the situation stays what it was.
        return;
    }
    // Asked before the guarded section, which holds the watcher's lock.
    let left = match &s.volume {
        Volume::Hung { mount, .. } => watch::WATCH.has_left(mount),
        _ => false,
    };
    if crate::detach::check(&ctx.paths).is_err() {
        // The listener has superseded the switch, not a completed recovery.
        note_recovery(ctx, s);
    } else {
        watch::guarded(|| note_now(ctx, s, left, by));
    }
}

/// [`note`]; `left`: this process moved the link off the volume that does
/// not answer.
fn note_now(ctx: &Ctx<'_>, s: &Switch, left: bool, by: By) {
    let mut ev = Events::load(ctx.fs, &ctx.paths);
    if ev.from_newer_version() {
        ctx.log("the event file is from a newer dev-cache: this switch is not recorded");
        return;
    }
    let now = events::secs(ctx.sys.now());
    let name = ctx.paths.volume_name().to_owned();
    let situation = match &s.volume {
        Volume::Hung { mount, probe } => {
            if let Some(h) = &mut ev.hang {
                h.probe = *probe;
            } else {
                let left_volume =
                    left || s.from.as_deref() == Some(Paths::external_target(mount).as_path());
                ev.hang = Some(Hang {
                    since: now,
                    mount: mount.clone(),
                    probe: *probe,
                    left_volume,
                });
                // A grant is the LaunchAgent's: a terminal is asked in its
                // own name.
                let granted = by == By::Agent && access::granted(ctx.fs, &ctx.paths);
                let why = volume::not_answering(granted);
                // Only a move under them can fail builds.
                let builds = if left_volume {
                    "; builds running then may fail: rerun them"
                } else {
                    ""
                };
                ev.record(
                    now,
                    Kind::Hung,
                    format!(
                        "{name} does not answer: {why}. Until it answers, ~/dev-cache points to \
                         the local folder{builds}."
                    ),
                );
            }
            "hung"
        }
        Volume::Ready { .. } => note_ready(ctx, s, &mut ev, now, &name),
        Volume::NoAccess { .. } => {
            // Answered meanwhile when its probe no longer waits: nothing
            // looks at the volume while there is no access.
            if ev
                .hang
                .as_ref()
                .is_some_and(|h| !ctx.sys.probe_waiting(h.probe))
            {
                ev.hang = None;
            }
            "no-access"
        }
        // Said by the status line; not an event, which would notify at
        // each run while it lasts.
        Volume::Denied { .. } => "denied",
        Volume::Absent | Volume::NotMounted { .. } => {
            // A volume left because it did not answer still had its flag.
            let left_hung = ev.hang.take().is_some_and(|h| h.left_volume);
            let left_now = s.outcome == Outcome::Flipped
                && s.from
                    .as_deref()
                    .is_some_and(|p| p != ctx.paths.local_target());
            if left_hung || left_now {
                ev.record(now, Kind::Detached, gone_text(&name));
            }
            "absent"
        }
        _ => "unusable",
    };
    if let Some(f) = s.forced.as_ref().filter(|f| !f.stopped.is_empty()) {
        crate::eject::record_stopped(ctx, &mut ev, &f.stopped);
    }
    // After the events above: a detach noticed now was last seen before.
    if let Volume::Ready { mount, .. } = &s.volume
        && s.to == Paths::external_target(mount)
    {
        ev.seen_in_use = Some(now);
    }
    ev.situation = Some(situation.to_owned());
    // A switch made could tell whether it may reach the volume.
    ev.access_unknown = None;
    ev.notify(ctx);
    if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
        ctx.log(&format!("could not record the switch: {e}"));
    }
}

/// Records that the disk is there again though no switch to it is done yet:
/// Agent Watch would offer no eject for one it takes for not attached.
fn note_attached(ctx: &Ctx<'_>) {
    watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        if ev.from_newer_version() || ev.situation.as_deref() != Some("absent") {
            return;
        }
        ev.situation = Some("attached".to_owned());
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!("could not record that the disk is attached: {e}"));
        }
    });
}

/// The text of the `detached` event for a volume that is gone.
pub(crate) fn gone_text(name: &str) -> String {
    format!(
        "{name} was detached without eject. Builds running then may fail with odd errors \
         (SIGBUS, missing files): rerun them. It is recovered when attached again."
    )
}

/// Records in the event file, alone, the recovery the switch `s` ran, if
/// any, and the unnoticed detach it left the volume for: for a switch that
/// ends in an error after either (a cancel, a failed `ps`, a recovery that
/// fails, a flag or link that cannot be written), or a forced one cancelled
/// after it, which record nothing else of the switch, though recently
/// written files were deleted, or the link moved under Go commands.
pub(crate) fn note_recovery(ctx: &Ctx<'_>, s: &Switch) {
    note_unfinished(ctx, s, None);
}

/// [`note_recovery`], with the `departure` of the same run, whose Go
/// commands the detach's event then names: no flip back does.
fn note_unfinished(ctx: &Ctx<'_>, s: &Switch, departure: Option<&Departure>) {
    // With the link still on the volume, the next run finds the disk
    // attached again as this one did, and records it.
    let left = || current_link(ctx).is_ok_and(|l| l == Some(ctx.paths.local_target()));
    if s.recovery.is_none() && !(s.reattached && left() && crate::detach::check(&ctx.paths).is_ok())
    {
        return;
    }
    let crossed = departure.and_then(|d| d.crossed().event_text());
    watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        if ev.from_newer_version() {
            ctx.log("the event file is from a newer dev-cache: this recovery is not recorded");
            return;
        }
        let now = events::secs(ctx.sys.now());
        let name = ctx.paths.volume_name();
        record_recovered(&mut ev, s, now, name, crossed.as_deref());
        ev.notify(ctx);
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!("could not record the recovery: {e}"));
        }
    });
}

/// Records the recovery the switch `s` ran, if any, after the detach it
/// follows when no run noticed that (`s.reattached`) and no deferral since
/// recorded it: `recovered_at` goes with the detach's record. `crossed`
/// ends the detach's text.
fn record_recovered(ev: &mut Events, s: &Switch, now: i64, name: &str, crossed: Option<&str>) {
    let was_deferred = ev
        .situation
        .as_deref()
        .is_some_and(|s| s.starts_with("deferred"));
    if s.reattached && !was_deferred {
        let crossed = crossed.map_or_else(String::new, |t| format!(" {t}"));
        // Without a recovery yet (deferred, or it failed), nothing is.
        let deleted = if s.recovery.is_some() {
            "what was written just before is deleted"
        } else {
            "its recovery will delete what was written just before"
        };
        ev.record(
            now,
            Kind::Detached,
            format!("{name} was detached and attached again without eject; {deleted}.{crossed}"),
        );
    }
    if let Some(r) = &s.recovery {
        ev.record(
            now,
            Kind::Recovered,
            format!(
                "{name} was not ejected cleanly: {} recently written files deleted.",
                r.recent
            ),
        );
    }
}

/// [`note`] for a volume that is ready; returns the situation.
fn note_ready(ctx: &Ctx<'_>, s: &Switch, ev: &mut Events, now: i64, name: &str) -> &'static str {
    let was_deferred = ev
        .situation
        .as_deref()
        .is_some_and(|s| s.starts_with("deferred"));
    let lsof_was_failing = ev.situation.as_deref() == Some("deferred-lsof");
    record_recovered(ev, s, now, name, None);
    match &s.outcome {
        Outcome::Deferred(busy) => {
            // A deferral that a failed lsof starts or stops holding is
            // news: what the last event named may be over, and nothing
            // else would tell why it still waits.
            if !was_deferred || s.lsof_failed.is_some() != lsof_was_failing {
                let mut until = Vec::new();
                if !busy.is_empty() {
                    until.push(format!("these end: {}", holders(ctx, busy)));
                }
                if let Some(e) = &s.lsof_failed {
                    until.push(format!("dev-cache can list open files ({e})"));
                }
                let until = until.join(", and ");
                ev.record(
                    now,
                    Kind::Deferred,
                    if s.to == ctx.paths.local_target() {
                        format!("{name} is attached; ~/dev-cache moves to it once {until}.")
                    } else {
                        format!("The recovery of {name} waits until {until}.")
                    },
                );
            }
            if s.lsof_failed.is_some() {
                "deferred-lsof"
            } else {
                "deferred"
            }
        }
        Outcome::Flipped => {
            let again = if ev.hang.take().is_some() {
                " answers again, and"
            } else {
                " is attached, and"
            };
            // Forced: told in the same event, so that an older dev-cache
            // reads the file.
            let forced = s.forced.as_ref().map_or_else(String::new, |f| {
                let stopped: Vec<String> =
                    f.stopped.iter().map(crate::force::Target::line).collect();
                let mut text = if stopped.is_empty() {
                    " It was moved by switch --force.".to_owned()
                } else {
                    format!(
                        " It was moved by switch --force, which stopped {}.",
                        stopped.join(", ")
                    )
                };
                if let Some(late) = f.late_text() {
                    let _ = write!(text, " Note: {late}.");
                }
                text
            });
            let crossed = s
                .crossed
                .as_ref()
                .and_then(Crossed::event_text)
                .map_or_else(String::new, |t| format!(" {t}"));
            if let Some(c) = &s.crossed {
                ev.crossed = Some(c.to_json());
            }
            ev.record(
                now,
                Kind::Attached,
                format!("{name}{again} ~/dev-cache points to it.{forced}{crossed}"),
            );
            "attached"
        }
        Outcome::Unchanged => "attached",
    }
}

/// Whether the volume at `mount` has a dirty flag. One that cannot be looked
/// at counts: a recovery too many costs time, one too few a broken build.
pub(crate) fn dirty(ctx: &Ctx<'_>, mount: &Path) -> bool {
    ctx.fs
        .symlink_metadata(&dirty_flag(mount))
        .map_or_else(|e| e.kind() != ErrorKind::NotFound, |_| true)
}

/// Whether a flip onto the volume at `mount` from the local folder would
/// recover it first: its dirty flag is there, and it was not left only
/// because it stopped answering. Read only: a flag an eject saved aside
/// is not looked at.
pub(crate) fn recovery_owed(ctx: &Ctx<'_>, mount: &Path) -> bool {
    ctx.fs.symlink_metadata(&dirty_flag(mount)).is_ok() && !left_only_hung(ctx, mount)
}

/// Whether the volume at `mount` was left only because it stopped
/// answering, and its disk has stayed attached since: then nothing was cut
/// off, everything only waited, and no recovery is owed. An attachment that
/// cannot be read is taken as a new one.
fn left_only_hung(ctx: &Ctx<'_>, mount: &Path) -> bool {
    Events::load(ctx.fs, &ctx.paths)
        .hang
        .is_some_and(|h| h.left_volume && h.mount == mount)
        && reattached_since_flag(ctx, mount, attachment(ctx, mount).as_ref()) == Some(false)
}

/// Switches for an already probed `volume`, with the lock held.
///
/// # Errors
/// When a step fails. A recovery that fails leaves the link local, or
/// missing where there was none.
pub fn apply(ctx: &Ctx<'_>, state: &State, volume: Volume, wait: Duration) -> Result<Switch> {
    // From the first wait on: a disk attached again unnoticed may first
    // wait for builds before the link leaves the volume.
    let mut deadline = None;
    apply_with(
        ctx,
        state,
        volume,
        wait,
        &awaited_writers(state),
        &mut |result, recovering| {
            let deadline = *deadline.get_or_insert_with(|| ctx.sys.now() + wait);
            wait_until_idle(ctx, state, result, recovering, deadline)
        },
    )
}

/// What clears the way for a flip onto the volume: given the switch so far
/// and the volume about to be recovered, if any, it returns whether nothing
/// holds the flip any more; when something does, it sets the outcome.
type Idle<'a> = dyn FnMut(&mut Switch, Option<&Path>) -> Result<bool> + 'a;

/// [`apply`], with `idle` clearing the way for a flip onto the volume;
/// `wait` bounds the wait for Cargo and Swift builds before the link leaves
/// a disk attached again unnoticed. Processes named `holders` that the look right
/// before the flip finds, started after `idle` cleared the way, defer it.
fn apply_with(
    ctx: &Ctx<'_>,
    state: &State,
    volume: Volume,
    wait: Duration,
    holders: &[&str],
    idle: &mut Idle<'_>,
) -> Result<Switch> {
    let local = ctx.paths.local_target();
    ensure_target(ctx, &local, state)?;
    let desired = desired_target(&ctx.paths, &volume);
    let mut from = current_link(ctx)?;
    let mut result = Switch {
        outcome: Outcome::Unchanged,
        from: from.clone(),
        to: desired.clone(),
        volume,
        recovery: None,
        reattached: false,
        lsof_failed: None,
        recovery_waits: false,
        forced: None,
        crossed: None,
    };

    // Refused by macOS although the gate let the switch look: the link
    // stays, as a denial recorded wrongly would cost a recovery on the way
    // back. Only grant-access records `denied`.
    // Nor does it move for a look cancelled: the disk may well work.
    if let (Volume::Denied { .. } | Volume::Cancelled { .. }, Some(at)) = (&result.volume, &from) {
        result.to.clone_from(at);
        return Ok(result);
    }
    let Volume::Ready { mount, uuid } = &result.volume else {
        if from.as_deref() != Some(desired.as_path()) {
            flip(ctx, &desired)?;
            result.outcome = Outcome::Flipped;
        }
        return Ok(result);
    };
    // A resumed check must leave even a same-name reattachment for a fresh probe.
    crate::detach::check(&ctx.paths)?;
    let (mount, uuid) = (mount.clone(), uuid.clone());
    settle_cleared_flag(ctx, &mount, &uuid)?;
    let mut departure = None;
    if from.as_deref() == Some(desired.as_path()) {
        ensure_target(ctx, &desired, state)?;
        if !mark_seen(ctx, &mount, &uuid)? {
            return Ok(result);
        }
        result.reattached = true;
        departure = leave_volume(ctx, state, &mut result, &local, wait)?;
        if departure.is_none() {
            return Ok(result);
        }
        from = Some(local.clone());
    } else if from.as_ref().is_some_and(|at| *at != local) && dirty(ctx, &mount) {
        // The disk is back under another name before any run saw it gone:
        // the link leads to its old name, where there is nothing, a folder
        // left behind or another disk. As for any disk that is gone, it goes
        // local at once, or builds would have no working folder during the
        // recovery, and after one that fails.
        result.reattached =
            reattached_since_flag(ctx, &mount, attachment(ctx, &mount).as_ref()) != Some(false);
        flip(ctx, &local)?;
        from = Some(local.clone());
    }

    let waits = from.as_deref() == Some(local.as_path());
    let left = departure.as_ref();
    let moved = onto_volume(ctx, state, &mut result, waits, left, holders, idle);
    // Nothing else records what a recovery deleted, and once the flag is
    // gone no later run recovers again (one whose flag could not be removed
    // recovers again, and records that recovery in its turn); nor an
    // unnoticed detach, since the next run finds the link local.
    if moved.is_err() {
        note_unfinished(ctx, &result, left);
    }
    moved.map(|()| result)
}

/// The rest of [`apply_with`], once the link is off the volume: recovers it
/// if that is owed and moves the link onto it, setting the outcome in
/// `result`. `waits`: the link is on the local folder, where tools may be
/// writing. `departure`: the move off the volume earlier in the same run.
///
/// # Errors
/// When a step fails; the link is then where it was.
fn onto_volume(
    ctx: &Ctx<'_>,
    state: &State,
    result: &mut Switch,
    waits: bool,
    departure: Option<&Departure>,
    holders: &[&str],
    idle: &mut Idle<'_>,
) -> Result<()> {
    let Volume::Ready { mount, uuid } = result.volume.clone() else {
        return Ok(());
    };
    crate::detach::check(&ctx.paths)?;
    let desired = result.to.clone();
    // Moving onto the volume: only wait if tools may be writing locally now,
    // or on the volume where a recovery would delete what they write.
    let flag = dirty_flag(&mount);
    let mut dirty = dirty(ctx, &mount);
    if dirty && waits && left_only_hung(ctx, &mount) {
        ctx.log(&format!(
            "{} was left only because it did not answer, and its disk stayed attached; \
             nothing to recover",
            mount.display()
        ));
        dirty = false;
    }
    if dirty {
        note_attached(ctx);
        // Before a forced switch stops anything for a recovery that would
        // not begin.
        if waits && recovering::wanted(ctx) {
            return Err(recovering::stopped(ctx));
        }
    }
    if waits && !idle(result, dirty.then_some(&mount))? {
        return Ok(());
    }

    if dirty {
        ctx.log(&format!(
            "{} was not ejected cleanly; recovering",
            mount.display()
        ));
        let text = ctx.fs.read_to_string(&flag).unwrap_or_default();
        let mut bounds = bounds(ctx, &mount, &text);
        // A recovery may end halfway (an eject, a disk pulled again), and
        // the next one starts over. Deleting a file sets the ctime of its
        // other hard links to now: taken for the last writes, they would end
        // that next window after the disconnect and keep what it cut short.
        // Nothing writes to the volume from here on, so this moment, or the
        // attach before it, bounds the window for good. Unrecorded, no
        // eject ends the recovery once it deletes.
        let last = bounds
            .attached
            .map_or_else(|| secs(ctx.sys.now()).saturating_sub(1), secs);
        bounds.recorded = record_last_write(ctx, &mount, last);
        result.recovery = Some(recovery::run(ctx, &mount, bounds)?);
        // The volume is clean now, and nothing writes to it while the link
        // is local, so the flag goes: whatever fails from here on leaves no
        // recovery to repeat. A recovered flag would also name the attachment
        // it was written in, and the next run would recover again.
        match ctx.fs.remove_file(&flag) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(Error::io("remove", &flag, &e));
            }
            _ => {}
        }
        // A build that started during the recovery, which can take minutes,
        // resolved the link to the local folder.
        if waits && !idle(result, None)? {
            return Ok(());
        }
    }
    // Go commands run on across the flip: a look on each side of it names
    // them. Off the local folder only: with the link missing or elsewhere,
    // no command used it. The look comes before the flag: a flip it defers
    // leaves the volume as clean as it found it.
    let names = if waits {
        crossing_writers(state)
    } else {
        Vec::new()
    };
    let before = match look(ctx, &names, holders)? {
        Looked::Held(busy) => {
            ctx.log(&format!(
                "switch deferred: {} started just before the move",
                describe_procs(&busy)
            ));
            result.to = ctx.paths.local_target();
            result.outcome = Outcome::Deferred(busy);
            return Ok(());
        }
        Looked::Clear(ran) => ran,
    };
    ensure_target(ctx, &desired, state).and_then(|()| mark_dirty(ctx, &mount, &uuid))?;
    // Off the local folder only: elsewhere no command has a work folder.
    if waits {
        crate::gotmp::flip_bridged(ctx, state, &desired)?;
    } else {
        flip(ctx, &desired)?;
    }
    result.outcome = Outcome::Flipped;
    if !names.is_empty() {
        result.crossed = Some(crossed(ctx, &names, departure.cloned(), before));
    }
    Ok(())
}

/// The commands named `names` that ran across the flip just made: those
/// the look right `before` it found, or one read right after it found
/// started no later than it, and those the look before the `departure`
/// found, the move off the volume earlier in the same run. A command the
/// flip made fail may be gone by then; one started in the flip's second
/// counts, as in `flipped_at`. A read after the flip that fails is logged;
/// when a look failed and none found a command, what ran is not known.
pub(crate) fn crossed(
    ctx: &Ctx<'_>,
    names: &[&str],
    departure: Option<Departure>,
    before: Seen,
) -> Crossed {
    let at = flip_time(ctx);
    let after = if ctx.sys.cancelled() {
        Err(CANCELLED_LOOK.to_owned())
    } else {
        ctx.sys.process_table().map_err(|e| {
            ctx.log(&format!(
                "could not list the Go commands running after the move: {e}"
            ));
            e.message().to_owned()
        })
    };
    let left_at = departure.as_ref().map(|d| d.at);
    let mut ran: Vec<ProcInfo> = Vec::new();
    let mut failed = None;
    for seen in departure.map(|d| d.ran).into_iter().chain([before, after]) {
        match seen {
            Ok(table) => {
                for p in table {
                    let new = !ran
                        .iter()
                        .any(|r| r.pid == p.pid && r.started_at == p.started_at);
                    if names.contains(&p.name()) && p.started_at <= at && new {
                        ran.push(p);
                    }
                }
            }
            Err(e) => {
                failed.get_or_insert(e);
            }
        }
    }
    ran.sort_by_key(|p| (p.started_at, p.pid));
    let unknown = if ran.is_empty() { failed } else { None };
    if !ran.is_empty() {
        ctx.log(&format!(
            "moved while these Go commands ran: {}",
            Crossed::named(&ran, usize::MAX)
        ));
    }
    Crossed {
        clock: ctx.sys.local_clock(at),
        at,
        left_at,
        ran,
        unknown,
    }
}

/// Keeps `crossed` in the event file, for `status`, from a move that
/// records no event of its own (eject's move back).
pub(crate) fn note_crossed(ctx: &Ctx<'_>, crossed: &Crossed) {
    watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        // The move off the volume is part of this record now.
        let left = |c: &Json| c.get("at").and_then(Json::as_i64);
        if crossed.left_at.is_some() && ev.crossed_off.as_ref().and_then(left) == crossed.left_at {
            ev.crossed_off = None;
        }
        ev.crossed = Some(crossed.to_json());
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!(
                "could not record the Go commands across the move: {e}"
            ));
        }
    });
}

/// Keeps in the event file, for the agent hook, the Go commands that ran
/// when an eject took the link off the volume, if any did. Written right
/// after the move: the waits and the unmount that follow can be cut short.
/// One that started after the look before the move is missing: a look after
/// it would hold up the eject by a `ps`, for a name only.
pub(crate) fn note_departure(ctx: &Ctx<'_>, departure: &Departure) {
    let left = departure.crossed();
    if !left.tells() {
        return;
    }
    watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        ev.crossed_off = Some(left.to_json());
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!(
                "could not record the Go commands the eject's move caught: {e}"
            ));
        }
    });
}

/// Waits until `deadline` for [`busy`] to find nothing. Returns whether it
/// did; when it did not, the switch is deferred with the link local.
fn wait_until_idle(
    ctx: &Ctx<'_>,
    state: &State,
    result: &mut Switch,
    recovering: Option<&Path>,
    deadline: SystemTime,
) -> Result<bool> {
    let local = ctx.paths.local_target();
    loop {
        let busy = busy(ctx, state, &local, recovering)?;
        if busy.is_empty() {
            return Ok(true);
        }
        if ctx.sys.now() >= deadline {
            if !busy.procs.is_empty() {
                ctx.log(&format!(
                    "switch deferred: busy {}",
                    describe_procs(&busy.procs)
                ));
            }
            if let Some(e) = &busy.lsof_failed {
                ctx.log(&format!("switch deferred: {e}"));
            }
            result.to = local;
            result.outcome = Outcome::Deferred(busy.procs);
            result.lsof_failed = busy.lsof_failed;
            result.recovery_waits = recovering.is_some();
            return Ok(false);
        }
        ctx.sys.sleep(POLL);
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use crate::fs::{Fs, RealFs};
    use crate::state::{Previous, Status, ToolRecord};
    use crate::testutil::{FailFs, FakeSys, MtimeOnly, Steps, TableChange, TempDir, test_paths};
    use std::fs::{self, File, FileTimes};

    const SEC: Duration = Duration::from_secs(1);
    const MIN: Duration = Duration::from_mins(1);
    const HOUR: Duration = Duration::from_hours(1);
    const DAY: Duration = Duration::from_hours(24);

    struct World {
        dir: TempDir,
        paths: Paths,
        sys: FakeSys,
        state: State,
    }

    impl World {
        fn new() -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            let mut state = State::new("devcache".into());
            state.tools.insert(
                "go-build".into(),
                ToolRecord {
                    status: Status::Enabled,
                    var: "GOCACHE".into(),
                    previous: Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
            Self {
                dir,
                paths,
                sys,
                state,
            }
        }

        fn with_cargo(mut self) -> Self {
            self.state.tools.insert(
                "cargo-build".into(),
                ToolRecord {
                    status: Status::Enabled,
                    var: "CARGO_BUILD_BUILD_DIR".into(),
                    previous: Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
            self
        }

        fn ctx<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
            Ctx {
                paths: self.paths.clone(),
                fs,
                sys: &self.sys,
                exe: PathBuf::from("/bin/dev-cache"),
            }
        }

        /// The disk attached at `at` in boot session `boot`.
        fn attach_at(&self, boot: &str, at: SystemTime) {
            *self.sys.attachment.borrow_mut() = Some(Attachment {
                boot: boot.into(),
                device: "disk9s1".into(),
                since: secs(at),
            });
        }

        fn attach_id(&self) -> String {
            self.sys.attachment.borrow().clone().unwrap().id()
        }

        fn mount(&self) -> PathBuf {
            self.dir.path().join("vol")
        }

        fn ready(&self) -> Volume {
            fs::create_dir_all(self.mount()).unwrap();
            Volume::Ready {
                mount: self.mount(),
                uuid: "U".into(),
            }
        }

        fn external(&self) -> PathBuf {
            Paths::external_target(&self.mount())
        }

        fn switch(&self, volume: Volume, wait: Duration) -> Result<Switch> {
            apply(&self.ctx(&RealFs), &self.state, volume, wait)
        }

        fn link(&self) -> Option<PathBuf> {
            current_link(&self.ctx(&RealFs)).unwrap()
        }

        /// A switch at `at` in which recovery goes by the mtimes tests set.
        fn switch_at(&self, at: SystemTime, volume: Volume) -> Result<Switch> {
            self.sys.now.set(at);
            apply(&self.ctx(&MtimeOnly), &self.state, volume, Duration::ZERO)
        }

        /// A Go cache file written at `at`.
        fn cache_file(&self, name: &str, at: SystemTime) -> PathBuf {
            let path = self.external().join("go-build/00").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "x").unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(at))
                .unwrap();
            path
        }

        fn flag(&self) -> String {
            fs::read_to_string(dirty_flag(&self.mount())).unwrap()
        }

        fn log(&self) -> String {
            fs::read_to_string(self.paths.log_file()).unwrap_or_default()
        }
    }

    impl World {
        /// A LaunchAgent switch at `at` that records and shows its events.
        fn noted(&self, at: SystemTime, volume: Volume) -> Switch {
            self.noted_by(at, volume, By::Agent)
        }

        /// [`Self::noted`], by `by`.
        fn noted_by(&self, at: SystemTime, volume: Volume, by: By) -> Switch {
            self.sys.now.set(at);
            let ctx = self.ctx(&MtimeOnly);
            let s = apply(&ctx, &self.state, volume, Duration::ZERO).unwrap();
            note(&ctx, &s, by);
            s
        }

        fn hung(&self) -> Volume {
            Volume::Hung {
                mount: self.mount(),
                probe: self.sys.hung_probe(),
            }
        }

        fn events(&self) -> Events {
            Events::load(&RealFs, &self.paths)
        }

        fn kinds(&self) -> Vec<Kind> {
            self.events().events.iter().map(|e| e.kind).collect()
        }

        fn shown(&self) -> Vec<String> {
            self.sys
                .notifications
                .borrow()
                .iter()
                .map(|(_, text)| text.clone())
                .collect()
        }
    }

    #[test]
    fn a_flip_within_a_second_counts_as_its_end() {
        assert_eq!(seconds_up(Duration::from_secs(5)), 5);
        assert_eq!(seconds_up(Duration::new(5, 1)), 6);
        assert_eq!(seconds_up(Duration::new(5, 999_999_999)), 6);
        assert_eq!(seconds_up(Duration::new(u64::MAX, 1)), i64::MAX);
    }

    #[test]
    fn a_volume_that_stops_answering_is_left_and_taken_back_without_recovery() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let written = w.cache_file("written-d", t0 + MIN);
        // Without a grant, macOS may wait for an answer to dev-cache's own
        // prompt, or the system may not answer: the link goes local.
        let s = w.noted(t0 + 2 * MIN, w.hung());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let hang = w.events().hang.unwrap();
        assert!(hang.left_volume);
        assert_eq!(hang.since, events::secs(t0 + 2 * MIN));
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Hung]);
        let told = &w.shown()[1];
        for part in [
            "disk access prompt, which may be behind other windows",
            "a system service is busy or restarting",
            "builds running then may fail",
        ] {
            assert!(told.contains(part), "{part}: {told}");
        }
        // Still waiting a minute later: nothing new to tell.
        w.noted(t0 + 3 * MIN, w.hung());
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Hung]);
        assert_eq!(w.shown().len(), 2);
        // Answered, and the disk never left: everything only waited.
        let s = w.noted(t0 + 10 * MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none());
        assert!(written.exists());
        assert_eq!(w.link(), Some(w.external()));
        assert!(w.events().hang.is_none());
        assert!(w.shown()[2].contains("answers again"), "{:?}", w.shown());
        assert!(w.log().contains("nothing to recover"), "{}", w.log());
    }

    #[test]
    fn a_volume_that_stops_answering_with_access_granted_names_the_system_first() {
        // macOS asks the LaunchAgent nothing once it granted access (seen
        // 2026-12-22: a restarted fseventsd held up the whole system).
        let w = World::new();
        w.attach_at("B-1", w.sys.now.get());
        access(&w, access::State::Granted, Some("req"));
        w.noted(w.sys.now.get(), w.ready());
        w.noted(w.sys.now.get() + MIN, w.hung());
        let told = &w.shown()[1];
        assert!(
            told.starts_with("devcache does not answer: the disk or macOS is not answering")
                && told.contains("or a disk access prompt for another program is waiting")
                && !told.contains("behind other windows"),
            "{told}"
        );
        assert!(told.contains("builds running then may fail"), "{told}");
    }

    #[test]
    fn a_hang_with_the_link_already_local_moves_nothing_under_builds() {
        // A link left by eject, or by a disk that went: nothing moved.
        let w = World::new();
        w.attach_at("B-1", w.sys.now.get());
        flip(&w.ctx(&RealFs), &w.paths.local_target()).unwrap();
        let s = w.noted(w.sys.now.get() + MIN, w.hung());
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert!(!w.events().hang.unwrap().left_volume);
        let told = &w.shown()[0];
        assert!(
            told.ends_with("Until it answers, ~/dev-cache points to the local folder.")
                && !told.contains("builds running then may fail"),
            "{told}"
        );
    }

    #[test]
    fn a_grant_tells_nothing_of_a_prompt_for_a_command_from_a_terminal() {
        // macOS asks about it in its terminal's name.
        let w = World::new();
        w.attach_at("B-1", w.sys.now.get());
        access(&w, access::State::Granted, Some("req"));
        w.noted_by(w.sys.now.get() + MIN, w.hung(), By::Terminal);
        let told = &w.shown()[0];
        assert!(
            told.contains("behind other windows") && !told.contains("itself was granted"),
            "{told}"
        );
    }

    impl World {
        /// What eject does up to its unmount, which it then does not see
        /// through: the link local, the flag saved and removed.
        fn unflag(&self) -> String {
            let ctx = self.ctx(&RealFs);
            flip(&ctx, &self.paths.local_target()).unwrap();
            let text = self.flag();
            fs::create_dir_all(self.paths.state_dir()).unwrap();
            fs::write(self.paths.cleared_flag(), format!("U\n{text}")).unwrap();
            fs::remove_file(dirty_flag(&self.mount())).unwrap();
            text
        }

        fn saved(&self) -> bool {
            self.paths.cleared_flag().exists()
        }
    }

    #[test]
    fn an_eject_cut_off_before_its_unmount_owes_a_recovery_once_the_disk_left() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let kept = w.cache_file("kept-d", t0 + MIN);
        let text = w.unflag();
        // A run held up by a build sets no flag: what eject saved stays.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        let s = w.noted(t0 + 2 * MIN, w.ready());
        assert!(matches!(s.outcome, Outcome::Deferred(_)));
        assert!(!dirty_flag(&w.mount()).exists());
        assert!(w.saved());
        // The disk stayed attached: nothing was cut, and the flag eject
        // cleared is back, as it was.
        w.sys.procs.borrow_mut().clear();
        let s = w.noted(t0 + 3 * MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none());
        assert!(kept.exists());
        assert_eq!(w.flag(), text);
        assert!(!w.saved());

        // Cut off again, and the disk pulled and attached again before any
        // run: the flag comes back, and the recovery runs.
        w.noted(t0 + DAY, w.ready());
        let cut = w.cache_file("cut-d", t0 + DAY + MIN);
        w.unflag();
        w.attach_at("B-1", t0 + DAY + 2 * MIN);
        let s = w.noted(t0 + DAY + 3 * MIN, w.ready());
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1, "{}", w.log());
        assert!(!cut.exists());
        assert!(kept.exists());
        assert!(!w.saved());
        assert!(w.log().contains("its dirty flag is back"), "{}", w.log());

        // A file in an earlier format, the flag alone, names no volume.
        assert!(matches!(saved_flag(&w.ctx(&RealFs), "U"), Saved::None));
        fs::write(w.paths.cleared_flag(), "in use since 1; seen 2\n").unwrap();
        assert!(matches!(
            saved_flag(&w.ctx(&RealFs), "U"),
            Saved::Damaged(_)
        ));

        // What eject saved, found beside a flag, is moot.
        fs::write(w.paths.cleared_flag(), "").unwrap();
        let flag = w.flag();
        settle_cleared_flag(&w.ctx(&RealFs), &w.mount(), "U").unwrap();
        assert!(!w.saved());
        assert_eq!(w.flag(), flag);
    }

    #[test]
    fn another_disk_of_the_same_name_leaves_a_cleared_flag_alone() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let cut = w.cache_file("cut-d", t0 + MIN);
        let saved = w.unflag();
        // Pulled; another disk of the same name, with a flag, is attached
        // there, and no UUID pins the volume in the state.
        let other = || Volume::Ready {
            mount: w.mount(),
            uuid: "B".into(),
        };
        let flag = dirty_flag(&w.mount());
        w.attach_at("B-2", t0 + 2 * MIN);
        fs::write(&flag, "in use since 1; seen 1; attach boot-1/disk9s1/1\n").unwrap();
        w.noted(t0 + 3 * MIN, other());
        assert!(w.saved(), "{}", w.log());
        // Nor does it take the flag when a run sets one.
        fs::remove_file(&flag).unwrap();
        mark_dirty(&w.ctx(&RealFs), &w.mount(), "B").unwrap();
        assert_ne!(w.flag(), saved);
        assert!(w.saved());
        // Ejected meanwhile, the other disk keeps its flag rather than lose
        // the volume's.
        crate::eject::eject_mount(
            &w.ctx(&RealFs),
            &w.state,
            &w.mount(),
            "B",
            Duration::from_secs(1),
        )
        .unwrap();
        assert!(flag.exists());
        assert!(w.saved());
        assert!(
            w.log().contains("it holds the flag of volume U"),
            "{}",
            w.log()
        );
        // The volume comes back, in another attachment: it is recovered.
        fs::remove_file(&flag).unwrap();
        w.attach_at("B-1", t0 + 4 * MIN);
        let s = w.noted(t0 + 5 * MIN, w.ready());
        assert!(s.recovery.is_some(), "{}", w.log());
        assert!(!cut.exists());
        assert!(!w.saved());
    }

    #[test]
    fn uninstall_puts_a_cleared_flag_back_as_it_was() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let text = w.unflag();
        let ctx = w.ctx(&RealFs);
        // Another volume's stays.
        put_back_cleared_flag(&ctx, &w.mount(), "B").unwrap();
        assert!(w.saved());
        w.attach_at("B-1", t0 + MIN);
        put_back_cleared_flag(&ctx, &w.mount(), "U").unwrap();
        assert_eq!(w.flag(), text);
        assert!(!w.saved());
    }

    #[test]
    fn a_cleared_flag_is_the_volumes_wherever_it_is_mounted_again() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let cut = w.cache_file("cut-d", t0 + MIN);
        w.unflag();
        // Pulled and attached again under another name.
        let moved = w.dir.path().join("vol 1");
        fs::rename(w.mount(), &moved).unwrap();
        w.attach_at("B-1", t0 + 2 * MIN);
        let s = w.noted(
            t0 + 3 * MIN,
            Volume::Ready {
                mount: moved.clone(),
                uuid: "U".into(),
            },
        );
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1, "{}", w.log());
        assert!(!moved.join("dev-cache/go-build/00/cut-d").exists());
        assert!(!cut.exists());
        assert!(!w.saved());
    }

    #[test]
    fn a_disk_attached_again_while_a_run_waits_still_owes_its_recovery() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let cut = w.cache_file("cut-d", t0 + MIN);
        let text = w.unflag();
        // The run found the disk as it was, waited, and the disk was pulled
        // and attached again meanwhile: the flag it then sets is the one
        // eject cleared, naming the old attachment.
        w.attach_at("B-1", t0 + 2 * MIN);
        let ctx = w.ctx(&RealFs);
        mark_dirty(&ctx, &w.mount(), "U").unwrap();
        assert_eq!(w.flag(), text);
        assert!(!w.saved());
        flip(&ctx, &w.external()).unwrap();
        // So the next run finds the reattach, and recovers.
        let s = w.noted(t0 + 3 * MIN, w.ready());
        assert!(s.reattached);
        assert!(s.recovery.is_some(), "{}", w.log());
        assert!(!cut.exists());
    }

    #[test]
    fn a_cleared_flag_that_cannot_be_read_owes_a_recovery() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let cut = w.cache_file("cut-d", t0 + MIN);
        w.unflag();
        // A damaged event file loses nothing: the flag is kept apart.
        fs::write(w.paths.events_file(), "{ damaged").unwrap();
        // And one that cannot be read counts as a flag that records nothing,
        // even with the disk never gone.
        fs::remove_file(w.paths.cleared_flag()).unwrap();
        fs::create_dir(w.paths.cleared_flag()).unwrap();
        fs::write(w.paths.cleared_flag().join("x"), "").unwrap();
        let ctx = w.ctx(&RealFs);
        settle_cleared_flag(&ctx, &w.mount(), "U").unwrap();
        assert_eq!(w.flag(), "");
        assert!(w.log().contains("records nothing"), "{}", w.log());
        fs::remove_dir_all(w.paths.cleared_flag()).unwrap();
        let s = w.noted(t0 + 2 * MIN, w.ready());
        assert!(s.recovery.is_some(), "{}", w.log());
        assert!(!cut.exists());
    }

    #[test]
    fn an_unflagged_volume_whose_attachment_cannot_be_read_is_recovered() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let cut = w.cache_file("cut-d", t0 + MIN);
        w.unflag();
        *w.sys.attachment.borrow_mut() = None;
        let s = w.noted(t0 + 2 * MIN, w.ready());
        assert!(s.recovery.is_some(), "{}", w.log());
        assert!(!cut.exists());
        // The flag cannot be put back: the run fails, and nothing is lost.
        w.unflag();
        let failing = FailFs(Steps::failing_at(0));
        let ctx = w.ctx(&failing);
        assert!(settle_cleared_flag(&ctx, &w.mount(), "U").is_err());
        assert!(w.saved());
    }

    #[test]
    fn a_volume_this_process_moved_the_link_off_is_recorded_as_left() {
        let w = World::new();
        let mount = w.paths.volumes_dir().join("devcache");
        fs::create_dir_all(&mount).unwrap();
        let ready = Volume::Ready {
            mount: mount.clone(),
            uuid: "U".into(),
        };
        let hung = Volume::Hung {
            mount,
            probe: w.sys.hung_probe(),
        };
        let ctx = w.ctx(&RealFs);
        let left = |hold: bool| {
            if hold {
                watch::WATCH.hold(None);
            }
            apply(&ctx, &w.state, ready.clone(), Duration::ZERO).unwrap();
            // Eject points the link to the local folder first.
            flip(&ctx, &w.paths.local_target()).unwrap();
            let s = apply(&ctx, &w.state, hung.clone(), Duration::ZERO).unwrap();
            note(&ctx, &s, By::Agent);
            watch::WATCH.release();
            let left = w.events().hang.unwrap().left_volume;
            Events::remove(&RealFs, &w.paths).unwrap();
            left
        };
        assert!(left(true));
        assert!(
            !left(false),
            "a process not holding the lock records nothing"
        );
    }

    #[test]
    fn a_volume_attached_again_after_it_stopped_answering_is_recovered() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        let written = w.cache_file("written-d", t0 + MIN);
        w.noted(t0 + 2 * MIN, w.hung());
        w.attach_at("B-1", t0 + 5 * MIN);
        let s = w.noted(t0 + 10 * MIN, w.ready());
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1);
        assert!(!written.exists());
        assert_eq!(
            w.kinds(),
            [Kind::Attached, Kind::Hung, Kind::Recovered, Kind::Attached]
        );
    }

    #[test]
    fn a_volume_that_stopped_answering_and_went_away_was_detached() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.noted(t0, w.ready());
        w.noted(t0 + MIN, w.hung());
        let s = w.noted(t0 + 2 * MIN, Volume::Absent);
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Hung, Kind::Detached]);
        assert!(w.events().hang.is_none());
        // While the link was local, a hang put nothing at risk.
        w.noted(t0 + 3 * MIN, w.hung());
        assert!(!w.events().hang.unwrap().left_volume);
        w.noted(t0 + 4 * MIN, Volume::Absent);
        assert_eq!(w.kinds().last(), Some(&Kind::Hung));
    }

    #[test]
    fn a_failed_lsof_holds_the_flip_and_the_recovery_as_a_writer_would() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.noted(t0, w.ready());
        let cut = w.cache_file("cut-d", t0 + MIN);
        w.noted(t0 + 2 * MIN, Volume::Absent);
        let failed = "lsof failed (exit status: 1): out of memory";
        *w.sys.open_error.borrow_mut() = Some(failed.into());
        let s = w.noted(t0 + 3 * MIN, w.ready());
        assert!(
            matches!(&s.outcome, Outcome::Deferred(b) if b.is_empty()),
            "{s:?}"
        );
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(s.recovery.is_none() && cut.exists());
        assert!(dirty_flag(&w.mount()).exists());
        assert_eq!(
            s.to_json().get("lsof_failed").unwrap().as_str(),
            Some(failed)
        );
        assert!(
            s.lines()
                .iter()
                .any(|l| l.contains(&format!("waiting for a list of open files ({failed})"))),
            "{:?}",
            s.lines()
        );
        assert_eq!(w.kinds().last(), Some(&Kind::Deferred));
        assert!(
            w.shown().last().unwrap().ends_with(&format!(
                "moves to it once dev-cache can list open files ({failed})."
            )),
            "{:?}",
            w.shown()
        );
        // A run where lsof works recovers and flips.
        *w.sys.open_error.borrow_mut() = None;
        let s = w.noted(t0 + 4 * MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_some() && !cut.exists());
        assert_eq!(s.to_json().get("lsof_failed").unwrap(), &Json::Null);
    }

    #[test]
    fn a_wait_that_lsof_starts_or_stops_holding_is_told_again() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.noted(t0 + MIN, w.ready());
        assert_eq!(w.kinds(), [Kind::Deferred]);
        assert!(
            w.shown()[0].ends_with("once these end: cargo (7)."),
            "{:?}",
            w.shown()
        );
        // The build ends, and lsof fails from then on.
        w.sys.procs.borrow_mut().clear();
        *w.sys.open_error.borrow_mut() = Some("lsof failed (exit status: 1)".into());
        w.noted(t0 + 2 * MIN, w.ready());
        w.noted(t0 + 3 * MIN, w.ready());
        assert_eq!(w.kinds(), [Kind::Deferred, Kind::Deferred], "told once");
        assert!(
            w.shown()[1].ends_with(
                "moves to it once dev-cache can list open files (lsof failed (exit status: 1))."
            ),
            "{:?}",
            w.shown()
        );
        // lsof works again while another build runs.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 8,
            name: "cargo".into(),
        });
        *w.sys.open_error.borrow_mut() = None;
        w.noted(t0 + 4 * MIN, w.ready());
        w.noted(t0 + 5 * MIN, w.ready());
        assert_eq!(w.kinds().len(), 3, "told once: {:?}", w.shown());
        assert!(
            w.shown()[2].ends_with("once these end: cargo (8)."),
            "{:?}",
            w.shown()
        );
        w.sys.procs.borrow_mut().clear();
        w.noted(t0 + 6 * MIN, w.ready());
        assert_eq!(w.kinds()[3], Kind::Attached);
    }

    #[test]
    fn each_change_is_told_once() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.noted(t0, w.ready());
        w.cache_file("cut-d", t0 + MIN);
        let s = w.noted(t0 + 2 * MIN, Volume::Absent);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(w.shown()[1].contains("detached without eject"));
        // Back, but a build holds the local folder.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.sys.age.set(Some(47 * MIN));
        w.noted(t0 + 3 * MIN, w.ready());
        w.noted(t0 + 4 * MIN, w.ready());
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached, Kind::Deferred]);
        assert!(
            w.shown()[2].ends_with("moves to it once these end: cargo (7, running 47 min)."),
            "{:?}",
            w.shown()
        );
        w.sys.procs.borrow_mut().clear();
        w.noted(t0 + 5 * MIN, w.ready());
        w.noted(t0 + 6 * MIN, w.ready());
        assert_eq!(
            w.kinds(),
            [
                Kind::Attached,
                Kind::Detached,
                Kind::Deferred,
                Kind::Recovered,
                Kind::Attached
            ]
        );
        assert_eq!(
            w.shown().len(),
            5,
            "one per run, and one as a recovery starts"
        );
        assert!(w.shown()[3].starts_with("Checking devcache"));
        assert!(w.shown()[4].contains("1 recently written files deleted"));
        assert!(w.shown()[4].ends_with("~/dev-cache points to it."));
    }

    #[test]
    fn an_unnoticed_reattach_is_told_as_a_detach() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        let s = w.noted(t0 + 2 * MIN, w.ready());
        assert!(s.reattached);
        assert_eq!(
            w.kinds(),
            [
                Kind::Attached,
                Kind::Detached,
                Kind::Recovered,
                Kind::Attached
            ]
        );
        assert!(w.shown()[2].contains("attached again without eject"));
    }

    #[test]
    fn a_build_the_look_finds_after_a_recovery_defers_the_flip_with_the_volume_clean() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        // Unseen by the waits and the look before the move off the volume,
        // and by the waits before and after the recovery: it started during
        // the last one.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.sys.procs_start_after.set(4);
        let s = w.noted(t0 + 2 * MIN, w.ready());
        assert!(s.recovery.is_some());
        assert!(
            matches!(&s.outcome, Outcome::Deferred(b) if b[0].pid == 7),
            "{s:?}"
        );
        assert!(!s.recovery_waits);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(
            !dirty_flag(&w.mount()).exists(),
            "recovered, and left clean"
        );
        assert_eq!(
            w.kinds()[1..],
            [Kind::Detached, Kind::Recovered, Kind::Deferred]
        );
        w.sys.procs.borrow_mut().clear();
        let s = w.noted(t0 + 3 * MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none(), "nothing to recover again");
    }

    /// Times as [`MtimeOnly`], but as APFS has it, deleting a file changes
    /// its other hard links now (here their mtime). An eject comes to wait at the first
    /// deletion, once `eject` is taken.
    struct Deleting<'a> {
        w: &'a World,
        eject: std::cell::RefCell<Option<recovering::Wanted>>,
        eject_comes: bool,
    }

    impl Fs for Deleting<'_> {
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
            if path.starts_with(self.w.external()) {
                if self.eject_comes {
                    self.eject
                        .borrow_mut()
                        .get_or_insert_with(|| recovering::Wanted::ask(&self.w.ctx(&RealFs)));
                }
                File::options()
                    .write(true)
                    .open(path)?
                    .set_modified(self.w.sys.now.get())?;
            }
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_dir_all(path)
        }
        fn change_time(&self) -> fn(&fs::Metadata) -> Option<SystemTime> {
            MtimeOnly.change_time()
        }
    }

    /// 600 files cut short by a pull at `pull`, more than between two looks
    /// for a waiting eject, the first and the last of them one file.
    fn cut_by_a_pull(w: &World, pull: SystemTime) -> Vec<PathBuf> {
        let mut cut: Vec<PathBuf> = (0..599)
            .map(|n| w.cache_file(&format!("cut-{n:03}"), pull))
            .collect();
        let linked = cut[0].with_file_name("cut-linked");
        fs::hard_link(&cut[0], &linked).unwrap();
        cut.push(linked);
        flip(&w.ctx(&RealFs), &w.paths.local_target()).unwrap();
        fs::write(
            dirty_flag(&w.mount()),
            flag_text(1, secs(pull - MIN), Some("B/disk9s1/1")),
        )
        .unwrap();
        cut
    }

    #[test]
    fn a_recovery_an_eject_stops_is_owed_still_and_runs_from_the_start_next_time() {
        let w = World::new();
        let t = SystemTime::UNIX_EPOCH + Duration::from_hours(400_000);
        w.sys.now.set(t);
        w.attach_at("A", t - MIN);
        let cut = cut_by_a_pull(&w, t - HOUR);
        let old = w.cache_file("old", t - DAY);
        let gone = || cut.iter().filter(|f| !f.exists()).count();
        let fails = |fs: &dyn Fs| {
            let switched = apply(&w.ctx(fs), &w.state, w.ready(), Duration::ZERO);
            assert!(switched.as_ref().unwrap_err().is_for_eject());
            assert_eq!(w.link(), Some(w.paths.local_target()));
            // No failure for Agent Watch.
            let update = recorded(&w.ctx(&RealFs), &w.state, &switched);
            assert_eq!(update.switch_error, None);
        };

        // During the check, by an eject that is over once it ejected.
        let wish = w.paths.eject_wanted_dir().join("10-0");
        let asks = wish.clone();
        *w.sys.on_verify.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
            fs::create_dir_all(asks.parent().unwrap()).unwrap();
            fs::write(&asks, "").unwrap();
        })));
        fails(&MtimeOnly);
        // Nor does one begin while it waits.
        fails(&MtimeOnly);
        assert_eq!(gone(), 0);
        fs::remove_file(wish).unwrap();

        // While it deletes: the first of the two links is gone, the other
        // changed just now.
        let mut deleting = Deleting {
            w: &w,
            eject: std::cell::RefCell::default(),
            eject_comes: true,
        };
        fails(&deleting);
        assert!(gone() > 0 && gone() < cut.len(), "{}", gone());
        assert!(!cut[0].exists() && cut[599].exists());
        assert!(w.log().contains("before it ended early"), "{}", w.log());

        // The next day, on another attach.
        deleting.eject_comes = false;
        deleting.eject.take();
        w.attach_at("C", t + DAY);
        w.sys.now.set(t + DAY + MIN);
        let s = apply(&w.ctx(&deleting), &w.state, w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(gone(), cut.len());
        assert!(old.exists());
    }

    #[test]
    fn a_recovery_whose_window_cannot_be_recorded_deletes_to_its_end() {
        /// The flag cannot be rewritten.
        struct FlagStays<'a>(Deleting<'a>);
        impl Fs for FlagStays<'_> {
            fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
                RealFs.create_dir_all(path)
            }
            fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
                if path == dirty_flag(&self.0.w.mount()) && path.exists() {
                    return Err(std::io::Error::other("disk full"));
                }
                RealFs.write_atomic(path, data)
            }
            fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
                RealFs.replace_symlink(target, link)
            }
            fn remove_file(&self, path: &Path) -> std::io::Result<()> {
                self.0.remove_file(path)
            }
            fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
                RealFs.remove_dir_all(path)
            }
            fn change_time(&self) -> fn(&fs::Metadata) -> Option<SystemTime> {
                self.0.change_time()
            }
        }
        let w = World::new();
        let t = SystemTime::UNIX_EPOCH + Duration::from_hours(400_000);
        w.sys.now.set(t);
        w.attach_at("A", t - MIN);
        let cut = cut_by_a_pull(&w, t - HOUR);
        let fs = FlagStays(Deleting {
            w: &w,
            eject: std::cell::RefCell::default(),
            eject_comes: true,
        });
        let s = apply(&w.ctx(&fs), &w.state, w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(cut.iter().all(|f| !f.exists()));
        assert!(w.log().contains("disk full"), "{}", w.log());
    }

    #[test]
    fn a_failed_look_after_a_recovery_still_records_the_recovery() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        // The move off the volume and the waits before and after the
        // recovery work; the look right before the move back fails.
        *w.sys.procs_error.borrow_mut() = Some((4, "ps failed".into()));
        w.sys.now.set(t0 + 2 * MIN);
        let e = w.switch(w.ready(), Duration::ZERO).unwrap_err();
        assert!(e.message().contains("ps failed"), "{e}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!dirty_flag(&w.mount()).exists(), "recovered");
        assert_eq!(w.kinds()[1..], [Kind::Detached, Kind::Recovered]);
    }

    #[test]
    fn a_recovery_that_fails_still_records_the_unnoticed_detach_once() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        w.sys.table.borrow_mut().push(go_info(8, 1_000));
        *w.sys.verify_error.borrow_mut() = Some("pulled".into());
        let e = w.switch_at(t0 + 2 * MIN, w.ready()).unwrap_err();
        assert!(e.message().contains("failed verification"), "{e}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached]);
        // No flip back names the commands the move off the volume caught.
        let text = w.events().last(Kind::Detached).unwrap().text.clone();
        assert!(
            text.ends_with("may fail once; rerun them: go (8)."),
            "{text}"
        );
        assert!(text.contains("its recovery will delete"), "{text}");
        w.switch_at(t0 + 3 * MIN, w.ready()).unwrap_err();
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached]);
        *w.sys.verify_error.borrow_mut() = None;
        w.noted(t0 + 4 * MIN, w.ready());
        assert_eq!(w.kinds()[2..], [Kind::Recovered, Kind::Attached]);
        assert!(w.events().unclean.unwrap().recovered_at.is_some());
    }

    #[test]
    fn a_recovery_that_fails_after_a_deferral_records_no_second_detach() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.noted(t0 + 2 * MIN, w.ready());
        assert_eq!(w.link(), Some(w.external()), "held by the build");
        w.sys.procs.borrow_mut().clear();
        *w.sys.verify_error.borrow_mut() = Some("pulled".into());
        w.switch_at(t0 + 3 * MIN, w.ready()).unwrap_err();
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached, Kind::Deferred]);
    }

    #[test]
    fn a_failed_look_before_a_recovery_still_records_the_unnoticed_detach() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        // The two looks before the move off the volume work.
        *w.sys.procs_error.borrow_mut() = Some((2, "ps failed".into()));
        let e = w.switch_at(t0 + 2 * MIN, w.ready()).unwrap_err();
        assert!(e.message().contains("ps failed"), "{e}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(dirty_flag(&w.mount()).exists(), "not recovered yet");
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached]);
    }

    #[test]
    fn a_cancelled_deferral_records_the_unnoticed_detach_only_once_the_link_left() {
        // As a forced switch cancelled then: it records nothing else.
        for held_on_volume in [true, false] {
            let w = World::new().with_cargo();
            let t0 = w.sys.now.get();
            w.attach_at("B-1", t0);
            w.noted(t0, w.ready());
            w.attach_at("B-1", t0 + MIN);
            let cargo = Proc {
                pid: 7,
                name: "cargo".into(),
            };
            if held_on_volume {
                w.sys.procs.borrow_mut().push(cargo);
            } else {
                let file = w.external().join("go-build/x");
                w.sys.open.borrow_mut().push((file, cargo));
            }
            let s = w.switch_at(t0 + 2 * MIN, w.ready()).unwrap();
            assert!(matches!(s.outcome, Outcome::Deferred(_)), "{s:?}");
            assert_eq!(w.link() == Some(w.external()), held_on_volume);
            note_recovery(&w.ctx(&RealFs), &s);
            assert_eq!(w.kinds().contains(&Kind::Detached), !held_on_volume);
            // The next run records it when it was not, and never again.
            w.noted(t0 + 3 * MIN, w.ready());
            let kinds = w.kinds();
            let detaches = kinds.iter().filter(|k| **k == Kind::Detached).count();
            assert_eq!(detaches, 1, "{kinds:?}");
        }
    }

    #[test]
    fn with_cargo_set_up_a_failed_look_for_go_commands_lets_the_flip_go_ahead() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        *w.sys.table_error.borrow_mut() = Some("ps did not end within 10s".into());
        let s = w.noted(t0 + MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(w.link(), Some(w.external()));
        assert_eq!(
            s.crossed.unwrap().unknown.as_deref(),
            Some("ps did not end within 10s")
        );
    }

    #[test]
    fn a_recovery_held_by_cargo_builds_is_told_once() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + MIN);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.noted(t0 + 2 * MIN, w.ready());
        w.noted(t0 + 3 * MIN, w.ready());
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached, Kind::Deferred]);
        assert!(
            w.shown()[1].ends_with("The recovery of devcache waits until these end: cargo (7)."),
            "{:?}",
            w.shown()
        );
        w.sys.procs.borrow_mut().clear();
        w.noted(t0 + 4 * MIN, w.ready());
        assert_eq!(
            w.kinds()[3..],
            [Kind::Recovered, Kind::Attached],
            "no second detach"
        );
    }

    #[test]
    fn holders_tell_how_long_they_run() {
        let w = World::new();
        let ctx = w.ctx(&RealFs);
        let go = Proc {
            pid: 7,
            name: "go".into(),
        };
        assert_eq!(holders(&ctx, std::slice::from_ref(&go)), "go (7)");
        w.sys.age.set(Some(3 * HOUR));
        assert_eq!(holders(&ctx, &[go]), "go (7, running 3 h)");
    }

    #[test]
    fn reads_what_the_flag_records() {
        let text = flag_text(100, 160, Some("B-1/disk5s1/90"));
        assert_eq!(
            text,
            "in use since 100; seen 160; attach B-1/disk5s1/90; cleared by `dev-cache eject`\n"
        );
        assert_eq!(flag_time(&text, "in use since"), Some(100));
        assert_eq!(flag_time(&text, "seen"), Some(160));
        assert_eq!(flag_field(&text, "attach"), Some("B-1/disk5s1/90"));
        // Written while the attachment could not be read.
        let text = flag_text(100, 160, None);
        assert_eq!(flag_time(&text, "seen"), Some(160));
        assert_eq!(flag_field(&text, "attach"), None);
        let old = "in use since 100; cleared by `dev-cache eject`\n";
        assert_eq!(flag_time(old, "in use since"), Some(100));
        assert_eq!(flag_time(old, "seen"), None);
        assert_eq!(flag_field(old, "attach"), None);
        for bad in [
            "",
            "in use sin",
            "in use since 1; seen",
            "x; seen x",
            "x; seen5",
        ] {
            assert_eq!(flag_time(bad, "seen"), None, "{bad}");
        }
        for bad in ["in use since 1; attach ; x", "x; attach", "x; attachB"] {
            assert_eq!(flag_field(bad, "attach"), None, "{bad}");
        }
    }

    #[test]
    fn the_agent_records_each_sighting_while_the_link_is_on_the_volume() {
        let w = World::new();
        let t0 = w.sys.now.get();
        let t = |d: Duration| secs(t0 + d);
        w.attach_at("B-1", t0);
        let a = w.attach_id();
        w.switch_at(t0, w.ready()).unwrap();
        let zero = Duration::ZERO;
        assert_eq!(w.flag(), flag_text(t(zero), t(zero), Some(&a)));
        // The same attachment: only the sighting moves.
        let s = w.switch_at(t0 + 5 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert!(!s.reattached && s.recovery.is_none());
        assert_eq!(w.flag(), flag_text(t(zero), t(5 * MIN), Some(&a)));
        // A flag in the old format gains a sighting and the attachment, and
        // keeps its start, with no recovery: nothing tells a reattach.
        fs::write(
            dirty_flag(&w.mount()),
            "in use since 5; cleared by `dev-cache eject`\n",
        )
        .unwrap();
        let s = w.switch_at(t0 + 10 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert!(!s.reattached && s.recovery.is_none());
        assert_eq!(w.flag(), flag_text(5, t(10 * MIN), Some(&a)));
        // A flag gone missing is set again.
        fs::remove_file(dirty_flag(&w.mount())).unwrap();
        w.switch_at(t0 + 11 * MIN, w.ready()).unwrap();
        assert_eq!(w.flag(), flag_text(t(11 * MIN), t(11 * MIN), Some(&a)));
    }

    #[test]
    fn a_disk_attached_again_unnoticed_is_recovered_with_the_sighting_before() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        // Pulled out and back 40 s after the sighting, before the next run,
        // which comes late: refreshing the sighting first would keep the cut.
        w.attach_at("B-1", seen + 40 * SEC);
        let s = w.switch_at(seen + 2 * HOUR, w.ready()).unwrap();
        assert!(s.reattached);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.from, Some(w.external()));
        assert_eq!(w.link(), Some(w.external()));
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1);
        assert!(!cut.exists());
        assert!(old.exists());
        let now = secs(seen + 2 * HOUR);
        assert_eq!(w.flag(), flag_text(now, now, Some(&w.attach_id())));
        assert!(
            w.log().contains("detached and attached again"),
            "{}",
            w.log()
        );
        assert!(s.lines()[0].contains("attached again before dev-cache noticed"));
        assert_eq!(
            s.to_json().get("reattached_unnoticed").unwrap().as_bool(),
            Some(true)
        );
        // The next run finds the attachment the flag now names.
        let s = w.switch_at(seen + 2 * HOUR + MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert!(!s.reattached && s.recovery.is_none());
    }

    #[test]
    fn a_disk_attached_again_unnoticed_and_pulled_during_the_wait_is_detached() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.attach_at("B-1", t0 + 40 * SEC);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        // Pulled while the run waits for the build.
        let mount = w.mount();
        *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
            fs::remove_dir_all(&mount).unwrap();
        })));
        w.sys.now.set(t0 + MIN);
        let s = apply(&w.ctx(&RealFs), &w.state, w.ready(), MIN).unwrap();
        note(&w.ctx(&RealFs), &s, By::Agent);
        assert_eq!(s.outcome, Outcome::Flipped);
        let lines = s.lines();
        assert!(
            lines[0].ends_with("detached once more; it is recovered when attached again"),
            "{lines:?}"
        );
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached]);
        assert_eq!(w.events().situation.as_deref(), Some("absent"));
        // Once: the next run finds the link local.
        w.noted(t0 + 2 * MIN, Volume::Absent);
        assert_eq!(w.kinds(), [Kind::Attached, Kind::Detached]);
    }

    #[test]
    fn a_disk_attached_again_unnoticed_waits_for_cargo_builds_and_changes_nothing() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        let before = w.flag();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert!(s.reattached);
        assert!(matches!(&s.outcome, Outcome::Deferred(busy) if busy.len() == 1));
        assert_eq!(s.to, w.external());
        assert_eq!(w.link(), Some(w.external()), "never moved under the build");
        // Neither the attachment nor the sighting changes; only when the
        // disk was found attached again is added.
        let owed = with_reattached(&before, secs(seen + 40 * SEC));
        assert_eq!(w.flag(), owed);
        assert!(cut.exists());
        assert!(w.log().contains("waits for cargo (7)"), "{}", w.log());
        let lines = s.lines();
        assert!(
            lines[0].contains("its recovery waits for cargo (7)"),
            "{lines:?}"
        );
        assert!(
            lines[1].starts_with("~/dev-cache still points to"),
            "{lines:?}"
        );
        // The builds go on for an hour, writing to the volume; their writes
        // must not end the window, or the cut file would stay.
        let during = w.cache_file("during-d", seen + 30 * MIN);
        let last = w.cache_file("last-d", seen + HOUR);
        let s = w.switch_at(seen + HOUR, w.ready()).unwrap();
        assert!(matches!(s.outcome, Outcome::Deferred(_)));
        assert_eq!(w.flag(), owed);
        w.sys.procs.borrow_mut().clear();
        let s = w.switch_at(seen + HOUR + MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 3);
        assert!(!cut.exists() && !during.exists() && !last.exists());
        assert!(old.exists());
        assert_eq!(w.link(), Some(w.external()));
    }

    #[test]
    fn a_go_build_at_an_unnoticed_reattach_holds_neither_the_move_nor_the_recovery() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        // Go's caches are content-addressed: the link moves under the build,
        // and with the link local the build reaches the volume only through
        // files it holds open, which hold nothing here.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 8,
            name: "go".into(),
        });
        w.sys.table.borrow_mut().push(go_info(8, 1_000));
        let reads = w.sys.table_reads.get();
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert!(s.reattached);
        assert_eq!(s.outcome, Outcome::Flipped);
        // Looked at before the move off the volume, before the move back
        // and after it.
        assert_eq!(
            w.sys.table_links.borrow()[reads..],
            [
                Some(w.external()),
                Some(w.paths.local_target()),
                Some(w.external())
            ]
        );
        assert_eq!(w.link(), Some(w.external()));
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!cut.exists());
        let crossed = s.crossed.unwrap();
        assert_eq!(crossed.ran, vec![go_info(8, 1_000)]);
        assert!(crossed.left_at.is_some_and(|l| l <= crossed.at));
    }

    #[test]
    fn a_go_command_that_ran_only_across_the_move_off_an_unnoticed_reattach_is_named() {
        // It failed when the link left the volume, and ended before the
        // move back: the record of the move back names it all the same.
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        w.attach_at("B-1", seen + 40 * SEC);
        w.sys.table.borrow_mut().push(go_info(8, 1_000));
        let reads = w.sys.table_reads.get();
        w.sys
            .table_changes
            .borrow_mut()
            .push((reads + 2, TableChange::End(8)));
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        let crossed = s.crossed.clone().unwrap();
        assert_eq!(crossed.ran, vec![go_info(8, 1_000)]);
        assert!(crossed.left_at.is_some());
        // The first look came before the move off the volume, the second
        // before the move back, the third after it.
        let links = w.sys.table_links.borrow()[reads..].to_vec();
        assert_eq!(
            links,
            vec![
                Some(w.external()),
                Some(w.paths.local_target()),
                Some(w.external())
            ]
        );
        assert!(
            s.lines().iter().any(
                |l| l.contains("after leaving the volume, while these Go commands ran: go (8)")
            ),
            "{:?}",
            s.lines()
        );
    }

    #[test]
    fn a_cargo_build_the_look_before_leaving_an_unnoticed_reattach_finds_holds_it() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        w.attach_at("B-1", seen + 40 * SEC);
        // Started after the wait for builds read `ps`.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 6,
            name: "cargo".into(),
        });
        w.sys.procs_start_after.set(1);
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert_eq!(
            s.outcome,
            Outcome::Deferred(vec![Proc {
                pid: 6,
                name: "cargo".into()
            }])
        );
        assert!(s.recovery_waits);
        assert_eq!(w.link(), Some(w.external()));
    }

    #[test]
    fn a_go_build_writing_on_a_volume_attached_again_unnoticed_holds_its_recovery() {
        // A file it opened while the link was still on the volume: the
        // recovery could delete it while it is written.
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        let held = w.cache_file("held-d", seen + 50 * SEC);
        w.sys.open.borrow_mut().push((
            held.clone(),
            Proc {
                pid: 8,
                name: "go".into(),
            },
        ));
        w.sys.open_for_calls.set(1);
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert!(s.reattached);
        assert!(matches!(&s.outcome, Outcome::Deferred(b) if b[0].name == "go"));
        assert!(s.recovery_waits);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(s.recovery.is_none() && cut.exists() && held.exists());
        let s = w.switch_at(seen + 2 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 2);
    }

    #[test]
    fn a_test_that_serves_from_go_tmp_holds_neither_the_flip_nor_the_recovery() {
        let mut w = World::new();
        let record = w.state.tools["go-build"].clone();
        w.state.tools.insert(tools::GO_TMP.into(), record);
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        // Its log on the volume, attached again unnoticed, and another
        // test's in the local folder.
        w.attach_at("B-1", t0 + 40 * SEC);
        for (pid, side) in [(8, w.external()), (9, w.paths.local_target())] {
            let dir = side.join(format!("go-tmp/go-build{pid}"));
            fs::create_dir_all(&dir).unwrap();
            let name = "serve.test".into();
            w.sys
                .open
                .borrow_mut()
                .push((dir.join("testlog.txt"), Proc { pid, name }));
        }
        let s = w.switch_at(t0 + MIN, w.ready()).unwrap();
        assert!(s.reattached && s.recovery.is_some());
        assert_eq!(s.outcome, Outcome::Flipped);
        // Both runs go on: one on the volume, one through its bridge.
        for pid in [8, 9] {
            let through = w.paths.link().join(format!("go-tmp/go-build{pid}"));
            assert!(through.is_dir(), "{pid}");
        }
    }

    #[test]
    fn a_tool_enabled_while_a_switch_waits_for_the_lock_gets_its_folder() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let record = w.state.tools["go-build"].clone();
        let mut enabled = w.state.clone();
        enabled.tools.insert(tools::GO_TMP.into(), record);
        // `enable` holds the lock, and ends as the switch waits for it.
        let held = lock::acquire(&w.paths, &w.sys, LOCK_TIMEOUT).unwrap();
        let paths = w.paths.clone();
        *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
            enabled.save(&RealFs, &paths).unwrap();
            drop(held);
        })));
        let s = run(&w.ctx(&RealFs), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(w.paths.local_target().join(tools::GO_TMP).is_dir());
    }

    #[test]
    fn the_go_tmp_folders_are_made_again_before_the_link_moves() {
        let mut w = World::new();
        let record = w.state.tools["go-build"].clone();
        w.state.tools.insert(tools::GO_TMP.into(), record);
        let (local, external) = (
            w.paths.local_target().join("go-tmp"),
            w.external().join("go-tmp"),
        );
        for volume in [w.ready(), Volume::Absent, w.ready(), w.hung(), w.ready()] {
            let _ = fs::remove_dir(&local);
            let _ = fs::remove_dir(&external);
            w.switch(volume.clone(), Duration::ZERO).unwrap();
            assert!(w.paths.link().join("go-tmp").is_dir(), "{volume:?}");
            assert!(local.is_dir());
        }
        // With the link staying where it is too.
        fs::remove_dir(&external).unwrap();
        w.switch(w.ready(), Duration::ZERO).unwrap();
        assert!(external.is_dir());
    }

    /// A world whose disk, seen in use a day in, was cut short 20 s later
    /// and attached again 40 s after the sighting with no run noticing, while
    /// a Cargo build that started there holds the recovery. Returns the
    /// sighting, an old file, the cut one and the flag the deferral leaves.
    fn deferred_by_cargo(w: &World) -> (SystemTime, PathBuf, PathBuf, String) {
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert!(matches!(s.outcome, Outcome::Deferred(_)));
        let flag = w.flag();
        assert!(flag.contains(&format!("reattached {}", secs(seen + 40 * SEC))));
        (seen, old, cut, flag)
    }

    #[test]
    fn a_disk_attached_once_more_while_its_recovery_waits_keeps_the_first_reattach() {
        // The build writes to the volume for hours; then eject moves the
        // link local and keeps the flag, and the disk is attached later. The
        // attachment found then would let the build's writes end the window.
        let w = World::new().with_cargo();
        let (seen, old, cut, owed) = deferred_by_cargo(&w);
        let late = w.cache_file("late-d", seen + 3 * HOUR);
        flip(&w.ctx(&RealFs), &w.paths.local_target()).unwrap();
        w.attach_at("B-1", seen + 4 * HOUR);
        w.sys.procs.borrow_mut().clear();
        assert_eq!(w.flag(), owed);
        let s = w.switch_at(seen + 4 * HOUR + MIN, w.ready()).unwrap();
        assert!(!s.reattached, "the link was local: an ordinary reattach");
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 2);
        assert!(!cut.exists() && !late.exists());
        assert!(old.exists());
        assert!(!w.flag().contains("reattached"), "{}", w.flag());
    }

    #[test]
    fn later_attachments_and_a_restart_keep_the_first_reattach() {
        let w = World::new().with_cargo();
        let (seen, old, cut, owed) = deferred_by_cargo(&w);
        let late = w.cache_file("late-d", seen + 3 * HOUR);
        // Pulled once more while the build runs, again unnoticed: the time
        // recorded first stays.
        w.attach_at("B-1", seen + 3 * HOUR + MIN);
        let s = w.switch_at(seen + 3 * HOUR + 2 * MIN, w.ready()).unwrap();
        assert!(s.reattached && matches!(s.outcome, Outcome::Deferred(_)));
        assert_eq!(w.flag(), owed);
        // Then a restart, which ends the build, with the link still on the
        // volume.
        w.sys.procs.borrow_mut().clear();
        w.attach_at("B-2", seen + 5 * HOUR);
        let s = w.switch_at(seen + 5 * HOUR + MIN, w.ready()).unwrap();
        assert!(s.reattached);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 2);
        assert!(!cut.exists() && !late.exists());
        assert!(old.exists());
    }

    #[test]
    fn a_recorded_reattach_is_recovered_when_the_attachment_cannot_be_read() {
        let w = World::new().with_cargo();
        let (seen, old, cut, _) = deferred_by_cargo(&w);
        w.sys.procs.borrow_mut().clear();
        *w.sys.attachment.borrow_mut() = None;
        let s = w.switch_at(seen + HOUR, w.ready()).unwrap();
        assert!(s.reattached);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!cut.exists() && old.exists());
        assert!(w.log().contains("now unknown"), "{}", w.log());
    }

    #[test]
    fn a_failed_record_of_the_reattach_is_logged_and_the_recovery_goes_on() {
        struct NoFlag;
        impl Fs for NoFlag {
            fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
                RealFs.create_dir_all(path)
            }
            fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
                if path.ends_with(DIRTY_NAME) {
                    return Err(std::io::Error::other("disk full"));
                }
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
        }
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let before = w.flag();
        w.attach_at("B-1", t0 + HOUR);
        w.sys.now.set(t0 + 2 * HOUR);
        let err = apply(&w.ctx(&NoFlag), &w.state, w.ready(), Duration::ZERO).unwrap_err();
        assert!(err.message().contains("disk full"), "{}", err.message());
        assert!(
            w.log()
                .contains("could not record when the disk was attached again"),
            "{}",
            w.log()
        );
        // Recovered, and the flag removed before the fresh one failed: the
        // link stays local and no recovery repeats, so this one is recorded.
        assert!(!dirty_flag(&w.mount()).exists(), "{before}");
        let ev = Events::load(&RealFs, &w.paths);
        let text = &ev.last(Kind::Recovered).expect("recovery recorded").text;
        assert!(text.contains("recently written files deleted"), "{text}");
        // After the detach no run noticed, which goes with it.
        assert!(ev.last(Kind::Detached).is_some());
        assert!(ev.unclean.as_ref().unwrap().recovered_at.is_some());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let s = w.switch_at(t0 + 2 * HOUR + MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none());
        assert_eq!(w.link(), Some(w.external()));
    }

    #[test]
    fn files_open_on_a_volume_attached_again_unnoticed_hold_its_recovery() {
        // A download that started on the volume after the reattach is not a
        // writer of a set-up tool, but the recovery could delete its file.
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        let held = w.cache_file("held-d", seen + 50 * SEC);
        w.sys.open.borrow_mut().push((
            held.clone(),
            Proc {
                pid: 9,
                name: "hf".into(),
            },
        ));
        w.sys.open_for_calls.set(1);
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert!(s.reattached);
        assert!(matches!(&s.outcome, Outcome::Deferred(b) if b[0].name == "hf"));
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(s.recovery.is_none() && cut.exists() && held.exists());
        assert!(w.flag().contains("reattached"));
        let s = w.switch_at(seen + 2 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 2);
        assert!(!cut.exists() && !held.exists());
    }

    #[test]
    fn readers_on_a_volume_attached_again_unnoticed_do_not_hold_its_recovery() {
        // A proc-macro server with a dylib mapped, a kernel with a model
        // mapped, a shell in a cache folder: each keeps a deleted file it
        // holds. A writer outside dev-cache's folder writes nothing the
        // recovery deletes.
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        let proc = |pid, name: &str| Proc {
            pid,
            name: name.into(),
        };
        w.sys.open_reading.borrow_mut().extend([
            (
                w.external().join("cargo-build/m.dylib"),
                proc(3, "rust-analyzer-proc-macro-srv"),
            ),
            (w.external().join("huggingface/model"), proc(4, "python")),
            (w.external().join("go-build"), proc(5, "zsh")),
        ]);
        w.sys
            .open
            .borrow_mut()
            .push((w.mount().join("notes.txt"), proc(6, "vim")));
        let s = w.switch_at(seen + MIN, w.ready()).unwrap();
        assert!(s.reattached);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!cut.exists());
    }

    #[test]
    fn files_open_on_a_clean_volume_do_not_hold_the_switch() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, Volume::Absent).unwrap();
        w.sys.open.borrow_mut().push((
            w.external().join("go-build/x"),
            Proc {
                pid: 9,
                name: "hf".into(),
            },
        ));
        w.sys.open_for_calls.set(5);
        let s = w.switch_at(t0 + MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none());
    }

    #[test]
    fn a_build_started_during_a_recovery_keeps_the_link_local() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        w.switch_at(t0 + MIN, Volume::Absent).unwrap();
        // Unseen by the wait before the recovery, seen by the one after.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.sys.procs_start_after.set(1);
        w.sys.procs_for_calls.set(1);
        let s = w.switch_at(t0 + HOUR, w.ready()).unwrap();
        assert!(s.recovery.is_some());
        assert!(matches!(&s.outcome, Outcome::Deferred(b) if b[0].name == "cargo"));
        assert_eq!(s.to, w.paths.local_target());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!dirty_flag(&w.mount()).exists());
        // Once it ends, the switch flips with no second recovery.
        let s = w.switch_at(t0 + HOUR + MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none());
        assert_eq!(w.link(), Some(w.external()));
        let now = secs(t0 + HOUR + MIN);
        assert_eq!(w.flag(), flag_text(now, now, Some(&w.attach_id())));
    }

    #[test]
    fn a_cargo_build_that_ends_within_the_wait_lets_an_unnoticed_reattach_recover() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        w.attach_at("B-1", seen + 40 * SEC);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        w.sys.procs_for_calls.set(3);
        w.sys.now.set(seen + MIN);
        let s = apply(&w.ctx(&MtimeOnly), &w.state, w.ready(), 10 * SEC).unwrap();
        assert!(s.reattached);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!cut.exists());
    }

    #[test]
    fn a_restart_counts_as_attaching_again() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        let seen = t0 + DAY;
        w.switch_at(seen, w.ready()).unwrap();
        let cut = w.cache_file("cut-d", seen + 20 * SEC);
        // Only the boot session differs: the same device, made at the same
        // second.
        let mut a = w.sys.attachment.borrow().clone().unwrap();
        a.boot = "B-2".into();
        *w.sys.attachment.borrow_mut() = Some(a);
        let s = w.switch_at(seen + HOUR, w.ready()).unwrap();
        assert!(s.reattached);
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!cut.exists());
        assert!(w.flag().contains("attach B-2/"));
    }

    #[test]
    fn an_attachment_that_cannot_be_read_keeps_the_sighting() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        w.switch_at(t0 + MIN, w.ready()).unwrap();
        let before = w.flag();
        *w.sys.attachment.borrow_mut() = None;
        let s = w.switch_at(t0 + 5 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert!(!s.reattached && s.recovery.is_none());
        assert_eq!(w.flag(), before);
        assert!(
            w.log().contains("cannot tell whether the disk of"),
            "{}",
            w.log()
        );
        // A flag written meanwhile leaves the attachment out; the next
        // sighting adds it.
        fs::remove_file(dirty_flag(&w.mount())).unwrap();
        w.switch_at(t0 + 6 * MIN, w.ready()).unwrap();
        let now = secs(t0 + 6 * MIN);
        assert_eq!(w.flag(), flag_text(now, now, None));
        w.attach_at("B-1", t0);
        w.switch_at(t0 + 7 * MIN, w.ready()).unwrap();
        assert_eq!(
            w.flag(),
            flag_text(now, secs(t0 + 7 * MIN), Some(&w.attach_id()))
        );
    }

    #[test]
    fn a_recovery_records_the_new_attachment() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        // An ordinary disconnect, noticed: the link goes local at once.
        w.switch_at(t0 + MIN, Volume::Absent).unwrap();
        w.attach_at("B-1", t0 + HOUR);
        let s = w.switch_at(t0 + HOUR + MIN, w.ready()).unwrap();
        assert!(!s.reattached);
        assert!(s.recovery.is_some());
        let now = secs(t0 + HOUR + MIN);
        assert_eq!(w.flag(), flag_text(now, now, Some(&w.attach_id())));
        let s = w.switch_at(t0 + HOUR + 2 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert!(s.recovery.is_none());
    }

    #[test]
    fn a_recovery_of_a_disk_that_never_left_is_not_bounded_by_its_attach() {
        // Eject gave up and left the link local with the flag; the disk
        // stayed attached. Every write of this attachment may have been cut,
        // so none is set apart, even with a flag that records no sighting.
        let w = World::new();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        let ancient = w.cache_file("ancient-d", t0 - DAY);
        w.switch_at(t0, w.ready()).unwrap();
        let week = w.cache_file("week-d", t0 + HOUR);
        let recent = w.cache_file("recent-d", t0 + 7 * DAY - 5 * MIN);
        flip(&w.ctx(&RealFs), &w.paths.local_target()).unwrap();
        let text = format!("in use since {}; attach {}; x\n", secs(t0), w.attach_id());
        fs::write(dirty_flag(&w.mount()), text).unwrap();
        let s = w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!recent.exists());
        assert!(week.exists() && ancient.exists());
    }

    /// The disk pulled out once the switch has set up its target: the target
    /// then reads as gone.
    struct Pulled(PathBuf);

    impl Fs for Pulled {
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
        fn symlink_metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
            if path == self.0 {
                return Err(ErrorKind::NotFound.into());
            }
            RealFs.symlink_metadata(path)
        }
    }

    #[test]
    fn a_disk_gone_while_the_recovery_waits_for_builds_flips_local() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.switch_at(t0, w.ready()).unwrap();
        w.attach_at("B-1", t0 + HOUR);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        let pulled = Pulled(w.external());
        let s = apply(
            &w.ctx(&pulled),
            &w.state,
            w.ready(),
            Duration::from_secs(30),
        )
        .unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.to, w.paths.local_target());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn an_old_write_outlives_a_disconnect_long_after_it() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        // A week without writes, the volume seen all along; then pulled out
        // and back an hour later.
        w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
        w.switch_at(t0 + 7 * DAY, Volume::Absent).unwrap();
        let s = w.switch_at(t0 + 7 * DAY + HOUR, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 0);
        assert!(old.exists());
    }

    #[test]
    fn writes_in_the_minutes_before_the_last_sighting_go() {
        let w = World::new();
        let t0 = w.sys.now.get();
        let seen = t0 + 7 * DAY;
        w.switch_at(t0, w.ready()).unwrap();
        let earlier = w.cache_file("earlier-d", seen - 12 * MIN);
        let near = w.cache_file("near-d", seen - 5 * MIN);
        w.switch_at(seen, w.ready()).unwrap();
        w.switch_at(seen + MIN, Volume::Absent).unwrap();
        let s = w.switch_at(seen + HOUR, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!near.exists());
        assert!(earlier.exists());
    }

    #[test]
    fn writes_after_the_last_sighting_end_the_window() {
        // The agent missed its runs after the sighting; the writes went on.
        let w = World::new();
        let t0 = w.sys.now.get();
        let seen = t0 + DAY;
        w.switch_at(t0, w.ready()).unwrap();
        w.switch_at(seen, w.ready()).unwrap();
        let kept = w.cache_file("kept-d", seen + 15 * MIN);
        let cut = w.cache_file("cut-d", seen + 25 * MIN);
        let last = w.cache_file("last-d", seen + 30 * MIN);
        w.switch_at(seen + 31 * MIN, Volume::Absent).unwrap();
        let s = w.switch_at(seen + 2 * HOUR, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 2);
        assert!(kept.exists());
        assert!(!cut.exists() && !last.exists());
    }

    #[test]
    fn a_flag_without_a_sighting_leaves_the_newest_write_to_end_the_window() {
        for text in [
            // The old format, set after the write: its start is no sighting.
            "in use since {start}; cleared by `dev-cache eject`\n",
            // Damaged, hand-edited, or a time SystemTime cannot hold.
            "",
            "in use since {start}; seen soon",
            "in use since {start}; seen 18446744073709551615; cleared by `dev-cache eject`\n",
        ] {
            let w = World::new();
            let t0 = w.sys.now.get();
            w.switch_at(t0, w.ready()).unwrap();
            let old = w.cache_file("old-d", t0 + HOUR);
            let text = text.replace("{start}", &secs(t0 + DAY).to_string());
            fs::write(dirty_flag(&w.mount()), &text).unwrap();
            w.switch_at(t0 + 2 * DAY, Volume::Absent).unwrap();
            let s = w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
            assert_eq!(s.recovery.unwrap().recent, 1, "{text:?}");
            assert!(!old.exists(), "{text:?}");
            assert!(w.log().contains("records no time the volume was last seen"));
        }
    }

    #[test]
    fn a_sighting_later_than_the_clock_is_not_trusted() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        // Seen "in a month": a clock that was wrong then. Trusting it, or
        // capping it at the current time, would keep a write the disconnect
        // may have cut short.
        fs::write(
            dirty_flag(&w.mount()),
            flag_text(secs(t0), secs(t0 + 30 * DAY), None),
        )
        .unwrap();
        w.switch_at(t0 + 2 * HOUR, Volume::Absent).unwrap();
        let s = w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!old.exists());
        assert!(w.log().contains("last seen in use later than the clock"));
    }

    #[test]
    fn a_flag_awaiting_recovery_keeps_its_sighting() {
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        w.switch_at(t0 + MIN, Volume::Absent).unwrap();
        let before = w.flag();
        // Back while a Cargo build runs locally: the switch waits.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo".into(),
        });
        let s = w.switch_at(t0 + DAY, w.ready()).unwrap();
        assert!(matches!(s.outcome, Outcome::Deferred(_)));
        assert_eq!(w.flag(), before);
        // Then verification fails: the link stays local.
        w.sys.procs.borrow_mut().clear();
        *w.sys.verify_error.borrow_mut() = Some("bad".into());
        assert!(w.switch_at(t0 + DAY + MIN, w.ready()).is_err());
        // The recovery begun left only the end of its window.
        let begun = secs(t0 + DAY + MIN) - 1;
        assert_eq!(w.flag(), with_reattached(&before, begun));
    }

    #[test]
    fn a_failed_sighting_is_logged_and_the_switch_goes_on() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        // Count the steps of a run with the link on the volume; the flag is
        // written last.
        let steps = Steps::none();
        let failing = FailFs(steps.clone());
        w.sys.now.set(t0 + MIN);
        apply(&w.ctx(&failing), &w.state, w.ready(), Duration::ZERO).unwrap();
        let before = w.flag();
        steps.reset(Some(steps.count() - 1));
        w.sys.now.set(t0 + 2 * MIN);
        let s = apply(&w.ctx(&failing), &w.state, w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert_eq!(w.flag(), before);
        let log = w.log();
        assert!(
            log.contains("could not record the volume as seen in use"),
            "{log}"
        );
        assert!(log.contains(DIRTY_NAME), "{log}");
    }

    #[test]
    fn first_switch_without_volume_links_local() {
        let w = World::new();
        let s = w.switch(Volume::Absent, Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.from, None);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(w.paths.local_target().join("go-build").is_dir());
        assert!(s.lines().iter().any(|l| l.contains("now points to")));
        assert_eq!(
            s.to_json().get("outcome").unwrap().as_str(),
            Some("flipped")
        );
        // Idempotent.
        let again = w.switch(Volume::Absent, Duration::ZERO).unwrap();
        assert_eq!(again.outcome, Outcome::Unchanged);
        assert!(again.lines().iter().any(|l| l.contains("already points")));
    }

    #[test]
    fn first_switch_with_volume_goes_straight_to_it_even_when_busy() {
        let w = World::new();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 1,
            name: "go".into(),
        });
        let s = w.switch(w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(w.link(), Some(w.external()));
        assert!(w.external().join("go-build").is_dir());
        assert!(dirty_flag(&w.mount()).exists());
        let again = w.switch(w.ready(), Duration::ZERO).unwrap();
        assert_eq!(again.outcome, Outcome::Unchanged);
    }

    #[test]
    fn detach_before_a_flip_does_not_send_local_builds_to_a_missing_volume() {
        let w = World::new();
        let ctx = w.ctx(&RealFs);
        let local = w.paths.local_target();
        flip(&ctx, &local).unwrap();
        let missing = w.paths.volumes_dir().join("devcache 1");
        assert!(flip(&ctx, &Paths::external_target(&missing)).is_err());
        assert_eq!(w.link(), Some(local));
    }

    #[test]
    fn detach_does_not_preempt_other_commands_or_another_checks_lock() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let external = Paths::external_target(&w.paths.volumes_dir().join("devcache"));
        fs::create_dir_all(w.paths.local_target()).unwrap();
        std::os::unix::fs::symlink(&external, w.paths.link()).unwrap();
        let child = w.sys.own_pid.get();
        for (command, pid) in [("eject", child), ("agent", child + 1)] {
            w.sys.own_args.replace(vec![command.into()]);
            let _command = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
            assert!(!crate::detach::fallback(&w.paths, pid, 0).unwrap());
            assert_eq!(w.link(), Some(external.clone()));
        }
        assert!(crate::detach::fallback(&w.paths, child, 0).unwrap());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let _next = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
        assert_eq!(w.kinds(), [Kind::Detached]);
    }

    #[test]
    fn detach_during_a_check_fences_its_late_flip_even_after_reattach() {
        let w = World::new();
        let ctx = w.ctx(&RealFs);
        w.state.save(&RealFs, &w.paths).unwrap();
        let mount = w.paths.volumes_dir().join("devcache 1");
        let external = Paths::external_target(&mount);
        let ready = Volume::Ready {
            mount: mount.clone(),
            uuid: "U".into(),
        };
        fs::create_dir_all(&external).unwrap();
        w.switch(ready.clone(), Duration::ZERO).unwrap();
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        w.sys.own_args.replace(vec!["agent".into()]);
        let check = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
        let recovered = w.switch(ready.clone(), Duration::ZERO).unwrap();
        assert!(recovered.recovery.is_some());
        let child = w.sys.own_pid.get();
        crate::detach::fallback(&w.paths, child, 0).unwrap();
        assert_eq!(w.link().unwrap(), external, "still listed");

        let away = w.dir.path().join("away");
        fs::rename(&mount, &away).unwrap();
        assert!(
            !crate::detach::fallback(&w.paths, child, i64::MAX).unwrap(),
            "old holder"
        );
        let gate = crate::detach::serialize(&w.paths).unwrap();
        assert!(!crate::detach::fallback(&w.paths, child, 0).unwrap());
        drop(gate);
        assert!(crate::detach::fallback(&w.paths, child, 0).unwrap());
        assert_eq!(w.link().unwrap(), w.paths.local_target());
        fs::rename(&away, &mount).unwrap();
        let flag = dirty_flag(&mount);
        fs::write(&flag, "prior attachment").unwrap();
        // A check already past its probe must not advance the recovery window.
        let _ = mark_seen(&ctx, &mount, "U");
        assert_eq!(fs::read_to_string(&flag).unwrap(), "prior attachment");
        assert!(w.switch(ready, Duration::ZERO).is_err());
        assert_eq!(fs::read_to_string(flag).unwrap(), "prior attachment");
        assert!(w.kinds().is_empty());
        // The second pull arrived after a completed recovery but before its report.
        note(&ctx, &recovered, By::Agent);
        assert_eq!(w.kinds(), [Kind::Recovered]);
        assert!(flip(&ctx, &external).is_err());
        assert_eq!(w.link().unwrap(), w.paths.local_target());
        drop(check);

        let _fresh = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
        assert_eq!(w.kinds(), [Kind::Recovered, Kind::Detached]);
        flip(&ctx, &external).unwrap();
        assert_eq!(w.link().unwrap(), external);
    }

    #[test]
    fn volume_gone_flips_local_at_once_even_when_busy() {
        let w = World::new();
        w.switch(w.ready(), Duration::ZERO).unwrap();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 1,
            name: "go".into(),
        });
        let s = w.switch(Volume::Absent, Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.from, Some(w.external()));
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn volume_back_waits_for_cargo_and_for_files_open_outside_gos_caches() {
        let w = World::new().with_cargo();
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        let proc = |pid, name: &str| Proc {
            pid,
            name: name.into(),
        };
        w.sys
            .procs
            .borrow_mut()
            .extend([proc(7, "go"), proc(8, "cargo")]);
        let local = w.paths.local_target();
        // A program `go run` started again runs mapped from the build cache
        // (the case that held the switch for 24 minutes); Go's own
        // files there, and a module a compiler reads, hold nothing either.
        w.sys
            .mapped
            .borrow_mut()
            .push((local.join("go-build/aa/aa-d/cli"), proc(11, "cli")));
        w.sys.open.borrow_mut().extend([
            (local.join("go-build/x"), proc(7, "go")),
            (local.join("huggingface/hub/blob"), proc(9, "python3")),
        ]);
        w.sys
            .open_reading
            .borrow_mut()
            .push((local.join("go-mod/m@v1/a.go"), proc(12, "compile")));
        let s = w.switch(w.ready(), Duration::from_secs(5)).unwrap();
        assert_eq!(
            s.outcome,
            Outcome::Deferred(vec![proc(8, "cargo"), proc(9, "python3")])
        );
        assert_eq!(s.to, w.paths.local_target());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(
            s.lines()
                .iter()
                .any(|l| l.contains("cargo (8), python3 (9)"))
        );
        assert_eq!(
            s.to_json().get("busy").unwrap().as_array().unwrap().len(),
            2
        );
        assert!(
            !dirty_flag(&w.mount()).exists(),
            "nothing is written to the volume yet"
        );

        // The build and the download end; Go runs on, and the link moves
        // under it.
        w.sys.procs.borrow_mut().retain(|p| p.name == "go");
        w.sys.open.borrow_mut().retain(|(_, p)| p.name == "go");
        let s = w.switch(w.ready(), Duration::from_secs(10)).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(w.link(), Some(w.external()));
    }

    /// A `go` command as `ps` lists it, started at `started_at`.
    fn go_info(pid: u32, started_at: i64) -> ProcInfo {
        ProcInfo {
            pid,
            ppid: 1,
            uid: 501,
            started_at,
            path: "/usr/local/go/bin/go".into(),
        }
    }

    #[test]
    fn the_go_commands_a_flip_onto_the_volume_crossed_are_named() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        // The flip makes one fail at once: gone at the look after it. One
        // started after the flip did not cross it; Cargo is not Go.
        let later = ProcInfo {
            started_at: 4_000_000_000,
            ..go_info(9, 0)
        };
        let cargo = ProcInfo {
            path: "/usr/local/bin/cargo".into(),
            ..go_info(6, 500)
        };
        w.sys
            .table
            .borrow_mut()
            .extend([go_info(8, 2_000), go_info(7, 1_000), cargo]);
        // One that started before the flip, but that `ps` listed only
        // after it.
        w.sys.table_changes.borrow_mut().extend([
            (2, TableChange::End(7)),
            (2, TableChange::Start(later)),
            (2, TableChange::Start(go_info(5, 1_500))),
        ]);
        let s = w.noted(t0 + MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        // A look on each side of the flip.
        assert_eq!(
            *w.sys.table_links.borrow(),
            vec![Some(w.paths.local_target()), Some(w.external())]
        );
        let crossed = s.crossed.clone().unwrap();
        assert_eq!(
            crossed.ran,
            vec![go_info(7, 1_000), go_info(5, 1_500), go_info(8, 2_000)]
        );
        assert_eq!(crossed.at, flipped_at(&w.ctx(&RealFs)).unwrap());
        assert_eq!(crossed.left_at, None);
        let clock = crossed.clock.clone().unwrap();
        assert!(
            s.lines().contains(&format!(
                "moved at {clock} while these Go commands ran: go (7), go (5), go (8); one that \
                 failed then can simply be rerun"
            )),
            "{:?}",
            s.lines()
        );
        let json = s.to_json();
        let procs = json.get("crossed").unwrap().get("processes").unwrap();
        assert_eq!(procs.as_array().unwrap().len(), 3);
        assert_eq!(
            procs.as_array().unwrap()[0]
                .get("started_at")
                .unwrap()
                .as_i64(),
            Some(1_000)
        );
        assert!(
            w.shown().last().unwrap().ends_with(
                "Go commands that ran across the move may fail once; rerun them: go (7), go (5), \
                 go (8)."
            ),
            "{:?}",
            w.shown()
        );
        assert_eq!(w.events().crossed, Some(crossed.to_json()));
        // As status reads it back: only what the JSON keeps.
        let back = Crossed::from_json(&crossed.to_json()).unwrap();
        assert_eq!(back.to_json(), crossed.to_json());
        assert!(
            w.log()
                .contains("moved while these Go commands ran: go (7), go (5), go (8)")
        );
    }

    #[test]
    fn a_long_list_of_go_commands_is_cut_short_in_the_notification() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        w.sys
            .table
            .borrow_mut()
            .extend((1..=12).map(|pid| go_info(pid, i64::from(pid))));
        let s = w.noted(t0 + MIN, w.ready());
        assert_eq!(s.crossed.unwrap().ran.len(), 12);
        assert!(
            w.shown()
                .last()
                .unwrap()
                .ends_with("rerun them: go (1), go (2), go (3), go (4), go (5), and 7 more."),
            "{:?}",
            w.shown()
        );
    }

    #[test]
    fn with_ps_failing_for_the_go_commands_what_ran_is_not_known_and_the_switch_is_done() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        *w.sys.table_error.borrow_mut() = Some("ps did not end within 10s".into());
        let s = w.noted(t0 + MIN, w.ready());
        assert_eq!(
            s.outcome,
            Outcome::Flipped,
            "the switch is done all the same"
        );
        let crossed = s.crossed.clone().unwrap();
        assert!(crossed.ran.is_empty());
        assert_eq!(
            crossed.unknown.as_deref(),
            Some("ps did not end within 10s")
        );
        let json = s.to_json();
        let record = json.get("crossed").unwrap();
        assert_eq!(record.get("processes"), Some(&Json::Null));
        assert_eq!(
            record.get("error").unwrap().as_str(),
            Some("ps did not end within 10s")
        );
        // Read back, as status reads it, with its reason.
        assert_eq!(Crossed::from_json(record).unwrap().unknown, crossed.unknown);
        assert!(
            s.lines().iter().any(|l| l.contains(
                "could not list the Go commands running then (ps did not end within 10s)"
            )),
            "{:?}",
            s.lines()
        );
        assert!(
            w.shown()
                .last()
                .unwrap()
                .ends_with("may fail once; rerun it.")
        );
        assert!(
            w.log()
                .contains("could not list the Go commands running before the move")
        );
        // The look before the flip failed, the one after it worked and
        // found one: that list stands.
        w.noted(t0 + 2 * MIN, Volume::Absent);
        w.sys.table.borrow_mut().push(go_info(7, 1_000));
        let reads = w.sys.table_reads.get();
        w.sys
            .table_changes
            .borrow_mut()
            .push((reads + 2, TableChange::Works));
        let s = w.noted(t0 + 3 * MIN, w.ready());
        let crossed = s.crossed.unwrap();
        assert_eq!(crossed.ran, vec![go_info(7, 1_000)]);
        assert_eq!(crossed.unknown, None);
        // The look after the flip failed: the one before it stands.
        w.noted(t0 + 4 * MIN, Volume::Absent);
        let reads = w.sys.table_reads.get();
        w.sys
            .table_changes
            .borrow_mut()
            .push((reads + 2, TableChange::Fails("ps failed".into())));
        let s = w.noted(t0 + 5 * MIN, w.ready());
        let crossed = s.crossed.unwrap();
        assert_eq!(crossed.ran, vec![go_info(7, 1_000)]);
        assert_eq!(crossed.unknown, None);
        assert!(
            w.log()
                .contains("could not list the Go commands running after the move: ps failed")
        );
        // A look that worked and found nothing does not make up for one
        // that failed: a command it missed may have failed at the flip.
        w.noted(t0 + 6 * MIN, Volume::Absent);
        *w.sys.table_error.borrow_mut() = Some("ps failed".into());
        w.sys.table.borrow_mut().retain(|p| p.pid != 7);
        let reads = w.sys.table_reads.get();
        w.sys
            .table_changes
            .borrow_mut()
            .push((reads + 2, TableChange::Works));
        let s = w.noted(t0 + 7 * MIN, w.ready());
        assert_eq!(s.crossed.unwrap().unknown.as_deref(), Some("ps failed"));
    }

    #[test]
    fn a_failed_look_for_builds_right_before_the_flip_holds_it() {
        // As a wait whose `ps` fails holds it: the volume is left as it was.
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        // The wait's `ps` works; the one right before the flip fails.
        *w.sys.procs_error.borrow_mut() = Some((1, "ps failed".into()));
        w.sys.now.set(t0 + MIN);
        let e = w.switch(w.ready(), Duration::ZERO).unwrap_err();
        assert!(e.message().contains("ps failed"), "{e}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_cargo_build_the_look_before_the_flip_finds_defers_it_and_leaves_the_volume_clean() {
        // It started after the wait for builds read `ps`: the flip would
        // change its folder halfway.
        let w = World::new().with_cargo();
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        w.sys.procs.borrow_mut().push(Proc {
            pid: 6,
            name: "cargo".into(),
        });
        w.sys.procs_start_after.set(1);
        let s = w.noted(t0 + MIN, w.ready());
        assert_eq!(
            s.outcome,
            Outcome::Deferred(vec![Proc {
                pid: 6,
                name: "cargo".into()
            }])
        );
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!dirty_flag(&w.mount()).exists());
        assert!(
            w.log()
                .contains("switch deferred: cargo (6) started just before the move")
        );
        // Once it ends, the next run moves the link without a recovery.
        w.sys.procs.borrow_mut().clear();
        let s = w.noted(t0 + 2 * MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(s.recovery.is_none());
        assert_eq!(w.link(), Some(w.external()));
    }

    #[test]
    fn without_go_set_up_nothing_is_looked_for_across_the_flip() {
        let mut w = World::new().with_cargo();
        w.state.tools.remove("go-build");
        let t0 = w.sys.now.get();
        w.noted(t0, Volume::Absent);
        w.sys.table.borrow_mut().push(go_info(7, 1_000));
        let s = w.noted(t0 + MIN, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.crossed, None);
        assert_eq!(w.sys.table_reads.get(), 0);
        assert_eq!(s.to_json().get("crossed"), Some(&Json::Null));
        // Nor on a flip that does not come from the local folder.
        let w = World::new();
        let s = w.noted(t0, w.ready());
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.crossed, None);
    }

    #[test]
    fn dirty_volume_is_recovered_before_flipping_back() {
        let w = World::new();
        // The file below gets a real change time: the sighting the switch
        // records must come from the same clock, as on a real Mac.
        w.sys.now.set(SystemTime::now());
        w.switch(w.ready(), Duration::ZERO).unwrap();
        let file = w.external().join("go-build/00/x-d");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "partial").unwrap();
        // Pulled out: flipped local; dirty flag stays on the volume.
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        let s = w.switch(w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1);
        assert!(!file.exists());
        assert!(s.lines().first().unwrap().starts_with("recovery:"));
        assert!(
            s.to_json()
                .get("recovery")
                .unwrap()
                .get("recent_files_deleted")
                .is_some()
        );
    }

    #[test]
    fn failed_verification_keeps_the_link_local() {
        let w = World::new();
        w.switch(w.ready(), Duration::ZERO).unwrap();
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        *w.sys.verify_error.borrow_mut() = Some("bad".into());
        assert!(w.switch(w.ready(), Duration::ZERO).is_err());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    /// The disk pulled and attached again under another name before any run
    /// noticed: the link still leads to the old one.
    fn back_under_another_name(w: &World) -> Volume {
        let t0 = w.sys.now.get();
        w.attach_at("B-1", t0);
        w.noted(t0, w.ready());
        w.cache_file("cut-d", t0 + MIN);
        let moved = w.dir.path().join("vol 1");
        fs::rename(w.mount(), &moved).unwrap();
        w.attach_at("B-1", t0 + 2 * MIN);
        w.sys.now.set(t0 + 3 * MIN);
        Volume::Ready {
            mount: moved,
            uuid: "U".into(),
        }
    }

    #[test]
    fn a_disk_back_under_another_name_leaves_the_link_local_when_its_recovery_fails() {
        let w = World::new();
        let back = back_under_another_name(&w);
        *w.sys.verify_error.borrow_mut() = Some("bad".into());
        assert!(w.switch(back, Duration::ZERO).is_err());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn a_disk_back_under_another_name_is_recovered_and_taken_with_its_detach_told() {
        let w = World::new();
        let back = back_under_another_name(&w);
        let to = w.dir.path().join("vol 1/dev-cache");
        let s = w.noted(w.sys.now.get(), back);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.from, Some(w.external()));
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1, "{}", w.log());
        assert!(!to.join("go-build/00/cut-d").exists());
        assert_eq!(w.link(), Some(to));
        assert!(s.reattached);
        assert_eq!(
            w.kinds(),
            [
                Kind::Attached,
                Kind::Detached,
                Kind::Recovered,
                Kind::Attached
            ]
        );
    }

    #[test]
    fn a_disk_back_under_another_name_waits_for_builds_with_the_link_local() {
        // With the link on the old name, a build has no folder at all.
        let w = World::new().with_cargo();
        let back = back_under_another_name(&w);
        let cut = w.dir.path().join("vol 1/dev-cache/go-build/00/cut-d");
        w.sys.procs.borrow_mut().push(Proc {
            pid: 6,
            name: "cargo".into(),
        });
        let s = w.noted(w.sys.now.get(), back.clone());
        assert!(matches!(s.outcome, Outcome::Deferred(_)), "{s:?}");
        assert_eq!(s.to, w.paths.local_target());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(cut.exists());
        w.sys.procs.borrow_mut().clear();
        let s = w.noted(w.sys.now.get() + MIN, back);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(!cut.exists());
        // The detach is told once.
        let told = w.kinds();
        assert_eq!(
            told.iter().filter(|k| **k == Kind::Detached).count(),
            1,
            "{told:?}"
        );
    }

    #[test]
    fn a_disk_back_under_another_name_has_its_detach_told_without_an_attachment() {
        // A flag an older version wrote; the move alone tells it was away.
        let w = World::new();
        let back = back_under_another_name(&w);
        fs::write(
            dirty_flag(&w.dir.path().join("vol 1")),
            "in use since 5; cleared by `dev-cache eject`\n",
        )
        .unwrap();
        let s = w.noted(w.sys.now.get(), back);
        assert!(s.reattached && s.recovery.is_some());
        assert!(w.kinds().contains(&Kind::Detached), "{:?}", w.kinds());
    }

    #[test]
    fn a_clean_disk_under_another_name_is_taken_without_a_move_to_local() {
        let w = World::new().with_cargo();
        let back = back_under_another_name(&w);
        fs::remove_file(dirty_flag(&w.dir.path().join("vol 1"))).unwrap();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 6,
            name: "cargo".into(),
        });
        let s = w.noted(w.sys.now.get(), back);
        assert_eq!(s.outcome, Outcome::Flipped);
        assert!(!s.reattached && s.recovery.is_none());
    }

    #[test]
    fn never_replaces_a_real_folder() {
        let w = World::new();
        fs::create_dir_all(w.paths.link().join("data")).unwrap();
        let err = w.switch(Volume::Absent, Duration::ZERO).unwrap_err();
        assert!(err.message().contains("not a symlink"));
        assert!(w.paths.link().join("data").is_dir());
    }

    #[test]
    fn any_failed_step_leaves_a_working_link() {
        // Fail each changing step in turn while moving onto the volume; the
        // link always points at one complete target and a re-run finishes.
        for n in 0.. {
            let w = World::new();
            w.switch(Volume::Absent, Duration::ZERO).unwrap();
            let steps = Steps::failing_at(n);
            let failing = FailFs(steps.clone());
            let result = apply(&w.ctx(&failing), &w.state, w.ready(), Duration::ZERO);
            let link = w.link().unwrap();
            assert!(
                link == w.paths.local_target() || link == w.external(),
                "step {n}: {link:?}"
            );
            assert!(link.join("go-build").is_dir(), "step {n}");
            if result.is_ok() {
                assert!(n >= steps.count(), "step {n} should have failed");
                break;
            }
            w.switch(w.ready(), Duration::ZERO).unwrap();
            assert_eq!(w.link(), Some(w.external()));
        }
    }

    #[test]
    fn run_requires_state() {
        let w = World::new();
        assert!(
            run(&w.ctx(&RealFs), Duration::ZERO)
                .unwrap_err()
                .message()
                .contains("dev-cache init")
        );
        w.state.save(&RealFs, &w.paths).unwrap();
        // No real mount in the volumes folder: local.
        let s = run(&w.ctx(&RealFs), Duration::ZERO).unwrap();
        assert_eq!(s.volume, Volume::Absent);
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    /// Records access to removable volumes as `state` for `certificate`.
    fn access(w: &World, state: access::State, requirement: Option<&str>) {
        let file = w.paths.access_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let json = Json::obj([
            ("version", Json::Int(1)),
            ("state", Json::str(state.as_str())),
            ("requirement", Json::opt_str(requirement)),
            ("certificate_sha1", Json::Null),
            ("changed_at", Json::Int(5)),
        ]);
        fs::write(file, json.to_line()).unwrap();
    }

    /// A LaunchAgent run's switch.
    fn agent(w: &World) -> Result<Switch> {
        let _lock = lock::acquire(&w.paths, &w.sys, LOCK_TIMEOUT).unwrap();
        run_for_agent(&w.ctx(&RealFs), &w.state)
    }

    /// The status line Agent Watch's state file shows, with its level.
    fn status(w: &World) -> (String, String) {
        let doc = Json::parse(&fs::read_to_string(w.paths.adapter_state_file()).unwrap()).unwrap();
        let status = doc.get("status").unwrap();
        let text = |k| status.get(k).and_then(Json::as_str).unwrap().to_owned();
        (text("level"), text("line"))
    }

    /// The link on the volume, as before access changed.
    fn on_volume(w: &World) -> PathBuf {
        let mount = w.paths.volumes_dir().join("devcache");
        fs::create_dir_all(Paths::external_target(&mount)).unwrap();
        flip(&w.ctx(&RealFs), &Paths::external_target(&mount)).unwrap();
        mount
    }

    #[test]
    fn a_grant_puts_the_system_first_only_for_the_launchagent_s_own_hang() {
        use crate::testutil::REQUIREMENT;
        let told = |by: By| {
            let w = World::new();
            w.state.save(&RealFs, &w.paths).unwrap();
            let mount = on_volume(&w);
            access(&w, access::State::Granted, Some(REQUIREMENT));
            w.sys.hung.borrow_mut().push(mount);
            let s = if by == By::Agent {
                agent(&w)
            } else {
                let _lock = lock::acquire(&w.paths, &w.sys, LOCK_TIMEOUT).unwrap();
                run_locked(&w.ctx(&RealFs), &w.state, Duration::ZERO)
            };
            assert!(matches!(s.unwrap().volume, Volume::Hung { .. }));
            w.shown().last().unwrap().clone()
        };
        let agent_told = told(By::Agent);
        assert!(agent_told.contains("for another program"), "{agent_told}");
        let terminal_told = told(By::Terminal);
        assert!(
            terminal_told.contains("behind other windows"),
            "{terminal_told}"
        );
    }

    /// A world whose link is on a volume that does not answer.
    fn silent() -> (World, PathBuf) {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let mount = on_volume(&w);
        access(
            &w,
            access::State::Granted,
            Some(crate::testutil::REQUIREMENT),
        );
        w.sys.hung.borrow_mut().push(mount.clone());
        (w, mount)
    }

    #[test]
    fn while_the_whole_mac_is_slow_the_link_stays_until_the_bound() {
        let (w, mount) = silent();
        let there = Some(Paths::external_target(&mount));
        fs::write(
            mount.join(crate::paths::MARKER_NAME),
            volume::marker_text("U"),
        )
        .unwrap();
        w.sys
            .uuids
            .borrow_mut()
            .insert(mount.clone(), "U".to_owned());
        let on = crate::testutil::Mounted(mount);
        let agent = || run_for_agent(&w.ctx(&on), &w.state).unwrap();
        *w.sys.waits.internal_slow.borrow_mut() = vec![true];
        let answers = &w.sys.waits.answers_after;
        // Late, not silent.
        answers.set(Some(Duration::from_secs(100)));
        let s = agent();
        assert!(matches!(s.volume, Volume::Ready { .. }), "{:?}", s.volume);
        assert_eq!((s.outcome, w.link()), (Outcome::Unchanged, there));

        answers.set(None);
        assert!(matches!(agent().volume, Volume::Hung { .. }));
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn a_volumes_folder_that_cannot_be_listed_is_no_detach() {
        use std::os::unix::fs::PermissionsExt as _;
        let (w, _) = silent();
        let folder = w.paths.volumes_dir().to_path_buf();
        // What is in it can still be reached.
        let mode = |m| fs::set_permissions(&folder, fs::Permissions::from_mode(m)).unwrap();
        mode(0o300);
        // With the link on the volume, then with it local after the hang.
        let runs = [agent(&w), agent(&w)];
        mode(0o755);
        for s in runs {
            let s = s.unwrap();
            assert!(matches!(s.volume, Volume::Hung { .. }), "{:?}", s.volume);
        }
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_eq!(w.kinds(), [Kind::Hung]);
        assert!(w.events().hang.unwrap().left_volume);
    }

    #[test]
    fn a_look_cancelled_leaves_the_link_and_records_nothing() {
        let (w, mount) = silent();
        *w.sys.waits.on_wait.borrow_mut() =
            Some(crate::testutil::OnWait(Box::new(|sys, waited| {
                if waited > Duration::from_secs(4) {
                    sys.cancel_from.set(Some(0));
                }
            })));
        let s = agent(&w).unwrap();
        assert!(matches!(s.volume, Volume::Cancelled { .. }));
        assert_eq!(w.link(), Some(Paths::external_target(&mount)));
        assert_eq!(w.kinds(), []);
    }

    #[test]
    fn a_volume_gone_while_it_is_silent_is_left_at_once() {
        let (w, mount) = silent();
        let start = w.sys.now.get();
        *w.sys.waits.on_wait.borrow_mut() =
            Some(crate::testutil::OnWait(Box::new(move |_, waited| {
                if waited > Duration::from_secs(4) {
                    let _ = fs::remove_dir_all(&mount);
                }
            })));
        let s = agent(&w).unwrap();
        assert_eq!(s.volume, Volume::Absent);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let took = w.sys.now.get().duration_since(start).unwrap();
        assert!(took < Duration::from_secs(5), "{took:?}");
        assert_eq!(w.kinds().last(), Some(&Kind::Detached));
    }

    #[test]
    fn without_access_the_launchagent_touches_nothing_of_the_volume() {
        use crate::testutil::REQUIREMENT;
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let mount = on_volume(&w);
        access(&w, access::State::Granted, Some("cdhash H\"35cf\""));
        let s = agent(&w).unwrap();
        // Not probed: macOS would ask, maybe with nobody at the Mac.
        assert_eq!(w.sys.probes.get(), 0);
        assert_eq!(s.volume, Volume::NoAccess { mount });
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_eq!(w.events().situation.as_deref(), Some("no-access"));
        assert_eq!(
            status(&w),
            (
                "attention".to_owned(),
                "Caches: local — disk access needed".to_owned()
            )
        );

        // With nothing of its name listed, it is absent as ever, still
        // untouched.
        fs::remove_dir_all(w.paths.volumes_dir().join("devcache")).unwrap();
        access(&w, access::State::Denied, Some(REQUIREMENT));
        assert_eq!(agent(&w).unwrap().volume, Volume::Absent);
        assert_eq!(w.sys.probes.get(), 0);

        // Granted for the requirement it has: probed as before.
        fs::create_dir_all(w.paths.volumes_dir().join("devcache")).unwrap();
        access(&w, access::State::Granted, Some(REQUIREMENT));
        agent(&w).unwrap();
        assert_eq!(w.sys.probes.get(), 1);

        // The hang watcher looks only once the run's switch found that it
        // may reach the volume.
        let watched = |state| {
            access(&w, state, Some(REQUIREMENT));
            let _lock = lock::acquire(&w.paths, &w.sys, LOCK_TIMEOUT).unwrap();
            run_for_agent(&w.ctx(&RealFs), &w.state).unwrap();
            watch::WATCH.watched(true).is_some()
        };
        assert!(!watched(access::State::Denied));
        assert!(watched(access::State::Granted));
        // Nor when access cannot be told.
        fs::write(w.paths.access_file(), "not a record").unwrap();
        let lock = lock::acquire(&w.paths, &w.sys, LOCK_TIMEOUT).unwrap();
        run_for_agent(&w.ctx(&RealFs), &w.state).unwrap_err();
        assert_eq!(watch::WATCH.watched(true), None);
        drop(lock);
    }

    #[test]
    fn without_access_a_switch_from_a_terminal_refuses_and_changes_nothing() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let ctx = w.ctx(&RealFs);
        let mount = on_volume(&w);
        // Another build, such as `cargo run`, or access not granted: the
        // link stays where the LaunchAgent may keep it.
        for (state, says) in [
            (access::State::Granted, "/bin/dev-cache is signed otherwise"),
            (access::State::Denied, "macOS denied"),
        ] {
            access(&w, state, Some("cdhash H\"35cf\""));
            let err = run(&ctx, Duration::ZERO).unwrap_err();
            assert!(err.message().contains(says), "{err:?}");
            assert!(
                err.message().contains("~/dev-cache is left as it is"),
                "{err:?}"
            );
            assert!(err.message().contains("grant-access"), "{err:?}");
            assert_eq!(w.sys.probes.get(), 0);
            assert_eq!(w.link(), Some(Paths::external_target(&mount)));
            assert_eq!(status(&w).1, "Caches: devcache — switch failed");
        }
    }

    #[test]
    fn when_access_cannot_be_told_no_switch_changes_anything() {
        use crate::testutil::{REQUIREMENT, designated};
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let ctx = w.ctx(&RealFs);
        let mount = on_volume(&w);
        access(&w, access::State::Granted, Some(REQUIREMENT));
        *w.sys.designated.borrow_mut() = Err("codesign did not end within 5s".to_owned());
        let start = events::secs(w.sys.now.get());
        for by in [By::Agent, By::Terminal] {
            let err = if by == By::Agent {
                agent(&w)
            } else {
                run(&ctx, Duration::ZERO)
            }
            .unwrap_err();
            assert!(err.message().contains("did not end within 5s"), "{err:?}");
            assert!(err.message().contains("next run looks again"), "{err:?}");
            // Nothing of the volume touched, and the link where it was:
            // leaving costs a recovery on the way back.
            assert_eq!(w.sys.probes.get(), 0, "{by:?}");
            assert_eq!(w.link(), Some(Paths::external_target(&mount)), "{by:?}");
            let unknown = w.events().access_unknown.unwrap();
            assert_eq!(unknown.get("since").and_then(Json::as_i64), Some(start));
            assert!(
                unknown
                    .get("text")
                    .and_then(Json::as_str)
                    .unwrap()
                    .contains("did not end"),
                "{unknown:?}"
            );
            assert_eq!(
                status(&w),
                (
                    "problem".to_owned(),
                    "Caches: devcache — cannot check disk access".to_owned()
                )
            );
            w.sys.now.set(w.sys.now.get() + Duration::from_secs(60));
        }
        // A record that cannot be read tells nothing either.
        *w.sys.designated.borrow_mut() = Ok(designated());
        fs::remove_file(w.paths.access_file()).unwrap();
        fs::create_dir(w.paths.access_file()).unwrap();
        let err = agent(&w).unwrap_err();
        assert!(err.message().contains("Is a directory"), "{err:?}");
        assert_eq!(w.link(), Some(Paths::external_target(&mount)));
        // A refusal that can say why says that instead.
        fs::remove_dir(w.paths.access_file()).unwrap();
        access(&w, access::State::Denied, Some(REQUIREMENT));
        run(&ctx, Duration::ZERO).unwrap_err();
        assert_eq!(w.events().access_unknown, None);
        assert_eq!(status(&w).1, "Caches: devcache — switch failed");
        fs::remove_file(w.paths.access_file()).unwrap();
        fs::create_dir(w.paths.access_file()).unwrap();
        agent(&w).unwrap_err();
        assert!(w.events().access_unknown.is_some());
        // Once it can be told, the next run switches as ever, and the
        // record of it goes.
        fs::remove_dir(w.paths.access_file()).unwrap();
        access(&w, access::State::Granted, Some(REQUIREMENT));
        agent(&w).unwrap();
        assert_eq!(w.sys.probes.get(), 1);
        assert_eq!(w.events().access_unknown, None);
        assert_ne!(status(&w).1, "Caches: devcache — cannot check disk access");
    }

    #[test]
    fn a_volume_macos_refuses_keeps_the_link_where_it_is_and_says_so() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let mount = on_volume(&w);
        let ctx = w.ctx(&RealFs);
        let on = Paths::external_target(&mount);
        let denied = Volume::Denied { mount };
        let switched = w.switch(denied.clone(), Duration::ZERO);
        record(&ctx, &w.state, &switched, By::Terminal);
        let s = switched.unwrap();
        assert_eq!((s.outcome, &s.to), (Outcome::Unchanged, &on));
        assert_eq!(w.link(), Some(on));
        assert_eq!(w.events().situation.as_deref(), Some("denied"));
        // Not an event, nor a record: only grant-access writes `denied`.
        assert!(w.kinds().is_empty());
        assert!(!w.paths.access_file().exists());
        assert_eq!(
            status(&w),
            (
                "problem".to_owned(),
                "Caches: devcache — macOS denies disk access".to_owned()
            )
        );
        let doc = Json::parse(&fs::read_to_string(w.paths.adapter_state_file()).unwrap()).unwrap();
        let facts = doc.get("facts").and_then(Json::as_array).unwrap();
        assert!(facts.iter().any(|f| {
            f.get("label").and_then(Json::as_str) == Some("Disk access")
                && f.get("value")
                    .and_then(Json::as_str)
                    .is_some_and(|v| v.contains("EPERM"))
        }));

        // Local, it stays local.
        let local = w.paths.local_target();
        flip(&ctx, &local).unwrap();
        let switched = w.switch(denied, Duration::ZERO);
        record(&ctx, &w.state, &switched, By::Terminal);
        assert_eq!(switched.unwrap().outcome, Outcome::Unchanged);
        assert_eq!(w.link(), Some(local));
        assert_eq!(
            status(&w).1,
            "Caches: local — macOS denies disk access".to_owned()
        );

        // A switch that may look again says what it finds.
        let switched = w.switch(Volume::Absent, Duration::ZERO);
        record(&ctx, &w.state, &switched, By::Terminal);
        assert_eq!(status(&w).1, "Caches: local — disk not attached".to_owned());
    }

    #[test]
    fn without_access_a_hang_ends_once_its_probe_no_longer_waits() {
        let w = World::new();
        let ctx = w.ctx(&RealFs);
        let ev = Events {
            hang: Some(Hang {
                since: 3,
                mount: w.mount(),
                probe: w.sys.hung_probe(),
                left_volume: false,
            }),
            ..Events::default()
        };
        ev.save(&RealFs, &w.paths).unwrap();
        let no_access = Volume::NoAccess { mount: w.mount() };
        // Still waiting: the question is still on screen.
        w.sys.probe_still_waiting.set(true);
        note(
            &ctx,
            &w.switch(no_access.clone(), Duration::ZERO).unwrap(),
            By::Agent,
        );
        assert!(w.events().hang.is_some());
        w.sys.probe_still_waiting.set(false);
        note(
            &ctx,
            &w.switch(no_access, Duration::ZERO).unwrap(),
            By::Agent,
        );
        assert_eq!(w.events().hang, None);
        assert_eq!(w.events().situation.as_deref(), Some("no-access"));
    }
}
