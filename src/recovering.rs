//! A recovery under way, as others see it, and how an eject stops it.
//!
//! A recovery holds the lock for minutes on a large volume. It writes which
//! step it is at to `recovery.json` on the internal disk, with how long each
//! step took last time, so that `status`, `doctor` and a waiting eject can
//! say what goes on. An eject that waits for the lock leaves a file of its
//! own in the folder `eject-wanted` beside it. The recovery looks there
//! between two files it handles, and ends: the volume keeps its dirty flag, so the next switch that finds
//! it attached recovers it from the start. Nothing is lost by that: while a
//! recovery runs, the link is on the local folder.
//!
//! None of these files decides what is recovered. One that cannot be written costs
//! only what people are told, or an eject that waits for the end.

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::adapter::state as adapter;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events;
use crate::json::Json;
use crate::lock::Holder;
use crate::watch;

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
    /// Whether an eject can end it.
    makes_way: bool,
}

/// `secs` in words, for people: seconds below two minutes, then minutes.
pub(crate) fn lasted(secs: i64) -> String {
    match secs.max(0) {
        s if s < 120 => format!("{s} s"),
        s => format!("{} min", s / 60),
    }
}

/// Why a recovery runs at all, for someone who only restarted the Mac.
const WHY: &str = "its last use did not end with a clean `dev-cache eject` (restarting the Mac \
                   with the disk attached counts too)";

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
            Step::Clean => "step 2 of 2, dev-cache deletes cache files that may be incomplete",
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

    /// Whether an eject has to wait until this step is over.
    #[must_use]
    pub fn holds_up(&self) -> bool {
        self.step == Step::Check || !self.makes_way
    }

    /// What the notification at its start says: macOS cuts a long one, so
    /// what to do comes early.
    fn announced(&self, name: &str) -> String {
        let long = self.took.both().map_or_else(
            || "This can take many minutes".to_owned(),
            |last| format!("This took {} last time", lasted(last)),
        );
        format!(
            "Checking {name}, which was not ejected cleanly. {long}. To unplug it now, run \
             `dev-cache eject` first."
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
            Step::Clean if !self.makes_way => format!(
                "dev-cache is deleting cache files on {name} that may be incomplete, because \
                 {WHY}. It could not save its place on the disk, maybe because the disk is full, \
                 so it cannot stop halfway, and eject waits for its end: running for {}. \
                 Then eject goes on by itself. Do not unplug the disk yet; Ctrl-C stops waiting.",
                lasted(now - self.step_since)
            ),
            Step::Clean => format!(
                "dev-cache was deleting cache files on {name} that may be incomplete, because \
                 {WHY}. Eject stops that; dev-cache starts it again when the disk is attached \
                 next, or in about a minute if the disk stays attached."
            ),
        }
    }

    /// What an action of Agent Watch that waits for it says. Without times:
    /// a line goes out each time the text changes.
    #[must_use]
    pub fn told_to_queue(&self, name: &str) -> String {
        let what = match self.step {
            Step::Check => "macOS is checking the disk for damage, which cannot be stopped halfway",
            Step::Clean => "dev-cache is deleting cache files that may be incomplete",
        };
        format!("Waiting: {what}, because the last use of {name} did not end with a clean eject")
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
            ("makes_way", Json::Bool(self.makes_way)),
            ("last_check_secs", opt(self.took.check)),
            ("last_clean_secs", opt(self.took.clean)),
        ])
    }
}

/// What `recovery.json` keeps from one recovery to the next.
#[derive(Debug, Clone, Default)]
struct Kept {
    took: Took,
    /// The attachment whose recovery was last announced: one that ends
    /// early, or fails, begins again each minute while the disk is attached.
    announced: Option<String>,
    /// The attachment whose failed check was last told of.
    failed: Option<String>,
}

/// `recovery.json`: what it keeps, and the recovery under way, if its
/// process did not end without saying so.
fn read(ctx: &Ctx<'_>) -> (Kept, Option<Recovering>) {
    let Some(json) = std::fs::read_to_string(ctx.paths.recovery_file())
        .ok()
        .and_then(|text| Json::parse(&text).ok())
    else {
        return (Kept::default(), None);
    };
    let int = |key: &str| json.get(key).and_then(Json::as_i64);
    let text = |key: &str| json.get(key).and_then(Json::as_str).map(str::to_owned);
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
            makes_way: json.get("makes_way").and_then(Json::as_bool) != Some(false),
        })
    };
    let kept = Kept {
        took,
        announced: text("last_announced"),
        failed: text("last_failed"),
    };
    (kept, now())
}

/// Whether a recovery may be under way that nothing should cut off, for one
/// that cannot tell who holds the lock: a record that nobody confirms
/// counts too.
pub(crate) fn may_hold_up(ctx: &Ctx<'_>) -> bool {
    read(ctx).1.is_some_and(|r| r.holds_up())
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

/// Writes `text` to `file` in the state folder, atomically. Once the hang
/// watcher took the process over, only from its thread: a check that ends
/// then would tell again of the recovery [`taken_over`] ended.
fn write(ctx: &Ctx<'_>, file: &Path, text: &str) {
    watch::guarded(|| {
        let temp = file.with_extension(format!("tmp-{}", ctx.sys.own_pid()));
        let written = std::fs::create_dir_all(ctx.paths.state_dir())
            .and_then(|()| std::fs::write(&temp, text))
            .and_then(|()| std::fs::rename(&temp, file));
        if let Err(e) = written {
            let _ = std::fs::remove_file(&temp);
            ctx.log(&format!("could not write {}: {e}", file.display()));
        }
    });
}

/// The recovery this process ran is over: the hang watcher took the process
/// over, still with the lock.
pub(crate) fn taken_over(ctx: &Ctx<'_>) {
    let file = ctx.paths.recovery_file();
    let Some(Json::Obj(mut pairs)) = std::fs::read_to_string(&file)
        .ok()
        .and_then(|text| Json::parse(&text).ok())
    else {
        return;
    };
    pairs.retain(|(key, _)| key.starts_with("last_"));
    write(ctx, &file, &Json::Obj(pairs).to_line());
}

/// Removes what is kept of recoveries, for `uninstall`.
pub(crate) fn remove(ctx: &Ctx<'_>) {
    let _ = std::fs::remove_file(ctx.paths.recovery_file());
    let _ = std::fs::remove_dir_all(ctx.paths.eject_wanted_dir());
}

/// A recovery this process runs; no longer told of once dropped.
pub(crate) struct Run<'a> {
    ctx: &'a Ctx<'a>,
    now: Recovering,
    kept: Kept,
    /// The attachment of the disk it recovers, when that can be told.
    attachment: Option<String>,
    handled: Cell<u32>,
}

impl<'a> Run<'a> {
    /// A recovery of the volume at `mount` begins, with its check. Shown as
    /// a notification once for each time the disk is attached, when it may
    /// take long.
    ///
    /// # Errors
    /// When an eject waits: the volume is then left as it is.
    pub(crate) fn start(ctx: &'a Ctx<'a>, mount: &Path) -> Result<Self> {
        if wanted(ctx) {
            return Err(stopped(ctx));
        }
        let since = events::secs(ctx.sys.now());
        let kept = read(ctx).0;
        let mut run = Self {
            ctx,
            now: Recovering {
                pid: ctx.sys.own_pid(),
                since,
                step: Step::Check,
                step_since: since,
                took: kept.took,
                makes_way: true,
            },
            kept,
            attachment: ctx.sys.attachment(mount).ok().map(|a| a.id()),
            handled: Cell::new(0),
        };
        let long = run.now.took.both().is_none_or(|last| last >= ANNOUNCED);
        let this = run.attachment.clone().unwrap_or_default();
        if long && run.kept.announced.as_ref() != Some(&this) {
            run.kept.announced = Some(this);
            run.notify(&run.now.announced(ctx.paths.volume_name()));
        }
        run.save(true);
        Ok(run)
    }

    fn notify(&self, text: &str) {
        if let Err(e) = self.ctx.sys.notify(events::TITLE, text) {
            self.ctx.log(&format!("could not show a notification: {e}"));
        }
    }

    /// The check of the volume at `mount` failed with `e`: told once for
    /// each time the disk is attached, and not when it is gone.
    pub(crate) fn failed(&mut self, mount: &Path, e: &Error) {
        let there = self.ctx.sys.attachment(mount).ok().map(|a| a.id());
        if there.is_some() && there == self.attachment && self.kept.failed != there {
            self.kept.failed = there;
            self.notify(e.message());
        }
    }

    /// From here on no eject ends it.
    pub(crate) fn go_to_the_end(&mut self) {
        self.now.makes_way = false;
        self.save(true);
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
        self.kept.announced = None;
        self.kept.failed = None;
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
        if self.now.makes_way && wanted(self.ctx) {
            return Err(stopped(self.ctx));
        }
        Ok(())
    }

    fn save(&self, running: bool) {
        let mut json = self.now.to_json();
        if let Json::Obj(pairs) = &mut json {
            if !running {
                pairs.retain(|(key, _)| key.starts_with("last_"));
            }
            for (key, value) in [
                ("last_announced", &self.kept.announced),
                ("last_failed", &self.kept.failed),
            ] {
                pairs.push((key.to_owned(), Json::opt_str(value.clone())));
            }
        }
        write(self.ctx, &self.ctx.paths.recovery_file(), &json.to_line());
        if running {
            // Agent Watch shows its state file, written at the end of a
            // switch otherwise: until then it would say what was before.
            adapter::write(
                self.ctx,
                &adapter::Update {
                    goes_on: true,
                    ..adapter::Update::default()
                },
            );
        }
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.save(false);
    }
}

/// Why a recovery does not begin, or ends early, for an eject.
pub(crate) fn stopped(ctx: &Ctx<'_>) -> Error {
    Error::for_eject(format!(
        "the check of {} was stopped, because the disk is being ejected; what else this command \
         had to do is not done: run it again once the eject is over",
        ctx.paths.volume_name()
    ))
}

/// Whether an eject wants the disk: one that still runs and waits for the
/// lock, or one Agent Watch asks its user about. The files of those that
/// are over (Ctrl-C, say) are removed; each has its own, so that none
/// removes, or stands for, the wish of another.
pub(crate) fn wanted(ctx: &Ctx<'_>) -> bool {
    let Ok(entries) = std::fs::read_dir(ctx.paths.eject_wanted_dir()) else {
        return false;
    };
    let mut any = false;
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name
            .to_str()
            .is_some_and(|name| stands(ctx, name, &entry.path()))
        {
            any = true;
        } else {
            let _ = std::fs::remove_file(entry.path());
        }
    }
    any
}

/// Whether the wish in the file `name` still stands: `<pid>-<start>`, or
/// `until-<time>`. One that a clock set back, or a pid used again, would
/// keep for long does not.
fn stands(ctx: &Ctx<'_>, name: &str, file: &Path) -> bool {
    let Some((who, at)) = name.split_once('-') else {
        return false;
    };
    let Ok(at) = at.parse::<i64>() else {
        return false;
    };
    if who == UNTIL {
        let left = at - events::secs(ctx.sys.now());
        return left > 0 && left <= QUESTION;
    }
    let Ok(pid) = who.parse::<u32>() else {
        return false;
    };
    match ctx.sys.start_of(pid) {
        // `ps` failed as it asked: it is the process that ran by then.
        Ok(Some(started)) if at == 0 => std::fs::metadata(file)
            .and_then(|m| m.modified())
            .is_ok_and(|written| started <= events::secs(written)),
        Ok(Some(started)) => started == at,
        Ok(None) => false,
        // A `ps` that fails, on a slow Mac, does not tell: the eject goes
        // first, which costs at most a recovery begun again.
        Err(_) => true,
    }
}

const UNTIL: &str = "until";

/// The longest a question holds a recovery up, in seconds: the life of its
/// token.
pub(crate) const QUESTION: i64 = 120;

fn wish(ctx: &Ctx<'_>, name: &str) -> PathBuf {
    let dir = ctx.paths.eject_wanted_dir();
    let file = dir.join(name);
    if let Err(e) = std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&file, "")) {
        ctx.log(&format!("could not write {}: {e}", file.display()));
    }
    file
}

/// An eject's wish that a recovery make way, until dropped.
pub(crate) struct Wanted(PathBuf);

impl Wanted {
    /// Asks a recovery, one under way or about to begin, to make way for
    /// this process.
    pub(crate) fn ask(ctx: &Ctx<'_>) -> Self {
        let pid = ctx.sys.own_pid();
        let started = ctx.sys.started_at(pid).unwrap_or(0);
        Self(wish(ctx, &format!("{pid}-{started}")))
    }
}

impl Drop for Wanted {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

/// Keeps recoveries from beginning until `at`, while Agent Watch's user is
/// asked whether to eject: one begun meanwhile would hold the answer up for
/// longer than it is good for.
pub(crate) fn hold_until(ctx: &Ctx<'_>, at: i64) {
    wish(ctx, &format!("{UNTIL}-{at}"));
}

/// The user, or Agent Watch for them, asked for something else since a
/// question of [`hold_until`]: that holds nothing up any more.
pub(crate) fn moved_on(ctx: &Ctx<'_>) {
    let Ok(entries) = std::fs::read_dir(ctx.paths.eject_wanted_dir()) else {
        return;
    };
    for entry in entries.flatten() {
        if entry.file_name().to_string_lossy().starts_with(UNTIL) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The answer to the question [`hold_until`] `at` came.
pub(crate) fn answered(ctx: &Ctx<'_>, at: i64) {
    let _ = std::fs::remove_file(ctx.paths.eject_wanted_dir().join(format!("{UNTIL}-{at}")));
}

/// How long an eject waits for the disk check of a recovery.
pub(crate) const CHECK_WAIT: Duration = Duration::from_mins(15);

#[cfg(test)]
#[path = "recovering/tests.rs"]
mod tests;
