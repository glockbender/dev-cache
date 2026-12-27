//! A recovery under way, as others see it, and how an eject stops it.
//!
//! A recovery holds the lock for minutes on a large volume. It writes which
//! step it is at to `recovery.json` on the internal disk, with how long each
//! step took last time, so that `status`, `doctor` and a waiting eject can
//! say what goes on. An eject that waits for the lock leaves `eject-wanted`
//! beside it. The recovery looks for that file between two files it handles,
//! and ends: the volume keeps its dirty flag, so the next switch that finds
//! it attached recovers it from the start. Nothing is lost by that: while a
//! recovery runs, the link is on the local folder.
//!
//! Neither file decides what is recovered. One that cannot be written costs
//! only what people are told, or an eject that waits for the end.

use std::cell::Cell;
use std::time::Duration;

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events;
use crate::json::Json;
use crate::lock::Holder;

/// How many files a recovery handles between two looks for a waiting eject:
/// a look is a `stat` on the internal disk, and a volume holds millions.
const LOOK_EVERY: u32 = 256;

/// A recovery that took no longer last time is not announced: its end is
/// told soon enough.
const ANNOUNCED: i64 = 60;

/// What a recovery does, in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// `diskutil verifyVolume`. Not interrupted: the check runs in a macOS
    /// service, which a killed `diskutil` need not stop, with the volume
    /// unmounted meanwhile.
    Check,
    /// Looks through the caches for what was cut off, and deletes it.
    Clean,
}

impl Step {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Check => "check",
            Self::Clean => "clean",
        }
    }
}

/// How long each step took the last time it ran to its end, in seconds.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Took {
    check: Option<i64>,
    clean: Option<i64>,
}

impl Took {
    fn both(self) -> Option<i64> {
        Some(self.check?.saturating_add(self.clean?))
    }
}

/// A recovery under way.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovering {
    pid: u32,
    /// When it began, in seconds since 1970.
    since: i64,
    /// The step it is at.
    pub step: Step,
    /// When that step began.
    step_since: i64,
    took: Took,
}

/// `secs` in words, for people: seconds below two minutes, then minutes.
pub(crate) fn lasted(secs: i64) -> String {
    match secs.max(0) {
        s if s < 120 => format!("{s} s"),
        s => format!("{} min", s / 60),
    }
}

/// Why a recovery runs at all, for someone who only restarted the Mac.
const WHY: &str = "it was last disconnected without `dev-cache eject` (restarting the Mac with \
                   the disk attached counts too)";

impl Recovering {
    /// How long is left, going by last time; says so when that is not known.
    fn left(&self, now: i64) -> String {
        let (last, since) = match self.step {
            Step::Check => (self.took.both(), self.since),
            Step::Clean => (self.took.clean, self.step_since),
        };
        last.map_or_else(
            || "how long it takes on this disk is not known yet".to_owned(),
            |last| match last - (now - since) {
                left if left > 0 => format!("about {} left, going by last time", lasted(left)),
                _ => format!("longer than last time, which took {}", lasted(last)),
            },
        )
    }

    /// What goes on, for `status` and `doctor`.
    #[must_use]
    pub fn describe(&self, name: &str, now: i64) -> String {
        let step = match self.step {
            Step::Check => "step 1 of 2, macOS checks the disk for damage",
            Step::Clean => {
                "step 2 of 2, dev-cache deletes files that the disconnect may have damaged"
            }
        };
        let ran = match now - self.since {
            s if s < 1 => "just begun".to_owned(),
            s => format!("running for {}", lasted(s)),
        };
        format!(
            "dev-cache is checking {name} before it uses it again, because {WHY}: {step}; {ran}, \
             {}. Until then builds use a folder on this Mac's own disk. To unplug the disk now, \
             run `dev-cache eject`",
            self.left(now)
        )
    }

    /// What an eject that waits for it says.
    #[must_use]
    pub fn told_to_eject(&self, name: &str, now: i64) -> String {
        match self.step {
            Step::Check => format!(
                "macOS is checking {name} for damage, because {WHY}. dev-cache cannot stop this \
                 check halfway, so eject waits for its end: running for {}, {}. Then eject goes on \
                 by itself. Do not unplug the disk yet; Ctrl-C stops waiting.",
                lasted(now - self.step_since),
                self.took.check.map_or_else(
                    || "how long it takes on this disk is not known yet".to_owned(),
                    |last| format!("last time it took {}", lasted(last))
                ),
            ),
            Step::Clean => format!(
                "dev-cache was deleting files on {name} that a disconnect may have damaged, because \
                 {WHY}. Eject stops that; it starts again when the disk is attached next."
            ),
        }
    }

    /// What an action of Agent Watch that waits for it says. Without times:
    /// a line goes out each time the text changes.
    #[must_use]
    pub fn told_to_queue(&self, name: &str) -> String {
        let what = match self.step {
            Step::Check => "macOS is checking the disk for damage, which cannot be stopped halfway",
            Step::Clean => "dev-cache is deleting files that the disconnect may have damaged",
        };
        format!("Waiting: {what}, because {name} was last disconnected without eject")
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let opt = |v: Option<i64>| v.map_or(Json::Null, Json::Int);
        Json::obj([
            ("pid", Json::Int(i64::from(self.pid))),
            ("since", Json::Int(self.since)),
            ("step", Json::str(self.step.as_str())),
            ("step_since", Json::Int(self.step_since)),
            ("last_check_secs", opt(self.took.check)),
            ("last_clean_secs", opt(self.took.clean)),
        ])
    }
}

/// `recovery.json`: how long the steps took last, and the recovery under
/// way, if its process did not end without saying so.
fn read(ctx: &Ctx<'_>) -> (Took, Option<Recovering>) {
    let Some(json) = std::fs::read_to_string(ctx.paths.recovery_file())
        .ok()
        .and_then(|text| Json::parse(&text).ok())
    else {
        return (Took::default(), None);
    };
    let int = |key: &str| json.get(key).and_then(Json::as_i64);
    let took = Took {
        check: int("last_check_secs"),
        clean: int("last_clean_secs"),
    };
    let now = || {
        Some(Recovering {
            pid: u32::try_from(int("pid")?).ok()?,
            since: int("since")?,
            step: match json.get("step")?.as_str()? {
                "check" => Step::Check,
                "clean" => Step::Clean,
                _ => return None,
            },
            step_since: int("step_since")?,
            took,
        })
    };
    (took, now())
}

/// The recovery that `holder`, who holds the lock, runs, if any.
#[must_use]
pub fn of(ctx: &Ctx<'_>, holder: &Holder) -> Option<Recovering> {
    read(ctx)
        .1
        // An earlier holder with the same pid may have ended without a word.
        .filter(|r| r.pid == holder.pid && r.since >= holder.since)
}

/// The recovery under way now, whoever runs it.
#[must_use]
pub fn now(ctx: &Ctx<'_>) -> Option<Recovering> {
    // Without a record there is none: `ps` is spared.
    read(ctx).1?;
    of(ctx, &crate::lock::holder(&ctx.paths, ctx.sys)?)
}

/// Writes `text` to `file` in the state folder, atomically.
fn write(ctx: &Ctx<'_>, file: &std::path::Path, text: &str) {
    let temp = file.with_extension(format!("tmp-{}", ctx.sys.own_pid()));
    let written = std::fs::create_dir_all(ctx.paths.state_dir())
        .and_then(|()| std::fs::write(&temp, text))
        .and_then(|()| std::fs::rename(&temp, file));
    if let Err(e) = written {
        let _ = std::fs::remove_file(&temp);
        ctx.log(&format!("could not write {}: {e}", file.display()));
    }
}

/// Removes what is kept of recoveries, for `uninstall`.
pub(crate) fn remove(ctx: &Ctx<'_>) {
    for file in [ctx.paths.recovery_file(), ctx.paths.eject_wanted_file()] {
        let _ = std::fs::remove_file(file);
    }
}

/// A recovery this process runs; no longer told of once dropped.
pub(crate) struct Run<'a> {
    ctx: &'a Ctx<'a>,
    now: Recovering,
    handled: Cell<u32>,
}

impl<'a> Run<'a> {
    /// A recovery begins, with its check. Shown as a notification when it
    /// may take long.
    ///
    /// # Errors
    /// When an eject waits: the volume is then left as it is.
    pub(crate) fn start(ctx: &'a Ctx<'a>) -> Result<Self> {
        if wanted(ctx) {
            return Err(stopped(ctx));
        }
        let since = events::secs(ctx.sys.now());
        let run = Self {
            ctx,
            now: Recovering {
                pid: ctx.sys.own_pid(),
                since,
                step: Step::Check,
                step_since: since,
                took: read(ctx).0,
            },
            handled: Cell::new(0),
        };
        run.save(true);
        if run.now.took.both().is_none_or(|last| last >= ANNOUNCED) {
            let text = format!("{}.", run.now.describe(ctx.paths.volume_name(), since));
            if let Err(e) = ctx.sys.notify(events::TITLE, &text) {
                ctx.log(&format!("could not show a notification: {e}"));
            }
        }
        Ok(run)
    }

    /// The check is over: the cleaning begins.
    ///
    /// # Errors
    /// When an eject waits.
    pub(crate) fn clean(&mut self) -> Result<()> {
        let now = events::secs(self.ctx.sys.now());
        self.now.took.check = Some(now - self.now.step_since);
        self.now.step = Step::Clean;
        self.now.step_since = now;
        self.save(true);
        self.ctx.sys.test_pause("in-recovery");
        self.look()
    }

    /// The cleaning got to its end.
    pub(crate) fn done(mut self) {
        let now = events::secs(self.ctx.sys.now());
        self.now.took.clean = Some(now - self.now.step_since);
    }

    /// Called for each file: looks for a waiting eject now and then.
    ///
    /// # Errors
    /// When an eject waits.
    pub(crate) fn tick(&self) -> Result<()> {
        self.handled.set(self.handled.get().wrapping_add(1));
        if self.handled.get().is_multiple_of(LOOK_EVERY) {
            self.look()?;
        }
        Ok(())
    }

    /// Looks for a waiting eject.
    ///
    /// # Errors
    /// When an eject waits.
    pub(crate) fn look(&self) -> Result<()> {
        if wanted(self.ctx) {
            return Err(stopped(self.ctx));
        }
        Ok(())
    }

    fn save(&self, running: bool) {
        let mut json = self.now.to_json();
        if !running && let Json::Obj(pairs) = &mut json {
            pairs.retain(|(key, _)| key.starts_with("last_"));
        }
        write(self.ctx, &self.ctx.paths.recovery_file(), &json.to_line());
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.save(false);
    }
}

fn stopped(ctx: &Ctx<'_>) -> Error {
    Error::for_eject(format!(
        "the check of {} was stopped, because `dev-cache eject` waits for the disk; it starts \
         again when the disk is attached next",
        ctx.paths.volume_name()
    ))
}

/// Whether an eject that still runs waits for the lock. The file of one
/// that ended (Ctrl-C, say) is removed.
fn wanted(ctx: &Ctx<'_>) -> bool {
    let file = ctx.paths.eject_wanted_file();
    let Ok(text) = std::fs::read_to_string(&file) else {
        return false;
    };
    let asker = text.split_once(' ').and_then(|(pid, started)| {
        Some((
            pid.parse::<u32>().ok()?,
            started.trim().parse::<i64>().ok()?,
        ))
    });
    let alive = match asker {
        None => false,
        // A `ps` that fails, on a slow Mac, does not tell: the eject goes
        // first, which costs at most a recovery begun again.
        Some((pid, started)) => ctx.sys.start_of(pid).map_or(true, |s| s == Some(started)),
    };
    if !alive {
        let _ = std::fs::remove_file(&file);
    }
    alive
}

/// An eject's wish that a recovery make way, until dropped.
pub(crate) struct Wanted {
    file: std::path::PathBuf,
    text: String,
}

impl Wanted {
    /// Asks a recovery, one under way or about to begin, to make way for
    /// this process.
    pub(crate) fn ask(ctx: &Ctx<'_>) -> Self {
        let pid = ctx.sys.own_pid();
        let wanted = Self {
            file: ctx.paths.eject_wanted_file(),
            text: format!("{pid} {}\n", ctx.sys.started_at(pid).unwrap_or(0)),
        };
        write(ctx, &wanted.file, &wanted.text);
        wanted
    }
}

impl Drop for Wanted {
    fn drop(&mut self) {
        // Another eject may have asked since.
        if std::fs::read_to_string(&self.file).is_ok_and(|text| text == self.text) {
            let _ = std::fs::remove_file(&self.file);
        }
    }
}

/// How long an eject waits for the disk check of a recovery.
pub(crate) const CHECK_WAIT: Duration = Duration::from_mins(15);

#[cfg(test)]
#[path = "recovering/tests.rs"]
mod tests;
