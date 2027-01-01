//! The lifecycle commands of the contract: `setup`, `repair`, `uninstall`,
//! `start` and `stop`.
//!
//! Each takes the lock as the terminal's commands do, but waits for it
//! [`LOCK_WAIT`], then ends `busy`. Each answers `adapter cancel` between
//! its steps. Each records itself in `last_action` once it changes
//! something, never when it refuses or asks first.
//!
//! `setup` is `init` with Agent Watch's answers. It asks before it takes
//! anything over (another copy's service, a volume to mark), in the
//! contract's two steps, with a token bound to the answers and to what it
//! asked. `start` and `stop` never touch the volume.

use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use super::state::{self as adapter_state, Action, Update};
use super::{End, Env, Ran, answered_volume, other_copy, token};
use crate::access::{self, Gate};
use crate::agent;
use crate::app::Ctx;
use crate::doctor;
use crate::error::{Error, Result};
use crate::events;
use crate::fs::Fs;
use crate::json::Json;
use crate::lock::{self, Lock};
use crate::ops::{self, Change};
use crate::paths::{self, Paths};
use crate::state::{State, Status};
use crate::switch;
use crate::tools::{self, Mechanism, TOOLS, Tool};
use crate::volume::{self, Volume};

/// The commands, as the contract names them.
pub(super) const COMMANDS: [&str; 5] = ["setup", "repair", "uninstall", "start", "stop"];

/// The commands that take `--confirm`. Only `setup` asks; the others
/// accept a token and leave it alone.
pub(super) const CONFIRMED: [&str; 3] = ["setup", "repair", "uninstall"];

/// How long a lifecycle command waits for the lock, as the contract has it.
const LOCK_WAIT: Duration = Duration::from_secs(10);

/// How often a wait for the lock looks for its cancel mark.
const LOOK: Duration = Duration::from_secs(1);

/// The caches `init`'s checklist offers before anything is set up.
const FIRST_TOOLS: [&str; 2] = ["go-build", "go-mod"];

/// The `setup` of `describe`: its questions, from `state.json` and the
/// registry alone (`init`'s checklist shows each tool's setting through
/// `go env` and `launchctl`, which `describe` may not run).
pub(super) fn described(fs: &dyn Fs, paths: &Paths) -> Json {
    let state = State::load(fs, paths).ok().flatten();
    let on = |tool: &Tool| {
        state.as_ref().map_or_else(
            || FIRST_TOOLS.contains(&tool.id),
            |s| {
                s.tools
                    .get(tool.id)
                    .is_some_and(|r| r.status != Status::Restoring)
            },
        )
    };
    let options = TOOLS
        .iter()
        .map(|t| {
            let mut pairs = vec![
                ("id".to_owned(), Json::str(t.id)),
                ("title".to_owned(), Json::str(t.what)),
                (
                    "state".to_owned(),
                    Json::str(if on(t) { "on" } else { "off" }),
                ),
            ];
            if t.id == "tart" {
                pairs.push((
                    "note".to_owned(),
                    Json::str("Existing VMs stay in ~/.tart until moved by hand."),
                ));
            }
            Json::Obj(pairs)
        })
        .collect();
    let volume = state.map_or_else(|| paths::DEFAULT_VOLUME_NAME.to_owned(), |s| s.volume_name);
    Json::obj([
        ("touches_removable_volume", Json::Bool(true)),
        // A stopped service stays stopped.
        ("starts_service", Json::Bool(!agent::is_stopped(fs, paths))),
        (
            "questions",
            Json::Arr(vec![
                Json::obj([
                    ("id", Json::str("tools")),
                    ("kind", Json::str("choose_many")),
                    ("title", Json::str("Caches to move")),
                    ("options", Json::Arr(options)),
                ]),
                Json::obj([
                    ("id", Json::str("volume")),
                    ("kind", Json::str("text")),
                    ("title", Json::str("Volume name")),
                    ("default", Json::str(volume)),
                    ("max_length", Json::Int(255)),
                ]),
            ]),
        ),
    ])
}

/// Runs `command`, one of [`COMMANDS`].
pub(super) fn run(
    env: &Env<'_>,
    paths: &Paths,
    command: &str,
    answers: Option<&Path>,
    confirm: Option<&str>,
    progress: &dyn Fn(&Json),
) -> Ran {
    match (command, answers) {
        ("setup", Some(file)) => setup(env, paths, file, confirm, progress),
        ("setup", None) => (
            End::Arguments,
            "setup needs --answers".to_owned(),
            Vec::new(),
        ),
        ("uninstall", _) => uninstall(env, paths, progress),
        _ => set_up(env, paths, command, progress),
    }
}

/// `repair`, `start` and `stop`: each needs the setup.
fn set_up(env: &Env<'_>, paths: &Paths, command: &str, progress: &dyn Fn(&Json)) -> Ran {
    let state = match required(env.fs, paths) {
        Ok(state) => state,
        Err(ran) => return ran,
    };
    let ctx = context(env, paths, &state.volume_name);
    let _lock = match take_lock(&ctx, progress) {
        Ok(lock) => lock,
        Err(ran) => return ran,
    };
    // Read again: the setup can change while the lock is waited for.
    let state = match required(env.fs, paths) {
        Ok(state) => state,
        Err(ran) => return ran,
    };
    let ctx = context(env, paths, &state.volume_name);
    match command {
        "repair" => repair(&ctx),
        "start" => start(&ctx),
        _ => stop(&ctx),
    }
}

fn required(fs: &dyn Fs, paths: &Paths) -> std::result::Result<State, Ran> {
    match State::load(fs, paths) {
        Ok(Some(state)) => Ok(state),
        Ok(None) => Err((
            End::Refused("not_set_up"),
            "dev-cache is not set up".to_owned(),
            Vec::new(),
        )),
        Err(e) => Err(failed(&e)),
    }
}

fn context<'a>(env: &Env<'a>, paths: &Paths, volume_name: &str) -> Ctx<'a> {
    Ctx {
        paths: paths.clone().with_volume_name(volume_name),
        fs: env.fs,
        sys: env.sys,
        exe: env.exe.clone(),
    }
}

fn failed(e: &Error) -> Ran {
    (End::Failed, e.message().to_owned(), Vec::new())
}

fn cancelled(left: &str) -> Ran {
    (End::Cancelled, format!("Cancelled: {left}"), Vec::new())
}

/// How a wait for the lock ended without it.
enum Waited {
    /// [`LOCK_WAIT`] passed; who held it, if known.
    Busy(Option<lock::Holder>),
    /// `adapter cancel` asked.
    Cancelled,
}

/// Takes the lock within [`LOCK_WAIT`], telling once in `progress` whom it
/// waits for, or ends `busy`; answers a cancel once a second meanwhile.
fn take_lock(ctx: &Ctx<'_>, progress: &dyn Fn(&Json)) -> std::result::Result<Lock, Ran> {
    let mut next = Duration::ZERO;
    let mut told = false;
    let waited = lock::acquire_while(&ctx.paths, ctx.sys, &mut |waited, holder| {
        if waited < next {
            return None;
        }
        next = waited + LOOK;
        if ctx.sys.cancelled() {
            return Some(Waited::Cancelled);
        }
        if waited >= LOCK_WAIT {
            return Some(Waited::Busy(holder()));
        }
        if !told {
            told = true;
            progress(&Json::obj([
                ("type", Json::str("progress")),
                (
                    "text",
                    Json::str(format!("Waiting for {}", holding(holder()))),
                ),
            ]));
        }
        None
    });
    match waited {
        Ok(Ok(lock)) => Ok(lock),
        Ok(Err(Waited::Busy(holder))) => Err((
            End::Busy,
            format!("Busy: {} holds dev-cache's lock", holding(holder)),
            Vec::new(),
        )),
        Ok(Err(Waited::Cancelled)) => Err(cancelled("nothing was changed")),
        Err(e) => Err(failed(&e)),
    }
}

fn holding(holder: Option<lock::Holder>) -> String {
    holder.map_or_else(
        || "another process".to_owned(),
        |h| format!("another dev-cache run, {}", h.describe()),
    )
}

/// Records the start of `id` in `last_action`; returns when it started.
fn begin(ctx: &Ctx<'_>, id: &'static str) -> i64 {
    let started_at = events::secs(ctx.sys.now());
    adapter_state::write(
        ctx,
        &Update {
            action: Some(Action {
                id,
                started_at,
                ended: None,
            }),
            ..Update::default()
        },
    );
    started_at
}

/// Records how `id`, started at `started_at`, ended.
fn finish(ctx: &Ctx<'_>, id: &'static str, started_at: i64, ran: &Ran) {
    let outcome = match ran.0 {
        End::Done | End::Confirm { .. } => "done",
        End::Cancelled => "cancelled",
        End::Failed | End::FailedWith(_) => "failed",
        _ => "refused",
    };
    adapter_state::write(
        ctx,
        &Update {
            action: Some(Action {
                id,
                started_at,
                ended: Some((events::secs(ctx.sys.now()), outcome, ran.1.clone())),
            }),
            ..Update::default()
        },
    );
}

/// `lines`, each a `log` line.
pub(super) fn logs(lines: &[String]) -> Vec<Json> {
    lines
        .iter()
        .map(|text| {
            Json::obj([
                ("type", Json::str("log")),
                ("text", Json::str(text)),
                ("level", Json::str("info")),
            ])
        })
        .collect()
}

/// Whether something with the volume's name is in the volumes folder,
/// which alone is listed: nothing of the volume is read.
fn mounted(ctx: &Ctx<'_>) -> bool {
    !matches!(volume::untouched(ctx.fs, &ctx.paths), Volume::Absent)
}

/// How a command that would reach the volume ends without access: refused
/// while the disk is there, and failed when access cannot be told. With
/// the gate closed and no disk, it goes on without touching the volume.
fn access_refusal(ctx: &Ctx<'_>, gate: &Gate) -> Option<Ran> {
    match gate {
        Gate::Closed(why) if mounted(ctx) => Some((
            End::Refused("no_access"),
            format!("{why}: allow access first"),
            Vec::new(),
        )),
        Gate::Open | Gate::Closed(_) => None,
        Gate::Unknown(why) => Some((End::Failed, why.clone(), Vec::new())),
    }
}

/// `stop`: the service stays stopped until `start`.
fn stop(ctx: &Ctx<'_>) -> Ran {
    if let Some(ran) = other_copy(ctx) {
        return ran;
    }
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    let started_at = begin(ctx, "stop");
    let ran = match agent::stop(ctx) {
        Ok(changed) => {
            let mut text = if changed {
                "The service is stopped until Start".to_owned()
            } else {
                "The service was stopped already".to_owned()
            };
            if let Some(note) = agent::eject_note(ctx) {
                let _ = write!(text, "; {note}");
            }
            // Only the service sets them at login (`launchctl setenv`).
            let vars = env_vars(ctx);
            if !vars.is_empty() {
                let _ = write!(
                    text,
                    "; from the next login until Start, apps opened from the Dock or Finder do \
                     not get {}",
                    vars.join(", ")
                );
            }
            (End::Done, text, Vec::new())
        }
        Err(e) => failed(&e),
    };
    finish(ctx, "stop", started_at, &ran);
    ran
}

/// `start`: the service of this copy loaded, or a run now if it is.
fn start(ctx: &Ctx<'_>) -> Ran {
    if let Some(ran) = other_copy(ctx) {
        return ran;
    }
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    let started_at = begin(ctx, "start");
    let ran = match agent::start(ctx) {
        Ok(true) => (End::Done, "The service is running".to_owned(), Vec::new()),
        Ok(false) => (
            End::Done,
            "The service was running; a run starts now".to_owned(),
            Vec::new(),
        ),
        Err(e) => failed(&e),
    };
    finish(ctx, "start", started_at, &ran);
    ran
}

/// `ran` of a command that may have moved the link, with the eject note of
/// a stopped service, both in what Agent Watch shows of a text. Done, the
/// note comes first: the rest may be cut. Cancelled or failed, why comes
/// first, cut to its end, with all of it in a `log` line.
pub(super) fn with_eject_note(ctx: &Ctx<'_>, mut ran: Ran) -> Ran {
    if !matches!(ran.0, End::Done | End::Cancelled | End::Failed) {
        return ran;
    }
    let Some(note) = agent::eject_note(ctx) else {
        return ran;
    };
    if ran.0 == End::Done {
        ran.1 = format!("{note}; {}", ran.1);
        return ran;
    }
    let text = adapter_state::with_note(&ran.1, &note);
    if !text.starts_with(&ran.1) {
        ran.2.extend(logs(std::slice::from_ref(&ran.1)));
    }
    ran.1 = text;
    ran
}

/// A finished `repair`, then what it cannot bring back: with no cache in
/// the settings (an `init` or `setup` that stopped before it saved them, or
/// one asked for none), it has none to set up.
fn with_no_caches_note(ctx: &Ctx<'_>, mut ran: Ran) -> Ran {
    if ran.0 == End::Done
        && State::load(ctx.fs, &ctx.paths).is_ok_and(|s| s.is_some_and(|s| s.tools.is_empty()))
    {
        ran.1
            .push_str("; no caches are set up: set up again to choose them");
    }
    ran
}

/// The variables the service gives apps for the tools set up.
fn env_vars(ctx: &Ctx<'_>) -> Vec<&'static str> {
    let Ok(Some(state)) = State::load(ctx.fs, &ctx.paths) else {
        return Vec::new();
    };
    state
        .tools
        .iter()
        .filter(|(_, r)| r.status != Status::Restoring)
        .filter_map(|(id, _)| match tools::find(id)?.mechanism {
            Mechanism::EnvVar(var) => Some(var),
            _ => None,
        })
        .collect()
}

/// `repair`: `doctor --fix`'s repairs. It never asks.
fn repair(ctx: &Ctx<'_>) -> Ran {
    if let Some(ran) = other_copy(ctx) {
        return ran;
    }
    if let Some(ran) = access_refusal(ctx, &access::gate(ctx)) {
        return ran;
    }
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    crate::recovering::moved_on(ctx);
    let started_at = begin(ctx, "repair");
    let stop = || ctx.sys.cancelled();
    let ran = match doctor::repair_locked(ctx, switch::By::Agent, &stop) {
        Ok(r) if !r.done => {
            let mut ran = cancelled("repair again to finish");
            ran.2 = logs(&r.fixed);
            ran
        }
        Ok(r) if r.fixed.is_empty() => (End::Done, "Nothing needed repair".to_owned(), Vec::new()),
        Ok(r) => (
            End::Done,
            format!("Repaired: {}", r.fixed.join("; ")),
            logs(&r.fixed),
        ),
        Err(e) if ctx.sys.cancelled() => cancelled(&format!("{}; repair again", e.message())),
        Err(e) if e.is_for_eject() => cancelled(e.message()),
        Err(e) => failed(&e),
    };
    let ran = with_no_caches_note(ctx, ran);
    // A stopped service leaves the link where the repair put it.
    let ran = with_eject_note(ctx, ran);
    finish(ctx, "repair", started_at, &ran);
    ran
}

/// `uninstall`: the terminal's, without asking (Agent Watch asked). Before
/// `init`, it removes what of the service and the link it finds.
fn uninstall(env: &Env<'_>, paths: &Paths, progress: &dyn Fn(&Json)) -> Ran {
    let name = |fs: &dyn Fs| match State::load(fs, paths) {
        Ok(state) => {
            Ok(state.map_or_else(|| paths::DEFAULT_VOLUME_NAME.to_owned(), |s| s.volume_name))
        }
        Err(e) => Err(failed(&e)),
    };
    let ctx = match name(env.fs) {
        Ok(n) => context(env, paths, &n),
        Err(ran) => return ran,
    };
    let _lock = match take_lock(&ctx, progress) {
        Ok(lock) => lock,
        Err(ran) => return ran,
    };
    let ctx = match name(env.fs) {
        Ok(n) => context(env, paths, &n),
        Err(ran) => return ran,
    };
    let ctx = &ctx;
    if let Some(ran) = other_copy(ctx) {
        return ran;
    }
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    // The flag an eject saved goes back on its volume only with access.
    let open = access::gate(ctx) == Gate::Open;
    let started_at = begin(ctx, "uninstall");
    let probe = |expected: Option<&str>| {
        if open {
            volume::probe(ctx.fs, ctx.sys, &ctx.paths, expected)
        } else {
            Volume::Absent
        }
    };
    let stop = || ctx.sys.cancelled();
    let ran = match ops::uninstall_locked(ctx, probe, &stop) {
        // Agent Watch's state file is gone with the rest.
        Ok(u) if u.done => {
            return (
                End::Done,
                format!(
                    "dev-cache is removed: every cache setting is restored; the data stays in {} \
                     and on the disk",
                    ctx.paths.local_target().display()
                ),
                logs(&[ops::change_lines(&u.changes), u.sandbox].concat()),
            );
        }
        Ok(u) => {
            let mut ran = cancelled(&format!(
                "{} of the caches restored, the service left; remove again to finish",
                u.changes.len()
            ));
            ran.2 = logs(&ops::change_lines(&u.changes));
            ran
        }
        Err(e) if ctx.sys.cancelled() => cancelled(&format!("{}; remove again", e.message())),
        Err(e) => failed(&e),
    };
    finish(ctx, "uninstall", started_at, &ran);
    ran
}

/// Agent Watch's answers to `setup`'s questions.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Answers {
    /// The caches to move, in the order given.
    tools: Vec<&'static Tool>,
    /// The volume's name, when given.
    volume: Option<String>,
}

/// The answers in `file`, or `refused` `answers` naming the question.
fn read_answers(fs: &dyn Fs, file: &Path) -> std::result::Result<Answers, Ran> {
    let refuse = |why: String| (End::Refused("answers"), why, Vec::new());
    let volume = answered_volume(fs, file).map_err(|(end, text)| (end, text, Vec::new()))?;
    let doc = fs
        .read_to_string(file)
        .ok()
        .and_then(|t| Json::parse(&t).ok())
        .ok_or_else(|| refuse(format!("{} is not a JSON object", file.display())))?;
    let list = doc
        .get("tools")
        .ok_or_else(|| refuse("Caches to move: no answer".to_owned()))?
        .as_array()
        .ok_or_else(|| refuse("Caches to move: the answer is not a list".to_owned()))?;
    let mut tools: Vec<&'static Tool> = Vec::new();
    for item in list {
        let id = item
            .as_str()
            .ok_or_else(|| refuse("Caches to move: an answer is not text".to_owned()))?;
        let tool = tools::find(id).ok_or_else(|| refuse(format!("Caches to move: no `{id}`")))?;
        if !tools.iter().any(|t| t.id == tool.id) {
            tools.push(tool);
        }
    }
    Ok(Answers { tools, volume })
}

/// `setup --answers <file>`.
fn setup(
    env: &Env<'_>,
    paths: &Paths,
    file: &Path,
    confirm: Option<&str>,
    progress: &dyn Fn(&Json),
) -> Ran {
    let answers = match read_answers(env.fs, file) {
        Ok(a) => a,
        Err(ran) => return ran,
    };
    // The answered name, else the settings', else `init`'s.
    let ctx_now = |fs: &dyn Fs| match State::load(fs, paths) {
        Ok(state) => {
            let name = answers
                .volume
                .clone()
                .or_else(|| state.as_ref().map(|s| s.volume_name.clone()))
                .unwrap_or_else(|| paths::DEFAULT_VOLUME_NAME.to_owned());
            Ok((context(env, paths, &name), state))
        }
        Err(e) => Err(failed(&e)),
    };
    let ctx = match ctx_now(env.fs) {
        Ok((ctx, _)) => ctx,
        Err(ran) => return ran,
    };
    let _lock = match take_lock(&ctx, progress) {
        Ok(lock) => lock,
        Err(ran) => return ran,
    };
    match ctx_now(env.fs) {
        Ok((ctx, state)) => setup_locked(&ctx, state, &answers, confirm),
        Err(ran) => ran,
    }
}

/// What `setup` takes over, which it asks about first.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Takes {
    /// The other copy the service runs.
    service_from: Option<PathBuf>,
    /// The volume of the name it marks, and its UUID: one with no marker,
    /// or one marked for itself though not the disk the settings name (a
    /// disk reformatted or replaced under the same name, or a setup that
    /// stopped between the mark and its save).
    mark: Option<(PathBuf, String)>,
    /// The UUID of the disk it replaces, when one is recorded for the name.
    replaces: Option<String>,
    /// Whether it carries a marker of its own UUID already.
    marked: bool,
}

impl Takes {
    const fn asks(&self) -> bool {
        self.service_from.is_some() || self.mark.is_some()
    }

    /// What a token stands for: the answers and what was asked.
    fn subject(&self, ctx: &Ctx<'_>, answers: &Answers) -> Json {
        let mut tools: Vec<&str> = answers.tools.iter().map(|t| t.id).collect();
        tools.sort_unstable();
        Json::obj([
            (
                "tools",
                Json::Arr(tools.into_iter().map(Json::str).collect()),
            ),
            ("volume", Json::str(ctx.paths.volume_name())),
            (
                "service_from",
                Json::opt_str(self.service_from.as_ref().map(|p| p.display().to_string())),
            ),
            (
                "mark",
                self.mark.as_ref().map_or(Json::Null, |(mount, uuid)| {
                    Json::obj([
                        ("mount", Json::str(mount.display().to_string())),
                        ("uuid", Json::str(uuid)),
                        ("replaces", Json::opt_str(self.replaces.clone())),
                    ])
                }),
            ),
        ])
    }
}

/// [`setup`] with the lock held.
fn setup_locked(
    ctx: &Ctx<'_>,
    state: Option<State>,
    answers: &Answers,
    confirm: Option<&str>,
) -> Ran {
    if let Err(e) = ops::check_uv(ctx, state.as_ref(), &answers.tools) {
        return (End::Refused("answers"), e.message().to_owned(), Vec::new());
    }
    // Read with the `needed` that setup writes where there is no record.
    let gate = match access::Record::load(ctx.fs, &ctx.paths) {
        Ok(None) => {
            Gate::Closed("dev-cache has not been granted access to removable volumes".to_owned())
        }
        _ => access::gate(ctx),
    };
    if let Gate::Unknown(why) = &gate {
        return (End::Failed, why.clone(), Vec::new());
    }
    let mut takes = Takes {
        service_from: agent::other_copy(ctx),
        mark: None,
        replaces: None,
        marked: false,
    };
    // Only with access is the volume looked at.
    if gate == Gate::Open {
        // A UUID recorded for a volume of another name is not this one's.
        let expected = state
            .as_ref()
            .filter(|s| s.volume_name == ctx.paths.volume_name())
            .and_then(|s| s.volume_uuid.as_deref());
        match volume::probe(ctx.fs, ctx.sys, &ctx.paths, expected) {
            Volume::Unmarked { mount } => match ctx.sys.volume_uuid(&mount) {
                Ok(uuid) => {
                    // It may be the disk recorded, reformatted, or another
                    // one while that is away: the question says which.
                    takes.replaces = expected.filter(|old| *old != uuid).map(str::to_owned);
                    takes.mark = Some((mount, uuid));
                }
                // Why comes last: Agent Watch cuts a long text.
                Err(e) => {
                    return failed(&Error::new(format!(
                        "Cannot use {}: its UUID cannot be read. Check it with `diskutil info`, \
                         detach it or name another volume, then set up again ({e})",
                        mount.display()
                    )));
                }
            },
            // Foreign only for the UUID recorded: the answers name it.
            Volume::Foreign { .. } if expected.is_some() => {
                if let Volume::Ready { mount, uuid } =
                    volume::probe(ctx.fs, ctx.sys, &ctx.paths, None)
                {
                    takes.mark = Some((mount, uuid));
                    takes.replaces = expected.map(str::to_owned);
                    takes.marked = true;
                }
            }
            _ => {}
        }
    }
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    let subject = takes.subject(ctx, answers);
    // A token is used once, whatever it is good for.
    let confirmed = confirm.and_then(|t| token::take_for(ctx, t, "setup"));
    if takes.asks() && confirmed.as_ref() != Some(&subject) {
        return ask(ctx, &takes, subject);
    }
    // The service moves before access is looked at: `grant-access` refuses
    // while another copy runs it, so this is the way out.
    let closed = match &gate {
        Gate::Closed(why) if mounted(ctx) => Some(why.clone()),
        _ => None,
    };
    if let (Some(why), Some(theirs)) = (&closed, &takes.service_from) {
        // Before the load: the moved service's first run would otherwise
        // find no record, an open gate, and reach the volume under a
        // signature macOS never allowed.
        if let Err(e) = access::record_needed(ctx) {
            return failed(&e);
        }
        crate::recovering::moved_on(ctx);
        let started_at = begin(ctx, "setup");
        let ran = match agent::install(ctx) {
            Ok(_) => (
                End::Refused("no_access"),
                format!(
                    "The service now runs this copy instead of {}; {why}: allow access, then set \
                     up again",
                    theirs.display()
                ),
                Vec::new(),
            ),
            Err(e) => failed(&e),
        };
        finish(ctx, "setup", started_at, &ran);
        return ran;
    }
    if let Some(why) = closed {
        return (
            End::Refused("no_access"),
            format!("{why}: allow access first, then set up"),
            Vec::new(),
        );
    }
    if let Err(e) = access::record_needed(ctx) {
        return failed(&e);
    }
    crate::recovering::moved_on(ctx);
    let started_at = begin(ctx, "setup");
    let mut saved = false;
    let steps = steps(ctx, state, answers, takes.mark.as_ref(), &mut saved);
    let ran = ended_setup(ctx, answers, &gate, steps, saved);
    let ran = with_eject_note(ctx, ran);
    finish(ctx, "setup", started_at, &ran);
    ran
}

/// What a `setup` that ran its steps ends with; `saved` says whether
/// they made their first save.
fn ended_setup(
    ctx: &Ctx<'_>,
    answers: &Answers,
    gate: &Gate,
    steps: Result<(Vec<String>, Option<Volume>)>,
    saved: bool,
) -> Ran {
    match steps {
        Ok((lines, Some(found))) => (
            End::Done,
            finished_text(ctx, answers, gate, &found),
            logs(&lines),
        ),
        Ok((lines, None)) => {
            let mut ran = cancelled("the setup is not finished; Repair finishes it");
            ran.2 = logs(&lines);
            ran
        }
        Err(e) if e.is_for_eject() => cancelled(e.message()),
        // Stopped before its first save: nothing for Repair to finish.
        Err(e) if !saved && ctx.sys.cancelled() => {
            cancelled(&format!("{}; set up again", e.message()))
        }
        Err(e) if !saved => (
            End::Failed,
            format!("{}; set up again", e.message()),
            Vec::new(),
        ),
        Err(e) if ctx.sys.cancelled() => cancelled(&format!(
            "{}; the setup is not finished; Repair finishes it",
            e.message()
        )),
        Err(e) => failed(&e),
    }
}

/// What a finished `setup` says.
fn finished_text(ctx: &Ctx<'_>, answers: &Answers, gate: &Gate, found: &Volume) -> String {
    let caches = if answers.tools.is_empty() {
        "no caches".to_owned()
    } else {
        answers
            .tools
            .iter()
            .map(|t| t.id)
            .collect::<Vec<_>>()
            .join(", ")
    };
    let name = ctx.paths.volume_name();
    let mut text = match found {
        _ if *gate != Gate::Open => {
            // `grant-access` starts no stopped service.
            let then = if agent::stopped(ctx) {
                "; Repair or Start then moves it"
            } else {
                ""
            };
            format!(
                "Set up: {caches} on the {name} disk, kept on this Mac until access to the disk is \
                 allowed{then}"
            )
        }
        Volume::Ready { .. } if agent::link_on_disk(ctx) => {
            format!("Set up: {caches} on the {name} disk")
        }
        // The switch waits: a build runs, or a recovery is owed.
        Volume::Ready { .. } => {
            let then = if agent::stopped(ctx) {
                "Repair or Start moves it"
            } else {
                "the service moves it"
            };
            format!(
                "Set up: {caches} for the {name} disk, kept on this Mac while the switch to it \
                 waits; {then} once it can"
            )
        }
        // Not attached yet, and nothing moves the link when it is.
        Volume::Absent | Volume::NotMounted { .. } if agent::stopped(ctx) => format!(
            "Set up: {caches} for the {name} disk, kept on this Mac until it is attached; \
             Repair or Start then moves it"
        ),
        // Not attached yet: the link follows it when it is.
        Volume::Absent | Volume::NotMounted { .. } => {
            format!("Set up: {caches} on the {name} disk")
        }
        // Rejected, and the link left where it was (`denied`, `hung`).
        rejected if agent::link_on_disk(ctx) => {
            format!(
                "Set up: {caches} on the {name} disk; {}",
                rejected.describe()
            )
        }
        rejected => format!(
            "Set up: {caches}, kept on this Mac: {}",
            rejected.describe()
        ),
    };
    if agent::stopped(ctx) {
        text.push_str("; the service stays stopped until Start");
    }
    text
}

/// `needs_confirmation` for what `setup` would take over.
fn ask(ctx: &Ctx<'_>, takes: &Takes, subject: Json) -> Ran {
    let (token, expires_at) = match token::issue_for(ctx, "setup", subject) {
        Ok(t) => t,
        Err(e) => return failed(&e),
    };
    let mut what = Vec::new();
    if let Some(theirs) = &takes.service_from {
        what.push(format!(
            "move the service from {} to this copy, {}",
            theirs.display(),
            ctx.exe.display()
        ));
    }
    match (&takes.mark, &takes.replaces) {
        (Some((mount, uuid)), Some(old)) if takes.marked => what.push(format!(
            "use the volume at {} in place of the disk set up before (UUID {old}): it already \
             carries a dev-cache marker of its own (UUID {uuid})",
            mount.display()
        )),
        (Some((mount, uuid)), Some(old)) => what.push(format!(
            "take the volume at {} (UUID {uuid}) for dev-cache in place of the disk set up \
             before (UUID {old})",
            mount.display()
        )),
        (Some((mount, _)), None) => what.push(format!(
            "take the volume at {} for dev-cache",
            mount.display()
        )),
        _ => {}
    }
    let end = End::Confirm {
        token,
        expires_at,
        holders: Json::Arr(Vec::new()),
    };
    (
        end,
        format!("Set up dev-cache and {}?", what.join(", and ")),
        Vec::new(),
    )
}

/// `init`'s steps under the lock: the mark, the state, the local folder,
/// the switch, the tools and the service. The first save holds the volume,
/// its UUID and every tool's record, so that an interruption after it
/// leaves `partial`, which `repair` finishes; `saved` says whether it was
/// made. Returns the lines for people and, when it got to its end, what
/// its switch found where the volume should be; `None` when a cancel
/// stopped it between two steps.
fn steps(
    ctx: &Ctx<'_>,
    state: Option<State>,
    answers: &Answers,
    mark: Option<&(PathBuf, String)>,
    saved: &mut bool,
) -> Result<(Vec<String>, Option<Volume>)> {
    let mut lines = Vec::new();
    switch::current_link(ctx)?;
    let mut state = state.unwrap_or_else(|| State::new(ctx.paths.volume_name().to_owned()));
    if state.volume_name != ctx.paths.volume_name() {
        // The UUID was the old volume's.
        ctx.paths.volume_name().clone_into(&mut state.volume_name);
        state.volume_uuid = None;
    }
    // What the switch waits for: the processes of tools whose settings are
    // applied, not of those this setup has yet to apply (as in `init`).
    let applied: Vec<String> = state.tools.keys().cloned().collect();
    // Every answer goes into the first save: from then on an interruption
    // anywhere, a cancel, the contract's SIGTERM or the hang watcher,
    // leaves `partial`, which Repair finishes. Before it, nothing but the
    // marker changes.
    let wanted = &answers.tools;
    let unwanted: Vec<String> = applied
        .iter()
        .filter(|id| !wanted.iter().any(|t| t.id == id.as_str()))
        .cloned()
        .collect();
    let mut added = Vec::new();
    for tool in wanted {
        if ops::add_previous(ctx, &mut state, tool)? {
            added.push(tool);
        } else if let Some(record) = state.tools.get_mut(tool.id) {
            // Asked for again after a disable was cut off: Repair would
            // finish restoring it.
            if record.status == Status::Restoring {
                record.status = Status::Applying;
            }
        }
    }
    for id in &unwanted {
        if let Some(record) = state.tools.get_mut(id) {
            record.status = Status::Restoring;
        }
    }
    // Marked before the save, so that its UUID is in it: only `setup`
    // marks a disk, and Repair could not finish that. The disk just marked
    // is the volume, whatever was recorded: a replaced or reformatted one
    // would otherwise read as foreign.
    if let Some((mount, _)) = mark {
        let uuid = ops::mark_volume(ctx, mount)?;
        lines.push(format!("marked {} (UUID {uuid})", mount.display()));
        state.volume_uuid = Some(uuid);
    } else if access::gate(ctx) == Gate::Open
        && state.volume_uuid.is_none()
        && let Volume::Ready { uuid, .. } = volume::probe(ctx.fs, ctx.sys, &ctx.paths, None)
    {
        state.volume_uuid = Some(uuid);
    }
    ctx.save(&state)?;
    *saved = true;
    for tool in added {
        ctx.log(&format!(
            "{}: recorded previous setting of {}",
            tool.id,
            tool.mechanism.var()
        ));
    }
    ctx.mkdir(&ctx.paths.local_target())?;
    if ctx.sys.cancelled() {
        return Ok((lines, None));
    }
    // Without access, as the LaunchAgent: nothing of the volume touched,
    // the link local.
    let mut switching = state.clone();
    switching.tools.retain(|id, _| applied.contains(id));
    let switched = switch::run_for_agent(ctx, &switching)?;
    lines.extend(switched.lines());
    let mut changes: Vec<(&'static str, Change)> = Vec::new();
    for tool in wanted {
        if ctx.sys.cancelled() {
            lines.extend(ops::change_lines(&changes));
            return Ok((lines, None));
        }
        changes.push((tool.id, ops::enable(ctx, &mut state, tool)?));
    }
    for id in &unwanted {
        if ctx.sys.cancelled() {
            lines.extend(ops::change_lines(&changes));
            return Ok((lines, None));
        }
        let change = ops::disable(ctx, &mut state, id)?;
        changes.push((tools::find(id).map_or("unknown", |t| t.id), change));
    }
    lines.extend(ops::change_lines(&changes));
    lines.extend(crate::codex::follow(ctx, &mut state)?);
    if ctx.sys.cancelled() {
        return Ok((lines, None));
    }
    let installed = agent::install(ctx)?;
    lines.push(
        match (agent::stopped(ctx), installed) {
            (true, _) => "the service stays stopped until Start",
            (false, true) => "the service is installed and loaded",
            (false, false) => "the service was installed already",
        }
        .to_owned(),
    );
    Ok((lines, Some(switched.volume)))
}

#[cfg(test)]
mod tests;
