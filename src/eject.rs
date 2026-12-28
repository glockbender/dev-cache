//! Planned disconnect: flip to local, wait for open files to close, clear the
//! dirty flag and unmount the volume (never the other partitions of the disk).

use std::collections::{BTreeMap, BTreeSet};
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
use crate::lock::{self, Holder};
use crate::paths::Paths;
use crate::recovering::{self, Step};
use crate::state::State;
use crate::switch::{self, describe_procs, procs_json};
use crate::sys::{Hold, Holders, Proc};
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
    /// Builds were running, so the link was left alone: Cargo's and SwiftPM's
    /// build folders are not content-addressed, and a build that changes
    /// folders halfway can link outputs from both.
    Busy(PathBuf, Vec<Proc>, Detail),
}

/// Asks whether to stop the processes listed as stoppable; `eject --force`
/// asks a person unless `--yes` was given. Only those are signalled, with
/// what each started, as Ctrl-C would.
pub type Confirm<'a> = &'a dyn Fn(&[Holding]) -> Result<bool>;

/// Told who an eject waits for, each time that changes: Agent Watch shows
/// them while it waits.
pub(crate) type Tell<'a> = &'a dyn Fn(&[Holding]);

/// The command that stops holders here, as the log names it.
const FORCE: &str = "eject --force";

/// The least time from the end of one listing of whom the waits wait for
/// to the start of the next, and from the start of one to the waits'
/// deadline. A listing is a `ps`, and for open files an `lsof`, each up to
/// 10 s on a loaded Mac: it must not keep a cancel waiting at each look.
/// The deadline is not kept free of a listing's worst case (10 s for the
/// builds, 20 s for open files): one begun 5 s before it can end 15 s
/// after it, then the last look runs its own `lsof`, and the refusal its
/// own full `ps` and `lsof`, up to 20 s more, all with the lock held. For
/// open files the eject can so end about 35 s after its deadline instead
/// of about 20 s, plus that last `lsof`. A margin of the worst case would
/// instead print no change in the last 10 to 20 s of a 30 s wait, and both
/// commands take well under a second on a Mac that is not loaded.
const LIST_EVERY: Duration = Duration::from_secs(5);

/// What the waits told last, so that they tell again only once the
/// processes they wait for change: telling costs a `ps`, and for open
/// files an `lsof`. A side output: it never fails or holds up the eject.
#[derive(Default)]
struct Watch<'a> {
    tell: Option<Tell<'a>>,
    pids: Option<BTreeSet<u32>>,
    listed_at: Option<SystemTime>,
}

impl<'a> Watch<'a> {
    const fn new(tell: Option<Tell<'a>>) -> Self {
        Self {
            tell,
            pids: None,
            listed_at: None,
        }
    }

    /// Tells the holders `list` names when `procs` are not those told
    /// last; none when there are none, at once. A listing starts only
    /// [`LIST_EVERY`] after the last one ended and before the waits'
    /// `deadline`: a change meanwhile is told at a later look, or by the
    /// refusal. Cancelled, it tells nothing: no `ps` or `lsof` to wait for
    /// after a cancel.
    fn saw(
        &mut self,
        ctx: &Ctx<'_>,
        procs: &[Proc],
        deadline: SystemTime,
        list: impl FnOnce() -> Result<Vec<Holding>>,
    ) {
        let Some(tell) = self.tell else {
            return;
        };
        let pids: BTreeSet<u32> = procs.iter().map(|p| p.pid).collect();
        if ctx.sys.cancelled() || self.pids.as_ref() == Some(&pids) {
            return;
        }
        if procs.is_empty() {
            self.pids = Some(pids);
            tell(&[]);
            return;
        }
        let now = ctx.sys.now();
        let soon = |at: SystemTime| now < at + LIST_EVERY;
        if self.listed_at.is_some_and(soon) || now + LIST_EVERY > deadline {
            return;
        }
        self.pids = Some(pids);
        let listed = list();
        // From its end: a slow listing is not followed by one at each look.
        self.listed_at = Some(ctx.sys.now());
        match listed {
            Ok(holders) => tell(&holders),
            // Cut short by a cancel: nothing went wrong.
            Err(_) if ctx.sys.cancelled() => {}
            Err(e) => ctx.log(&format!("eject could not list whom it waits for: {e}")),
        }
    }
}

/// Who holds `mount`, for the wait for open files to tell: `ps`, then,
/// unless cancelled meanwhile, `lsof`.
///
/// # Errors
/// When `ps` or `lsof` fails, or a cancel came after `ps`.
fn waited_for(ctx: &Ctx<'_>, mount: &Path) -> Result<Vec<Holding>> {
    let table = ctx.sys.process_table()?;
    if ctx.sys.cancelled() {
        return Err(Error::new("cancelled"));
    }
    let holders = ctx.sys.holders(mount)?;
    Ok(force::survey(ctx, &table, &holders, &[]).holders)
}

/// `procs` as holders, from `ps` alone: the builds eject waits for. An
/// `lsof` each second would be a system-wide one each second.
///
/// # Errors
/// When `ps` fails.
fn building(ctx: &Ctx<'_>, procs: &[Proc]) -> Result<Vec<Holding>> {
    let table = ctx.sys.process_table()?;
    Ok(force::survey(ctx, &table, &Holders::default(), procs).holders)
}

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
    /// On the local folder, because Cargo or Swift builds started there
    /// during the eject and outlasted the wait for them. The dirty flag
    /// stays: eject gave up because the volume was in use, so a disk pulled
    /// now must be recovered. The next switch recovers it and moves the link back once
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
                "~/dev-cache stays on the local folder: Cargo or Swift builds started there during \
                 the eject ({}), and pointing it back would change their build folder halfway; the \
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

/// How often a wait for the lock asks who holds it: that runs a `ps`.
const LOOK: Duration = Duration::from_secs(1);

/// Who else uses the lock, as an eject tells it: what runs, for how long.
fn in_the_way(holder: Option<&Holder>, now: i64) -> String {
    let Some(h) = holder else {
        return "another program (dev-cache cannot tell which)".to_owned();
    };
    let what = if h.is_service() {
        "dev-cache's own background run".to_owned()
    } else {
        format!("`{}`", h.command())
    };
    format!(
        "{what} (process {}, running for {})",
        h.pid,
        recovering::lasted(now - h.since)
    )
}

/// Why an eject gives up on the lock, and what to do. `r`: the recovery its
/// holder runs, if any.
fn gave_up(ctx: &Ctx<'_>, holder: Option<&Holder>, r: Option<recovering::Recovering>) -> String {
    let name = ctx.paths.volume_name();
    let now = events::secs(ctx.sys.now());
    if let Some(r) = r.filter(recovering::Recovering::holds_up) {
        let what = match r.step {
            Step::Check => "macOS is still checking",
            Step::Clean => "dev-cache is still checking",
        };
        return format!(
            "not ejected: {what} {name} for damage, for over {} min now. Do not \
             unplug the disk yet. Run `dev-cache eject` again later; `dev-cache status` tells \
             when the check is over",
            recovering::CHECK_WAIT.as_secs() / 60
        );
    }
    let stop = match holder {
        Some(h) if h.is_service() => "Try again in a minute".to_owned(),
        Some(h) => format!(
            "Let it finish, or stop it (Ctrl-C where it runs, or `kill {}`), then run \
             `dev-cache eject` again",
            h.pid
        ),
        None => "Let it finish, then run `dev-cache eject` again".to_owned(),
    };
    let mut text = format!(
        "not ejected: {} is using dev-cache, and eject has to wait for it. Do not unplug the disk \
         yet. {stop}",
        in_the_way(holder, now)
    );
    // Not under a disk check, which may go on though `ps` cannot tell who
    // runs it.
    let mount = mount_in_use(ctx).filter(|_| holder.is_some() || !recovering::may_hold_up(ctx));
    if let Some(mount) = mount {
        let _ = write!(
            text,
            ". If you cannot wait, `diskutil unmount force '{}'` takes the disk away at once: \
             builds running now may fail and have to be run again, a tart virtual machine running \
             from the disk stops as at a power cut, and dev-cache checks the disk when it is \
             attached next",
            mount.display()
        );
    }
    text
}

/// Where the volume is mounted, without a look at it, which could hang:
/// where the link says, or the one folder in `/Volumes` of its name. With
/// two (`devcache` and `devcache 1`), only a look would tell.
fn mount_in_use(ctx: &Ctx<'_>) -> Option<PathBuf> {
    if let Some(mount) = switch::current_link(ctx)
        .ok()
        .flatten()
        .and_then(|link| ctx.paths.mount_of(&link))
    {
        return Some(mount);
    }
    let name = ctx.paths.volume_name();
    let mut named = ctx
        .fs
        .read_dir(ctx.paths.volumes_dir())
        .ok()?
        .into_iter()
        .filter(|path| {
            path.file_name()
                .and_then(|f| f.to_str())
                .and_then(|f| f.strip_prefix(name))
                .is_some_and(|rest| {
                    rest.is_empty()
                        || rest
                            .strip_prefix(' ')
                            .is_some_and(|n| n.bytes().all(|b| b.is_ascii_digit()))
                })
        });
    let mount = named.next()?;
    named.next().is_none().then_some(mount)
}

/// Takes the lock for an eject. A recovery that holds it is asked to make
/// way: it does so within moments, but for its disk check, which is waited
/// for. `say` tells a person what goes on, each time that changes.
///
/// # Errors
/// When the lock file cannot be opened, or its holder does not make way.
fn take_lock(ctx: &Ctx<'_>, say: &dyn Fn(&str)) -> Result<lock::Lock> {
    let _wanted = recovering::Wanted::ask(ctx);
    let mut next = Duration::ZERO;
    let mut limit = switch::LOCK_TIMEOUT;
    let mut told = String::new();
    lock::acquire_while(&ctx.paths, ctx.sys, &mut |waited, holder| {
        if waited < next {
            return None;
        }
        next = waited + LOOK;
        let holder = holder();
        let recovering = holder.as_ref().and_then(|h| recovering::of(ctx, h));
        let now = events::secs(ctx.sys.now());
        let (key, text) = match recovering {
            Some(r) => {
                if r.holds_up() && waited < recovering::CHECK_WAIT {
                    limit = waited + switch::LOCK_TIMEOUT;
                }
                let text = r.told_to_eject(ctx.paths.volume_name(), now);
                (format!("{:?} {}", r.step, r.holds_up()), text)
            }
            // Most runs end within the first second.
            None if waited < LOOK => return None,
            None => {
                let who = in_the_way(holder.as_ref(), now);
                let secs = limit.saturating_sub(waited).as_secs();
                let text = format!("Waiting up to {secs} s for {who} to finish.");
                (holder.as_ref().map_or(0, |h| h.pid).to_string(), text)
            }
        };
        if key != told {
            say(&text);
            told = key;
        }
        (waited >= limit).then(|| gave_up(ctx, holder.as_ref(), recovering))
    })?
    .map_err(Error::new)
}

/// Ejects the marked volume, waiting up to `timeout` for open files.
///
/// With `force`, what still holds it then is stopped, once `force` confirms the
/// list (see [`force`]). `say` tells a person why it waits for another run
/// of dev-cache.
///
/// # Errors
/// When the volume is not attached and marked, or unmounting fails.
pub fn run(
    ctx: &Ctx<'_>,
    timeout: Duration,
    force: Option<Confirm<'_>>,
    say: &dyn Fn(&str),
) -> Result<Eject> {
    ctx.require_state()?;
    let lock = take_lock(ctx, say)?;
    let (state, ctx) = &ctx.reloaded()?;
    locked(ctx, state, &lock, timeout, force, None, |result, _| {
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
/// nothing to eject, telling `tell` whom its waits wait for. `finish`
/// returns the reply and what of it the state file records.
///
/// # Errors
/// The probed volume when it is not ready.
pub(crate) fn locked<T>(
    ctx: &Ctx<'_>,
    state: &State,
    _lock: &lock::Lock,
    timeout: Duration,
    force: Option<Confirm<'_>>,
    tell: Option<Tell<'_>>,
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
            let watch = Watch::new(tell);
            let result = eject_watched(ctx, state, &mount, &uuid, timeout, force, watch);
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
/// Cargo or Swift builds started in the local folder meanwhile.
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
    eject_watched(ctx, state, mount, uuid, timeout, force, Watch::default())
}

/// [`eject_with`], telling `watch` whom its waits wait for.
fn eject_watched(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    uuid: &str,
    timeout: Duration,
    force: Option<Confirm<'_>>,
    mut watch: Watch<'_>,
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
        let mut builds = switch::watch_builds(ctx, &names, &external, deadline, &mut |busy| {
            watch.saw(ctx, busy, deadline, || building(ctx, busy));
        })?;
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
                note_gone(ctx);
                return Err(Error::new(format!(
                    "{} disappeared while eject waited for builds; ~/dev-cache now points to the local folder",
                    mount.display()
                )));
            }
        }
    }

    let stopped = noting(ctx, &forced.stopped);
    if ctx.sys.cancelled() {
        return Err(stopped(cancelled_in_use(mount)));
    }
    switch::ensure_target(ctx, &local, state).map_err(stopped)?;
    let mut departure = None;
    if from.as_deref() != Some(local.as_path()) {
        match move_off(ctx, state, mount, on_volume, &names).map_err(stopped)? {
            Ok(left) => departure = left,
            Err(busy) => return Ok(busy_refusal(ctx, mount, busy, forced)),
        }
    }
    let result = wait_for_open(ctx, mount, deadline, &mut watch).and_then(|open| {
        unmount_when_closed(ctx, mount, uuid, on_volume, open, force, &mut forced)
    });
    if !result.as_ref().is_ok_and(Eject::succeeded) {
        note_stopped(ctx, &forced.stopped);
    }
    // After writers were stopped, the link stays local and the flag set, for
    // the next switch to recover what they left.
    let back = |ctx: &Ctx<'_>| {
        if forced.wrote() {
            mark_in_use(ctx, mount, uuid, departure.is_some())?;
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

/// The error of an eject cancelled before the link moved.
fn cancelled_in_use(mount: &Path) -> Error {
    Error::new(format!(
        "not ejected: cancelled before ~/dev-cache moved; {} stays in use",
        mount.display()
    ))
}

/// Moves the link to the local folder. Returns the move off the volume,
/// for a move back to name the Go commands that ran across both: `None`
/// with the link missing or elsewhere (`on_volume` false), where no command
/// used the volume. A build named in `names` that started since the wait
/// for builds refuses the move, `--force` included, and is returned instead.
///
/// # Errors
/// When `ps` fails for the builds, the eject was cancelled meanwhile, or
/// the link cannot be written.
fn move_off(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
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
    // The look takes seconds on a loaded Mac; moving off and back again
    // would catch the Go commands twice for nothing.
    if on_volume && ctx.sys.cancelled() {
        return Err(cancelled_in_use(mount));
    }
    switch::flip(ctx, &ctx.paths.local_target())?;
    if !on_volume {
        return Ok(Ok(None));
    }
    let departure = switch::Departure {
        at: switch::flip_time(ctx),
        ran,
    };
    switch::note_departure(ctx, &departure);
    Ok(Ok(Some(departure)))
}

/// Refuses the eject for Cargo or Swift builds that still run, with the
/// link on the volume.
fn busy_refusal(ctx: &Ctx<'_>, mount: &Path, busy: Vec<Proc>, mut forced: Detail) -> Eject {
    ctx.log(&format!("eject refused: busy {}", describe_procs(&busy)));
    note_stopped(ctx, &forced.stopped);
    forced.holders = holders_at_refusal(ctx, mount, &busy);
    Eject::Busy(mount.to_path_buf(), busy, forced)
}

/// Sets the dirty flag again after an eject that did not finish. When that
/// fails because the disk was pulled, the detach is recorded: the link is
/// local already, so no later switch would. The volumes folder tells, which
/// is on the internal disk: a volume that is listed may only not answer.
/// Without a move off the volume by this eject (`left` false), no command
/// used it through the link, and there is no detach to tell.
///
/// # Errors
/// When the flag cannot be written.
fn mark_in_use(ctx: &Ctx<'_>, mount: &Path, uuid: &str, left: bool) -> Result<()> {
    switch::mark_dirty(ctx, mount, uuid).inspect_err(|_| {
        if left && !volume::listed(ctx.fs, &ctx.paths, mount) {
            note_gone(ctx);
        }
    })
}

/// After an eject that did not finish, points the link back at the volume
/// it was on, its `departure`, unless that would move it under Cargo
/// or Swift builds that started in the local folder meanwhile: those get up to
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
    // Not unmounted by this eject, which did not finish: pulled.
    let pulled = || {
        note_gone(ctx);
        Ok(Left::Gone)
    };
    let gone = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    if matches!(ctx.fs.symlink_metadata(&external), Err(e) if gone(&e)) {
        return pulled();
    }
    let not_back = |e: Error| {
        Error::new(format!(
            "~/dev-cache could not be pointed back to the volume: {}",
            e.message()
        ))
    };
    // In use again; set before the wait, so a disk pulled during it is
    // recovered.
    mark_in_use(ctx, mount, uuid, true).map_err(not_back)?;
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
            switch::Builds::VolumeGone => return pulled(),
            switch::Builds::Running(busy) => return Ok(building(busy)),
        }
    }
    let crossing = switch::crossing_writers(state);
    // Cancelled, there are seconds left before a SIGTERM. The wait's `ps`
    // just looked for builds, and no slow table was read since.
    let before = if ctx.sys.cancelled() {
        Err(switch::CANCELLED_LOOK.to_owned())
    } else {
        match switch::look(ctx, &crossing, &names).map_err(not_back)? {
            switch::Looked::Held(busy) => return Ok(building(busy)),
            switch::Looked::Clear(ran) => ran,
        }
    };
    // Go fails every command while its work folder's parent is missing, and
    // the runs that started on the local folder meanwhile go on.
    switch::ensure_target(ctx, &external, state).map_err(not_back)?;
    crate::gotmp::flip_bridged(ctx, state, &external).map_err(not_back)?;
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
fn list_holders(ctx: &Ctx<'_>, mount: &Path) -> Result<(Holders, Survey)> {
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
    let mut stopping = forced.stopped.clone();
    stopping.extend(found.targets().iter().cloned());
    // Recorded as soon as the first signals went out: what follows (the
    // rest of the signal ladder, a recovery of minutes, the waits, the
    // unmount) may be cut short by a cancel and its kill, and the stopped
    // builds must not go unrecorded.
    let stopped = force::stop(ctx, found.targets(), by, &|| note_stopped(ctx, &stopping));
    if stopped.signalled {
        forced
            .followed
            .extend(stopped.followed.iter().map(|p| p.pid));
        forced.stopped = stopping;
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
            let still = not_left_running(&now, &found, forced);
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

/// The holders in `now` that are not working folders the person agreed to
/// leave running. Told by pid and start (from `found`, the survey of the
/// same listing): one `ps` does not show, or a pid reused since the
/// answer, is no process agreed to.
fn not_left_running(now: &Holders, found: &Survey, forced: &Detail) -> Vec<Proc> {
    let left_running = |pid| {
        found.holders.iter().any(|h| {
            h.proc.pid == pid && forced.confirmed.get(&(pid, h.started_at)) == Some(&false)
        })
    };
    now.list
        .iter()
        .filter(|h| h.hold > Hold::Cwd || !left_running(h.proc.pid))
        .map(|h| h.proc.clone())
        .collect()
}

/// With the link off the volume: waits until `deadline` for the files open
/// on `mount` to close, telling `watch` who holds them. Returns what is
/// still open then.
///
/// # Errors
/// When `lsof` fails.
fn wait_for_open(
    ctx: &Ctx<'_>,
    mount: &Path,
    deadline: SystemTime,
    watch: &mut Watch<'_>,
) -> Result<Vec<Proc>> {
    loop {
        let open = ctx.sys.open_files_under(&[mount], &[], &[])?;
        // The holders shown are gone: told so as the eject goes on.
        if open.is_empty() {
            watch.saw(ctx, &open, deadline, || Ok(Vec::new()));
        }
        // A cancelled command waits no longer, as at the deadline.
        if open.is_empty() || ctx.sys.now() >= deadline || ctx.sys.cancelled() {
            return Ok(open);
        }
        // Named by a survey of their own: what decides the wait stays the
        // list of open files.
        watch.saw(ctx, &open, deadline, || waited_for(ctx, mount));
        ctx.sys.sleep(POLL);
    }
}

/// With the link off the volume and `open` still open on it after the
/// wait: clears the flag and unmounts once none is. With `force`, what
/// still holds the volume is stopped first, except processes that only
/// work in it: the unmount goes on with force under them. Leaves the link
/// to the caller.
fn unmount_when_closed(
    ctx: &Ctx<'_>,
    mount: &Path,
    uuid: &str,
    on_volume: bool,
    mut open: Vec<Proc>,
    force: Option<Confirm<'_>>,
    forced: &mut Detail,
) -> Result<Eject> {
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

    let unflagged = clear_flag_for_unmount(ctx, mount, uuid, on_volume, forced)?;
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
    // The volume stays attached: the flag this run cleared goes back with
    // the link. One an earlier eject saved stays as `settle_cleared_flag`
    // left it: put on the volume with the link off it, it would start a
    // needless recovery.
    let put_back = || {
        if unflagged {
            switch::put_back_cleared_flag(ctx, mount, uuid)
        } else {
            Ok(())
        }
    };
    let cancelled_here = || {
        ctx.sys.cancelled().then(|| match put_back() {
            Ok(()) => cancelled(),
            Err(e) => cancelled().with_note(e.message()),
        })
    };
    if let Some(e) = cancelled_here() {
        return Err(e);
    }
    let late = came_before_unmount(ctx, mount, &working, forced)?;
    // The listing can take as long as `lsof` does: asked once more.
    if let Some(e) = cancelled_here() {
        return Err(e);
    }
    if let Some((late, holders)) = late {
        ctx.log(&format!(
            "eject refused: {} came to hold the volume before its forced unmount",
            describe_procs(&late)
        ));
        if let Err(e) = put_back() {
            ctx.log(e.message());
        }
        let mut detail = forced.clone();
        detail.holders = holders;
        return Ok(Eject::Held(mount.to_path_buf(), late, Left::Local, detail));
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

/// Clears the volume's dirty flag for the unmount, once saved (see
/// [`unflag`]), where it may go.
///
/// A flag found while the link points elsewhere is from an unclean
/// disconnect whose recovery has not run yet; it must survive. So must
/// one that names another attachment of the disk, or records when a run
/// found one: it was detached and attached again before any run noticed,
/// and its recovery is owed too. An attachment that cannot be read keeps
/// it as well; that costs at most a needless recovery. So does one whose
/// writers eject stopped (the caller sets it then): the recovery on the
/// next attach removes what they left half written.
///
/// Returns whether it cleared the flag itself.
///
/// # Errors
/// When the flag cannot be saved or removed.
fn clear_flag_for_unmount(
    ctx: &Ctx<'_>,
    mount: &Path,
    uuid: &str,
    on_volume: bool,
    forced: &Detail,
) -> Result<bool> {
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
    Ok(unflagged)
}

/// What came to hold the volume since the list a forced unmount goes on
/// under, `working`: the kernel would not refuse it, so it is looked for
/// once more, as close to the unmount as `lsof` allows. The processes, and
/// every holder for the reply; `None` when nothing came, or the unmount is
/// not forced.
///
/// # Errors
/// When `lsof` or `ps` fails.
fn came_before_unmount(
    ctx: &Ctx<'_>,
    mount: &Path,
    working: &[Proc],
    forced: &Detail,
) -> Result<Option<(Vec<Proc>, Vec<Holding>)>> {
    if working.is_empty() {
        return Ok(None);
    }
    let (now, found) = list_holders(ctx, mount)?;
    let late = not_left_running(&now, &found, forced);
    Ok((!late.is_empty()).then_some((late, found.holders)))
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

/// Records in the event file that the volume was pulled while eject waited,
/// whether the link was still on it or had just left it: the next switch
/// finds the link local already, and would record no detach.
fn note_gone(ctx: &Ctx<'_>) {
    crate::watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        if ev.from_newer_version() {
            ctx.log("the event file is from a newer dev-cache: this detach is not recorded");
            return;
        }
        let text = switch::gone_text(ctx.paths.volume_name());
        ev.record(events::secs(ctx.sys.now()), Kind::Detached, text);
        ev.hang = None;
        ev.situation = Some("absent".to_owned());
        ev.notify(ctx);
        if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
            ctx.log(&format!("could not record the detach: {e}"));
        }
    });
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
        _dir: TempDir,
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
                _dir: dir,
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
            self.paths.volumes_dir().join("devcache")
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
    fn an_eject_looks_for_the_volume_named_once_it_has_the_lock() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let mount = w.paths.volumes_dir().join("other");
        std::fs::create_dir_all(&mount).unwrap();
        let mark = volume::marker_text("U");
        std::fs::write(mount.join(crate::paths::MARKER_NAME), mark).unwrap();
        w.sys.uuids.borrow_mut().insert(mount.clone(), "U".into());
        // `init --volume other` holds the lock, and ends as eject waits.
        let mut other = w.state.clone();
        other.volume_name = "other".to_owned();
        let held = lock::acquire(&w.paths, &w.sys, switch::LOCK_TIMEOUT).unwrap();
        let paths = w.paths.clone();
        *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
            other.save(&RealFs, &paths).unwrap();
            drop(held);
        })));
        let fs = crate::testutil::Mounted(mount.clone());
        let ctx = Ctx { fs: &fs, ..w.ctx() };
        assert!(
            run(&ctx, Duration::ZERO, None, &|_| {})
                .unwrap()
                .succeeded()
        );
        assert_eq!(*w.sys.unmounted.borrow(), [mount]);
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
        let w = World::with_tools(&["go-build"]);
        w.attach();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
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
        // The Go command the move caught is recorded by then too.
        let off = Events::load(&RealFs, &w.paths).crossed_off.unwrap();
        assert_eq!(switch::Crossed::from_json(&off).unwrap().ran[0].pid, 3);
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
        let ctx = w.ctx();
        let e = wait_for_open(&ctx, &w.mount(), deadline, &mut Watch::default())
            .and_then(|open| {
                unmount_when_closed(
                    &ctx,
                    &w.mount(),
                    "U",
                    false,
                    open,
                    None,
                    &mut Detail::default(),
                )
            })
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
    fn a_watch_tells_each_change_once_and_nothing_once_cancelled() {
        let w = World::new();
        let ctx = w.ctx();
        let told = std::cell::RefCell::new(Vec::new());
        let tell = |holders: &[Holding]| {
            let pids: Vec<u32> = holders.iter().map(|h| h.proc.pid).collect();
            told.borrow_mut().push(pids);
        };
        let listed = std::cell::Cell::new(0);
        let list = |procs: &[Proc]| {
            listed.set(listed.get() + 1);
            Ok(procs
                .iter()
                .map(|p| Holding {
                    proc: p.clone(),
                    started_at: 1,
                    mode: force::Mode::Running,
                    path: None,
                    stoppable: true,
                    folder: None,
                    started_by: None,
                    started: Vec::new(),
                })
                .collect())
        };
        let (cargo, go, sh) = ([proc(7, "cargo")], [proc(30, "go")], [proc(40, "sh")]);
        let far = w.sys.now.get() + Duration::from_secs(3600);
        let later = || w.sys.now.set(w.sys.now.get() + LIST_EVERY);
        let mut watch = Watch::new(Some(&tell));
        watch.saw(&ctx, &cargo, far, || list(&cargo));
        // The same processes: neither listed nor told again.
        watch.saw(&ctx, &cargo, far, || list(&cargo));
        // Soon after a listing: none, and the change is told at a later look.
        watch.saw(&ctx, &go, far, || panic!("listed too soon"));
        later();
        // A slow one: the next waits from its end, not its start.
        watch.saw(&ctx, &go, far, || {
            w.sys.now.set(w.sys.now.get() + 2 * LIST_EVERY);
            list(&go)
        });
        watch.saw(&ctx, &sh, far, || {
            panic!("listed right after a slow listing")
        });
        // None left: told so at once, with nothing to list.
        watch.saw(&ctx, &[], far, || panic!("nothing to list"));
        watch.saw(&ctx, &[], far, || panic!("nothing to list"));
        later();
        // A listing that fails is logged and tells nothing.
        watch.saw(&ctx, &cargo, far, || Err(Error::new("ps: status 1")));
        later();
        // None close to the deadline.
        let near = w.sys.now.get() + LIST_EVERY - Duration::from_secs(1);
        watch.saw(&ctx, &go, near, || panic!("listed near the deadline"));
        // One a cancel cut short is no failure.
        watch.saw(&ctx, &sh, far, || {
            w.sys.cancel_from.set(Some(0));
            Err(Error::new("cancelled"))
        });
        // Cancelled: no listing to wait for.
        watch.saw(&ctx, &go, far, || panic!("no listing once cancelled"));
        assert_eq!(*told.borrow(), [vec![7], vec![30], vec![]]);
        assert_eq!(listed.get(), 2);
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(
            log.contains("eject could not list whom it waits for: ps: status 1"),
            "{log}"
        );
        assert!(!log.contains("waits for: cancelled"), "{log}");
        // A watch with no one to tell lists nothing.
        Watch::default().saw(&ctx, &go, far, || panic!("no one to tell"));
    }

    #[test]
    fn the_wait_for_open_files_lists_with_no_lsof_once_cancelled_after_ps() {
        let w = World::new();
        let ctx = w.ctx();
        let (reads, lsof) = (w.sys.table_reads.get(), w.sys.lsof_runs.get());
        w.sys.cancel_from.set(Some(w.sys.cancel_looks.get() + 1));
        assert!(waited_for(&ctx, &w.mount()).is_err());
        assert_eq!(w.sys.table_reads.get(), reads + 1);
        assert_eq!(w.sys.lsof_runs.get(), lsof, "no lsof after the cancel");
        w.sys.cancel_from.set(None);
        waited_for(&ctx, &w.mount()).unwrap();
        assert_eq!(w.sys.lsof_runs.get(), lsof + 1);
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
        w.sys.cancel_from.set(Some(4));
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
    fn a_cancel_during_the_look_before_the_move_leaves_the_link() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        let external = w.link();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        // Not cancelled before the look, cancelled after it.
        w.sys.cancel_from.set(Some(2));
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(
            err.message().contains("cancelled before ~/dev-cache moved"),
            "{err}"
        );
        assert_eq!(w.sys.table_reads.get(), 1);
        assert_eq!(w.sys.lsof_runs.get(), 0);
        assert_eq!(w.link(), external);
        assert!(Events::load(&RealFs, &w.paths).crossed.is_none());
    }

    #[test]
    fn a_cancelled_eject_points_back_after_one_ps_and_names_what_it_saw_before() {
        // `go` runs at the first move; whether one did is not known when
        // that look saw none.
        for go in [true, false] {
            let w = World::with_tools(&["go-build", "cargo-build"]);
            w.attach();
            let external = w.link();
            w.sys
                .open
                .borrow_mut()
                .push((w.mount().join("dev-cache/go-build/x"), proc(9, "sh")));
            if go {
                w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
            }
            // The wait for builds, the look after it, and one look for
            // builds before pointing back; one more would fail.
            *w.sys.procs_error.borrow_mut() = Some((3, "one ps too many".into()));
            // Seen once the link is local, in the wait for open files.
            w.sys.cancel_from.set(Some(4));
            let e =
                eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
            assert!(
                matches!(e, Eject::Refused(_, _, Left::Volume(Some(_)), _)),
                "{e:?}"
            );
            assert_eq!(w.sys.table_reads.get(), 1, "only before the first move");
            assert_eq!(w.link(), external);
            let crossed = Events::load(&RealFs, &w.paths).crossed.unwrap();
            let crossed = switch::Crossed::from_json(&crossed).unwrap();
            assert_eq!(crossed.ran.len(), usize::from(go));
            assert_eq!(crossed.unknown.is_none(), go, "{crossed:?}");
        }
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
        w.sys.cancel_from.set(Some(4));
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
        w.sys.cancel_from.set(Some(5));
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
        w.sys.cancel_from.set(Some(4));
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
        // It tells of both moves: nothing is kept of the first alone.
        assert_eq!(ev.crossed_off, None);
        let notes = told(&w, "s1");
        assert_eq!(notes.matches("dev-cache: ").count(), 1, "{notes}");
        assert!(notes.contains("and moved back onto it"), "{notes}");
    }

    /// What the agent hook tells the session `name`, or nothing.
    fn told(w: &World, name: &str) -> String {
        w.state.save(&RealFs, &w.paths).unwrap();
        // The moves have the link's own time, not this clock's.
        let moved = u64::try_from(switch::flip_time(&w.ctx())).unwrap();
        w.sys
            .now
            .set(std::time::UNIX_EPOCH + Duration::from_secs(moved + 1));
        let input = format!(r#"{{"session_id": "{name}", "hook_event_name": "PostToolUse"}}"#);
        let until = std::time::Instant::now() + crate::hook::DEADLINE;
        crate::hook::respond(&w.ctx(), input.as_bytes(), until).unwrap_or_default()
    }

    #[test]
    fn an_eject_under_a_go_command_is_told_to_the_agents_once() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        w.sys.run_proc(4, 1, "/bin/zsh");
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        // No second look: it would hold up the eject.
        assert_eq!(w.sys.table_reads.get(), 1);
        let note = told(&w, "s1");
        assert!(
            note.contains("left the cache disk \\\"devcache\\\" for an eject at "),
            "{note}"
        );
        assert!(
            note.contains(
                "while these Go commands ran: \\\"go\\\" (3). If one of yours failed then or later"
            ),
            "{note}"
        );
        assert_eq!(told(&w, "s1"), "");
        // A switch back onto the volume, whose own record says nothing ran,
        // leaves it for a session that was idle.
        w.sys.table.borrow_mut().clear();
        let ready = Volume::Ready {
            mount: w.mount(),
            uuid: "U".into(),
        };
        let s = switch::apply(&w.ctx(), &w.state, ready, Duration::ZERO).unwrap();
        switch::note(&w.ctx(), &s, switch::By::Agent);
        assert!(!s.crossed.unwrap().tells());
        assert!(told(&w, "s2").contains("for an eject"));
    }

    #[test]
    fn a_move_back_keeps_what_an_earlier_eject_caught() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        let first = Events::load(&RealFs, &w.paths).crossed_off;
        assert!(first.is_some());
        w.sys.table.borrow_mut().clear();
        // The link's times have whole seconds: the next move gets another.
        std::thread::sleep(Duration::from_millis(1100));
        w.attach();
        hold_a_file(&w);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(
            matches!(e, Eject::Refused(_, _, Left::Volume(Some(_)), _)),
            "{e:?}"
        );
        assert_eq!(Events::load(&RealFs, &w.paths).crossed_off, first);
    }

    #[test]
    fn an_eject_whose_go_commands_cannot_be_recorded_goes_on() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        // From a newer dev-cache: never written over.
        let file = w.paths.events_file();
        std::fs::create_dir_all(file.parent().unwrap()).unwrap();
        std::fs::write(&file, "{\"version\": 99}").unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded(), "{e:?}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "{\"version\": 99}");
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(
            log.contains("could not record the Go commands the eject's move caught"),
            "{log}"
        );
    }

    /// Pulls the disk right after `at` was looked at with the link local.
    struct PulledAt<'a> {
        w: &'a World,
        at: PathBuf,
    }

    impl crate::fs::Fs for PulledAt<'_> {
        fn symlink_metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
            let found = RealFs.symlink_metadata(path);
            if path == self.at && self.w.link() == Some(self.w.paths.local_target()) {
                let _ = std::fs::remove_dir_all(self.w.mount());
            }
            found
        }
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
    }

    #[test]
    fn a_disk_pulled_after_a_forced_stop_is_recorded_once() {
        // Gone; still listed, so it may only not answer; or gone with the
        // link local since before the eject.
        for (gone, linked) in [(true, true), (false, true), (true, false)] {
            let w = World::with_tools(&["go-build"]);
            w.attach();
            if !linked {
                switch::flip(&w.ctx(), &w.paths.local_target()).unwrap();
            }
            go_writing(&w);
            // Ends at SIGTERM: the disk is pulled in the grace before it.
            let term = Some(crate::sys::Signal::Term);
            w.sys.ends_at.borrow_mut().insert(3, term);
            let mount = w.mount();
            *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
                let _ = std::fs::remove_dir_all(&mount);
                if !gone {
                    std::fs::write(&mount, "").unwrap();
                }
            })));
            let asked = std::cell::Cell::new(0);
            let err = eject_with(
                &w.ctx(),
                &w.state,
                &w.mount(),
                "U",
                Duration::from_secs(3),
                Some(&yes_to_all(&asked)),
            )
            .unwrap_err();
            assert!(err.message().contains(".dev-cache-dirty"), "{err}");
            assert_eq!(w.link(), Some(w.paths.local_target()));
            if gone && linked {
                assert_detached_once(&w);
            } else {
                assert!(Events::load(&RealFs, &w.paths).events.is_empty());
            }
        }
    }

    #[test]
    fn a_disk_pulled_right_before_the_link_points_back_is_recorded_once() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        hold_a_file(&w);
        let fs = PulledAt {
            w: &w,
            at: Paths::external_target(&w.mount()),
        };
        let ctx = Ctx { fs: &fs, ..w.ctx() };
        let err = eject_mount(&ctx, &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        let note = "~/dev-cache could not be pointed back to the volume: write ";
        assert!(err.message().contains(note), "{err}");
        assert_detached_once(&w);
    }

    #[test]
    fn an_eject_that_no_go_command_ran_across_is_not_told() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        w.sys.run_proc(4, 1, "/bin/zsh");
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(told(&w, "s1"), "");
        // Not kept either: it would write over what an earlier eject caught.
        assert_eq!(Events::load(&RealFs, &w.paths).crossed_off, None);
        // Nor one that found the link on the local folder.
        let w = World::with_tools(&["go-build"]);
        w.attach();
        switch::flip(&w.ctx(), &w.paths.local_target()).unwrap();
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(told(&w, "s1"), "");
    }

    #[test]
    fn a_refused_eject_that_found_no_link_does_not_point_it_at_the_volume() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        std::fs::remove_file(w.paths.link()).unwrap();
        hold_a_file(&w);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Refused(_, _, Left::Local, _)), "{e:?}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn a_forced_eject_tells_of_the_go_command_it_stopped_and_of_the_move() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        go_writing(&w);
        let asked = std::cell::Cell::new(0);
        assert!(forced_eject(&w, &yes_to_all(&asked)).succeeded());
        let note = told(&w, "s1");
        assert!(note.contains("signalled"), "{note}");
        assert!(note.contains("for an eject"), "{note}");
    }

    #[test]
    fn an_eject_that_could_not_list_the_go_commands_says_so() {
        let w = World::with_tools(&["go-build"]);
        w.attach();
        *w.sys.table_error.borrow_mut() = Some("ps failed".into());
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        let note = told(&w, "s1");
        assert!(note.contains("could not list the Go commands"), "{note}");
        assert!(note.contains("yours failed then, with"), "{note}");
    }

    #[test]
    fn go_commands_are_told_also_when_the_link_stays_local() {
        // A Cargo build started there meanwhile.
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        hold_a_file(&w);
        w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.procs_start_after.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(
            matches!(e, Eject::Refused(_, _, Left::Building(_), _)),
            "{e:?}"
        );
        let note = told(&w, "s1");
        assert!(note.contains("for an eject"), "{note}");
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

    /// The compiler ends only at SIGTERM, a grace after the first signals
    /// went out: the stop is recorded then, and what fails later has a later
    /// time.
    fn outlives_sigint(w: &World) {
        w.sys
            .ends_at
            .borrow_mut()
            .insert(8, Some(crate::sys::Signal::Term));
    }

    /// When the event file says builds were stopped.
    fn stop_recorded_at(w: &World) -> Option<i64> {
        let stopped = Events::load(&RealFs, &w.paths).stopped?;
        stopped.get("at").and_then(Json::as_i64)
    }

    #[test]
    fn a_stop_is_recorded_when_the_look_right_before_leaving_the_volume_fails() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        cargo_building(&w);
        outlives_sigint(&w);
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
            vec![
                (7, crate::sys::Signal::Int),
                (8, crate::sys::Signal::Int),
                (8, crate::sys::Signal::Term)
            ]
        );
        // Before the flip: the link and its flag stay on the volume, and
        // the stop is recorded.
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(stop_recorded_at(&w), Some(events::secs(w.sys.now.get())));
    }

    #[test]
    fn a_stop_is_recorded_when_the_local_folder_cannot_be_made() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        cargo_building(&w);
        outlives_sigint(&w);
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
        assert_eq!(stop_recorded_at(&w), Some(events::secs(w.sys.now.get())));
    }

    /// The real file system, where no link can be written.
    struct NoLink;

    impl crate::fs::Fs for NoLink {
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.create_dir_all(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
            RealFs.write_atomic(path, data)
        }
        fn replace_symlink(&self, _: &Path, _: &Path) -> std::io::Result<()> {
            Err(std::io::Error::other("disk full"))
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_dir_all(path)
        }
    }

    #[test]
    fn a_stop_is_recorded_when_the_link_cannot_be_moved() {
        let w = World::with_tools(&["go-build", "cargo-build"]);
        w.attach();
        cargo_building(&w);
        outlives_sigint(&w);
        let asked = std::cell::Cell::new(0);
        let confirm = yes_to_all(&asked);
        let err = eject_with(
            &Ctx {
                fs: &NoLink,
                ..w.ctx()
            },
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(&confirm),
        )
        .unwrap_err();
        assert!(err.message().contains("disk full"), "{err}");
        assert!(!w.sys.signals.borrow().is_empty());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(stop_recorded_at(&w), Some(events::secs(w.sys.now.get())));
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
    fn pointing_back_makes_go_tmp_again_and_keeps_the_runs_started_meanwhile() {
        let w = World::with_tools(&["go-tmp"]);
        w.attach();
        let external = w.mount().join("dev-cache/go-tmp");
        let local = w.paths.local_target().join("go-tmp");
        std::fs::remove_dir(&external).unwrap();
        std::fs::remove_dir(&local).unwrap();
        // The test's program holds the volume; another command starts on
        // the local folder while eject waits for it.
        w.sys.mapped.borrow_mut().push((
            w.mount().join("dev-cache/go-tmp/go-build1/b001/x.test"),
            proc(3, "x.test"),
        ));
        let started = local.join("go-build2");
        let made = started.clone();
        *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
            // Not `create_dir_all`: eject made the folder before the move.
            std::fs::create_dir(made).unwrap();
        })));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert!(matches!(&e, Eject::Refused(_, open, Left::Volume(_), _) if open[0].pid == 3));
        assert_eq!(w.link(), Some(w.mount().join("dev-cache")));
        assert_eq!(
            std::fs::read_link(external.join("go-build2")).unwrap(),
            started
        );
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

    /// The eject recorded the detach, and the next switch, which finds the
    /// link local, records none.
    fn assert_detached_once(w: &World) {
        let kinds = || {
            let ev = Events::load(&RealFs, &w.paths);
            ev.events.iter().map(|e| e.kind).collect::<Vec<_>>()
        };
        assert_eq!(kinds(), [Kind::Detached]);
        let s = switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        switch::note(&w.ctx(), &s, switch::By::Agent);
        assert_eq!(kinds(), [Kind::Detached]);
    }

    #[test]
    fn a_volume_gone_before_pointing_back_leaves_the_link_local() {
        let w = World::new();
        w.attach();
        hold_a_file(&w);
        std::fs::remove_dir_all(w.mount()).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Refused(_, _, Left::Gone, _)));
        assert_detached_once(&w);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(e.lines()[1].contains("disappeared"));
        assert_eq!(e.to_json().get("link").unwrap().as_str(), Some("local"));
    }

    #[test]
    fn a_volume_pulled_while_pointing_back_waits_for_a_build_is_recorded() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.procs_start_after.set(1);
        let mount = w.mount();
        *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |sys| {
            // The wait for open files is over: this one is for the build.
            assert_eq!(sys.procs.borrow().len(), 1);
            std::fs::remove_dir_all(&mount).unwrap();
        })));
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(9));
        assert!(e.unwrap_err().message().contains("disappeared"));
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_detached_once(&w);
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
        assert_detached_once(&w);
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
        let err = run(&w.ctx(), Duration::ZERO, None, &|_| {}).unwrap_err();
        assert!(err.message().contains("nothing to eject"));
    }

    const MIN: Duration = Duration::from_mins(1);

    /// The lock held by another dev-cache, pid 77, that runs `args` since
    /// now, with the recovery it is at, if any, since then as well.
    fn held_by_another(w: &World, args: &[&str], step: Option<&str>) -> std::fs::File {
        let lock = std::fs::File::create(w.paths.lock_file()).unwrap();
        lock.lock().unwrap();
        let at = events::secs(w.sys.now.get());
        let own = w.sys.table.borrow()[0].clone();
        w.sys.table.borrow_mut().push(crate::sys::ProcInfo {
            pid: 77,
            ppid: 1,
            started_at: 5,
            ..own
        });
        let args = Json::Arr(args.iter().map(|&a| Json::str(a)).collect()).to_line();
        std::fs::write(
            w.paths.lock_holder_file(),
            format!(r#"{{"pid":77,"started_at":5,"command":{args},"since":{at}}}"#),
        )
        .unwrap();
        if let Some(step) = step {
            std::fs::create_dir_all(w.paths.state_dir()).unwrap();
            std::fs::write(
                w.paths.recovery_file(),
                format!(
                    r#"{{"pid":77,"since":{at},"step":"{step}","step_since":{at},"last_check_secs":130}}"#
                ),
            )
            .unwrap();
        }
        lock
    }

    /// The volume attached, set up, with the link local and a recovery owed.
    fn owed(w: &World) -> PathBuf {
        w.attach();
        w.state.save(&RealFs, &w.paths).unwrap();
        switch::flip(&w.ctx(), &w.paths.local_target()).unwrap();
        let flag = switch::dirty_flag(&w.mount());
        std::fs::write(&flag, "in use since 1; seen 2; attach A; cleared by x\n").unwrap();
        flag
    }

    #[test]
    fn an_eject_during_a_recovery_asks_it_to_stop_and_keeps_the_flag() {
        for (step, says) in [
            ("check", "last time it took 2 min"),
            ("clean", "Eject stops that"),
        ] {
            let w = World::new();
            let flag = owed(&w);
            let lock = held_by_another(&w, &["agent"], Some(step));
            let wanted = w.paths.eject_wanted_dir();
            *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
                // Asked, and answered.
                assert_eq!(std::fs::read_dir(&wanted).unwrap().count(), 1);
                drop(lock);
            })));
            let said = std::cell::RefCell::new(Vec::new());
            let say = |text: &str| said.borrow_mut().push(text.to_owned());
            std::fs::write(
                w.mount().join(crate::paths::MARKER_NAME),
                volume::marker_text("U"),
            )
            .unwrap();
            w.sys.uuids.borrow_mut().insert(w.mount(), "U".into());
            let ctx = Ctx {
                fs: &crate::testutil::Mounted(w.mount()),
                ..w.ctx()
            };
            let e = run(&ctx, Duration::ZERO, None, &say).unwrap();
            assert!(e.succeeded(), "{e:?}");
            assert!(flag.exists(), "the next attach recovers it");
            assert_eq!(
                std::fs::read_dir(w.paths.eject_wanted_dir())
                    .unwrap()
                    .count(),
                0
            );
            let said = said.into_inner();
            assert_eq!(said.len(), 1, "{said:?}");
            assert!(said[0].contains(says), "{said:?}");
        }
    }

    #[test]
    fn an_eject_waits_long_for_a_disk_check_and_not_for_cleaning_that_does_not_stop() {
        for (step, waits, says) in [
            ("check", 15 * MIN, "still checking devcache for damage"),
            (
                "clean",
                MIN / 2,
                "dev-cache's own background run (process 77",
            ),
        ] {
            let w = World::new();
            owed(&w);
            let _lock = held_by_another(&w, &["agent"], Some(step));
            let start = w.sys.now.get();
            let e = run(&w.ctx(), Duration::ZERO, None, &|_| {}).unwrap_err();
            assert!(e.message().contains(says), "{e}");
            assert!(e.message().contains("Do not unplug the disk yet"), "{e}");
            // No forced unmount is offered under a disk check.
            assert_eq!(
                e.message().contains("diskutil unmount force"),
                step == "clean",
                "{e}"
            );
            let waited = w.sys.now.get().duration_since(start).unwrap();
            assert!(
                waited >= waits && waited < waits + 3 * MIN / 2,
                "{waited:?}"
            );
            assert_eq!(
                std::fs::read_dir(w.paths.eject_wanted_dir())
                    .unwrap()
                    .count(),
                0
            );
        }
    }

    #[test]
    fn an_eject_that_gives_up_on_another_run_says_what_runs_and_what_to_do() {
        let w = World::new();
        owed(&w);
        let lock = held_by_another(&w, &["prune", "--older-than", "30"], None);
        let said = std::cell::RefCell::new(Vec::new());
        let say = |text: &str| said.borrow_mut().push(text.to_owned());
        let e = run(&w.ctx(), Duration::ZERO, None, &say).unwrap_err();
        assert_eq!(
            said.into_inner(),
            ["Waiting up to 29 s for `dev-cache prune` (process 77, running for 1 s) to finish."]
        );
        let force = format!(
            "`diskutil unmount force '{}'`",
            w.paths.volumes_dir().join("devcache").display()
        );
        for part in [
            "`dev-cache prune` (process 77, running for 30 s) is using dev-cache",
            "`kill 77`",
            &force,
        ] {
            assert!(e.message().contains(part), "{part}: {e}");
        }
        // Held by a script that says nothing of itself.
        std::fs::remove_file(w.paths.lock_holder_file()).unwrap();
        let e = run(&w.ctx(), Duration::ZERO, None, &|_| {}).unwrap_err();
        assert!(e.message().contains("another program"), "{e}");
        assert!(e.message().contains(&force), "{e}");
        // Nor under a check it cannot make sure of.
        std::fs::write(
            w.paths.recovery_file(),
            r#"{"pid":77,"since":1,"step":"check","step_since":1}"#,
        )
        .unwrap();
        let e = run(&w.ctx(), Duration::ZERO, None, &|_| {}).unwrap_err();
        assert!(!e.message().contains("diskutil"), "{e}");
        std::fs::remove_file(w.paths.recovery_file()).unwrap();
        // Nor when it may name another disk.
        std::fs::create_dir_all(w.paths.volumes_dir().join("devcache 1")).unwrap();
        let e = run(&w.ctx(), Duration::ZERO, None, &|_| {}).unwrap_err();
        assert!(!e.message().contains("diskutil"), "{e}");
        drop(lock);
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
    fn a_holder_that_comes_right_before_a_forced_unmount_keeps_the_volume() {
        let w = World::new();
        w.attach();
        let external = w.link();
        let flag = switch::dirty_flag(&w.mount());
        let text = std::fs::read_to_string(&flag).unwrap();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys.run_proc(6, 1, "/usr/bin/vim");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // vim opens a file once every check before the unmount is done.
        w.sys
            .open_before_unmount
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-build/x"), proc(6, "vim")));
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(
            matches!(&e, Eject::Held(_, kept, Left::Volume(_), _) if kept == &vec![proc(6, "vim")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), external);
        assert_eq!(
            std::fs::read_to_string(&flag).unwrap(),
            text,
            "the flag goes back with the link"
        );
        assert!(!w.paths.cleared_flag().exists());
        let holders: Vec<u32> = e.detail().holders.iter().map(|h| h.proc.pid).collect();
        assert!(holders.contains(&6), "{holders:?}");
    }

    #[test]
    fn a_pid_reused_before_a_forced_unmount_is_no_process_agreed_to() {
        let w = World::new();
        w.attach();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        // The shell agreed to ends, and another takes its pid in the same
        // folder, once every check before the unmount is done.
        w.sys.reused_before_unmount.borrow_mut().push(4);
        let asked = std::cell::Cell::new(0);
        let e = forced_eject(&w, &yes_to_all(&asked));
        assert!(
            matches!(&e, Eject::Held(_, kept, _, _) if kept == &vec![proc(4, "zsh")]),
            "{e:?}"
        );
        assert!(w.sys.forced.borrow().is_empty());
    }

    #[test]
    fn a_cancel_while_holders_are_listed_before_a_forced_unmount_stops_it() {
        let w = World::new();
        w.attach();
        let external = w.link();
        w.sys.run_proc(4, 1, "/bin/zsh");
        w.sys
            .working
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-mod"), proc(4, "zsh")));
        w.sys.cancel_in_last_listing.set(1);
        let asked = std::cell::Cell::new(0);
        let yes = yes_to_all(&asked);
        let e = eject_with(
            &w.ctx(),
            &w.state,
            &w.mount(),
            "U",
            Duration::from_secs(3),
            Some(&yes),
        )
        .unwrap_err();
        assert!(e.message().contains("cancelled"), "{e:?}");
        assert!(w.sys.forced.borrow().is_empty());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), external);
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
        // The compiler ends at its own SIGINT, not with cargo's.
        w.sys
            .ends_at
            .borrow_mut()
            .insert(8, Some(crate::sys::Signal::Int));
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
