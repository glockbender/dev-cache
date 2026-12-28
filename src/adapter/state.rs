//! Agent Watch's state file, `agentwatch-state.json` beside dev-cache's own
//! state: what Agent Watch shows without running dev-cache.
//!
//! Its format is the contract's, version 1. It is written whole, atomically
//! and only under the lock: by the LaunchAgent at the start and the end of
//! each run, and by `eject` at the start and the end of each eject. Each
//! write reads the last one for what it does not know itself: the last
//! run, the last action and since when the LaunchAgent waits. A write that
//! fails is logged and never fails the command. Nothing is written while
//! dev-cache is not set up, and `uninstall` removes the file.
//!
//! Building it reads no file on the volume or behind the link: the link
//! itself, the internal state, event and access files and `launchctl`.

use std::path::{Path, PathBuf};

use crate::access::Record;
use crate::app::Ctx;
use crate::events::{self, Events};
use crate::force::{Holding, Mode};
use crate::json::Json;
use crate::paths::Paths;
use crate::recovering;
use crate::state::{State, Status};
use crate::switch::{self, Outcome, Switch};
use crate::sys::{Holder, Proc};
use crate::volume::Volume;
use crate::watch;

/// The most holders a list keeps: the file must stay far below the 64 KB
/// Agent Watch reads.
const MAX_HOLDERS: usize = 50;

/// How long a status line holds: a loaded LaunchAgent rewrites it every
/// minute.
const VALID_FOR: i64 = 180;

/// The longest text Agent Watch shows whole.
const MAX_TEXT: usize = 200;

/// What a write knows beyond what it reads afresh.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Update {
    /// A LaunchAgent run started or ended.
    pub run: Option<Run>,
    /// An action started or ended.
    pub action: Option<Action>,
    /// What the LaunchAgent waits for now; `None` keeps the last.
    pub held_by: Option<Held>,
    /// Why the switch just made failed.
    pub switch_error: Option<String>,
    /// The last action to put back, in place of one that started and asked
    /// again having changed nothing; `null` for none.
    pub restored: Option<Json>,
    /// Written in the middle of a command: an action without an end is
    /// still under way.
    pub goes_on: bool,
}

/// A LaunchAgent run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Run {
    /// Started at, in seconds since 1970.
    Started(i64),
    /// Ended.
    Ended {
        /// When it started.
        started_at: i64,
        /// When it ended.
        ended_at: i64,
        /// Its exit code and why, if it failed.
        error: Option<(u8, String)>,
    },
}

/// An action of the contract's (`eject`, `eject-force`, `switch-force`,
/// `prune-local`), run by hand or by Agent Watch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    /// Its id.
    pub id: &'static str,
    /// When it started.
    pub started_at: i64,
    /// When it ended, with the contract's `outcome` and a text; none while
    /// it runs.
    pub ended: Option<(i64, &'static str, String)>,
}

/// What keeps processes from the LaunchAgent or the volume, by the
/// contract's `held_by`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Held {
    /// Nothing.
    Nothing,
    /// `reason` (`in_use`, `switch`, `recovery`) and the processes.
    By {
        /// The contract's reason.
        reason: &'static str,
        /// The processes, at most 50.
        list: Vec<Holding>,
        /// Why `lsof` failed, when that holds the switch too.
        lsof_failed: Option<String>,
    },
}

/// Writes the file. Call it with the lock held.
pub fn write(ctx: &Ctx<'_>, update: &Update) {
    let _ = write_guarded(ctx, update);
}

/// Records an eject's start under the command lock and returns the previous
/// action so it can be restored if the eject asks for confirmation again.
pub(crate) fn start_action(ctx: &Ctx<'_>, update: &Update) -> Option<Json> {
    write_guarded(ctx, update)
}

fn write_guarded(ctx: &Ctx<'_>, update: &Update) -> Option<Json> {
    // Never after the watcher took the process over and gave the lock up:
    // another run may hold it by then.
    watch::guarded(|| write_now(ctx, update))
}

fn write_now(ctx: &Ctx<'_>, update: &Update) -> Option<Json> {
    let state = match State::load(ctx.fs, &ctx.paths) {
        Ok(Some(state)) => state,
        Ok(None) => return None,
        Err(e) => {
            ctx.log(&format!("Agent Watch's state file is not written: {e}"));
            return None;
        }
    };
    let last = read(ctx);
    let doc = document(ctx, &state, last.as_ref(), update);
    save(ctx, &doc).then(|| {
        last.and_then(|last| last.get("last_action").cloned())
            .unwrap_or(Json::Null)
    })
}

/// Restores the previous action under the same command lock as the start.
pub(crate) fn restore_action(ctx: &Ctx<'_>, previous: Option<Json>) {
    let Some(previous) = previous else {
        return;
    };
    watch::guarded(|| {
        if let Some(Json::Obj(mut fields)) = read(ctx)
            && let Some((_, action)) = fields.iter_mut().find(|(key, _)| key == "last_action")
        {
            *action = closed(Some(&previous), events::secs(ctx.sys.now()));
            save(ctx, &Json::Obj(fields));
        }
    });
}

fn read(ctx: &Ctx<'_>) -> Option<Json> {
    ctx.fs
        .read_to_string(&ctx.paths.adapter_state_file())
        .ok()
        .and_then(|text| Json::parse(&text).ok())
}

fn save(ctx: &Ctx<'_>, doc: &Json) -> bool {
    let file = ctx.paths.adapter_state_file();
    // Agent Watch reads no more than 64 KB of it.
    let text = super::cap::state_file(doc.clone()).to_pretty();
    let written = ctx
        .fs
        .create_dir_all(&ctx.paths.state_dir())
        .and_then(|()| ctx.fs.write_atomic(&file, text.as_bytes()));
    if let Err(e) = written {
        ctx.log(&format!("could not write {}: {e}", file.display()));
        return false;
    }
    true
}

/// Removes the file, for `uninstall`. One that cannot be removed is
/// logged and left: the rollback goes on, and with the state gone no run
/// writes it again.
pub fn remove(ctx: &Ctx<'_>) {
    let file = ctx.paths.adapter_state_file();
    if let Err(e) = ctx.fs.remove_file(&file)
        && e.kind() != std::io::ErrorKind::NotFound
    {
        ctx.log(&format!("could not remove {}: {e}", file.display()));
    }
}

/// What the LaunchAgent waits for after the switch `s`.
///
/// The processes that hold its flip or a recovery, else, while the link is
/// on the volume, the running processes of set-up tools that may write
/// through it (from `ps`, never the volume), else nothing.
#[must_use]
pub fn held_after(ctx: &Ctx<'_>, state: &State, s: &Switch) -> Held {
    let names = switch::writers(state);
    if let Outcome::Deferred(busy) = &s.outcome {
        // Go's commands hold the switch only through a file they write on
        // the volume before its recovery: told by that file, not as running.
        let awaited = switch::awaited_writers(state);
        let mut looked = vec![ctx.paths.local_target()];
        if let (true, Volume::Ready { mount, .. }) = (s.recovery_waits, &s.volume) {
            looked.push(Paths::external_target(mount));
        }
        // A refused forced switch already surveyed its holders: no lsof
        // for those, which it may not run without a recovery owed. Of them,
        // only what the LaunchAgent waits for holds: a build it waits for,
        // or a process with a file there. A `go` listed for the VM it
        // started holds nothing of its own.
        let surveyed: &[Holding] = s.forced.as_ref().map_or(&[], |f| &f.holders);
        let rest: Vec<Proc> = busy
            .iter()
            .filter(|p| !surveyed.iter().any(|h| h.proc.pid == p.pid))
            .cloned()
            .collect();
        let found = holdings(ctx, &awaited, &rest, &looked);
        let holds = |h: &&Holding| awaited.contains(&h.proc.name.as_str()) || h.path.is_some();
        let list = busy
            .iter()
            .filter_map(|p| {
                surveyed
                    .iter()
                    .filter(holds)
                    .chain(&found)
                    .find(|h| h.proc.pid == p.pid)
                    .map(|h| Holding {
                        stoppable: false,
                        ..h.clone()
                    })
            })
            .take(MAX_HOLDERS)
            .collect();
        return Held::By {
            reason: if s.recovery_waits {
                "recovery"
            } else {
                "switch"
            },
            list,
            lsof_failed: s.lsof_failed.clone(),
        };
    }
    if matches!(s.volume, Volume::Cancelled { .. }) {
        // The link stayed where it was.
        return held_now(ctx, state);
    }
    let on_volume =
        matches!(&s.volume, Volume::Ready { mount, .. } if s.to == Paths::external_target(mount));
    if on_volume {
        in_use(ctx, &names)
    } else {
        Held::Nothing
    }
}

/// What holds the volume when no switch tells: after one that failed, or
/// before it ran. Only what is known without it: while the link is on a
/// volume, the running processes of set-up tools.
#[must_use]
pub fn held_now(ctx: &Ctx<'_>, state: &State) -> Held {
    let on_volume = ctx
        .fs
        .read_link(&ctx.paths.link())
        .ok()
        .and_then(|t| ctx.paths.mount_of(&t))
        .is_some();
    if on_volume {
        in_use(ctx, &switch::writers(state))
    } else {
        Held::Nothing
    }
}

/// The running processes of set-up tools, from `ps`, as `in_use`.
fn in_use(ctx: &Ctx<'_>, names: &[&str]) -> Held {
    match ctx.sys.processes_named(names) {
        Ok(running) => {
            // Those gone by the time the table was read ended: none holds.
            let list = holdings(ctx, names, &running, &[]);
            if list.is_empty() {
                Held::Nothing
            } else {
                Held::By {
                    reason: "in_use",
                    list,
                    lsof_failed: None,
                }
            }
        }
        Err(e) => {
            ctx.log(&format!("in use: {e}"));
            Held::Nothing
        }
    }
}

/// `procs` as the contract's holders: a process of a set-up tool as
/// `running`, any other as `lsof` finds it under one of `looked`. One no
/// longer running, or whose hold is not found, is left out. Nothing is
/// stopped for these: none is `stoppable`.
pub(crate) fn holdings(
    ctx: &Ctx<'_>,
    names: &[&str],
    procs: &[Proc],
    looked: &[PathBuf],
) -> Vec<Holding> {
    if procs.is_empty() {
        return Vec::new();
    }
    let tool = |p: &Proc| names.contains(&p.name.as_str());
    let table = ctx.sys.process_table().unwrap_or_else(|e| {
        ctx.log(&format!("held by: {e}"));
        Vec::new()
    });
    let mut held: Vec<Holder> = Vec::new();
    // Only lsof finds the others: after it failed, there are none to ask
    // it about again.
    if procs.iter().any(|p| !tool(p)) {
        for path in looked {
            match ctx.sys.holders(path) {
                Ok(h) => held.extend(h.list),
                Err(e) => ctx.log(&format!("held by: {e}")),
            }
        }
    }
    procs
        .iter()
        .filter_map(|p| {
            let started_at = table.iter().find(|t| t.pid == p.pid)?.started_at;
            let (mode, path) = if tool(p) {
                (Mode::Running, None)
            } else {
                let h = held
                    .iter()
                    .filter(|h| h.proc.pid == p.pid)
                    .max_by_key(|h| h.hold)?;
                (Mode::of(h.hold), Some(h.path.clone()))
            };
            Some(Holding {
                proc: p.clone(),
                started_at,
                mode,
                path,
                stoppable: false,
                folder: None,
                started_by: None,
                started: Vec::new(),
            })
        })
        .take(MAX_HOLDERS)
        .collect()
}

/// The whole file, from what `ctx` reads, the last file and `update`.
fn document(ctx: &Ctx<'_>, state: &State, last: Option<&Json>, update: &Update) -> Json {
    let now = events::secs(ctx.sys.now());
    let ev = Events::load(ctx.fs, &ctx.paths);
    let last_service = last.and_then(|l| l.get("service"));
    let (last_run, run_error) = match &update.run {
        Some(Run::Started(at)) => (
            Json::obj([("started_at", Json::Int(*at))]),
            last_service.and_then(|s| s.get("last_error")).cloned(),
        ),
        Some(Run::Ended {
            started_at,
            ended_at,
            error,
        }) => (
            Json::obj([
                ("started_at", Json::Int(*started_at)),
                ("ended_at", Json::Int(*ended_at)),
                (
                    "exit",
                    Json::Int(error.as_ref().map_or(0, |(code, _)| i64::from(*code))),
                ),
            ]),
            error.as_ref().map(|(_, e)| Json::str(clip(e))),
        ),
        None => (
            last_service
                .and_then(|s| s.get("last_run"))
                .cloned()
                .unwrap_or(Json::Null),
            last_service.and_then(|s| s.get("last_error")).cloned(),
        ),
    };
    let run_error = run_error.filter(|e| *e != Json::Null);
    // Kept while the run's error is: until a run ends well.
    let failed = if update.switch_error.is_some() {
        Some("switch failed")
    } else {
        run_error.is_some().then_some("last run failed")
    };
    let (service, last_error, advice) = service(ctx, run_error);
    let last_held = last.and_then(|l| l.get("held_by"));
    let held_by = update.held_by.as_ref().map_or_else(
        || last_held.cloned().unwrap_or(Json::Null),
        |h| held_json(h, last_held, now),
    );
    let target = ctx.fs.read_link(&ctx.paths.link()).ok();
    let (level, text) = status_line(ctx, state, target.as_deref(), &ev, &held_by, failed);
    let mut status = vec![
        ("level".to_owned(), Json::str(level)),
        ("line".to_owned(), Json::str(text)),
    ];
    // A loaded LaunchAgent rewrites the line every minute, failing or
    // not. One not loaded does not, and the line goes stale too.
    status.push(("valid_for".to_owned(), Json::Int(VALID_FOR)));
    let last_action = last_action(last, update, now);
    let partial = state
        .tools
        .values()
        .any(|t| matches!(t.status, Status::Applying | Status::Restoring))
        // A setup stopped before its last step installed no service.
        || (ctx.fs.symlink_metadata(&ctx.paths.agent_plist()).is_err()
            && !crate::agent::stopped(ctx));
    with_access(
        ctx,
        &ev,
        Json::obj([
            ("contract", Json::Int(super::CONTRACT)),
            (
                "tool",
                Json::obj([
                    ("id", Json::str("dev-cache")),
                    ("version", Json::str(env!("CARGO_PKG_VERSION"))),
                ]),
            ),
            ("program", Json::str(ctx.exe.display().to_string())),
            ("written_at", Json::Int(now)),
            ("setup", Json::str(if partial { "partial" } else { "done" })),
            (
                "service",
                Json::obj([
                    ("state", Json::str(service)),
                    ("last_error", last_error),
                    ("last_run", last_run),
                ]),
            ),
            ("status", Json::Obj(status)),
            ("advice", advice),
            ("repair_reason", repair_reason(ctx, service)),
            ("actions", actions(ctx, target.as_deref(), &ev)),
            ("last_action", last_action),
            ("held_by", held_by.clone()),
            (
                "unclean_detach",
                ev.unclean
                    .as_ref()
                    .map_or(Json::Null, events::Unclean::to_json),
            ),
            ("facts", facts(state, target.as_deref(), &held_by, &ev)),
        ]),
    )
}

/// Whether each action of `adapter run` can run now, and why not, as the
/// last switch found the volume: nothing of it is read here. Each is
/// refused without access, as `adapter run` refuses it.
fn actions(ctx: &Ctx<'_>, link: Option<&Path>, ev: &Events) -> Json {
    let situation = ev.situation.as_deref();
    let access_off = if ev.access_unknown.is_some() {
        Some("Cannot check disk access")
    } else if situation == Some("no-access") {
        Some("Disk access is needed")
    } else {
        None
    };
    // Off for what keeps an action from the volume, a missing disk aside.
    let reached_off = if access_off.is_some() {
        access_off
    } else if ev.hang.is_some() && recovering::now(ctx).is_none() {
        Some("The disk does not answer")
    } else if situation == Some("denied") {
        Some("macOS denies disk access")
    } else {
        None
    };
    let on_volume = link.is_some_and(|l| ctx.paths.mount_of(l).is_some());
    let eject_off = match reached_off {
        None if !on_volume && situation == Some("absent") => Some("The disk is not attached"),
        off => off,
    };
    let switch_off = match eject_off {
        None if on_volume => Some("The caches are on the disk"),
        off => off,
    };
    let prune_off = match reached_off {
        None if !on_volume => Some("The caches are not on the disk"),
        off => off,
    };
    let entry = |id: &str, off: Option<&str>| {
        let mut pairs = vec![
            ("id".to_owned(), Json::str(id)),
            ("enabled".to_owned(), Json::Bool(off.is_none())),
        ];
        if let Some(why) = off {
            pairs.push(("reason".to_owned(), Json::str(why)));
        }
        Json::Obj(pairs)
    };
    Json::Arr(vec![
        entry("eject", eject_off),
        entry("eject-force", eject_off),
        entry("doctor", access_off),
        entry("switch-force", switch_off),
        entry("prune-local", prune_off),
    ])
}

/// `doc` with `access` before `advice`, as the contract orders them, once
/// `grant-access` recorded one. Without a record dev-cache works as before
/// grants, and the contract reads no field as that.
fn with_access(ctx: &Ctx<'_>, ev: &Events, mut doc: Json) -> Json {
    if let (Json::Obj(pairs), Some(record)) = (&mut doc, Record::shown(ctx.fs, &ctx.paths)) {
        let at = pairs
            .iter()
            .position(|(k, _)| k == "advice")
            .unwrap_or(pairs.len());
        let since = ev.hang.as_ref().map(|h| h.since);
        pairs.insert(at, ("access".to_owned(), record.to_json(since)));
    }
    doc
}

/// The contract's `status` level and line.
fn status_line(
    ctx: &Ctx<'_>,
    state: &State,
    link: Option<&Path>,
    ev: &Events,
    held_by: &Json,
    failed: Option<&'static str>,
) -> (&'static str, String) {
    let name = &state.volume_name;
    let reason = held_by.get("reason").and_then(Json::as_str);
    let Some(link) = link else {
        return ("problem", "Caches: ~/dev-cache is missing".to_owned());
    };
    // Whether a switch may reach the volume could not be told, and nothing
    // changed: wherever the link points.
    let failed = if ev.access_unknown.is_some() {
        Some("cannot check disk access")
    } else {
        failed
    };
    // macOS refused the last switch a look at the volume, which it left
    // as it was: nothing is recorded, and the next run looks again.
    let failed = failed.or_else(|| {
        (ev.situation.as_deref() == Some("denied")).then_some("macOS denies disk access")
    });
    if ctx.paths.mount_of(link).is_some() {
        if let Some(failed) = failed {
            return ("problem", format!("Caches: {name} — {failed}"));
        }
        return if reason == Some("recovery") {
            (
                "attention",
                format!("Caches: {name} — waiting for recovery"),
            )
        } else {
            ("ok", format!("Caches: {name}"))
        };
    }
    let (level, what) = if recovering::now(ctx).is_some() {
        // Whatever the last switch left: this one is under way.
        ("attention", "checking the disk")
    } else if ev.hang.is_some() {
        ("problem", "disk not answering")
    } else if let Some(failed) = failed {
        // Not "not attached": the disk may be, and the switch to it failed.
        ("problem", failed)
    } else if ev.situation.as_deref() == Some("no-access") {
        ("attention", "disk access needed")
    } else if reason == Some("recovery") {
        ("attention", "waiting for recovery")
    } else if reason == Some("switch") {
        ("attention", "waiting to switch")
    } else if ev.situation.as_deref() == Some("unusable") {
        ("problem", "disk not usable")
    } else if ev
        .situation
        .as_deref()
        .is_some_and(|s| s == "attached" || s.starts_with("deferred"))
    {
        // Its recovery ended early, for an eject that was then refused.
        ("attention", "disk to be checked")
    } else {
        ("ok", "disk not attached")
    };
    (level, format!("Caches: local — {what}"))
}

/// `last_action`: the update's, or the one it puts back, or the last
/// file's; one that never wrote its end ended now (see [`closed`]).
fn last_action(last: Option<&Json>, update: &Update, now: i64) -> Json {
    update.action.as_ref().map_or_else(
        || {
            if update.goes_on {
                return last
                    .and_then(|l| l.get("last_action"))
                    .cloned()
                    .unwrap_or(Json::Null);
            }
            closed(
                update
                    .restored
                    .as_ref()
                    .or_else(|| last?.get("last_action")),
                now,
            )
        },
        action_json,
    )
}

/// `service.state`, its `last_error` and `advice`.
fn service(ctx: &Ctx<'_>, run_error: Option<Json>) -> (&'static str, Json, Json) {
    let loaded = ctx.sys.agent_loaded().unwrap_or_else(|e| {
        ctx.log(&format!("Agent Watch's state file: {e}"));
        true
    });
    let (state, advice) = match (loaded, &run_error) {
        // Stopped as asked: nothing to repair, until a stop left it loaded.
        _ if crate::agent::stopped(ctx) => (
            "stopped",
            if loaded {
                Json::str("The LaunchAgent stays loaded until logout: Stop again.")
            } else {
                Json::Null
            },
        ),
        // Not loaded, it does not run: `stopped`, though not by a `stop`.
        (false, _) => (
            "stopped",
            Json::str(
                "The LaunchAgent is not loaded: Repair loads it, as `dev-cache doctor --fix` does.",
            ),
        ),
        (true, None) => ("enabled", Json::Null),
        (true, Some(_)) => ("failed", Json::Null),
    };
    (state, run_error.unwrap_or(Json::Null), advice)
}

/// `repair_reason`: only for a service `stopped` though not by a `stop`,
/// which Repair loads.
fn repair_reason(ctx: &Ctx<'_>, service: &str) -> Json {
    if service == "stopped" && !crate::agent::stopped(ctx) {
        Json::str("The LaunchAgent is not loaded")
    } else {
        Json::Null
    }
}

/// The last action, ended now as `failed` if it never wrote its end: with
/// the lock held, no other command runs, so it was stopped (Ctrl-C) or
/// taken over by the hang watcher.
fn closed(last: Option<&Json>, now: i64) -> Json {
    let Some(Json::Obj(pairs)) = last else {
        return last.cloned().unwrap_or(Json::Null);
    };
    if last.and_then(|l| l.get("ended_at")).is_some() {
        return Json::Obj(pairs.clone());
    }
    let mut pairs = pairs.clone();
    pairs.extend([
        ("ended_at".to_owned(), Json::Int(now)),
        ("outcome".to_owned(), Json::str("failed")),
        (
            "text".to_owned(),
            Json::str(
                "It ended before it could record its end: it was stopped, or the disk stopped \
                 answering.",
            ),
        ),
    ]);
    Json::Obj(pairs)
}

/// `held_by`: since when is kept while the reason stays.
fn held_json(held: &Held, last: Option<&Json>, now: i64) -> Json {
    let Held::By {
        reason,
        list,
        lsof_failed,
    } = held
    else {
        return Json::Null;
    };
    let since = last
        .filter(|l| l.get("reason").and_then(Json::as_str) == Some(*reason))
        .and_then(|l| l.get("since"))
        .and_then(Json::as_i64)
        .unwrap_or(now);
    let mut pairs = vec![
        ("reason".to_owned(), Json::str(*reason)),
        ("since".to_owned(), Json::Int(since)),
        (
            "list".to_owned(),
            Json::Arr(list.iter().map(Holding::to_json).collect()),
        ),
    ];
    if let Some(e) = lsof_failed {
        pairs.push(("lsof_failed".to_owned(), Json::str(clip(e))));
    }
    Json::Obj(pairs)
}

fn action_json(action: &Action) -> Json {
    let mut pairs = vec![
        ("id".to_owned(), Json::str(action.id)),
        ("started_at".to_owned(), Json::Int(action.started_at)),
    ];
    if let Some((ended_at, outcome, text)) = &action.ended {
        pairs.extend([
            ("ended_at".to_owned(), Json::Int(*ended_at)),
            ("outcome".to_owned(), Json::str(*outcome)),
            ("text".to_owned(), Json::str(clip(text))),
        ]);
    }
    Json::Obj(pairs)
}

/// Pairs for the page, which Agent Watch shows as they are.
fn facts(state: &State, link: Option<&Path>, held_by: &Json, ev: &Events) -> Json {
    let fact = |label: &str, value: String| {
        Json::obj([
            ("label", Json::str(label)),
            ("value", Json::str(clip(&value))),
        ])
    };
    let tools: Vec<&str> = state.tools.keys().map(String::as_str).collect();
    let mut list = vec![
        fact(
            "Link",
            link.map_or_else(|| "missing".to_owned(), |l| l.display().to_string()),
        ),
        fact("Volume", state.volume_name.clone()),
        fact(
            "Tools",
            if tools.is_empty() {
                "none".to_owned()
            } else {
                tools.join(", ")
            },
        ),
    ];
    if let Some(e) = held_by.get("lsof_failed").and_then(Json::as_str) {
        list.push(fact("Waiting for", format!("a list of open files ({e})")));
    }
    if ev.situation.as_deref() == Some("denied") {
        list.push(fact(
            "Disk access",
            "macOS refused dev-cache a look at the disk (EPERM); the link is left as it is. If \
             access was turned off, allow it in System Settings > Privacy & Security > Files & \
             Folders."
                .to_owned(),
        ));
    }
    Json::Arr(list)
}

/// `text` and then `note`, both within [`MAX_TEXT`]: a longer `text` loses
/// its start, since an error says why at its end, and what to do next.
pub(crate) fn with_note(text: &str, note: &str) -> String {
    let room = MAX_TEXT.saturating_sub(note.chars().count() + 2);
    let length = text.chars().count();
    if length <= room {
        return format!("{text}; {note}");
    }
    let end: String = text.chars().skip(length + 1 - room.max(1)).collect();
    format!("…{end}; {note}")
}

/// `text` cut to [`MAX_TEXT`] characters, with an ellipsis.
fn clip(text: &str) -> String {
    if text.chars().count() <= MAX_TEXT {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(MAX_TEXT - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests;
