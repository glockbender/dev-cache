//! `adapter run <action>`: the actions `describe` lists.
//!
//! Each runs in dev-cache's own name, as Agent Watch starts it, so it is
//! refused without access to removable volumes: macOS would ask, as it asks
//! the LaunchAgent. An action that changes things waits for the lock
//! without a limit, telling who holds it, unless another eject does: then
//! there is nothing to wait for.

use std::time::Duration;

use super::{End, Env, Ran, env_paths, other_copy};
use crate::access::{self, Gate};
use crate::app::Ctx;
use crate::doctor::{self, Level};
use crate::eject::{self, Eject};
use crate::force::Holding;
use crate::json::Json;
use crate::lock::{self, Lock};
use crate::state::State;
use crate::volume::Volume;

/// How long eject waits for builds and open files, as in a terminal.
const EJECT_WAIT: Duration = Duration::from_secs(30);

/// How often a wait for the lock asks who holds it.
const LOOK: Duration = Duration::from_secs(1);

/// The most bytes a list of holders takes in a line, which is at most
/// 64 KB with its text.
const HOLDERS_BYTES: usize = 48 * 1024;

/// The actions, as `describe` lists them.
pub(super) const ACTIONS: [&str; 2] = ["eject", "doctor"];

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
            ("id", Json::str("doctor")),
            ("title", Json::str("Check Setup")),
            ("touches_removable_volume", Json::Bool(true)),
        ]),
    ])
}

/// Runs `action`, one of [`ACTIONS`].
pub(super) fn run(env: &Env<'_>, action: &str, progress: &dyn Fn(&Json)) -> Ran {
    let paths = match env_paths(env.get) {
        Ok(p) => p,
        Err((end, text)) => return (end, text, Vec::new()),
    };
    let state = match State::load(env.fs, &paths) {
        Ok(Some(state)) => state,
        Ok(None) => {
            return (
                End::Refused("not_set_up"),
                "dev-cache is not set up".to_owned(),
                Vec::new(),
            );
        }
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    let ctx = Ctx {
        paths: paths.with_volume_name(&state.volume_name),
        fs: env.fs,
        sys: env.sys,
        exe: env.exe.clone(),
    };
    // Checking changes nothing.
    if action != "doctor"
        && let Some(ran) = other_copy(&ctx)
    {
        return ran;
    }
    match access::gate(&ctx) {
        Gate::Open => {}
        Gate::Closed(why) => {
            return (
                End::Refused("no_access"),
                format!("{why}: allow access first"),
                Vec::new(),
            );
        }
        Gate::Unknown(why) => return (End::Failed, why, Vec::new()),
    }
    if action == "doctor" {
        doctor(&ctx)
    } else {
        eject(&ctx, &state, progress)
    }
}

/// The checks of `doctor`, each a `log` line, without repairs: it reads
/// only, and takes no lock.
fn doctor(ctx: &Ctx<'_>) -> Ran {
    let d = match doctor::run(ctx, false) {
        Ok(d) => d,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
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

/// `eject`, as in a terminal, once the lock is taken.
fn eject(ctx: &Ctx<'_>, state: &State, progress: &dyn Fn(&Json)) -> Ran {
    let lock = match wait_for_lock(ctx, progress) {
        Ok(lock) => lock,
        Err(ran) => return ran,
    };
    match eject::locked(ctx, state, &lock, EJECT_WAIT, None) {
        Ok(Ok(e)) => ended(&e),
        Ok(Err(Volume::Absent | Volume::NotMounted { .. })) => (
            End::Refused("no_volume"),
            format!("The {} disk is not attached", state.volume_name),
            Vec::new(),
        ),
        Ok(Err(found @ Volume::Denied { .. })) => {
            (End::Refused("denied"), found.describe(), Vec::new())
        }
        Ok(Err(found)) => (
            End::Failed,
            format!("nothing to eject: {}", found.describe()),
            Vec::new(),
        ),
        Err(e) => (End::Failed, e.message().to_owned(), Vec::new()),
    }
}

/// How an eject ended: done, or refused for its holders, which a `holders`
/// line gives too.
pub(super) fn ended(e: &Eject) -> Ran {
    let text = e.lines().join("; ");
    if e.succeeded() {
        return (End::Done, text, Vec::new());
    }
    let holders = fitting(&e.detail().holders);
    let line = Json::obj([("type", Json::str("holders")), ("holders", holders.clone())]);
    (End::Held(holders), text, vec![line])
}

/// As many of `holders` as fit in [`HOLDERS_BYTES`], in their order.
pub(super) fn fitting(holders: &[Holding]) -> Json {
    let mut size = 2;
    let fit = holders
        .iter()
        .map(Holding::to_json)
        .take_while(|h| {
            size += h.to_line().len() + 1;
            size <= HOLDERS_BYTES
        })
        .collect();
    Json::Arr(fit)
}

/// Takes the lock, waiting as long as it takes, and telling in `progress`
/// who holds it each time that changes. Another eject is not waited for.
fn wait_for_lock(ctx: &Ctx<'_>, progress: &dyn Fn(&Json)) -> Result<Lock, Ran> {
    let mut told = String::new();
    let mut next = Duration::ZERO;
    let waited = lock::acquire_while(&ctx.paths, ctx.sys, &mut |waited, holder| {
        if waited < next {
            return None;
        }
        next = waited + LOOK;
        let holder = holder();
        if let Some(h) = holder.as_ref().filter(|h| h.is_eject()) {
            return Some(format!("Another eject is running: {}", h.describe()));
        }
        let text = format!(
            "Waiting for another dev-cache run: {}",
            holder.map_or_else(
                || "a process that holds ~/.dev-cache.lock".to_owned(),
                |h| h.describe()
            )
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
        Ok(Err(text)) => Err((End::Busy, text, Vec::new())),
        Err(e) => Err((End::Failed, e.message().to_owned(), Vec::new())),
    }
}
