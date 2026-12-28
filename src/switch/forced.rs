//! `switch --force`: the flip onto the volume that does not wait.
//!
//! Go, Hugging Face and uv run on across a flip (see
//! [`crate::tools::Tool::crosses_flip`]), and so does whatever has files open
//! under the local target. The others' processes (Cargo, tart, SwiftPM)
//! hold the flip: once a person agrees, they are stopped as `eject --force`
//! stops builds. They are found from the process list alone: a system-wide
//! `lsof` can take minutes under load, and runs only while a recovery is
//! owed.

use std::path::Path;
use std::time::Duration;

use super::{
    By, LOCK_TIMEOUT, Outcome, Switch, apply_with, current_link, describe_procs, flipped_at,
    holding_writers, note, procs_json, reach, record, recorded,
};
use crate::adapter::state as adapter;
use crate::agent;
use crate::app::Ctx;
use crate::eject::{self, Confirm, Detail, Record, Stop};
use crate::error::{Error, Result};
use crate::events;
use crate::force::{self, Holding, Survey, Target, holdings_json, targets_json};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::state::State;
use crate::sys::{Hold, Holder, Holders, Proc, ProcInfo};
use crate::tools;
use crate::volume::{self, Volume};

/// The command, as logs and lines name it.
const NAME: &str = "switch --force";

/// Agent Watch's action, as its state file records the switch.
pub(crate) const ACTION: &str = "switch-force";

impl Forced {
    /// What the look right after the flip found, for a person; `None` when
    /// it found nothing.
    #[must_use]
    pub fn late_text(&self) -> Option<String> {
        match &self.late {
            Late::Nothing => None,
            Late::Found(late) => Some(format!(
                "{} started just before the move and {} not stopped; what it builds may mix \
                 both folders",
                describe_procs(late),
                if late.len() == 1 { "was" } else { "were" },
            )),
            Late::Unknown(e) => Some(format!(
                "it could not look for a build started just before the move ({e}); one may mix \
                 both folders"
            )),
        }
    }
}

impl Switch {
    /// Its lines as one text for Agent Watch, which may cut a long one, and
    /// what was stopped can fill it: the eject note comes first.
    pub(crate) fn told(&self) -> String {
        let mut lines = self.lines();
        if let Some(note) = self.forced.as_ref().and_then(|f| f.eject_note.as_ref()) {
            lines.retain(|l| l != note);
            lines.insert(0, note.clone());
        }
        lines.join("; ")
    }
}

/// How many times one forced switch stops what holds it: builds that keep
/// starting refuse it after that.
const ROUNDS: usize = 3;

/// What `switch --force` did besides the switch.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Forced {
    /// Who held the flip when it was refused, in the form of Agent Watch's
    /// adapter contract.
    pub holders: Vec<Holding>,
    /// What it stopped.
    pub stopped: Vec<Target>,
    /// Refused as `switch` refuses the recovery of a disk attached again
    /// unnoticed, for the Cargo or Swift builds that hold it: nothing was asked or
    /// stopped.
    pub waits: bool,
    /// What would hold it, started after the last look and no later than
    /// the flip: not stopped, and it may mix both folders.
    pub late: Late,
    /// Whether the service is stopped: no run of it follows.
    pub service_stopped: bool,
    /// What to do before unplugging the disk, when the service is stopped
    /// and the link ends on it.
    pub eject_note: Option<String>,
}

/// What a look right after the flip found.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Late {
    /// Nothing; or nothing was looked for before the flip, so nothing can
    /// have slipped past a look.
    #[default]
    Nothing,
    /// These started after the last look and no later than the flip.
    Found(Vec<Proc>),
    /// The look failed, for this reason.
    Unknown(String),
}

impl Forced {
    /// Its fields of the switch's JSON form; `refused`: the switch did not
    /// flip for what holds it.
    pub(super) fn json_fields(&self, refused: bool) -> Vec<(String, Json)> {
        vec![
            ("forced".to_owned(), Json::Bool(true)),
            // Agent Watch's adapter contract calls a refusal for holders
            // `held`, with its `holders`.
            (
                "code".to_owned(),
                Json::opt_str(refused.then(|| "held".to_owned())),
            ),
            ("holders".to_owned(), holdings_json(&self.holders)),
            ("stopped".to_owned(), targets_json(&self.stopped)),
            (
                "late".to_owned(),
                match &self.late {
                    Late::Nothing => Json::Arr(Vec::new()),
                    Late::Found(late) => procs_json(late),
                    Late::Unknown(_) => Json::Null,
                },
            ),
        ]
    }

    /// Lines for people.
    pub(super) fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.stopped.is_empty() {
            let stopped: Vec<String> = self.stopped.iter().map(Target::line).collect();
            lines.push(format!("{NAME} stopped {}", stopped.join(", ")));
        }
        if let Some(late) = self.late_text() {
            lines.push(format!("{NAME}: {late}"));
        }
        if self.waits {
            lines.push(format!(
                "{NAME} stops no build for the recovery of a disk attached again unnoticed; {}",
                if self.service_stopped {
                    "run it again once they end"
                } else {
                    "the LaunchAgent runs it once they end"
                }
            ));
        } else if !self.holders.is_empty() {
            let held: Vec<String> = self.holders.iter().map(Holding::line).collect();
            lines.push(format!(
                "not switched, these still hold the move: {}. {NAME} does not stop dev-cache \
                 itself or what started it, another user's processes or the system's, and a \
                 process stuck in the kernel outlives SIGKILL",
                held.join("; ")
            ));
        }
        lines
    }
}

/// Takes the lock and moves the link onto the volume, stopping what holds
/// the move once `confirm` agrees.
///
/// # Errors
/// When not set up, the lock is held too long, the volume is not attached,
/// marked and answering, or a step fails.
pub fn run(ctx: &Ctx<'_>, confirm: Confirm<'_>) -> Result<Switch> {
    ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, LOCK_TIMEOUT)?;
    // Read again: an `enable` that held the lock may have added a tool whose
    // folder must be there before the link moves.
    let state = ctx.require_state()?;
    match reach(ctx, &state, By::Terminal) {
        // Left and recorded as by the plain switch: builds wait on it, and
        // the next run must find the probe.
        Ok(hung @ Volume::Hung { .. }) => {
            let why = hung.describe();
            let refused = super::apply(ctx, &state, hung, Duration::ZERO).and_then(|s| {
                note(ctx, &s, By::Terminal);
                Err(Error::new(format!(
                    "not switched: {why}; ~/dev-cache points to {}",
                    s.to.display()
                )))
            });
            record(ctx, &state, &refused, By::Terminal);
            refused
        }
        Ok(volume) => force(ctx, &state, volume, confirm),
        // Recorded as a switch that waits records it.
        Err(e) => {
            let refused = Err(e);
            record(ctx, &state, &refused, By::Terminal);
            refused
        }
    }
}

/// [`run`] for the probed `volume`, with the lock held.
///
/// # Errors
/// As [`run`].
pub fn force(ctx: &Ctx<'_>, state: &State, volume: Volume, confirm: Confirm<'_>) -> Result<Switch> {
    // Nothing to switch to changes nothing, and leaves the last switch
    // standing: a volume that does not answer is not touched either.
    if !matches!(volume, Volume::Ready { .. }) {
        let refused = Err(Error::new(format!(
            "not switched: {}; ~/dev-cache is left as it is",
            volume.describe()
        )));
        record(ctx, state, &refused, By::Terminal);
        return refused;
    }
    locked(ctx, state, volume, confirm, |switched, _| {
        // Told with what is still to be done; a terminal cuts nothing.
        let told = switched.map_err(|e| match agent::eject_note(ctx) {
            Some(note) => e.with_note(&note),
            None => e,
        });
        (told, Record::Outcome)
    })
}

/// What a forced switch that did not move the link onto the volume met,
/// beyond its result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Met {
    /// Nothing the result does not say.
    Nothing,
    /// A cancel.
    Cancel,
    /// The disk is no longer mounted: the result is the error that says so.
    NoDisk,
}

/// The error of a forced switch whose disk went away after it was found
/// ready, `why` being the step that failed for it.
fn no_disk(ctx: &Ctx<'_>, why: Option<&Error>) -> Error {
    let why = why.map_or_else(String::new, |e| format!(" ({})", e.message()));
    let gone = no_disk_text(ctx);
    let at = match current_link(ctx) {
        Ok(Some(at)) => format!("; ~/dev-cache points to {}", at.display()),
        _ => String::new(),
    };
    Error::new(format!("{gone}{why}{at}"))
}

/// What [`no_disk`] says first.
fn no_disk_text(ctx: &Ctx<'_>) -> String {
    format!(
        "not switched: the {} disk is no longer mounted",
        ctx.paths.volume_name()
    )
}

/// What Agent Watch shows of the error `e` of a switch that met `met`, with
/// what to do before unplugging the disk the link is on, if anything. That
/// leaves no room for all of a missing disk's error, which says what matters
/// first: only that stays.
pub(crate) fn error_text(ctx: &Ctx<'_>, e: &Error, met: Met) -> String {
    match agent::eject_note(ctx) {
        None => e.message().to_owned(),
        Some(note) if met == Met::NoDisk => adapter::with_note(&no_disk_text(ctx), &note),
        Some(note) => adapter::with_note(e.message(), &note),
    }
}

/// [`force()`] for the ready `volume`, recorded in Agent Watch's state file
/// as its action [`ACTION`], whoever runs it, as eject records itself: at
/// its start once it finds the link off the volume, and at its end in the
/// write that records the switch. With the link on the volume nothing is
/// moved, and only the switch is recorded. A cancel records nothing of the
/// switch but what was stopped. A disk that goes away meanwhile ends it in
/// an error ([`Met::NoDisk`]), though the link then moved where it should
/// without the disk: it was to go onto it. `finish` returns the reply and
/// what of it the state file records.
pub(crate) fn locked<T>(
    ctx: &Ctx<'_>,
    state: &State,
    volume: Volume,
    confirm: Confirm<'_>,
    finish: impl FnOnce(Result<Switch>, Met) -> (T, Record),
) -> T {
    crate::recovering::moved_on(ctx);
    let started_at = events::secs(ctx.sys.now());
    let action = |ended| adapter::Action {
        id: ACTION,
        started_at,
        ended,
    };
    let from = current_link(ctx).ok();
    let moves = match (&volume, &from) {
        (Volume::Ready { mount, .. }, Some(from)) => {
            from.as_deref() != Some(Paths::external_target(mount).as_path())
        }
        _ => false,
    };
    let previous = moves.then(|| {
        adapter::start_action(
            ctx,
            &adapter::Update {
                action: Some(action(None)),
                ..adapter::Update::default()
            },
        )
    });
    let (switched, stopped) = switch(ctx, state, volume, confirm);
    let ended_at = events::secs(ctx.sys.now());
    // With the link where it goes, the switch is done, however late a
    // cancel came (during the flip, or the look for late builds after it):
    // recorded in full, as without one.
    let ended = matches!(&switched, Ok(s) if !matches!(s.outcome, Outcome::Deferred(_)));
    let left = matches!(&switched, Ok(s) if s.volume == Volume::Absent);
    let done = ended && !left;
    let cancelled = !ended && ctx.sys.cancelled();
    let met = if cancelled {
        Met::Cancel
    } else if left || !ended && volume::none_listed(ctx.fs, &ctx.paths) {
        Met::NoDisk
    } else {
        Met::Nothing
    };
    if let Ok(s) = &switched {
        if ended || met == Met::Nothing {
            note(ctx, s, By::Terminal);
        } else {
            // Refused after its recovery (a build started during it, or a
            // holder outlived the stop): the flag is gone, so no later run
            // recovers again and records it. The same goes for a detach no
            // run noticed. That the switch waits is not recorded: cancelled
            // or without its disk, it does not.
            eject::note_stopped(ctx, &stopped);
            super::note_recovery(ctx, s);
        }
    }
    let switched = match switched {
        Err(e) if met == Met::NoDisk => Err(no_disk(ctx, Some(&e))),
        // Put off: by builds, which hold nothing any more, or by an `lsof`
        // that failed.
        Ok(s) if met == Met::NoDisk && !left => {
            Err(no_disk(ctx, s.lsof_failed.map(Error::new).as_ref()))
        }
        switched => switched,
    };
    let lines = Switch::told;
    let (outcome, text) = match &switched {
        Ok(s) if done => ("done", lines(s)),
        Ok(s) if cancelled => ("cancelled", lines(s)),
        Ok(s) if s.lsof_failed.is_some() => ("failed", lines(s)),
        Ok(s) => ("refused", lines(s)),
        Err(e) => {
            let outcome = match met {
                Met::Nothing if e.is_for_eject() => "cancelled",
                Met::Nothing => "failed",
                Met::Cancel => "cancelled",
                Met::NoDisk => "refused",
            };
            (outcome, error_text(ctx, e, met))
        }
    };
    let mut update = if cancelled {
        adapter::Update::default()
    } else {
        recorded(ctx, state, &switched)
    };
    // Recorded above as the move off the disk that it was.
    let switched = if left {
        Err(no_disk(ctx, None))
    } else {
        switched
    };
    let (reply, record) = finish(switched, met);
    if let Some(previous) = previous {
        match record {
            // Asked again having stopped and moved nothing: the previous
            // action stands.
            Record::AskedAgain if stopped.is_empty() && current_link(ctx).ok() == from => {
                update.restored = previous;
            }
            Record::Failed(text) => update.action = Some(action(Some((ended_at, "failed", text)))),
            Record::Outcome | Record::AskedAgain => {
                update.action = Some(action(Some((ended_at, outcome, text))));
            }
        }
    }
    if update != adapter::Update::default() {
        adapter::write(ctx, &update);
    }
    reply
}

/// The forced switch onto the ready `volume`, unrecorded, and what it
/// stopped.
fn switch(
    ctx: &Ctx<'_>,
    state: &State,
    volume: Volume,
    confirm: Confirm<'_>,
) -> (Result<Switch>, Vec<Target>) {
    let mut detail = Detail::default();
    // Whether it looked for holders before the flip and found none: with
    // the link missing or elsewhere, nothing is looked for.
    let mut looked = false;
    // A build that starts just before the flip is told by `late`, after it.
    let mut switched = apply_with(
        ctx,
        state,
        volume,
        Duration::ZERO,
        &[],
        &mut |result, recovering| {
            clear(
                ctx,
                state,
                result,
                recovering,
                confirm,
                &mut detail,
                &mut looked,
            )
        },
    );
    let stopped = detail.stopped.clone();
    match &mut switched {
        Ok(s) => {
            // Deferred before any look of its own: by the recovery of a disk
            // attached again unnoticed, which `switch` leaves to wait.
            let waits =
                matches!(&s.outcome, Outcome::Deferred(_)) && s.to != ctx.paths.local_target();
            let holders = match &s.outcome {
                Outcome::Deferred(procs) if waits => running(ctx, procs),
                _ => detail.holders,
            };
            let late = if s.outcome == Outcome::Flipped && looked {
                late(ctx, state)
            } else {
                Late::Nothing
            };
            s.forced = Some(Forced {
                holders,
                stopped: detail.stopped,
                waits,
                late,
                service_stopped: agent::stopped(ctx),
                eject_note: agent::eject_note(ctx),
            });
        }
        // Once a signal went out, an error still records what got it.
        Err(_) => eject::note_stopped(ctx, &detail.stopped),
    }
    (switched, stopped)
}

/// What would hold a forced switch from the local folder onto the volume
/// now, as its first look finds it, changing nothing: from `ps`, the
/// processes of set-up tools that may not run on across the flip, and with
/// `recovering`, the volume owed a recovery, what `lsof` finds open for
/// writing in its `dev-cache` folder.
///
/// # Errors
/// When `ps` or `lsof` fails.
pub(crate) fn holders_now(
    ctx: &Ctx<'_>,
    state: &State,
    recovering: Option<&Path>,
) -> Result<Survey> {
    let (table, running) = running_now(ctx, &holding_writers(state))?;
    let writing = match recovering {
        Some(mount) => writing_in(ctx, mount)?,
        None => Holders::default(),
    };
    Ok(force::survey(ctx, &table, &writing, &running))
}

/// `ps`, and the processes of `names` it lists.
///
/// # Errors
/// When `ps` fails.
fn running_now(ctx: &Ctx<'_>, names: &[&str]) -> Result<(Vec<ProcInfo>, Vec<Proc>)> {
    let table = ctx.sys.process_table()?;
    let running = table
        .iter()
        .filter(|p| names.contains(&p.name()))
        .map(|p| Proc {
            pid: p.pid,
            name: p.name().to_owned(),
        })
        .collect();
    Ok((table, running))
}

/// The error of a forced switch cancelled before it moved the link.
fn cancelled(ctx: &Ctx<'_>) -> Error {
    Error::new(format!(
        "not switched: cancelled; ~/dev-cache still points to {}",
        ctx.paths.local_target().display()
    ))
}

/// Clears the way for the flip: stops what holds it once `confirm` agrees,
/// and looks again. `recovering`: the volume about to be recovered, which
/// files open for writing in its `dev-cache` folder hold too. `looked`
/// turns true once a look finds nothing that holds it.
fn clear(
    ctx: &Ctx<'_>,
    state: &State,
    result: &mut Switch,
    recovering: Option<&Path>,
    confirm: Confirm<'_>,
    detail: &mut Detail,
    looked: &mut bool,
) -> Result<bool> {
    let names = holding_writers(state);
    let mut rounds = 0;
    loop {
        // Before each round of looking and stopping: no stop, and no
        // recovery after the last look, once cancelled.
        if ctx.sys.cancelled() {
            return Err(cancelled(ctx));
        }
        let (table, running) = running_now(ctx, &names)?;
        let writing = match recovering {
            Some(mount) => match writing_in(ctx, mount) {
                Ok(holders) => holders,
                Err(e) => {
                    let why = e.message().to_owned();
                    ctx.log(&format!(
                        "{NAME} refused: a recovery is owed, and open files cannot be listed: {why}"
                    ));
                    refuse(ctx, result, running, recovering);
                    result.lsof_failed = Some(why);
                    return Ok(false);
                }
            },
            None => Holders::default(),
        };
        if running.is_empty() && writing.list.is_empty() {
            // Asked once more: a recovery, minutes long, may come next.
            if ctx.sys.cancelled() {
                return Err(cancelled(ctx));
            }
            *looked = true;
            return Ok(true);
        }
        let found = force::survey(ctx, &table, &writing, &running);
        // A writer `lsof` found that started after `ps` ran is no holder of
        // the survey: it is looked for again, as builds that keep starting.
        let unseen: Vec<Proc> = writing
            .list
            .iter()
            .filter(|h| !found.holders.iter().any(|f| f.proc.pid == h.proc.pid))
            .map(|h| h.proc.clone())
            .collect();
        let mut procs: Vec<Proc> = found.holders.iter().map(|h| h.proc.clone()).collect();
        procs.extend(unseen.iter().cloned());
        // What outlived a stop gets no second one.
        let outlived = procs.iter().any(|p| detail.followed.contains(&p.pid));
        if outlived || rounds == ROUNDS {
            ctx.log(&format!(
                "{NAME} refused: {} still hold the move",
                describe_procs(&procs)
            ));
            refuse(ctx, result, procs, recovering);
            detail.holders = found.holders;
            return Ok(false);
        }
        // With only unseen ones, nothing is asked or stopped: the next round
        // reads `ps` again.
        match eject::stop_holders(ctx, confirm, &found, detail, NAME)? {
            Stop::Done => rounds += 1,
            Stop::Declined | Stop::Protected(_) => {
                refuse(ctx, result, procs, recovering);
                detail.holders = found.holders;
                return Ok(false);
            }
        }
    }
}

/// What would hold the switch and started no later than its flip: after
/// the last look, which found none, so it was not stopped.
fn late(ctx: &Ctx<'_>, state: &State) -> Late {
    let names = holding_writers(state);
    match flipped_at(ctx).and_then(|flipped| Ok((flipped, ctx.sys.process_table()?))) {
        Ok((flipped, table)) => {
            let late: Vec<Proc> = table
                .iter()
                .filter(|p| names.contains(&p.name()) && p.started_at <= flipped)
                .map(|p| Proc {
                    pid: p.pid,
                    name: p.name().to_owned(),
                })
                .collect();
            if late.is_empty() {
                Late::Nothing
            } else {
                Late::Found(late)
            }
        }
        Err(e) => {
            ctx.log(&format!(
                "{NAME}: could not look for builds started just before the move: {e}"
            ));
            Late::Unknown(e.message().to_owned())
        }
    }
}

/// `procs` as holders of the contract's form, unasked.
fn running(ctx: &Ctx<'_>, procs: &[Proc]) -> Vec<Holding> {
    match ctx.sys.process_table() {
        Ok(table) => force::survey(ctx, &table, &Holders::default(), procs).holders,
        Err(e) => {
            ctx.log(&format!("{NAME}: could not list the holders: {e}"));
            Vec::new()
        }
    }
}

/// Leaves `result` deferred for `procs`, with the link on the local
/// target, as a switch that waits leaves it: the LaunchAgent moves it once
/// they end.
fn refuse(ctx: &Ctx<'_>, result: &mut Switch, mut procs: Vec<Proc>, recovering: Option<&Path>) {
    procs.sort();
    result.to = ctx.paths.local_target();
    result.outcome = Outcome::Deferred(procs);
    result.recovery_waits = recovering.is_some();
}

/// What has files open for writing in the `dev-cache` folder of the volume
/// at `mount`, which a recovery could delete while they are written.
///
/// # Errors
/// When `lsof` fails.
fn writing_in(ctx: &Ctx<'_>, mount: &Path) -> Result<Holders> {
    let folder = Paths::external_target(mount);
    // No recovery touches Go's work folders (see `switch::busy`).
    let open = ctx
        .sys
        .open_files_under(&[], &[&folder.join(tools::GO_TMP)], &[&folder])?;
    Ok(Holders {
        list: open
            .into_iter()
            .map(|proc| Holder {
                proc,
                hold: Hold::Write,
                path: folder.clone(),
            })
            .collect(),
        cwd: std::collections::BTreeMap::new(),
    })
}

#[cfg(test)]
mod tests;
