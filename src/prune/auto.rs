//! `prune --auto on`: a stale prune of both disks once a day.
//!
//! The LaunchAgent's run that finds a pass due starts it as a process of its
//! own and ends: the listener starts no second run while one goes on, and a pulled
//! disk must not wait for a walk through the caches. The pass is what
//! [`super::run`] does by hand; it takes dev-cache's lock for one folder at a
//! time and stops when an eject moves the link.
//!
//! The setting and what the last pass did are kept in a file of their own,
//! so that an older dev-cache reads the others as before.

use std::fs::{File, OpenOptions};
use std::time::Duration;

use super::{Ages, Prune, Terms, size};
use crate::access::{self, Gate};
use crate::agent;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events;
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::switch;
use crate::volume::{self, Volume};
use crate::watch::WATCH;

/// How long after a pass began the next one is due, in seconds.
const EVERY: i64 = 24 * 60 * 60;

/// How long a pass may take. One that is ended keeps what it freed, and the
/// next goes on from there.
pub const LIMIT: Duration = Duration::from_mins(15);

/// A pass that freed less is told of in `status` and the log only.
const WORTH_TELLING: u64 = 10 << 30;

/// With less free on the volume than this, stale folders alone may not be
/// enough: its other caches are not cleaned by themselves.
const LOW: u64 = 150 << 30;

/// So many passes in a row that failed are told of, once.
const FAILED_IN_A_ROW: i64 = 3;

/// The setting, and what the last pass did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Cleaning {
    /// Whether it is on.
    pub on: bool,
    /// When the last pass began, in seconds since 1970.
    pub started_at: Option<i64>,
    /// When it ended; `None` while it runs, or when it was cut short.
    pub ended_at: Option<i64>,
    /// What it did, for people.
    pub text: Option<String>,
    /// How many passes in a row failed.
    pub failures: i64,
}

impl Cleaning {
    /// Reads the file; off when there is none or it is damaged: nothing is
    /// deleted on a guess.
    #[must_use]
    pub fn load(ctx: &Ctx<'_>) -> Self {
        ctx.fs
            .read_to_string(&ctx.paths.cleaning_file())
            .ok()
            .and_then(|text| Json::parse(&text).ok())
            .map(|json| Self {
                on: json.get("on").and_then(Json::as_bool) == Some(true),
                started_at: json.get("started_at").and_then(Json::as_i64),
                ended_at: json.get("ended_at").and_then(Json::as_i64),
                text: json.get("text").and_then(Json::as_str).map(str::to_owned),
                failures: json.get("failures").and_then(Json::as_i64).unwrap_or(0),
            })
            .unwrap_or_default()
    }

    fn save(&self, ctx: &Ctx<'_>) -> Result<()> {
        let file = ctx.paths.cleaning_file();
        ctx.mkdir(&ctx.paths.state_dir())?;
        ctx.fs
            .write_atomic(&file, self.to_json().to_pretty().as_bytes())
            .map_err(|e| Error::io("write", &file, &e))
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let int = |v: Option<i64>| v.map_or(Json::Null, Json::Int);
        Json::obj([
            ("on", Json::Bool(self.on)),
            ("started_at", int(self.started_at)),
            ("ended_at", int(self.ended_at)),
            ("text", Json::opt_str(self.text.clone())),
            ("failures", Json::Int(self.failures)),
        ])
    }

    /// For `status`; `None` when it is off.
    #[must_use]
    pub fn line(&self, now: i64) -> Option<String> {
        if !self.on {
            return None;
        }
        let last = match (self.started_at, self.ended_at) {
            (None, _) => "no pass yet".to_owned(),
            (Some(at), Some(_)) => format!(
                "last pass {}: {}",
                crate::status::ago(now, at),
                self.text.as_deref().unwrap_or("nothing recorded")
            ),
            (Some(at), None) if now - at <= secs(LIMIT) => "a pass runs now".to_owned(),
            (Some(at), None) => format!(
                "the last pass, {}, did not finish",
                crate::status::ago(now, at)
            ),
        };
        Some(format!("daily cleaning of stale build folders: on; {last}"))
    }

    fn due(&self, now: i64) -> bool {
        // One in the future means a clock set back.
        self.on
            && self
                .started_at
                .is_none_or(|at| at > now || now - at >= EVERY)
    }
}

fn secs(d: Duration) -> i64 {
    i64::try_from(d.as_secs()).unwrap_or(i64::MAX)
}

/// `prune --auto on|off`.
///
/// # Errors
/// When not set up, the lock is held too long, or the file cannot be written.
pub fn set(ctx: &Ctx<'_>, on: bool) -> Result<Cleaning> {
    ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    let mut c = Cleaning::load(ctx);
    let was = std::mem::replace(&mut c.on, on);
    // Written also when it reads as so already: a file that cannot be read
    // now counts as off, and may say on once it can.
    c.save(ctx)?;
    if was != on {
        ctx.log(&format!(
            "daily cleaning turned {}",
            if on { "on" } else { "off" }
        ));
    }
    Ok(c)
}

/// Starts a pass if one is due. Called with the lock held, by a run of the
/// LaunchAgent whose switch left nothing waiting. A failure is only logged.
pub fn start_if_due(ctx: &Ctx<'_>) {
    let mut c = Cleaning::load(ctx);
    let now = events::secs(ctx.sys.now());
    if !c.due(now) {
        return;
    }
    // One that was ended at the limit, or never started, could not say so.
    if c.started_at.is_some() && c.ended_at.is_none() {
        c.failures += 1;
        if c.failures == FAILED_IN_A_ROW {
            tell(ctx, &failed_text(c.failures, "it did not finish"));
        }
    }
    // Written here: a pass that cannot start is not tried every minute.
    c.started_at = Some(now);
    c.ended_at = None;
    if let Err(e) = c.save(ctx).and_then(|()| ctx.sys.start_cleaning()) {
        ctx.log(&format!("daily cleaning did not start: {e}"));
    }
}

fn failed_text(times: i64, why: &str) -> String {
    format!("Daily cleaning failed {times} times in a row: {why}")
}

fn tell(ctx: &Ctx<'_>, text: &str) {
    if let Err(e) = ctx.sys.notify(events::TITLE, text) {
        ctx.log(&format!("could not show a notification: {e}"));
    }
}

/// Takes the lock that keeps a second pass out while one runs.
fn alone(paths: &Paths) -> Option<File> {
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.cleaning_lock())
        .ok()?;
    file.try_lock().ok().map(|()| file)
}

/// Whether the daily cleaning is still to run: `--auto off` and `adapter
/// stop` end a pass before its next removal.
fn wanted(ctx: &Ctx<'_>) -> Result<()> {
    if !Cleaning::load(ctx).on {
        return Err(Error::new("daily cleaning was turned off"));
    }
    if agent::stopped(ctx) {
        return Err(Error::new("the service was stopped"));
    }
    Ok(())
}

/// One pass, in the process [`start_if_due`] started. Records what it did.
///
/// # Errors
/// When the result cannot be recorded.
pub fn pass(ctx: &Ctx<'_>) -> Result<()> {
    let Some(_alone) = alone(&ctx.paths) else {
        return Ok(());
    };
    // Turned off since it was started.
    if wanted(ctx).is_err() {
        return Ok(());
    }
    // As a switch of the LaunchAgent: macOS would ask, maybe with nobody at
    // the Mac. The local folder is cleaned all the same.
    let open = access::gate(ctx) == Gate::Open;
    // As it says to the watcher, each time the lock is taken.
    let reach = || {
        if open {
            WATCH.may_reach();
        }
    };
    let terms = Terms {
        probe: &|state| {
            if open {
                reach();
                volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref())
            } else {
                volume::untouched(ctx.fs, &ctx.paths)
            }
        },
        wanted: &|| {
            reach();
            wanted(ctx)
        },
    };
    let ran = super::run_on(ctx, None, Ages::default(), false, &terms);
    let failed = !ran.as_ref().is_ok_and(Prune::complete) && wanted(ctx).is_ok();
    let text = match &ran {
        Ok(p) => p.account(),
        Err(e) => e.message().to_owned(),
    };
    let failures = {
        let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
        // Read again: `--auto off` may have come meanwhile. An uninstall
        // removes the file, which stays removed.
        let mut c = Cleaning::load(ctx);
        if ctx.fs.symlink_metadata(&ctx.paths.cleaning_file()).is_err() {
            return Ok(());
        }
        c.ended_at = Some(events::secs(ctx.sys.now()));
        c.text = Some(text.clone());
        c.failures = if failed { c.failures + 1 } else { 0 };
        c.save(ctx)?;
        c.failures
    };
    ctx.log(&format!("daily cleaning: {text}"));
    let mut told = Vec::new();
    if let Ok(p) = &ran
        && p.freed() >= WORTH_TELLING
    {
        told.push(format!(
            "Removed {} of stale build folders.",
            size(p.freed())
        ));
    }
    if failures == FAILED_IN_A_ROW {
        told.push(failed_text(failures, &text));
    }
    if open {
        told.extend(low_space(ctx));
    }
    if !told.is_empty() {
        tell(ctx, &told.join("\n"));
    }
    Ok(())
}

/// What to say when the volume is short of space.
fn low_space(ctx: &Ctx<'_>) -> Option<String> {
    let state = ctx.require_state().ok()?;
    let found = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    let Volume::Ready { mount, .. } = found else {
        return None;
    };
    let free = ctx
        .sys
        .free_bytes(&mount)
        .map_err(|e| ctx.log(&format!("daily cleaning: {e}")))
        .ok()?;
    (free < LOW).then(|| {
        format!(
            "Only {} free on {}. `dev-cache prune --all --external` empties its caches.",
            size(free),
            state.volume_name
        )
    })
}

#[cfg(test)]
mod tests;
