//! Planned disconnect: flip to local, wait for open files to close, clear the
//! dirty flag and unmount the volume (never the other partitions of the disk).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::adapter::state as adapter;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::{self, Events, Kind};
use crate::force::{self, Holding, Survey, Target, holdings_json, targets_json};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::state::State;
use crate::switch::{self, describe_procs, procs_json};
use crate::sys::{Hold, Proc};
use crate::volume::{self, Volume};

const POLL: Duration = Duration::from_secs(1);

/// The result of an eject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eject {
    /// Unmounted; safe to unplug once the disk's other partitions are
    /// ejected. The second field says what `--force` did to get there.
    Ejected(PathBuf, Detail),
    /// Files stayed open; nothing was unmounted. The third field says where
    /// the link was left; the last, here and below, what `--force` stopped
    /// before.
    Refused(PathBuf, Vec<Proc>, Left, Detail),
    /// `--force` does not stop these, or they outlived it; nothing was
    /// unmounted.
    Held(PathBuf, Vec<Proc>, Left, Detail),
    /// Builds were running, so the link was left alone: Cargo's build folder
    /// is not content-addressed, and a build that changes folders halfway
    /// can link outputs from both.
    Busy(PathBuf, Vec<Proc>, Detail),
}

/// Asks whether to stop the processes listed as stoppable; `eject --force`
/// asks a person unless `--yes` was given. Only those are signalled, with
/// what each started, as Ctrl-C would.
pub type Confirm<'a> = &'a dyn Fn(&[Holding]) -> Result<bool>;

/// The command that stops holders here, as the log names it.
const FORCE: &str = "eject --force";

/// Who held the volume when an eject stopped short, and what `--force` did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Detail {
    /// Who held the volume at a refusal, in the form of Agent Watch's
    /// adapter contract.
    pub holders: Vec<Holding>,
    /// The processes `--force` stopped.
    pub stopped: Vec<Target>,
    /// The processes left working in the volume, which it unmounted with
    /// force under them.
    pub working: Vec<Proc>,
    /// Every process the stops followed: one that outlived them gets no
    /// second stop.
    pub(crate) followed: Vec<u32>,
    /// Every holder on a list the person agreed to, by pid and start, with
    /// whether it was to be stopped, as last agreed. The volume is unmounted
    /// with force under none but those last agreed to be left running.
    confirmed: BTreeMap<(u32, i64), bool>,
}

impl Detail {
    /// Whether it stopped a process that wrote to the volume.
    fn wrote(&self) -> bool {
        self.stopped.iter().any(|t| t.wrote)
    }

    fn writers(&self) -> Vec<Proc> {
        self.stopped
            .iter()
            .filter(|t| t.wrote)
            .map(|t| t.proc.clone())
            .collect()
    }

    fn line(&self) -> Option<String> {
        (!self.stopped.is_empty()).then(|| {
            let list: Vec<String> = self.stopped.iter().map(Target::line).collect();
            format!("stopped: {}", list.join("; "))
        })
    }
}

/// Where an eject that did not finish left the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Left {
    /// Back on the volume, which stays in use (dirty flag set), with the
    /// Go commands that ran across the moves off it and back when Go is set
    /// up and the link moved.
    Volume(Option<Box<switch::Crossed>>),
    /// On the local folder, where it was before the eject.
    Local,
    /// On the local folder, because Cargo builds started there during the
    /// eject and outlasted the wait for them. The dirty flag stays: eject
    /// gave up because the volume was in use, so a disk pulled now must be
    /// recovered. The next switch recovers it and moves the link back once
    /// the builds end.
    Building(Vec<Proc>),
    /// On the local folder, because the volume disappeared; its flag stays
    /// for the recovery on reattach.
    Gone,
    /// On the local folder, because `--force` stopped these, which wrote to
    /// the volume: it keeps its dirty flag, and the next switch recovers
    /// what they left before it moves the link back.
    Recovering(Vec<Proc>),
}

impl Left {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Volume(_) => "volume",
            _ => "local",
        }
    }

    const fn crossed(&self) -> Option<&switch::Crossed> {
        match self {
            Self::Volume(Some(c)) => Some(c),
            _ => None,
        }
    }

    fn building(&self) -> &[Proc] {
        match self {
            Self::Building(b) => b,
            _ => &[],
        }
    }

    /// What people need to know, if anything.
    fn describe(&self) -> Option<String> {
        match self {
            Self::Volume(Some(c)) if c.tells() => Some(c.line(&c.clock.as_ref().map_or_else(
                || "~/dev-cache moved back onto the volume".to_owned(),
                |clock| format!("~/dev-cache moved back onto the volume at {clock}"),
            ))),
            Self::Volume(_) | Self::Local => None,
            Self::Building(busy) => Some(format!(
                "~/dev-cache stays on the local folder: Cargo builds started there during the \
                 eject ({}), and pointing it back would change their build folder halfway; the \
                 volume was in use, so it keeps its dirty flag, and `dev-cache switch` (the \
                 LaunchAgent runs it every minute) recovers it and moves the link back once they end",
                describe_procs(busy)
            )),
            Self::Gone => {
                Some("the volume disappeared; ~/dev-cache points to the local folder".to_owned())
            }
            Self::Recovering(stopped) => Some(format!(
                "~/dev-cache stays on the local folder: eject stopped processes that wrote to the \
                 volume ({}), so it keeps its dirty flag, and `dev-cache switch` (the LaunchAgent \
                 runs it every minute) recovers what they left and moves the link back",
                describe_procs(stopped)
            )),
        }
    }
}

impl Eject {
    /// Whether the volume was unmounted.
    #[must_use]
    pub const fn succeeded(&self) -> bool {
        matches!(self, Self::Ejected(..))
    }

    /// Who held the volume at a refusal, and what `--force` did.
    #[must_use]
    pub const fn detail(&self) -> &Detail {
        match self {
            Self::Ejected(_, f) | Self::Refused(.., f) | Self::Held(.., f) | Self::Busy(.., f) => f,
        }
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let crossed = match self {
            Self::Refused(_, _, left, _) | Self::Held(_, _, left, _) => left.crossed(),
            _ => None,
        };
        let (outcome, mount, open, busy, link, building, kept): (
            _,
            _,
            &[Proc],
            &[Proc],
            _,
            _,
            &[Proc],
        ) = match self {
            Self::Ejected(m, _) => ("ejected", m, &[], &[], "local", &[][..], &[]),
            Self::Refused(m, open, left, _) => {
                ("refused", m, open, &[], left.as_str(), left.building(), &[])
            }
            Self::Held(m, held, left, _) => (
                "refused",
                m,
                held,
                &[],
                left.as_str(),
                left.building(),
                held,
            ),
            Self::Busy(m, busy, _) => ("busy", m, &[], busy, "volume", &[][..], &[]),
        };
        let forced = self.detail();
        Json::obj([
            ("outcome", Json::str(outcome)),
            // Agent Watch's adapter contract calls a refusal for holders
            // `held`, with its `holders`.
            (
                "code",
                Json::opt_str((!self.succeeded()).then(|| "held".to_owned())),
            ),
            ("holders", holdings_json(&forced.holders)),
            ("mount", Json::str(mount.display().to_string())),
            ("open_by", procs_json(open)),
            ("busy", procs_json(busy)),
            ("link", Json::str(link)),
            ("building", procs_json(building)),
            ("stopped", targets_json(&forced.stopped)),
            ("not_stopped", procs_json(kept)),
            ("forced_unmount", Json::Bool(!forced.working.is_empty())),
            (
                "crossed",
                crossed.map_or(Json::Null, switch::Crossed::to_json),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = match self {
            Self::Ejected(m, forced) => {
                let mut lines = vec![format!(
                    "{} is unmounted; ~/dev-cache points to the local folder",
                    m.display()
                )];
                lines.extend(forced.line());
                if forced.wrote() {
                    lines.push(format!(
                        "{} keeps its dirty flag: the next attach recovers what the stopped \
                         processes were writing",
                        m.display()
                    ));
                }
                if !forced.working.is_empty() {
                    lines.push(format!(
                        "unmounted with force: {} worked in it, and their working folder is gone",
                        describe_procs(&forced.working)
                    ));
                }
                lines.push(
                    "eject the disk's other partitions in Finder before unplugging".to_owned(),
                );
                return lines;
            }
            Self::Refused(m, open, left, _) => {
                let mut lines = vec![refused(m, open)];
                lines.extend(left.describe());
                lines
            }
            Self::Held(m, held, left, _) => {
                let mut lines = vec![format!(
                    "not ejected: {} still hold {}; `eject --force` does not stop dev-cache \
                     itself or what started it, another user's processes or the system's, \
                     unmounts under no process it did not list, and a process stuck in the \
                     kernel outlives SIGKILL; close them and try again",
                    describe_procs(held),
                    m.display()
                )];
                lines.extend(left.describe());
                lines
            }
            Self::Busy(m, busy, _) => vec![format!(
                "not ejected: builds are running ({}); let them finish and try again; {} stays in use",
                describe_procs(busy),
                m.display()
            )],
        };
        lines.extend(self.detail().line());
        lines
    }
}

fn refused(mount: &Path, open: &[Proc]) -> String {
    format!(
        "not ejected: {} still has open files ({}); close them and try again",
        mount.display(),
        describe_procs(open)
    )
}

/// Ejects the marked volume, waiting up to `timeout` for open files. With
/// `force`, what still holds it then is stopped, once `force` confirms the
/// list (see [`force`]).
///
/// # Errors
/// When the volume is not attached and marked, or unmounting fails.
pub fn run(ctx: &Ctx<'_>, timeout: Duration, force: Option<Confirm<'_>>) -> Result<Eject> {
    let state = ctx.require_state()?;
    let lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    locked(ctx, &state, &lock, timeout, force, |result, _| {
        (result, Record::Outcome)
    })
    .map_err(|found| Error::new(format!("nothing to eject: {}", found.describe())))?
}

/// What the state file records for a run, as `finish` replied to it.
pub(crate) enum Record {
    /// The run's own outcome.
    Outcome,
    /// The reply asks for confirmation again: the previous action stands
    /// when the eject stopped nothing and left the link where it started.
    AskedAgain,
    /// The reply failed after the run, saying this: the state file must
    /// not tell Agent Watch otherwise.
    Failed(String),
}

/// [`run`] under `_lock`, with the volume as the error when there is
/// nothing to eject. `finish` returns the reply and what of it the state
/// file records.
///
/// # Errors
/// The probed volume when it is not ready.
pub(crate) fn locked<T>(
    ctx: &Ctx<'_>,
    state: &State,
    _lock: &lock::Lock,
    timeout: Duration,
    force: Option<Confirm<'_>>,
    finish: impl FnOnce(Result<Eject>, bool) -> (T, Record),
) -> std::result::Result<T, Volume> {
    // In Agent Watch's state file as its actions, whoever runs it.
    let id = if force.is_some() {
        "eject-force"
    } else {
        "eject"
    };
    let started_at = events::secs(ctx.sys.now());
    let action = |ended| adapter::Update {
        action: Some(adapter::Action {
            id,
            started_at,
            ended,
        }),
        ..adapter::Update::default()
    };
    // Nothing to eject changes nothing, and leaves the last action standing.
    let found = (!ctx.sys.cancelled())
        .then(|| volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref()));
    let (result, previous, from) = match found {
        Some(Volume::Ready { mount, uuid }) => {
            let previous = adapter::start_action(ctx, &action(None));
            let from = force.and_then(|_| switch::current_link(ctx).ok());
            let result = eject_with(ctx, state, &mount, &uuid, timeout, force);
            (result, previous, from)
        }
        Some(other) if !ctx.sys.cancelled() => return Err(other),
        _ => (Err(Error::new("nothing was changed")), None, None),
    };
    let ended_at = events::secs(ctx.sys.now());
    let cancelled = ctx.sys.cancelled();
    let (outcome, text) = match &result {
        Ok(e) if e.succeeded() => ("done", e.lines().join("; ")),
        Ok(e) if cancelled => ("cancelled", e.lines().join("; ")),
        Ok(e) => ("refused", e.lines().join("; ")),
        Err(e) if cancelled => ("cancelled", e.message().to_owned()),
        Err(e) => ("failed", e.message().to_owned()),
    };
    let mut update = action(Some((ended_at, outcome, text)));
    if result.as_ref().is_ok_and(Eject::succeeded) {
        update.held_by = Some(adapter::Held::Nothing);
    }
    let stopped_nothing = result.as_ref().is_ok_and(|e| e.detail().stopped.is_empty());
    let (reply, record) = finish(result, cancelled);
    match record {
        Record::AskedAgain
            if stopped_nothing
                && from
                    .is_some_and(|from| switch::current_link(ctx).is_ok_and(|now| now == from)) =>
        {
            adapter::restore_action(ctx, previous);
        }
        Record::Failed(text) => adapter::write(ctx, &action(Some((ended_at, "failed", text)))),
        Record::Outcome | Record::AskedAgain => adapter::write(ctx, &update),
    }
    Ok(reply)
}

/// Ejects the volume `uuid` at `mount`, with the lock held.
///
/// # Errors
/// When a step fails; the link is then pointed back where it was, unless
/// Cargo builds started in the local folder meanwhile.
pub fn eject_mount(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    uuid: &str,
    timeout: Duration,
) -> Result<Eject> {
    eject_with(ctx, state, mount, uuid, timeout, None)
}

/// [`eject_mount`], stopping what holds the volume after the waits when
/// `force` confirms it.
///
/// # Errors
/// As [`eject_mount`].
pub fn eject_with(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    uuid: &str,
    timeout: Duration,
    force: Option<Confirm<'_>>,
) -> Result<Eject> {
    switch::settle_cleared_flag(ctx, mount, uuid)?;
    let from = switch::current_link(ctx)?;
    let external = Paths::external_target(mount);
    let local = ctx.paths.local_target();
    let on_volume = from.as_deref() == Some(external.as_path());
    // One deadline for the waits up to the unmount; pointing back may wait
    // another `timeout`, so the lock is held for about twice that at most,
    // plus the time lsof, ps and diskutil take.
    let deadline = ctx.sys.now() + timeout;

    // Only a flip can mix outputs, and there is none when the link is
    // already elsewhere (a switch still waiting for builds, say).
    let names = switch::unmixable_writers(state);
    let mut forced = Detail::default();
    if on_volume && !names.is_empty() {
        let mut builds = switch::wait_for_builds(ctx, &names, &external, deadline)?;
        // Stopped, the builds no longer mix outputs; the link then moves.
        // What else holds the volume is stopped with them, in one list to
        // confirm: the wait for open files that follows is over by then.
        // Cancelled, it stops nothing.
        if let (switch::Builds::Running(busy), Some(confirm), false) =
            (&builds, force, ctx.sys.cancelled())
        {
            let found = survey(ctx, mount, busy)?;
            // Once a signal went out, an error still records what got it.
            let stop = stop_holders(ctx, confirm, &found, &mut forced, FORCE).and_then(|stop| {
                // Cancelled during the stop, no `ps` more: the builds count
                // as running, and the eject ends there.
                if matches!(stop, Stop::Done) && !ctx.sys.cancelled() {
                    builds = switch::wait_for_builds(ctx, &names, &external, ctx.sys.now())?;
                }
                Ok(stop)
            });
            match stop {
                Err(e) => {
                    note_stopped(ctx, &forced.stopped);
                    return Err(e);
                }
                Ok(Stop::Protected(kept)) => {
                    forced.holders = found.holders;
                    return Ok(Eject::Held(
                        mount.to_path_buf(),
                        kept,
                        Left::Volume(None),
                        forced,
                    ));
                }
                Ok(Stop::Declined | Stop::Done) => {}
            }
        }
        match builds {
            switch::Builds::Done => {}
            // The link stays on the volume, and so does its flag: as after
            // a build stopped with Ctrl-C, a later clean eject clears it.
            switch::Builds::Running(busy) => return Ok(busy_refusal(ctx, mount, busy, forced)),
            // As `switch` does when the volume is gone, without waiting for
            // the LaunchAgent, which this lock holds up.
            switch::Builds::VolumeGone => {
                note_stopped(ctx, &forced.stopped);
                switch::ensure_target(ctx, &local, state)?;
                switch::flip(ctx, &local)?;
                return Err(Error::new(format!(
                    "{} disappeared while eject waited for builds; ~/dev-cache now points to the local folder",
                    mount.display()
                )));
            }
        }
    }

    if ctx.sys.cancelled() {
        note_stopped(ctx, &forced.stopped);
        return Err(Error::new(format!(
            "not ejected: cancelled before ~/dev-cache moved; {} stays in use",
            mount.display()
        )));
    }
    let stopped = noting(ctx, &forced.stopped);
    switch::ensure_target(ctx, &local, state).map_err(stopped)?;
    let departure = if from.as_deref() == Some(local.as_path()) {
        None
    } else {
        match move_off(ctx, state, on_volume, &names).map_err(stopped)? {
            Ok(departure) => departure,
            Err(busy) => return Ok(busy_refusal(ctx, mount, busy, forced)),
        }
    };
    let result = unmount_when_closed(ctx, mount, uuid, on_volume, deadline, force, &mut forced);
    if !result.as_ref().is_ok_and(Eject::succeeded) {
        note_stopped(ctx, &forced.stopped);
    }
    // After writers were stopped, the link stays local and the flag set, for
    // the next switch to recover what they left.
    let back = |ctx: &Ctx<'_>| {
        if forced.wrote() {
            switch::mark_dirty(ctx, mount, uuid)?;
            Ok(Left::Recovering(forced.writers()))
        } else {
            point_back(ctx, state, mount, uuid, departure.clone(), timeout)
        }
    };
    match result {
        Ok(Eject::Refused(m, open, _, f)) => match back(ctx) {
            Ok(left) => Ok(Eject::Refused(m, open, left, f)),
            Err(r) => Err(Error::new(refused(&m, &open)).with_note(r.message())),
        },
        Ok(Eject::Held(m, held, _, f)) => match back(ctx) {
            Ok(left) => Ok(Eject::Held(m, held, left, f)),
            Err(r) => Err(Error::new(refused(&m, &held)).with_note(r.message())),
        },
        Ok(other) => Ok(other),
        // The step's error is the one to report; where the link was left
        // is added.
        Err(e) => Err(match back(ctx) {
            Ok(left) => match left.describe() {
                Some(note) => e.with_note(&note),
                None => e,
            },
            Err(r) => e.with_note(r.message()),
        }),
    }
}

/// Passes on an error, having recorded what got a signal before it: once
/// one went out, an error still records the stop.
fn noting<'a>(ctx: &'a Ctx<'_>, stopped: &'a [Target]) -> impl Fn(Error) -> Error + Copy + 'a {
    move |e| {
        note_stopped(ctx, stopped);
        e
    }
}

/// Moves the link to the local folder, for a move back to name the Go
/// commands that ran across both moves: the departure, when it left the
/// volume (with the link missing or elsewhere, no command used it there),
/// or the builds started since the wait, which refuse it, `--force`
/// included.
fn move_off(
    ctx: &Ctx<'_>,
    state: &State,
    on_volume: bool,
    names: &[&str],
) -> Result<std::result::Result<Option<switch::Departure>, Vec<Proc>>> {
    let crossing = if on_volume {
        switch::crossing_writers(state)
    } else {
        Vec::new()
    };
    let ran = match switch::look(ctx, &crossing, names)? {
        switch::Looked::Held(busy) => return Ok(Err(busy)),
        switch::Looked::Clear(ran) => ran,
    };
    switch::flip(ctx, &ctx.paths.local_target())?;
    Ok(Ok(on_volume.then(|| switch::Departure {
        at: switch::flip_time(ctx),
        ran,
    })))
}

/// Refuses the eject for Cargo builds that still run, with the link on
/// the volume.
fn busy_refusal(ctx: &Ctx<'_>, mount: &Path, busy: Vec<Proc>, mut forced: Detail) -> Eject {
    ctx.log(&format!("eject refused: busy {}", describe_procs(&busy)));
    note_stopped(ctx, &forced.stopped);
    forced.holders = holders_at_refusal(ctx, mount, &busy);
    Eject::Busy(mount.to_path_buf(), busy, forced)
}

/// After an eject that did not finish, points the link back at the volume
/// it was on, its `departure`, unless that would move it under Cargo
/// builds that started in the local folder meanwhile: those get up to
/// `timeout` to end. The Go commands that ran across the moves are named,
/// and kept for `status`, as a switch onto the volume names them.
///
/// # Errors
/// When the flag or the link cannot be written, or `ps` fails.
fn point_back(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    uuid: &str,
    departure: Option<switch::Departure>,
    timeout: Duration,
) -> Result<Left> {
    let Some(departure) = departure else {
        return Ok(Left::Local);
    };
    let external = Paths::external_target(mount);
    let gone = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    if matches!(ctx.fs.symlink_metadata(&external), Err(e) if gone(&e)) {
        return Ok(Left::Gone);
    }
    let not_back = |e: Error| {
        Error::new(format!(
            "~/dev-cache could not be pointed back to the volume: {}",
            e.message()
        ))
    };
    // In use again; set before the wait, so a disk pulled during it is
    // recovered.
    switch::mark_dirty(ctx, mount, uuid).map_err(not_back)?;
    let names = switch::unmixable_writers(state);
    let building = |busy: Vec<Proc>| {
        // Do not move the link under the builds. The flag stays: eject got
        // here because the volume was in use (files open, an unmount
        // refused, `lsof` failing), so whatever holds files on it may still
        // write, and a disk pulled now must be recovered on reattach.
        ctx.log(&format!(
            "eject left the link local: building {}",
            describe_procs(&busy)
        ));
        Left::Building(busy)
    };
    if !names.is_empty() {
        let deadline = ctx.sys.now() + timeout;
        match switch::wait_for_builds(ctx, &names, &external, deadline).map_err(not_back)? {
            switch::Builds::Done => {}
            switch::Builds::VolumeGone => return Ok(Left::Gone),
            switch::Builds::Running(busy) => return Ok(building(busy)),
        }
    }
    let crossing = switch::crossing_writers(state);
    let before = match switch::look(ctx, &crossing, &names).map_err(not_back)? {
        switch::Looked::Held(busy) => return Ok(building(busy)),
        switch::Looked::Clear(ran) => ran,
    };
    switch::flip(ctx, &external).map_err(not_back)?;
    if crossing.is_empty() {
        return Ok(Left::Volume(None));
    }
    let crossed = switch::crossed(ctx, &crossing, Some(departure), before);
    switch::note_crossed(ctx, &crossed);
    Ok(Left::Volume(Some(Box::new(crossed))))
}

/// Who holds `mount` now, as `eject --force` would list them, without
/// waiting for anyone: the builds eject waits for while the link is on the
/// volume, then what `lsof` finds.
///
/// # Errors
/// When the link, `lsof` or `ps` cannot be read.
pub fn survey_now(ctx: &Ctx<'_>, state: &State, mount: &Path) -> Result<Survey> {
    let external = Paths::external_target(mount);
    let on_volume = switch::current_link(ctx)?.as_deref() == Some(external.as_path());
    let names = switch::unmixable_writers(state);
    let running = if on_volume && !names.is_empty() {
        ctx.sys.processes_named(&names)?
    } else {
        Vec::new()
    };
    survey(ctx, mount, &running)
}

/// Who holds `mount`, `running` (builds eject waits for) first.
///
/// # Errors
/// When `lsof` or `ps` fails.
fn survey(ctx: &Ctx<'_>, mount: &Path, running: &[Proc]) -> Result<Survey> {
    let table = ctx.sys.process_table()?;
    let holders = ctx.sys.holders(mount)?;
    Ok(force::survey(ctx, &table, &holders, running))
}

/// What `lsof` finds on `mount`, and the survey of it, with `ps` run
/// first (see [`force::survey`]).
///
/// # Errors
/// When `lsof` or `ps` fails.
fn list_holders(ctx: &Ctx<'_>, mount: &Path) -> Result<(crate::sys::Holders, Survey)> {
    let table = ctx.sys.process_table()?;
    let holders = ctx.sys.holders(mount)?;
    let found = force::survey(ctx, &table, &holders, &[]);
    Ok((holders, found))
}

/// The holders a refusal names besides the processes it refuses for: only
/// a detail, so a failure to list them is logged and leaves none.
fn holders_at_refusal(ctx: &Ctx<'_>, mount: &Path, running: &[Proc]) -> Vec<Holding> {
    // Cancelled, the reply names nobody: no `lsof` and `ps` to wait for,
    // each allowed seconds, after the cancel.
    if ctx.sys.cancelled() {
        return Vec::new();
    }
    survey(ctx, mount, running).map_or_else(
        |e| {
            ctx.log(&format!(
                "eject could not list the holders of {}: {e}",
                mount.display()
            ));
            Vec::new()
        },
        |s| s.holders,
    )
}

/// How a forced stop ended.
pub(crate) enum Stop {
    /// What was listed was stopped, if anything was.
    Done,
    /// The person said no.
    Declined,
    /// These are never stopped.
    Protected(Vec<Proc>),
}

/// Stops what `found` lists as stoppable, once `confirm` agrees to the
/// list; nothing when it lists a holder that is never stopped. A list with
/// only processes working in the volume is asked about too: the volume is
/// then unmounted with force under them. One whose holders were all
/// agreed to before, each as it is listed now (to stop, or to leave
/// running), is not asked about again.
///
/// # Errors
/// When `ps` fails, or the confirmation cannot be read. What was signalled
/// before is recorded in `forced` all the same.
pub(crate) fn stop_holders(
    ctx: &Ctx<'_>,
    confirm: Confirm<'_>,
    found: &Survey,
    forced: &mut Detail,
    by: &str,
) -> Result<Stop> {
    let kept = found.protected();
    if !kept.is_empty() {
        ctx.log(&format!("{by} does not stop {}", describe_procs(&kept)));
        return Ok(Stop::Protected(kept));
    }
    let new = found
        .holders
        .iter()
        .any(|h| forced.confirmed.get(&(h.proc.pid, h.started_at)) != Some(&h.stoppable));
    if new {
        if !confirm(&found.holders)? {
            ctx.log(&format!("{by}: the list was not confirmed"));
            return Ok(Stop::Declined);
        }
        // The latest answer stands.
        forced.confirmed.extend(
            found
                .holders
                .iter()
                .map(|h| ((h.proc.pid, h.started_at), h.stoppable)),
        );
    }
    if found.targets().is_empty() {
        return Ok(Stop::Done);
    }
    let stopped = force::stop(ctx, found.targets(), by);
    if stopped.signalled {
        forced
            .followed
            .extend(stopped.followed.iter().map(|p| p.pid));
        forced.stopped.extend(found.targets().iter().cloned());
    }
    stopped.error.map_or(Ok(Stop::Done), Err)
}

/// How a forced stop after the flip left the volume.
enum Cleared {
    /// The person said no.
    Declined,
    /// Only these work in it, with nothing open there.
    Working(Vec<Proc>),
    /// Something still holds files there.
    Held(Eject),
}

/// Stops what holds files on `mount`, after the flip, once `confirm` agrees.
///
/// # Errors
/// When `lsof` or `ps` fails, or the confirmation cannot be read.
fn force_open(
    ctx: &Ctx<'_>,
    mount: &Path,
    confirm: Confirm<'_>,
    forced: &mut Detail,
) -> Result<Cleared> {
    let held = |procs, holders, forced: &Detail| {
        let mut detail = forced.clone();
        detail.holders = holders;
        Cleared::Held(Eject::Held(mount.to_path_buf(), procs, Left::Local, detail))
    };
    // What holds the volume is judged from `lsof` itself: the survey
    // leaves out a holder `ps` does not show, and the volume is unmounted
    // under none but working folders.
    let (listed, found) = list_holders(ctx, mount)?;
    // What outlived a stop before the flip gets no second one.
    let outlived: Vec<Proc> = listed
        .list
        .iter()
        .filter(|h| h.hold > Hold::Cwd && forced.followed.contains(&h.proc.pid))
        .map(|h| h.proc.clone())
        .collect();
    if !outlived.is_empty() {
        return Ok(held(outlived, found.holders, forced));
    }
    match stop_holders(ctx, confirm, &found, forced, FORCE)? {
        Stop::Declined => Ok(Cleared::Declined),
        Stop::Protected(kept) => Ok(held(kept, found.holders, forced)),
        // Cancelled during the stop, no `lsof` more: the eject ends there.
        Stop::Done if ctx.sys.cancelled() => Ok(Cleared::Declined),
        Stop::Done => {
            // Done means only working folders agreed to be left running hold
            // it now, whatever ended: a holder not on the list, or one that
            // outlived SIGKILL, keeps it.
            let (now, found) = list_holders(ctx, mount)?;
            // Told by pid and start: one `ps` does not show, or a pid reused
            // since the answer, is no process agreed to.
            let left_running = |pid| {
                found.holders.iter().any(|h| {
                    h.proc.pid == pid && forced.confirmed.get(&(pid, h.started_at)) == Some(&false)
                })
            };
            let still: Vec<Proc> = now
                .list
                .iter()
                .filter(|h| h.hold > Hold::Cwd || !left_running(h.proc.pid))
                .map(|h| h.proc.clone())
                .collect();
            if still.is_empty() {
                return Ok(Cleared::Working(
                    now.list.into_iter().map(|h| h.proc).collect(),
                ));
            }
            ctx.log(&format!(
                "eject refused: {} still hold the volume after eject --force",
                describe_procs(&still)
            ));
            Ok(held(still, found.holders, forced))
        }
    }
}

/// With the link off the volume: waits until `deadline` for open files,
/// then clears the flag and unmounts. With `force`, what still holds the
/// volume is stopped first, except processes that only work in it: the
/// unmount goes on with force under them. Leaves the link to the caller.
fn unmount_when_closed(
    ctx: &Ctx<'_>,
    mount: &Path,
    uuid: &str,
    on_volume: bool,
    deadline: SystemTime,
    force: Option<Confirm<'_>>,
    forced: &mut Detail,
) -> Result<Eject> {
    let mut open = loop {
        let open = ctx.sys.open_files_under(&[mount], &[], &[])?;
        // A cancelled command waits no longer, as at the deadline.
        if open.is_empty() || ctx.sys.now() >= deadline || ctx.sys.cancelled() {
            break open;
        }
        ctx.sys.sleep(POLL);
    };
    let mut working = Vec::new();
    // Cancelled, it stops nothing.
    if let (false, Some(confirm), false) = (open.is_empty(), force, ctx.sys.cancelled()) {
        match force_open(ctx, mount, confirm, forced)? {
            Cleared::Declined => {}
            Cleared::Held(e) => return Ok(e),
            Cleared::Working(w) => {
                working = w;
                open.clear();
            }
        }
    }
    if !open.is_empty() {
        ctx.log(&format!(
            "eject refused: open files by {}",
            describe_procs(&open)
        ));
        forced.holders = holders_at_refusal(ctx, mount, &[]);
        return Ok(Eject::Refused(
            mount.to_path_buf(),
            open,
            Left::Local,
            forced.clone(),
        ));
    }
    let cancelled = || Error::new("not ejected: cancelled before unmount");
    if ctx.sys.cancelled() {
        return Err(cancelled());
    }
    // An earlier eject's flag, which the start found the disk still in, may
    // be owed since: the disk may have been pulled and attached again while
    // files were open. Before the flag below is cleared: a flag cleared
    // here names its attachment or none, and none would come back at once.
    switch::settle_cleared_flag(ctx, mount, uuid)?;

    // A flag found while the link points elsewhere is from an unclean
    // disconnect whose recovery has not run yet; it must survive. So must
    // one that names another attachment of the disk, or records when a run
    // found one: it was detached and attached again before any run noticed,
    // and its recovery is owed too. An attachment that cannot be read keeps
    // it as well; that costs at most a needless recovery. So does one whose
    // writers eject stopped (below): the recovery on the next attach
    // removes what they left half written.
    let mut unflagged = false;
    if on_volume {
        let current = switch::recorded_attachment(ctx, mount)
            .is_some()
            .then(|| switch::attachment(ctx, mount));
        let owed = current
            .as_ref()
            .is_some_and(|c| switch::reattached_since_flag(ctx, mount, c.as_ref()) != Some(false));
        let flag = switch::dirty_flag(mount);
        if owed {
            // Eject may be the first to see the other attachment (a long
            // prune held the lock meanwhile): what it was found as must
            // bound the recovery, or writes made since end its window.
            switch::record_reattached(ctx, mount, current.flatten().as_ref());
            ctx.log(&format!(
                "eject keeps the dirty flag on {}: the disk was attached again since it was \
                 last seen in use, and it is recovered on the next attach",
                mount.display()
            ));
        } else if !forced.wrote() {
            match ctx.fs.read_to_string(&flag) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                text => {
                    unflag(ctx, mount, uuid, &text.unwrap_or_default())?;
                    unflagged = true;
                }
            }
        }
    }
    if forced.wrote() {
        // Set when the link was elsewhere: the writers held files from
        // before it moved.
        switch::mark_dirty(ctx, mount, uuid)?;
        ctx.log(&format!(
            "eject keeps the dirty flag on {}: it stopped {}, which wrote to it",
            mount.display(),
            describe_procs(&forced.writers())
        ));
    }
    ctx.sys.test_pause("before-unmount");
    if ctx.sys.cancelled() {
        // The volume stays attached: the flag this run cleared goes back
        // with the link. One an earlier eject saved stays as
        // `settle_cleared_flag` left it: put on the volume with the link
        // off it, it would start a needless recovery.
        let back = if unflagged {
            switch::put_back_cleared_flag(ctx, mount, uuid)
        } else {
            Ok(())
        };
        return Err(match back {
            Ok(()) => cancelled(),
            Err(e) => cancelled().with_note(e.message()),
        });
    }
    ctx.sys.unmount_volume(mount, !working.is_empty())?;
    crate::watch::WATCH.unmounted(mount);
    switch::drop_cleared_flag(ctx, uuid);
    if working.is_empty() {
        ctx.log(&format!("ejected {}", mount.display()));
    } else {
        ctx.log(&format!(
            "ejected {} with force: {} worked in it",
            mount.display(),
            describe_procs(&working)
        ));
    }
    forced.working = working;
    note_ejected(ctx, &forced.stopped);
    Ok(Eject::Ejected(mount.to_path_buf(), forced.clone()))
}

/// Removes the dirty flag on the volume `uuid` at `mount`, whose text is
/// `text`, once it is saved on the internal disk: should this process end
/// before the unmount (taken over, killed), the volume stays attached
/// without its flag, and a later run puts it back (see
/// [`switch::settle_cleared_flag`]). When it cannot be saved, or the file
/// holds another volume's flag, the flag stays: the next attach then
/// recovers a volume that was ejected cleanly.
///
/// # Errors
/// When the flag cannot be removed.
fn unflag(ctx: &Ctx<'_>, mount: &Path, uuid: &str, text: &str) -> Result<()> {
    let file = ctx.paths.cleared_flag();
    let saved = match switch::saved_flag(ctx, uuid) {
        switch::Saved::Other(other) => Err(format!(
            "it holds the flag of volume {other}, which an eject cleared before its unmount; \
             remove that file if volume {other} is gone for good"
        )),
        _ => ctx
            .fs
            .create_dir_all(&ctx.paths.state_dir())
            .and_then(|()| {
                ctx.fs
                    .write_atomic(&file, format!("{uuid}\n{text}").as_bytes())
            })
            .map_err(|e| e.to_string()),
    };
    if let Err(e) = saved {
        ctx.log(&format!(
            "eject keeps the dirty flag on {}, since it cannot be saved to {}: {e}",
            mount.display(),
            file.display()
        ));
        return Ok(());
    }
    let flag = switch::dirty_flag(mount);
    match ctx.fs.remove_file(&flag) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &flag, &e)),
        _ => Ok(()),
    }
}

/// Records the eject in the event file and shows it, for whoever started
/// the eject from a menu and does not see its output.
fn note_ejected(ctx: &Ctx<'_>, stopped: &[Target]) {
    crate::watch::guarded(|| note_ejected_now(ctx, stopped));
}

fn note_ejected_now(ctx: &Ctx<'_>, stopped: &[Target]) {
    let mut ev = Events::load(ctx.fs, &ctx.paths);
    let mut text = format!("{} is ejected", ctx.paths.volume_name());
    if !stopped.is_empty() {
        let names: Vec<Proc> = stopped.iter().map(|t| t.proc.clone()).collect();
        let _ = write!(text, " after stopping {}", describe_procs(&names));
        record_stopped(ctx, &mut ev, stopped);
    }
    text.push_str(": eject the disk in Finder and unplug it.");
    ev.record(events::secs(ctx.sys.now()), Kind::Ejected, text);
    ev.hang = None;
    ev.situation = Some("absent".to_owned());
    ev.notify(ctx);
    if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
        ctx.log(&format!("could not record the eject: {e}"));
    }
}

/// Notes in the event file what `eject --force` stopped, when the eject
/// did not finish: the record must not wait for a later one.
pub(crate) fn note_stopped(ctx: &Ctx<'_>, stopped: &[Target]) {
    if stopped.is_empty() {
        return;
    }
    crate::watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        record_stopped(ctx, &mut ev, stopped);
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!("could not record what was stopped: {e}"));
        }
    });
}

pub(crate) fn record_stopped(ctx: &Ctx<'_>, ev: &mut Events, stopped: &[Target]) {
    ev.stopped = Some(Json::obj([
        ("at", Json::Int(events::secs(ctx.sys.now()))),
        ("processes", targets_json(stopped)),
    ]));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::state::{Previous, Status, ToolRecord};
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

    struct World {
        dir: TempDir,
        sys: FakeSys,
        paths: Paths,
        state: State,
    }

    impl World {
        fn new() -> Self {
            Self::with_tools(&[])
        }
        fn with_tools(ids: &[&str]) -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            let mut state = State::new("devcache".into());
            for id in ids {
                state.tools.insert(
                    (*id).into(),
                    ToolRecord {
                        status: Status::Enabled,
                        var: String::new(),
                        previous: Previous::GoEnv { value: None },
                        enabled_at: None,
                    },
                );
            }
            Self {
                dir,
                sys,
                paths,
                state,
            }
        }
        fn ctx(&self) -> Ctx<'_> {
            Ctx {
                paths: self.paths.clone(),
                fs: &RealFs,
                sys: &self.sys,
                exe: PathBuf::from("/x"),
            }
        }
        fn mount(&self) -> PathBuf {
            self.dir.path().join("vol")
        }
        fn attach(&self) {
            std::fs::create_dir_all(self.mount()).unwrap();
            let v = Volume::Ready {
                mount: self.mount(),
                uuid: "U".into(),
            };
            switch::apply(&self.ctx(), &self.state, v, Duration::ZERO).unwrap();
        }
        fn link(&self) -> Option<PathBuf> {
            switch::current_link(&self.ctx()).unwrap()
        }
    }

    #[test]
    fn clean_eject_clears_the_flag_and_unmounts() {
        let w = World::new();
        w.attach();
        assert!(switch::dirty_flag(&w.mount()).exists());
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!switch::dirty_flag(&w.mount()).exists());
        assert_eq!(*w.sys.unmounted.borrow(), vec![w.mount()]);
        let json = e.to_json();
        assert_eq!(json.get("outcome").unwrap().as_str(), Some("ejected"));
        assert_eq!(json.get("code"), Some(&Json::Null));
        assert_eq!(json.get("holders").unwrap().as_array(), Some(&[][..]));
        assert_eq!(e.lines().len(), 2);
        let ev = Events::load(&RealFs, &w.paths);
        assert_eq!(ev.last(Kind::Ejected).unwrap().id, ev.next_id - 1);
        assert_eq!(ev.situation.as_deref(), Some("absent"));
        assert!(
            !w.paths.cleared_flag().exists(),
            "the unmount is seen through"
        );
        let shown = w.sys.notifications.borrow();
        assert!(
            shown.last().unwrap().1.contains("eject the disk in Finder"),
            "{shown:?}"
        );
    }

    #[test]
    fn an_eject_cut_off_before_its_unmount_leaves_a_record_of_the_flag() {
        let w = World::new();
        w.attach();
        let flag = switch::dirty_flag(&w.mount());
        let text = std::fs::read_to_string(&flag).unwrap();
        *w.sys.panic_at.borrow_mut() = Some("before-unmount");
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5))
        }));
        assert!(cut.is_err());
        assert!(!flag.exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let saved = std::fs::read_to_string(w.paths.cleared_flag()).unwrap();
        assert_eq!(saved, format!("U\n{text}"));
        // Ejected again, with the disk never gone: the record goes with the
        // unmount, and no flag is left for a recovery.
        *w.sys.panic_at.borrow_mut() = None;
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert!(!flag.exists());
        assert!(!w.paths.cleared_flag().exists());
    }

    #[test]
    fn a_disk_attached_again_while_eject_waits_gets_its_cleared_flag_back() {
        let w = World::new();
        w.attach();
        let flag = switch::dirty_flag(&w.mount());
        let text = std::fs::read_to_string(&flag).unwrap();
        // An earlier eject cut off before its unmount, then found the disk
        // still there; it was pulled and attached again while files were
        // open.
        *w.sys.panic_at.borrow_mut() = Some("before-unmount");
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5))
        }));
        assert!(cut.is_err());
        *w.sys.panic_at.borrow_mut() = None;
        w.sys.attachment.borrow_mut().as_mut().unwrap().since = 2;
        let deadline = w.sys.now.get() + Duration::from_secs(5);
        let e = unmount_when_closed(
            &w.ctx(),
            &w.mount(),
            "U",
            false,
            deadline,
            None,
            &mut Detail::default(),
        )
        .unwrap();
        assert!(e.succeeded());
        assert_eq!(std::fs::read_to_string(&flag).unwrap(), text);
        assert!(!w.paths.cleared_flag().exists());
    }

    #[test]
    fn an_eject_that_cannot_record_the_flag_keeps_it() {
        let w = World::new();
        w.attach();
        // A folder in the way of the file.
        std::fs::create_dir_all(w.paths.cleared_flag().join("x")).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert!(switch::dirty_flag(&w.mount()).exists());
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("eject keeps the dirty flag"), "{log}");
    }

    fn proc(pid: u32, name: &str) -> Proc {
        Proc {
            pid,
            name: name.into(),
        }
    }

    #[test]
    fn refuses_after_the_timeout_while_cargo_builds_and_leaves_the_link() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        let external = w.link();
        w.sys.procs.borrow_mut().push(proc(7, "cargo-nextest"));
        w.sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo-nextest");
        let start = w.sys.now.get();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert!(matches!(e, Eject::Busy(..)));
        // For Agent Watch: held by a running build, which has no path.
        let json = e.to_json();
        assert_eq!(json.get("code").unwrap().as_str(), Some("held"));
        let holders = json.get("holders").unwrap().as_array().unwrap();
        assert_eq!(holders.len(), 1);
        assert_eq!(holders[0].get("mode").unwrap().as_str(), Some("running"));
        assert_eq!(holders[0].get("path"), Some(&Json::Null));
        assert_eq!(holders[0].get("stoppable").unwrap().as_bool(), Some(true));
        assert!(w.sys.now.get() >= start + Duration::from_secs(3));
        assert!(!e.succeeded());
        assert_eq!(w.link(), external);
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert!(e.lines()[0].contains("cargo-nextest (7)"));
        assert_eq!(e.to_json().get("outcome").unwrap().as_str(), Some("busy"));
    }

    /// As `adapter cancel` leaves it for the fake process, 10.
    fn cancel(w: &World) {
        let mark = w.paths.cancel_mark(10, 1_000_010);
        std::fs::create_dir_all(w.paths.cancel_dir()).unwrap();
        std::fs::write(&mark, "").unwrap();
        crate::sys::Sys::cancel_on(&w.sys, mark);
    }

    #[test]
    fn a_cancelled_eject_waits_for_no_build_stops_none_and_moves_nothing() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        let external = w.link();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
        cancel(&w);
        let start = w.sys.now.get();
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(matches!(e, Eject::Busy(..)), "{e:?}");
        assert_eq!(w.sys.now.get(), start, "it did not wait");
        assert_eq!(w.sys.lsof_runs.get(), 0, "nobody is listed");
        assert_eq!(asked.get(), 0);
        assert!(w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), external);
        // With no build, it stops before the link moves.
        w.sys.procs.borrow_mut().clear();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3));
        assert!(e.unwrap_err().message().contains("cancelled"));
        assert_eq!(w.link(), external);
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn a_cancelled_eject_waits_for_no_open_file_and_points_back() {
        let w = World::new();
        w.attach();
        let external = w.link();
        go_writing(&w);
        let start = w.sys.now.get();
        // Asked once the link is local, before the second look at the
        // files: the wait for them ends then.
        let asked = std::cell::Cell::new(0);
        w.sys.cancel_from.set(Some(3));
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(
            matches!(e, Eject::Refused(_, _, Left::Volume(_), _)),
            "{e:?}"
        );
        // The two looks at the open files, and no list of holders.
        assert_eq!(w.sys.lsof_runs.get(), 2);
        assert!(w.sys.now.get() < start + Duration::from_secs(3));
        assert_eq!(asked.get(), 0);
        assert!(w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), external);
    }

    #[test]
    fn a_cancel_during_a_stop_lists_nobody_after_it() {
        // After the flip: no `lsof` once the stop ends.
        let w = World::new();
        w.attach();
        go_writing(&w);
        w.sys.cancel_at_signal.set(true);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(!e.succeeded(), "{e:?}");
        assert_eq!(w.sys.lsof_at_cancel.get(), Some(w.sys.lsof_runs.get()));
        assert!(w.sys.unmounted.borrow().is_empty());
        // Before the flip: no look for builds once the stop ends.
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        w.sys.cancel_at_signal.set(true);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(matches!(e, Eject::Busy(..)), "{e:?}");
        assert_eq!(w.sys.lsof_at_cancel.get(), Some(w.sys.lsof_runs.get()));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
    }

    #[test]
    fn cancellation_during_confirmation_sends_no_first_signal() {
        let w = World::new();
        w.attach();
        go_writing(&w);
        let external = w.link();
        let confirm = |_: &[Holding]| {
            cancel(&w);
            Ok(true)
        };
        let _ = eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::ZERO,
            Some(&confirm),
        );
        assert!(w.sys.signals.borrow().is_empty());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), external);
    }

    #[test]
    fn cancellation_after_the_last_writer_closes_prevents_unmount() {
        let w = World::new();
        w.attach();
        go_writing(&w);
        let external = w.link();
        w.sys.open_for_calls.set(1);
        w.sys.cancel_from.set(Some(3));
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3));
        assert!(result.unwrap_err().message().contains("cancelled"));
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), external);
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn cancellation_just_before_unmount_restores_the_cleared_flag() {
        let w = World::new();
        w.attach();
        let external = w.link();
        // The link moved and the dirty flag was saved for unmount.
        w.sys.cancel_from.set(Some(4));
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        assert!(result.unwrap_err().message().contains("cancelled"));
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), external);
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(!w.paths.cleared_flag().exists());
    }

    #[test]
    fn cancellation_before_the_flag_is_cleared_leaves_it_untouched() {
        use std::os::unix::fs::MetadataExt as _;
        let w = World::new();
        w.attach();
        let flag = switch::dirty_flag(&w.mount());
        let inode = std::fs::metadata(&flag).unwrap().ino();
        // Asked once the link is local, before the flag is looked at.
        w.sys.cancel_from.set(Some(3));
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        assert!(result.unwrap_err().message().contains("cancelled"));
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(std::fs::metadata(&flag).unwrap().ino(), inode);
        assert!(!w.paths.cleared_flag().exists());
    }

    #[test]
    fn cancellation_just_before_unmount_keeps_an_earlier_saved_flag_saved() {
        let w = World::new();
        w.attach();
        let flag = switch::dirty_flag(&w.mount());
        // An earlier eject cut off before its unmount: the link is local,
        // the flag saved, and the disk never left.
        *w.sys.panic_at.borrow_mut() = Some("before-unmount");
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO)
        }));
        assert!(cut.is_err());
        *w.sys.panic_at.borrow_mut() = None;
        let saved = std::fs::read_to_string(w.paths.cleared_flag()).unwrap();
        w.sys.cancel_looks.set(0);
        // The last look before the unmount.
        w.sys.cancel_from.set(Some(4));
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        assert!(result.unwrap_err().message().contains("cancelled"));
        assert_eq!(w.sys.cancel_looks.get(), 4);
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!flag.exists(), "no recovery is started");
        assert_eq!(
            std::fs::read_to_string(w.paths.cleared_flag()).unwrap(),
            saved
        );
    }

    #[test]
    fn a_tool_being_disabled_still_holds_eject() {
        let mut w = World::with_tools(&["cargo-build"]);
        w.state.tools.get_mut("cargo-build").unwrap().status = Status::Restoring;
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Busy(..)));
    }

    #[test]
    fn waits_for_a_cargo_build_that_ends() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "rustc"));
        w.sys.procs_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(10)).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn go_builds_and_tools_not_set_up_do_not_hold_eject() {
        // Go's caches are content-addressed; cargo-build is not set up.
        let w = World::with_tools(&["go-build", "go-mod"]);
        w.attach();
        w.sys
            .procs
            .borrow_mut()
            .extend([proc(1, "go"), proc(2, "cargo")]);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
    }

    #[test]
    fn eject_with_the_link_already_local_ignores_builds_and_keeps_an_owed_flag() {
        // A switch waits for a build after an unclean disconnect: the link is
        // local and the volume still carries the flag recovery needs.
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        assert!(switch::dirty_flag(&w.mount()).exists());
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn keeps_the_flag_of_a_disk_attached_again_unnoticed() {
        // The disk was pulled and put back before any run noticed, then
        // ejected: its recovery is still owed.
        let w = World::new();
        w.attach();
        let first = w.sys.attachment.borrow().clone().unwrap();
        *w.sys.attachment.borrow_mut() = Some(crate::sys::Attachment {
            since: first.since + 60,
            ..first.clone()
        });
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let flag = std::fs::read_to_string(switch::dirty_flag(&w.mount())).unwrap();
        assert!(flag.contains(&first.id()), "{flag}");
        // Eject was the first to see the other attachment, so it records
        // when that was made: a later attach must not bound the recovery.
        let reattached = format!("reattached {}", first.since + 60);
        assert!(flag.contains(&reattached), "{flag}");
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("eject keeps the dirty flag"), "{log}");
        // Attached once more and ejected again: the first time stays.
        w.attach();
        std::fs::write(switch::dirty_flag(&w.mount()), &flag).unwrap();
        *w.sys.attachment.borrow_mut() = Some(crate::sys::Attachment {
            since: first.since + 600,
            ..first
        });
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(
            std::fs::read_to_string(switch::dirty_flag(&w.mount())).unwrap(),
            flag
        );
        // So does one whose attachment cannot be read, with nothing to add.
        let w = World::new();
        w.attach();
        *w.sys.attachment.borrow_mut() = None;
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        let kept = std::fs::read_to_string(switch::dirty_flag(&w.mount())).unwrap();
        assert!(!kept.contains("reattached"), "{kept}");
        // A flag from an older version, without an attachment, is cleared.
        let w = World::new();
        w.attach();
        std::fs::write(switch::dirty_flag(&w.mount()), "in use since 1; x\n").unwrap();
        *w.sys.attachment.borrow_mut() = None;
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert!(!switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn waits_for_files_that_close() {
        let w = World::new();
        w.attach();
        w.sys.open.borrow_mut().push((
            w.mount().join("dev-cache/go-build/x"),
            Proc {
                pid: 3,
                name: "go".into(),
            },
        ));
        w.sys.open_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
    }

    #[test]
    fn a_refusal_that_points_back_names_the_go_commands_that_ran_across_both_moves() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        let file = w.mount().join("dev-cache/go-build/x");
        w.sys.open.borrow_mut().push((file, proc(3, "go")));
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        // This one failed when the link left the volume, and ended: only
        // the look before that move saw it.
        w.sys.run_proc(4, 1, "/usr/local/go/bin/go");
        let reads = w.sys.table_reads.get();
        w.sys
            .table_changes
            .borrow_mut()
            .push((reads + 2, crate::testutil::TableChange::End(4)));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        let Eject::Refused(_, _, Left::Volume(Some(c)), _) = &e else {
            panic!("{e:?}")
        };
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        let named: Vec<u32> = c.ran.iter().map(|p| p.pid).collect();
        assert_eq!(named, vec![3, 4]);
        assert!(c.left_at.is_some_and(|l| l <= c.at));
        assert_eq!(c.at, switch::flipped_at(&w.ctx()).unwrap());
        let clock = c.clock.clone().unwrap();
        assert!(
            e.lines()
                .iter()
                .any(|l| l.starts_with(&format!(
                    "~/dev-cache moved back onto the volume at {clock}, "
                )) && l.contains("while these Go commands ran: go (3), go (4)")),
            "{:?}",
            e.lines()
        );
        let json = e.to_json();
        assert_eq!(json.get("crossed"), Some(&c.to_json()));
        // Kept for `status`, as a switch keeps its record.
        let ev = Events::load(&RealFs, &w.paths);
        assert_eq!(ev.crossed, Some(c.to_json()));
    }

    #[test]
    fn a_cargo_build_the_look_before_pointing_back_finds_keeps_the_link_local() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        let file = w.mount().join("dev-cache/go-build/x");
        w.sys.open.borrow_mut().push((file, proc(3, "go")));
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        // Unseen by the waits for builds before both moves and by the look
        // before the first: it started after the wait before pointing back.
        w.sys.procs_start_after.set(3);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(
            matches!(&e, Eject::Refused(_, _, Left::Building(b), _) if b == &vec![proc(7, "cargo")]),
            "{e:?}"
        );
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn a_cargo_build_the_look_before_leaving_the_volume_finds_refuses_the_eject() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        // Started after the wait for builds read `ps`.
        w.sys.procs_start_after.set(1);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(
            matches!(&e, Eject::Busy(_, b, _) if b == &vec![proc(7, "cargo")]),
            "{e:?}"
        );
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
    }

    #[test]
    fn a_stop_is_recorded_when_the_look_right_before_leaving_the_volume_fails() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        cargo_building(&w);
        // The waits for builds work, before the stop and after it; the look
        // right before the flip fails.
        *w.sys.procs_error.borrow_mut() = Some((5, "ps failed".into()));
        let asked = std::cell::Cell::new(0);
        let confirm = yes_to_all(&asked);
        let err = eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(&confirm),
        )
        .unwrap_err();
        assert!(err.message().contains("ps failed"), "{err}");
        assert_eq!(
            *w.sys.signals.borrow(),
            vec![(7, crate::sys::Signal::Int), (8, crate::sys::Signal::Int)]
        );
        // Before the flip: the link and its flag stay on the volume, and
        // the stop is recorded.
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(Events::load(&RealFs, &w.paths).stopped.is_some());
    }

    #[test]
    fn a_stop_is_recorded_when_the_local_folder_cannot_be_made() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        cargo_building(&w);
        // A file where the local folder goes.
        let local = w.paths.local_target();
        if local.exists() {
            std::fs::remove_dir_all(&local).unwrap();
        }
        std::fs::write(&local, "").unwrap();
        let asked = std::cell::Cell::new(0);
        let confirm = yes_to_all(&asked);
        let err = eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(&confirm),
        );
        assert!(err.is_err(), "{err:?}");
        assert!(!w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(Events::load(&RealFs, &w.paths).stopped.is_some());
    }

    #[test]
    fn a_failing_lsof_names_the_go_commands_in_its_error() {
        // Eject ends in that error: the move back is told in it and kept
        // for `status`; its JSON holds only the error.
        let w = World::with_tools(&["go-build"]);
        w.attach();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        *w.sys.open_error.borrow_mut() = Some("lsof: cannot run".into());
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().contains("lsof: cannot run"), "{err}");
        assert!(
            err.message()
                .contains("~/dev-cache moved back onto the volume at ")
                && err
                    .message()
                    .contains("while these Go commands ran: go (3)"),
            "{err}"
        );
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        let crossed = Events::load(&RealFs, &w.paths).crossed.unwrap();
        assert_eq!(switch::Crossed::from_json(&crossed).unwrap().ran[0].pid, 3);
    }

    #[test]
    fn a_failed_look_on_either_side_of_the_moves_fails_the_eject_where_it_stands() {
        // The look right before leaving the volume: the link stays on it.
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        go_writing(&w);
        *w.sys.procs_error.borrow_mut() = Some((1, "ps failed".into()));
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().contains("ps failed"), "{err}");
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        // The look right before pointing back: the link stays local, with
        // the flag set again for the volume still in use.
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        go_writing(&w);
        *w.sys.procs_error.borrow_mut() = Some((3, "ps failed".into()));
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(
            err.message()
                .contains("~/dev-cache could not be pointed back to the volume: ps failed"),
            "{err}"
        );
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(Events::load(&RealFs, &w.paths).crossed.is_none());
    }

    #[test]
    fn refuses_with_open_files_and_points_back() {
        let w = World::new();
        w.attach();
        let file = w.mount().join("dev-cache/go-build/x");
        w.sys.open.borrow_mut().push((file.clone(), proc(3, "go")));
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        let Eject::Refused(_, open, Left::Volume(_), detail) = &e else {
            panic!("{e:?}")
        };
        assert_eq!(open, &vec![proc(3, "go")]);
        assert!(detail.stopped.is_empty() && detail.working.is_empty());
        // For Agent Watch: `refused` with code `held` and its holders.
        let json = e.to_json();
        assert_eq!(json.get("outcome").unwrap().as_str(), Some("refused"));
        assert_eq!(json.get("code").unwrap().as_str(), Some("held"));
        let holder = &json.get("holders").unwrap().as_array().unwrap()[0];
        assert_eq!(holder.get("pid").unwrap().as_i64(), Some(3));
        assert_eq!(holder.get("started_at").unwrap().as_i64(), Some(1_000_003));
        assert_eq!(holder.get("name").unwrap().as_str(), Some("go"));
        assert_eq!(holder.get("mode").unwrap().as_str(), Some("write"));
        assert_eq!(
            holder.get("path").unwrap().as_str(),
            Some(file.display().to_string().as_str())
        );
        assert_eq!(holder.get("stoppable").unwrap().as_bool(), Some(true));
        // One that ended before `ps` ran is not listed.
        w.sys.table.borrow_mut().retain(|p| p.pid != 3);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(&e, Eject::Refused(_, open, ..) if open.len() == 1));
        assert!(e.detail().holders.is_empty());
        // The list is a detail: when `ps` fails, the refusal stands without it.
        *w.sys.table_error.borrow_mut() = Some("ps failed".into());
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(&e, Eject::Refused(_, open, ..) if open.len() == 1));
        assert!(e.detail().holders.is_empty());
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("could not list the holders"), "{log}");
        assert!(!e.succeeded());
        assert!(e.lines()[0].contains("go (3)"));
        assert_eq!(
            e.to_json()
                .get("open_by")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn failed_unmount_restores_the_link_and_flag() {
        let w = World::new();
        w.attach();
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().contains("busy"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_failing_lsof_points_the_link_back() {
        let w = World::new();
        w.attach();
        *w.sys.open_error.borrow_mut() = Some("lsof: cannot run".into());
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().contains("lsof"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn a_flag_that_cannot_be_removed_points_the_link_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        w.attach();
        let lock = |mode| {
            std::fs::set_permissions(w.mount(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        lock(0o755);
        assert!(result.unwrap_err().message().starts_with("remove"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn a_failed_restore_is_added_to_the_unmount_error() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        w.attach();
        // No flag to remove, and none can be written back.
        std::fs::remove_file(switch::dirty_flag(&w.mount())).unwrap();
        let lock = |mode| {
            std::fs::set_permissions(w.mount(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        lock(0o755);
        let err = result.unwrap_err();
        assert!(
            err.message()
                .starts_with("Resource busy; ~/dev-cache could not be pointed back")
        );
        assert_eq!(err.exit_code(), 1);
        // Without a flag the volume must not be used again: the link stays local.
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    /// An editor keeps a file open on the volume, so eject is refused.
    fn hold_a_file(w: &World) {
        w.sys
            .open
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-build/x"), proc(3, "vim")));
    }

    #[test]
    fn a_build_that_starts_during_the_wait_keeps_the_link_local() {
        // No build when eject starts; one starts in the local folder once
        // the link points there, and outlasts the wait.
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        hold_a_file(&w);
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.procs_start_after.set(1);
        let start = w.sys.now.get();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert!(!e.succeeded());
        // It waited a second timeout for the build before giving up.
        assert!(w.sys.now.get() >= start + Duration::from_secs(6));
        assert_eq!(w.link(), Some(w.paths.local_target()));
        // vim still holds a file on the volume: were the disk pulled now,
        // the flag must bring a recovery on reattach.
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(
            e,
            Eject::Refused(
                w.mount(),
                vec![proc(3, "vim")],
                Left::Building(vec![proc(7, "cargo")]),
                Detail::default()
            )
        );
        let json = e.to_json();
        assert_eq!(json.get("link").unwrap().as_str(), Some("local"));
        assert_eq!(json.get("building").unwrap().as_array().unwrap().len(), 1);
        let lines = e.lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("stays on the local folder") && lines[1].contains("cargo (7)"));

        // Once the build ends, the LaunchAgent's switch recovers the volume
        // and moves back.
        w.sys.procs.borrow_mut().clear();
        w.sys.open.borrow_mut().clear();
        let ready = Volume::Ready {
            mount: w.mount(),
            uuid: "U".into(),
        };
        let s = switch::apply(&w.ctx(), &w.state, ready, Duration::ZERO).unwrap();
        assert_eq!(s.outcome, switch::Outcome::Flipped);
        assert!(s.recovery.is_some());
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_volume_gone_before_pointing_back_leaves_the_link_local() {
        let w = World::new();
        w.attach();
        hold_a_file(&w);
        std::fs::remove_dir_all(w.mount()).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Refused(_, _, Left::Gone, _)));
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(e.lines()[1].contains("disappeared"));
        assert_eq!(e.to_json().get("link").unwrap().as_str(), Some("local"));
    }

    #[test]
    fn waits_for_a_build_that_started_during_the_wait_before_pointing_back() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        hold_a_file(&w);
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.procs_start_after.set(1);
        w.sys.procs_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert!(!e.succeeded());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(e.lines().len(), 1);
        assert_eq!(e.to_json().get("link").unwrap().as_str(), Some("volume"));
    }

    #[test]
    fn a_failed_unmount_with_a_build_running_leaves_the_link_local() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        w.sys.procs.borrow_mut().push(proc(7, "rustc"));
        w.sys.procs_start_after.set(1);
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().starts_with("Resource busy; "), "{err}");
        assert!(err.message().contains("rustc (7)"), "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        // lsof saw nothing, yet the unmount was refused: something still
        // holds the volume, so the flag stays.
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_volume_pulled_while_eject_waits_for_builds_flips_local_at_once() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        std::fs::remove_dir_all(w.mount()).unwrap();
        let start = w.sys.now.get();
        let err =
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(30)).unwrap_err();
        assert!(err.message().contains("disappeared"), "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(w.sys.now.get() < start + Duration::from_secs(30));
    }

    #[test]
    fn a_refusal_that_cannot_point_back_says_both() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        w.attach();
        hold_a_file(&w);
        // No flag, and none can be written back.
        std::fs::remove_file(switch::dirty_flag(&w.mount())).unwrap();
        let lock = |mode| {
            std::fs::set_permissions(w.mount(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        lock(0o755);
        let err = result.unwrap_err();
        assert!(err.message().starts_with("not ejected: "), "{err}");
        assert!(err.message().contains("vim (3)"), "{err}");
        assert!(err.message().contains("could not be pointed back"), "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn eject_while_already_local_stays_local() {
        let w = World::new();
        std::fs::create_dir_all(w.mount()).unwrap();
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn run_needs_a_ready_volume() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let err = run(&w.ctx(), Duration::ZERO, None).unwrap_err();
        assert!(err.message().contains("nothing to eject"));
    }

    /// Confirms every list, counting the lists.
    fn yes_to_all(asked: &std::cell::Cell<usize>) -> impl Fn(&[Holding]) -> Result<bool> + '_ {
        move |_| {
            asked.set(asked.get() + 1);
            Ok(true)
        }
    }

    fn forced_eject(w: &World, confirm: Confirm<'_>) -> Eject {
        eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(confirm),
        )
        .unwrap()
    }

    /// go (3), in a terminal, writing in the volume.
    fn go_writing(w: &World) {
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        w.sys
            .open
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-build/x"), proc(3, "go")));
        w.sys
            .cwds
            .borrow_mut()
            .insert(3, PathBuf::from("/Users/me/proj"));
    }

    #[test]
    fn force_stops_a_writer_keeps_the_flag_and_records_it() {
        let w = World::new();
        w.attach();
        go_writing(&w);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(e.succeeded(), "{e:?}");
        assert_eq!(asked.get(), 1);
        assert_eq!(*w.sys.signals.borrow(), vec![(3, crate::sys::Signal::Int)]);
        assert!(w.sys.forced.borrow().is_empty(), "nothing left in it");
        assert!(switch::dirty_flag(&w.mount()).exists(), "the flag stays");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let lines = e.lines();
        assert!(
            lines[1].contains("stopped: go (3) in /Users/me/proj, writing"),
            "{lines:?}"
        );
        assert!(lines[2].contains("keeps its dirty flag"), "{lines:?}");
        let json = e.to_json();
        assert_eq!(json.get("stopped").unwrap().as_array().unwrap().len(), 1);
        assert_eq!(json.get("forced_unmount").unwrap().as_bool(), Some(false));
        let ev = Events::load(&RealFs, &w.paths);
        let stopped = ev.stopped.as_ref().unwrap();
        assert!(stopped.get("at").is_some());
        let first = &stopped.get("processes").unwrap().as_array().unwrap()[0];
        assert_eq!(first.get("name").unwrap().as_str(), Some("go"));
        assert_eq!(
            first.get("folder").unwrap().as_str(),
            Some("/Users/me/proj")
        );
        let text = &ev.last(Kind::Ejected).unwrap().text;
        assert!(
            text.contains("is ejected after stopping go (3): eject"),
            "{text}"
        );
        // The record survives a save by a dev-cache that never reads it.
        let again = Events::load(&RealFs, &w.paths);
        again.save(&RealFs, &w.paths).unwrap();
        assert_eq!(Events::load(&RealFs, &w.paths).stopped, ev.stopped);
    }

    #[test]
    fn force_leaves_processes_working_in_the_volume_and_unmounts_under_them() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // The forced unmount is asked about, even with nothing to stop.
        let no = |h: &[Holding]| {
            assert_eq!(h.len(), 1);
            assert!(!h[0].stoppable);
            Ok(false)
        };
        let e = forced_eject(&w, &no);
        assert!(matches!(e, Eject::Refused(..)), "{e:?}");
        assert!(w.sys.forced.borrow().is_empty());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(e.succeeded(), "{e:?}");
        assert_eq!(asked.get(), 1);
        assert!(w.sys.signals.borrow().is_empty());
        assert_eq!(*w.sys.forced.borrow(), vec![w.mount()]);
        assert!(!switch::dirty_flag(&w.mount()).exists(), "nobody wrote");
        assert_eq!(e.detail().working, vec![proc(4, "zsh")]);
        assert!(
            e.lines()[1].contains("unmounted with force: zsh (4)"),
            "{e:?}"
        );
        assert_eq!(
            e.to_json().get("forced_unmount").unwrap().as_bool(),
            Some(true)
        );
        // Nothing was stopped: no record.
        assert!(Events::load(&RealFs, &w.paths).stopped.is_none());
    }

    #[test]
    fn a_process_that_starts_working_in_the_volume_after_the_list_keeps_it() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys.run_proc(5, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // A second shell cd's into the volume once the list is agreed to.
        let yes = |_: &[Holding]| {
            w.sys
                .working
                .borrow_mut()
                .push((w.mount().join("dev-cache/go-build"), proc(5, "zsh")));
            Ok(true)
        };
        let e = forced_eject(&w, &yes);
        assert!(
            matches!(&e, Eject::Held(_, kept, Left::Volume(_), _) if kept == &vec![proc(5, "zsh")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
        assert!(e.lines()[0].contains("unmounts under no process it did not list"));
    }

    #[test]
    fn a_stop_cut_short_by_ps_is_recorded_and_keeps_the_flag() {
        let w = World::new();
        w.attach();
        go_writing(&w);
        w.sys.ends_at.borrow_mut().insert(3, None);
        w.sys.ps_fails_after_a_signal.set(true);
        let asked = std::cell::Cell::new(0);
        let confirm = yes_to_all(&asked);
        let err = eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(&confirm),
        )
        .unwrap_err();
        assert!(err.message().contains("ps failed"), "{err}");
        assert_eq!(*w.sys.signals.borrow(), vec![(3, crate::sys::Signal::Int)]);
        // The writer got SIGINT: the flag stays, the link local, and the
        // stop is recorded.
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let stopped = Events::load(&RealFs, &w.paths).stopped.unwrap();
        assert_eq!(
            stopped.get("processes").unwrap().as_array().unwrap().len(),
            1
        );
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn a_stop_of_a_build_cut_short_by_ps_is_recorded() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        w.sys.ends_at.borrow_mut().insert(7, None);
        w.sys.ps_fails_after_a_signal.set(true);
        let asked = std::cell::Cell::new(0);
        let confirm = yes_to_all(&asked);
        let err = eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(&confirm),
        )
        .unwrap_err();
        assert!(err.message().contains("ps failed"), "{err}");
        // Before the flip: the link and its flag stay on the volume.
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(Events::load(&RealFs, &w.paths).stopped.is_some());
    }

    #[test]
    fn a_process_agreed_to_be_left_running_is_asked_about_before_it_is_stopped() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // The shell, listed to be left running, opens a file during the
        // build's stop: after the flip it is a reader, to be stopped.
        let asked = std::cell::Cell::new(0);
        let confirm = |h: &[Holding]| {
            asked.set(asked.get() + 1);
            if asked.get() == 1 {
                assert!(h.iter().any(|h| h.proc.pid == 4 && !h.stoppable));
                w.sys
                    .open_reading
                    .borrow_mut()
                    .push((w.mount().join("dev-cache/go-mod/x"), proc(4, "zsh")));
            } else {
                assert!(h.iter().any(|h| h.proc.pid == 4 && h.stoppable));
            }
            Ok(true)
        };
        let e = forced_eject(&w, &confirm);
        assert!(e.succeeded(), "{e:?}");
        assert_eq!(asked.get(), 2, "asked again before it is stopped");
        assert!(
            w.sys
                .signals
                .borrow()
                .contains(&(4, crate::sys::Signal::Int))
        );
    }

    /// A Cargo build, and a shell (4) working in the volume.
    fn building_beside_a_shell(w: &World) {
        cargo_building(w);
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
    }

    #[test]
    fn a_list_unchanged_since_the_answer_is_not_asked_about_again() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        building_beside_a_shell(&w);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(e.succeeded(), "{e:?}");
        // Asked once, before the flip: the shell left after it is the one
        // agreed to then.
        assert_eq!(asked.get(), 1);
        assert_eq!(*w.sys.forced.borrow(), vec![w.mount()]);
        assert_eq!(e.detail().working, vec![proc(4, "zsh")]);
    }

    #[test]
    fn the_latest_answer_about_a_process_stands() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        building_beside_a_shell(&w);
        // Agreed to be left running, then, as a reader after the flip, to be
        // stopped: it closes its file and outlives every signal, in the
        // volume.
        w.sys.ends_at.borrow_mut().insert(4, None);
        let asked = std::cell::Cell::new(0);
        let confirm = |_: &[Holding]| {
            asked.set(asked.get() + 1);
            let file = w.mount().join("dev-cache/go-mod/x");
            if asked.get() == 1 {
                w.sys.open_reading.borrow_mut().push((file, proc(4, "zsh")));
            } else {
                w.sys.open_reading.borrow_mut().clear();
            }
            Ok(true)
        };
        let e = forced_eject(&w, &confirm);
        assert_eq!(asked.get(), 2);
        assert!(
            matches!(&e, Eject::Held(_, kept, _, _) if kept == &vec![proc(4, "zsh")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
    }

    #[test]
    fn a_pid_reused_after_the_answer_is_no_process_agreed_to() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // The shell agreed to ends, and another process gets its pid.
        let yes = |_: &[Holding]| {
            for p in w.sys.table.borrow_mut().iter_mut().filter(|p| p.pid == 4) {
                p.started_at += 60;
            }
            Ok(true)
        };
        let e = forced_eject(&w, &yes);
        assert!(
            matches!(&e, Eject::Held(_, kept, _, _) if kept == &vec![proc(4, "zsh")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
    }

    #[test]
    fn one_agreed_to_be_stopped_that_lives_on_in_the_volume_keeps_it() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(5, 1, "/usr/bin/vim");
        w.sys
            .open_reading
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod/x"), proc(5, "vim")));
        // vim closes its file but outlives every signal, in the volume.
        w.sys.ends_at.borrow_mut().insert(5, None);
        let yes = |_: &[Holding]| {
            w.sys.open_reading.borrow_mut().clear();
            w.sys
                .working
                .borrow_mut()
                .push((w.mount().join("dev-cache/go-mod"), proc(5, "vim")));
            Ok(true)
        };
        let e = forced_eject(&w, &yes);
        assert!(
            matches!(&e, Eject::Held(_, kept, _, _) if kept == &vec![proc(5, "vim")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
    }

    #[test]
    fn a_holder_ps_does_not_show_keeps_the_volume_from_a_forced_unmount() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // lsof lists it, ps does not: nothing to stop, and no unmount under it.
        w.sys
            .open_reading
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod/x"), proc(6, "ghost")));
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(
            matches!(&e, Eject::Held(_, kept, Left::Volume(_), _) if kept == &vec![proc(6, "ghost")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert!(w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
    }

    #[test]
    fn force_clears_the_flag_after_stopping_only_readers() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(5, 1, "/usr/local/bin/gopls");
        w.sys
            .open_reading
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod/x"), proc(5, "gopls")));
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(e.succeeded(), "{e:?}");
        assert_eq!(*w.sys.signals.borrow(), vec![(5, crate::sys::Signal::Int)]);
        assert!(!switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_declined_force_refuses_as_without_it() {
        let w = World::new();
        w.attach();
        go_writing(&w);
        let no = |_: &[Holding]| Ok(false);
        let e = forced_eject(&w, &no);
        assert!(
            matches!(e, Eject::Refused(_, _, Left::Volume(_), _)),
            "{e:?}"
        );
        assert!(w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
    }

    #[test]
    fn force_never_stops_another_users_process() {
        let w = World::new();
        w.attach();
        go_writing(&w);
        w.sys.table.borrow_mut().last_mut().unwrap().uid = 0;
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        let Eject::Held(_, kept, Left::Volume(_), detail) = &e else {
            panic!("{e:?}")
        };
        assert_eq!(kept, &vec![proc(3, "go")]);
        assert!(detail.stopped.is_empty());
        assert_eq!(detail.holders.len(), 1);
        let h = &detail.holders[0];
        assert_eq!((h.mode, h.stoppable), (force::Mode::Write, false));
        assert_eq!(asked.get(), 0);
        assert!(w.sys.signals.borrow().is_empty());
        assert!(e.lines()[0].contains("does not stop"), "{e:?}");
        let json = e.to_json();
        assert_eq!(json.get("outcome").unwrap().as_str(), Some("refused"));
        assert_eq!(
            json.get("not_stopped").unwrap().as_array().unwrap().len(),
            1
        );
    }

    #[test]
    fn a_writer_that_outlives_sigkill_leaves_the_link_local_for_a_recovery() {
        let w = World::new();
        // The recovery compares the clock with real file times.
        w.sys.now.set(SystemTime::now());
        w.attach();
        go_writing(&w);
        w.sys.ends_at.borrow_mut().insert(3, None);
        let written = w.mount().join("dev-cache/go-build/half");
        std::fs::create_dir_all(written.parent().unwrap()).unwrap();
        std::fs::write(&written, "x").unwrap();
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        let Eject::Held(_, held, Left::Recovering(writers), forced) = &e else {
            panic!("{e:?}")
        };
        assert_eq!(held, &vec![proc(3, "go")]);
        assert_eq!(writers, &vec![proc(3, "go")]);
        assert_eq!(forced.stopped.len(), 1);
        assert_eq!(w.sys.signals.borrow().len(), 3);
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(
            e.lines()
                .iter()
                .any(|l| l.contains("recovers what they left")),
            "{e:?}"
        );
        assert!(Events::load(&RealFs, &w.paths).stopped.is_some());
        // Once it ends, the next switch recovers what it left and moves
        // the link back.
        w.sys.table.borrow_mut().retain(|p| p.pid != 3);
        w.sys.open.borrow_mut().clear();
        let v = Volume::Ready {
            mount: w.mount(),
            uuid: "U".into(),
        };
        let s = switch::apply(&w.ctx(), &w.state, v, Duration::ZERO).unwrap();
        assert!(s.recovery.is_some(), "{s:?}");
        assert!(
            !written.exists(),
            "a file written before the stop is recovered"
        );
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
    }

    #[test]
    fn writers_stopped_while_the_link_was_local_flag_the_volume() {
        let w = World::new();
        std::fs::create_dir_all(w.mount()).unwrap();
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        assert!(!switch::dirty_flag(&w.mount()).exists());
        go_writing(&w);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(e.succeeded(), "{e:?}");
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    /// cargo (7) runs a build in the volume, with rustc (8) writing there.
    fn cargo_building(w: &World) {
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
        w.sys
            .run_proc(8, 7, "/Users/me/.rustup/toolchains/x/bin/rustc");
        w.sys
            .open
            .borrow_mut()
            .push((w.mount().join("dev-cache/cargo-build/x"), proc(8, "rustc")));
    }

    #[test]
    fn force_stops_a_running_build_with_its_compiler_in_one_list() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(e.succeeded(), "{e:?}");
        assert_eq!(asked.get(), 1);
        let signals = w.sys.signals.borrow().clone();
        assert_eq!(
            signals,
            vec![(7, crate::sys::Signal::Int), (8, crate::sys::Signal::Int)]
        );
        assert_eq!(e.detail().stopped[0].proc, proc(7, "cargo"));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn a_build_that_outlives_force_keeps_the_eject_busy_and_is_recorded() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        w.sys.ends_at.borrow_mut().insert(7, None);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(matches!(e, Eject::Busy(..)), "{e:?}");
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        let json = e.to_json();
        assert_eq!(json.get("stopped").unwrap().as_array().unwrap().len(), 1);
        assert!(
            e.lines()
                .iter()
                .any(|l| l.starts_with("stopped: cargo (7)")),
            "{e:?}"
        );
        assert!(Events::load(&RealFs, &w.paths).stopped.is_some());
    }

    #[test]
    fn what_outlives_a_stop_before_the_flip_is_not_stopped_again() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        // rustc outlives every signal, cargo does not.
        w.sys.ends_at.borrow_mut().insert(8, None);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        let Eject::Held(_, held, Left::Recovering(_), _) = &e else {
            panic!("{e:?}")
        };
        assert_eq!(held, &vec![proc(8, "rustc")]);
        assert_eq!(asked.get(), 1, "one list only");
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn force_does_not_stop_another_users_build() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        w.sys.table.borrow_mut().retain(|p| p.pid != 8);
        w.sys.table.borrow_mut().last_mut().unwrap().uid = 502;
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(matches!(e, Eject::Held(_, _, Left::Volume(_), _)), "{e:?}");
        assert!(w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
    }

    #[test]
    fn a_declined_force_on_a_running_build_is_busy() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        cargo_building(&w);
        let no = |_: &[Holding]| Ok(false);
        let e = forced_eject(&w, &no);
        assert!(matches!(e, Eject::Busy(..)), "{e:?}");
        assert!(w.sys.signals.borrow().is_empty());
    }
}
