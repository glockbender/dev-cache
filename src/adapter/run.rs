//! `adapter run <action>`: the actions `describe` lists.
//!
//! Each runs in dev-cache's own name, as Agent Watch starts it, so it is
//! refused without access to removable volumes: macOS would ask, as it asks
//! the LaunchAgent. An action that changes things waits for the lock
//! without a limit, telling who holds it, unless another eject does: then
//! there is nothing to wait for. `adapter cancel` stops each of them
//! between its steps and in its waits. While an eject waits for builds and
//! open files, it prints whom it waits for in a `holders` line each time
//! that changes.
//!
//! `eject-force` asks first: run without `--confirm`, it lists who holds
//! the volume and ends `needs_confirmation` with a token, changing nothing
//! and waiting for no holder, only for the lock. Run again with that token, it ejects as
//! `eject --force` does, stopping only holders the token covers: those
//! shown, each in the role shown (to stop, or to leave running), and what
//! they started since. Anyone else means `needs_confirmation` again.
//! `switch-force` asks the same way (see [`switch_force`]), and so does
//! `prune-local`, which stops nothing (see [`prune_local`]).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::time::Duration;

use super::token::{self, Claimed, Shown};
use super::{End, Env, Ran, other_copy};
use crate::access::{self, Gate};
use crate::app::Ctx;
use crate::doctor::{self, Level};
use crate::eject;
use crate::error::Result;
use crate::force::{Holding, Mode, holdings_json};
use crate::json::Json;
use crate::lock::{self, Holder, Lock};
use crate::paths::Paths;
use crate::recovering;
use crate::state::State;
use crate::volume::{self, Volume};

pub(super) mod prune_local;
mod switch_force;

/// How long eject waits for builds and open files, as in a terminal.
const EJECT_WAIT: Duration = Duration::from_secs(30);

/// How often a wait for the lock asks who holds it, and whether it was
/// cancelled.
const LOOK: Duration = Duration::from_secs(1);

/// The most bytes a list of holders takes in a line, which is at most
/// 64 KB with its text.
const HOLDERS_BYTES: usize = 48 * 1024;

/// The actions, as `describe` lists them.
pub(super) const ACTIONS: [&str; 5] = [
    "eject",
    "eject-force",
    "doctor",
    switch_force::ID,
    prune_local::ID,
];

/// The actions that take `--confirm`.
pub(super) const CONFIRMED: [&str; 3] = ["eject-force", switch_force::ID, prune_local::ID];

/// The actions for `describe`.
pub(super) fn described() -> Json {
    Json::Arr(vec![
        Json::obj([
            ("id", Json::str("eject")),
            ("title", Json::str("Eject Cache Disk")),
            ("menu", Json::Bool(true)),
            ("touches_removable_volume", Json::Bool(true)),
            // Refused for holders, it may be run again once their agents
            // end their turns.
            ("deferrable", Json::Bool(true)),
        ]),
        Json::obj([
            ("id", Json::str("eject-force")),
            ("title", Json::str("Force Eject Cache Disk")),
            ("menu", Json::Bool(true)),
            ("touches_removable_volume", Json::Bool(true)),
            ("may_stop_processes", Json::Bool(true)),
        ]),
        Json::obj([
            ("id", Json::str("doctor")),
            ("title", Json::str("Check Setup")),
            ("touches_removable_volume", Json::Bool(true)),
        ]),
        Json::obj([
            ("id", Json::str(switch_force::ID)),
            ("title", Json::str("Move Caches to Disk Now")),
            ("menu", Json::Bool(true)),
            ("touches_removable_volume", Json::Bool(true)),
            ("may_stop_processes", Json::Bool(true)),
        ]),
        // Not in the menu: it frees disk space, rarely and for good.
        Json::obj([
            ("id", Json::str(prune_local::ID)),
            ("title", Json::str("Clear Local Fallback Caches")),
            ("touches_removable_volume", Json::Bool(true)),
        ]),
    ])
}

/// Runs `action`, one of [`ACTIONS`], with the token of `--confirm`.
pub(super) fn run(
    env: &Env<'_>,
    paths: Paths,
    action: &str,
    confirm: Option<&str>,
    progress: &dyn Fn(&Json),
) -> Ran {
    let state = match load_state(env.fs, &paths) {
        Ok(state) => state,
        Err(ran) => return ran,
    };
    let ctx = Ctx {
        paths: paths.with_volume_name(&state.volume_name),
        fs: env.fs,
        sys: env.sys,
        exe: env.exe.clone(),
    };
    checked(&ctx, action, confirm, progress)
}

fn load_state(fs: &dyn crate::fs::Fs, paths: &Paths) -> std::result::Result<State, Ran> {
    match State::load(fs, paths) {
        Ok(Some(state)) => Ok(state),
        Ok(None) => Err((
            End::Refused("not_set_up"),
            "dev-cache is not set up".to_owned(),
            Vec::new(),
        )),
        Err(e) => Err((End::Failed, e.message().to_owned(), Vec::new())),
    }
}

/// [`run`], once this process looks for its cancel mark.
fn checked(ctx: &Ctx<'_>, action: &str, confirm: Option<&str>, progress: &dyn Fn(&Json)) -> Ran {
    if let Some(ran) = preflight(ctx, action != "doctor") {
        return ran;
    }
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    match action {
        "doctor" => doctor(ctx),
        "eject" => eject(ctx, None, progress),
        switch_force::ID => {
            let claimed = confirm.and_then(|t| token::take(ctx, t, action));
            switch_force::run(ctx, claimed.as_ref(), progress)
        }
        prune_local::ID => {
            let agreed = confirm.and_then(|t| token::take_for(ctx, t, action));
            prune_local::run(ctx, agreed.as_ref(), progress)
        }
        _ => confirm
            .and_then(|t| token::take(ctx, t, action))
            .map_or_else(
                || ask_queued(ctx, progress),
                |claimed| eject(ctx, Some(&claimed), progress),
            ),
    }
}

fn preflight(ctx: &Ctx<'_>, check_copy: bool) -> Option<Ran> {
    if check_copy && let Some(ran) = other_copy(ctx) {
        return Some(ran);
    }
    match access::gate(ctx) {
        Gate::Open => None,
        Gate::Closed(why) => Some((
            End::Refused("no_access"),
            format!("{why}: allow access first"),
            Vec::new(),
        )),
        Gate::Unknown(why) => Some((End::Failed, why, Vec::new())),
    }
}

/// `cancelled`, saying where things were left.
fn cancelled(left: &str) -> Ran {
    (End::Cancelled, format!("Cancelled: {left}"), Vec::new())
}

/// The checks of `doctor`, each a `log` line, without repairs: it reads
/// only, and takes no lock.
fn doctor(ctx: &Ctx<'_>) -> Ran {
    let d = match doctor::run(ctx, false) {
        Ok(d) => d,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    // Its checks take seconds: a cancel during them is answered, not its
    // findings.
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    let lines = d
        .checks
        .iter()
        .map(|c| {
            let level = match c.level {
                Level::Ok => "info",
                Level::Warn => "warning",
                Level::Fail => "error",
            };
            Json::obj([
                ("type", Json::str("log")),
                ("text", Json::str(format!("{}: {}", c.name, c.detail))),
                ("level", Json::str(level)),
            ])
        })
        .collect();
    let failing: Vec<&str> = d
        .checks
        .iter()
        .filter(|c| c.level == Level::Fail)
        .map(|c| c.name.as_str())
        .collect();
    let warnings = d.checks.iter().filter(|c| c.level == Level::Warn).count();
    if !failing.is_empty() {
        let text = format!(
            "Failing: {}. `dev-cache doctor --fix` repairs what it can.",
            failing.join(", ")
        );
        return (End::Failed, text, lines);
    }
    let text = match warnings {
        0 => "Every check passed".to_owned(),
        1 => "Every check passed, with a warning".to_owned(),
        n => format!("Every check passed, with {n} warnings"),
    };
    (End::Done, text, lines)
}

/// How an eject that found nothing to eject ends, by the volume it found.
fn not_ready(state: &State, found: &Volume) -> Ran {
    unready(state, found, "nothing to eject")
}

/// How an action that found the volume not ready ends: `failed`, past a
/// missing or refused disk, saying `what` came of it.
fn unready(state: &State, found: &Volume, what: &str) -> Ran {
    match found {
        Volume::Absent | Volume::NotMounted { .. } => (
            End::Refused("no_volume"),
            format!("The {} disk is not attached", state.volume_name),
            Vec::new(),
        ),
        Volume::Denied { .. } => (End::Refused("denied"), found.describe(), Vec::new()),
        _ => (
            End::Failed,
            format!("{what}: {}", found.describe()),
            Vec::new(),
        ),
    }
}

/// `eject`, as in a terminal, once the lock is taken. A claimed
/// confirmation allows a forced eject while it is still valid.
fn eject(ctx: &Ctx<'_>, claimed: Option<&Claimed>, progress: &dyn Fn(&Json)) -> Ran {
    let wanted = recovering::Wanted::ask(ctx);
    let queued = queued(ctx, progress);
    drop(wanted);
    let (lock, state, ctx) = match queued {
        Ok(queued) => queued,
        Err(ran) => return ran,
    };
    let ctx = &ctx;
    if let Some(c) = claimed {
        recovering::answered(ctx, c.expires_at);
    }
    let refused = preflight(ctx, true);
    if ctx.sys.cancelled() {
        // A cancel records `cancelled`, but only from the service's own
        // copy, set up and with access: otherwise the state file is not
        // this run's to write.
        if refused.is_some() {
            return cancelled("nothing was changed");
        }
    } else {
        if let Some(ran) = refused {
            return ran;
        }
        if claimed.is_some_and(|c| crate::events::secs(ctx.sys.now()) >= c.expires_at)
            && !ctx.sys.cancelled()
        {
            return ask(ctx, &state);
        }
    }
    let shown = claimed.map(|c| c.holders.as_slice());
    // The holders no token covers, when a stop came to them.
    let again: RefCell<Option<Vec<Holding>>> = RefCell::new(None);
    let check = |holders: &[Holding]| -> Result<bool> {
        // Cancelled, nothing is stopped: no `ps` to tell who is covered.
        if ctx.sys.cancelled() {
            return Ok(false);
        }
        let shown = shown.unwrap_or_default();
        let uncovered = !uncovered(ctx, shown, holders)?.is_empty();
        if uncovered {
            *again.borrow_mut() = Some(holders.to_vec());
        }
        Ok(!uncovered)
    };
    let force: Option<eject::Confirm<'_>> = shown.map(|_| &check as eject::Confirm<'_>);
    let told = Told::new(progress);
    let tell = |holders: &[Holding]| told.tell(holders);
    let finish = |result: Result<eject::Eject>, cancel| {
        let ran = match result {
            Ok(e) if e.succeeded() => (End::Done, e.lines().join("; "), Vec::new()),
            Ok(e) if cancel => cancelled(&e.lines().join("; ")),
            Ok(e) => again
                .take()
                .or_else(|| {
                    let d = e.detail();
                    came_during_the_stop(ctx, shown?, &d.holders, &d.followed)
                })
                .map_or_else(
                    || held(&e.lines().join("; "), &e.detail().holders),
                    |holders| needs_confirmation(ctx, &state, &holders),
                ),
            Err(e) if cancel => cancelled(e.message()),
            Err(e) => (End::Failed, e.message().to_owned(), Vec::new()),
        };
        // A question that could not be asked again fails, in the state
        // file too.
        let record = match ran.0 {
            End::Confirm { .. } => eject::Record::AskedAgain,
            End::Failed => eject::Record::Failed(ran.1.clone()),
            _ => eject::Record::Outcome,
        };
        (told.unrepeated(ran), record)
    };
    eject::locked(ctx, &state, &lock, EJECT_WAIT, force, Some(&tell), finish)
        .unwrap_or_else(|found| not_ready(&state, &found))
}

/// The holders left after a confirmed stop, when one came that no token
/// covers: they are asked about, as holders found before a stop are, unless
/// one is never stopped, which ends it `held` as the asking step does. One
/// the stop followed is no newcomer: what a confirmed holder started and
/// outlived SIGKILL (stuck in the kernel) hangs under launchd by then.
fn came_during_the_stop(
    ctx: &Ctx<'_>,
    shown: &[Shown],
    holders: &[Holding],
    followed: &[u32],
) -> Option<Vec<Holding>> {
    let kept = holders.iter().any(|h| !h.stoppable && h.mode != Mode::Cwd);
    let fresh = uncovered(ctx, shown, holders)
        .is_ok_and(|u| u.iter().any(|h| !followed.contains(&h.proc.pid)));
    (fresh && !kept).then(|| holders.to_vec())
}

/// `eject-force`'s first step: who holds the volume now, and a token to
/// stop them. It changes nothing and waits for nobody.
fn ask(ctx: &Ctx<'_>, state: &State) -> Ran {
    let found = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    // Asked while the probe ran: no survey, whatever it found.
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    let mount = match found {
        Volume::Ready { mount, .. } => mount,
        found => return not_ready(state, &found),
    };
    let survey = match eject::survey_now(ctx, state, &mount) {
        Ok(s) => s,
        Err(_) if ctx.sys.cancelled() => return cancelled("nothing was changed"),
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    // Asked while it looked: no question, and no token to forget.
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    // No answer would let these be stopped.
    let kept = survey.protected();
    if !kept.is_empty() {
        let text = format!(
            "not ejected: {} hold {} and are never stopped: dev-cache itself or what started \
             it, another user's processes or the system's; close them and try again",
            crate::switch::describe_procs(&kept),
            mount.display()
        );
        return held(&text, &survey.holders);
    }
    needs_confirmation(ctx, state, &survey.holders)
}

/// Takes the lock, then reads the setup again: it, the access record and
/// the service can change while a run queues.
fn queued<'a>(
    ctx: &Ctx<'a>,
    progress: &dyn Fn(&Json),
) -> std::result::Result<(Lock, State, Ctx<'a>), Ran> {
    let lock = wait_for_lock(ctx, progress)?;
    let state = load_state(ctx.fs, &ctx.paths)?;
    let ctx = Ctx {
        paths: ctx.paths.clone().with_volume_name(&state.volume_name),
        fs: ctx.fs,
        sys: ctx.sys,
        exe: ctx.exe.clone(),
    };
    Ok((lock, state, ctx))
}

/// [`ask`] under the lock: a dev-cache run, the LaunchAgent's included,
/// rewrites the volume's flags under it, and caught at that by `lsof` it
/// is a holder no answer would let be stopped.
fn ask_queued(ctx: &Ctx<'_>, progress: &dyn Fn(&Json)) -> Ran {
    // The question alone ejects nothing, but whoever asks it means to.
    let wanted = recovering::Wanted::ask(ctx);
    let queued = queued(ctx, progress);
    drop(wanted);
    let (_lock, state, ctx) = match queued {
        Ok(queued) => queued,
        Err(ran) => return ran,
    };
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    if let Some(ran) = preflight(&ctx, true) {
        return ran;
    }
    ask(&ctx, &state)
}

/// `needs_confirmation` for `holders`, with a token covering those it
/// shows.
fn needs_confirmation(ctx: &Ctx<'_>, state: &State, holders: &[Holding]) -> Ran {
    let name = &state.volume_name;
    let ran = confirmation(ctx, "eject-force", holders, |stopped, left| {
        match (stopped, left) {
            (0, 0) => format!("Eject the {name} disk? Nothing holds it now."),
            (n, 0) => format!("Eject the {name} disk, stopping {}?", count(n)),
            (0, m) => format!(
                "Eject the {name} disk, unmounting it under {} that only work in it?",
                count(m)
            ),
            (n, m) => format!(
                "Eject the {name} disk, stopping {} and unmounting it under {} that only work in \
             it?",
                count(n),
                count(m)
            ),
        }
    });
    if let End::Confirm { expires_at, .. } = &ran.0 {
        recovering::hold_until(ctx, *expires_at);
    }
    ran
}

/// `needs_confirmation` for `holders`, with a token for `command` covering
/// them; `ask` words the question for how many of them would be stopped
/// and how many left running. Holders too many to list in a line are
/// refused `held` instead, a log line saying how many are left out.
pub(super) fn confirmation(
    ctx: &Ctx<'_>,
    command: &str,
    holders: &[Holding],
    ask: impl FnOnce(usize, usize) -> String,
) -> Ran {
    let shown = fitting(holders);
    // A list cut to fit a line could never be confirmed: those left out
    // stay uncovered, and each new question would cut it the same way.
    if shown.len() < holders.len() {
        let text = format!(
            "{} hold it, more than one question can list; close some and try again",
            count(holders.len())
        );
        let (end, text, mut lines) = held(&text, holders);
        lines.push(Json::obj([
            ("type", Json::str("log")),
            (
                "text",
                Json::str(format!(
                    "{} of the {} holders are not listed: the list is longer than a line allows",
                    holders.len() - shown.len(),
                    holders.len()
                )),
            ),
            ("level", Json::str("warning")),
        ]));
        return (end, text, lines);
    }
    let (token, expires_at) = match token::issue(ctx, command, shown) {
        Ok(t) => t,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    let stopped = shown.iter().filter(|h| h.stoppable).count();
    let end = End::Confirm {
        token,
        expires_at,
        holders: holdings_json(shown),
    };
    (end, ask(stopped, shown.len() - stopped), Vec::new())
}

/// "1 process", "2 processes".
fn count(n: usize) -> String {
    if n == 1 {
        "1 process".to_owned()
    } else {
        format!("{n} processes")
    }
}

/// `refused` `held`, the holders in a `holders` line too.
fn held(text: &str, holders: &[Holding]) -> Ran {
    let holders = holdings_json(fitting(holders));
    (
        End::Held(holders.clone()),
        text.to_owned(),
        vec![holders_line(holders)],
    )
}

/// A `holders` line: the whole list, which replaces the one before.
fn holders_line(holders: Json) -> Json {
    Json::obj([("type", Json::str("holders")), ("holders", holders)])
}

/// The `holders` lines an action prints as it waits: each only when the
/// list differs from the last one printed, and an empty one only after one
/// that was not.
struct Told<'a> {
    progress: &'a dyn Fn(&Json),
    /// The last list printed; none printed is an empty one.
    last: RefCell<Json>,
}

impl<'a> Told<'a> {
    fn new(progress: &'a dyn Fn(&Json)) -> Self {
        Self {
            progress,
            last: RefCell::new(Json::Arr(Vec::new())),
        }
    }

    fn tell(&self, holders: &[Holding]) {
        let list = holdings_json(fitting(holders));
        if *self.last.borrow() != list {
            (self.progress)(&holders_line(list.clone()));
            *self.last.borrow_mut() = list;
        }
    }

    /// `ran` without a `holders` line that would repeat the last list
    /// printed: its result still names them.
    fn unrepeated(&self, mut ran: Ran) -> Ran {
        let last = self.last.borrow();
        ran.2.retain(|line| {
            line.get("type").and_then(Json::as_str) != Some("holders")
                || line.get("holders") != Some(&*last)
        });
        ran
    }
}

/// How an eject ended: done, or refused for its holders, which a `holders`
/// line gives too.
#[cfg(test)]
pub(super) fn ended(e: &eject::Eject) -> Ran {
    let text = e.lines().join("; ");
    if e.succeeded() {
        return (End::Done, text, Vec::new());
    }
    held(&text, &e.detail().holders)
}

/// The holders among `holders` that `shown` does not cover. One is
/// covered when it, or the nearest process above it that was shown, was
/// shown to be stopped, or it is not to be stopped now.
///
/// # Errors
/// When `ps` fails.
pub(super) fn uncovered(
    ctx: &Ctx<'_>,
    shown: &[Shown],
    holders: &[Holding],
) -> Result<Vec<Holding>> {
    let table = ctx.sys.process_table()?;
    let by_pid: BTreeMap<u32, _> = table.iter().map(|p| (p.pid, p)).collect();
    let role = |pid: u32, started_at: i64| {
        shown
            .iter()
            .find(|s| s.pid == pid && s.started_at == started_at)
            .map(|s| s.stoppable)
    };
    let covered = |h: &Holding| {
        let mut at = (h.proc.pid, h.started_at);
        let mut seen = Vec::new();
        loop {
            if let Some(stoppable) = role(at.0, at.1) {
                return stoppable || !h.stoppable;
            }
            seen.push(at.0);
            // Above it, as `ps` shows it now.
            let Some(parent) = by_pid.get(&at.0).map(|p| p.ppid) else {
                return false;
            };
            let Some(info) = by_pid.get(&parent) else {
                return false;
            };
            if parent <= 1 || seen.contains(&parent) {
                return false;
            }
            at = (parent, info.started_at);
        }
    };
    Ok(holders.iter().filter(|h| !covered(h)).cloned().collect())
}

/// As many of `holders` as fit in [`HOLDERS_BYTES`], in their order.
pub(super) fn fitting(holders: &[Holding]) -> &[Holding] {
    let mut size = 2;
    let fit = holders
        .iter()
        .take_while(|h| {
            size += h.to_json().to_line().len() + 1;
            size <= HOLDERS_BYTES
        })
        .count();
    holders.get(..fit).unwrap_or_default()
}

/// How a wait for the lock ended without it.
enum Waited {
    /// Another eject holds it.
    Eject(String),
    /// `adapter cancel` asked.
    Cancelled,
}

/// Takes the lock, waiting as long as it takes, and telling in `progress`
/// who holds it each time that changes. Another eject is not waited for.
fn wait_for_lock(ctx: &Ctx<'_>, progress: &dyn Fn(&Json)) -> std::result::Result<Lock, Ran> {
    let mut told = String::new();
    let mut next = Duration::ZERO;
    let waited = lock::acquire_while(&ctx.paths, ctx.sys, &mut |waited, holder| {
        if waited < next {
            return None;
        }
        next = waited + LOOK;
        if ctx.sys.cancelled() {
            return Some(Waited::Cancelled);
        }
        let holder = holder();
        if let Some(h) = holder.as_ref().filter(|h| h.is_eject()) {
            return Some(Waited::Eject(format!(
                "Another eject is running: {}",
                h.describe()
            )));
        }
        let text = holder
            .as_ref()
            .and_then(|h| recovering::of(ctx, h))
            .map_or_else(
                || {
                    format!(
                        "Waiting for another dev-cache run: {}",
                        holder.as_ref().map_or_else(
                            || "a process that holds ~/.dev-cache.lock".to_owned(),
                            Holder::describe
                        )
                    )
                },
                |r| r.told_to_queue(ctx.paths.volume_name()),
            );
        if text != told {
            progress(&Json::obj([
                ("type", Json::str("progress")),
                ("text", Json::str(&text)),
            ]));
            told = text;
        }
        None
    });
    match waited {
        Ok(Ok(lock)) => Ok(lock),
        Ok(Err(Waited::Eject(text))) => Err((End::Busy, text, Vec::new())),
        Ok(Err(Waited::Cancelled)) => Err(cancelled("nothing was changed")),
        Err(e) => Err((End::Failed, e.message().to_owned(), Vec::new())),
    }
}
