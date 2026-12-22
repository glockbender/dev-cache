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
    By, LOCK_TIMEOUT, Outcome, Switch, apply_with, describe_procs, flipped_at, holding_writers,
    procs_json, reach, record,
};
use crate::app::Ctx;
use crate::eject::{self, Confirm, Detail, Stop};
use crate::error::{Error, Result};
use crate::force::{self, Holding, Target, holdings_json, targets_json};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::state::State;
use crate::sys::{Hold, Holder, Holders, Proc};
use crate::volume::Volume;

/// The command, as logs and lines name it.
const NAME: &str = "switch --force";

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
    /// unnoticed, for the Cargo builds that hold it: nothing was asked or
    /// stopped.
    pub waits: bool,
    /// What would hold it, started after the last look and no later than
    /// the flip: not stopped, and it may mix both folders.
    pub late: Late,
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
                "{NAME} stops no build for the recovery of a disk attached again unnoticed; \
                 the LaunchAgent runs it once they end"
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
    let state = ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, LOCK_TIMEOUT)?;
    match reach(ctx, &state, By::Terminal) {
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
            });
        }
        // Once a signal went out, an error still records what got it.
        Err(_) => eject::note_stopped(ctx, &detail.stopped),
    }
    record(ctx, state, &switched, By::Terminal);
    switched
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
        let table = ctx.sys.process_table()?;
        let running: Vec<Proc> = table
            .iter()
            .filter(|p| names.contains(&p.name()))
            .map(|p| Proc {
                pid: p.pid,
                name: p.name().to_owned(),
            })
            .collect();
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
    let open = ctx.sys.open_files_under(&[], &[], &[&folder])?;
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
