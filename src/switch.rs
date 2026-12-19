//! Choosing the target and flipping `~/dev-cache` atomically.
//!
//! A path is resolved on every file operation, so a tool that writes a
//! temporary file and renames it can fail if the link flips in between:
//! - volume gone → flip to local at once (nothing left to protect);
//! - volume back → flip only when no writer of a set-up tool runs (see
//!   [`writers`]) and nothing is open under the local target; until then work
//!   continues locally.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock;
use crate::paths::{DIRTY_NAME, Paths};
use crate::recovery;
use crate::state::State;
use crate::sys::Proc;
use crate::tools::{self, Tool};
use crate::volume::{self, Volume};

/// How long `switch` waits for the lock.
pub const LOCK_TIMEOUT: Duration = Duration::from_secs(30);
const POLL: Duration = Duration::from_secs(2);

/// What a switch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The link already pointed at the right target.
    Unchanged,
    /// The link now points at the right target.
    Flipped,
    /// The volume is back but these processes are busy; still local.
    Deferred(Vec<Proc>),
}

/// The result of a switch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Switch {
    /// What happened.
    pub outcome: Outcome,
    /// Where the link pointed before.
    pub from: Option<PathBuf>,
    /// Where the link points now.
    pub to: PathBuf,
    /// What was found where the volume should be.
    pub volume: Volume,
    /// Cleanup done before flipping back to a dirty volume.
    pub recovery: Option<recovery::Report>,
}

impl Switch {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let (outcome, busy) = match &self.outcome {
            Outcome::Unchanged => ("unchanged", Vec::new()),
            Outcome::Flipped => ("flipped", Vec::new()),
            Outcome::Deferred(busy) => ("deferred", busy.clone()),
        };
        Json::obj([
            ("outcome", Json::str(outcome)),
            (
                "from",
                Json::opt_str(self.from.as_ref().map(|p| p.display().to_string())),
            ),
            ("to", Json::str(self.to.display().to_string())),
            ("volume", self.volume.to_json()),
            ("busy", procs_json(&busy)),
            (
                "recovery",
                self.recovery
                    .as_ref()
                    .map_or(Json::Null, recovery::Report::to_json),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if let Some(r) = &self.recovery {
            lines.push(r.describe());
        }
        lines.push(match &self.outcome {
            Outcome::Unchanged => format!("~/dev-cache already points to {}", self.to.display()),
            Outcome::Flipped => format!("~/dev-cache now points to {}", self.to.display()),
            Outcome::Deferred(busy) => format!(
                "volume is back, but waiting for {} before switching; still using {}",
                describe_procs(busy),
                self.to.display()
            ),
        });
        lines.push(format!("volume: {}", self.volume.describe()));
        lines
    }
}

/// `name (pid)` list for messages.
#[must_use]
pub fn describe_procs(procs: &[Proc]) -> String {
    procs
        .iter()
        .map(|p| format!("{} ({})", p.name, p.pid))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Processes as JSON.
#[must_use]
pub fn procs_json(procs: &[Proc]) -> Json {
    Json::Arr(
        procs
            .iter()
            .map(|p| {
                Json::obj([
                    ("pid", Json::Int(i64::from(p.pid))),
                    ("name", Json::str(p.name.clone())),
                ])
            })
            .collect(),
    )
}

/// Where `~/dev-cache` points; `None` when it does not exist.
///
/// # Errors
/// When `~/dev-cache` exists but is not a symlink: the tool never replaces
/// real data.
pub fn current_link(ctx: &Ctx<'_>) -> Result<Option<PathBuf>> {
    let link = ctx.paths.link();
    match ctx.fs.symlink_metadata(&link) {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(Error::io("inspect", &link, &e)),
        Ok(m) if !m.file_type().is_symlink() => Err(Error::new(format!(
            "{} exists and is not a symlink; move it away first, dev-cache never replaces it",
            link.display()
        ))),
        Ok(_) => ctx
            .fs
            .read_link(&link)
            .map(Some)
            .map_err(|e| Error::io("read", &link, &e)),
    }
}

/// The target the link should point at for `volume`.
#[must_use]
pub fn desired_target(paths: &Paths, volume: &Volume) -> PathBuf {
    match volume {
        Volume::Ready { mount, .. } => Paths::external_target(mount),
        _ => paths.local_target(),
    }
}

/// Creates `target` and the folder of every managed tool in it.
///
/// # Errors
/// When a folder cannot be created.
pub fn ensure_target(ctx: &Ctx<'_>, target: &Path, state: &State) -> Result<()> {
    ctx.mkdir(target)?;
    for id in state.tools.keys() {
        ctx.mkdir(&target.join(id))?;
    }
    Ok(())
}

/// Points the link at `target` atomically.
///
/// # Errors
/// When the symlink cannot be replaced.
pub fn flip(ctx: &Ctx<'_>, target: &Path) -> Result<()> {
    let link = ctx.paths.link();
    ctx.fs
        .replace_symlink(target, &link)
        .map_err(|e| Error::io("update", &link, &e))?;
    ctx.log(&format!(
        "flipped {} -> {}",
        link.display(),
        target.display()
    ));
    Ok(())
}

/// The dirty flag on a mounted volume.
#[must_use]
pub fn dirty_flag(mount: &Path) -> PathBuf {
    mount.join(DIRTY_NAME)
}

fn secs(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// The dirty flag's text: since when the volume is in use, and when it was
/// last seen in use, in seconds since 1970.
fn flag_text(since: u64, seen: u64) -> String {
    format!("in use since {since}; seen {seen}; cleared by `dev-cache eject`\n")
}

/// The time the dirty flag records under `key` (`in use since` or `seen`);
/// `None` when it records none or it cannot be read: older versions wrote
/// no `seen`, and a damaged or hand-edited flag may hold anything.
fn flag_time(text: &str, key: &str) -> Option<u64> {
    text.lines()
        .next()?
        .split("; ")
        .find_map(|part| part.strip_prefix(key)?.strip_prefix(' ')?.parse().ok())
}

fn write_flag(ctx: &Ctx<'_>, flag: &Path, since: u64, seen: u64) -> Result<()> {
    ctx.fs
        .write_atomic(flag, flag_text(since, seen).as_bytes())
        .map_err(|e| Error::io("write", flag, &e))
}

/// Sets the dirty flag: the volume is in use and not cleanly ejected. An
/// existing flag stays as it is: it may await a recovery.
///
/// # Errors
/// When the flag cannot be written.
pub fn mark_dirty(ctx: &Ctx<'_>, mount: &Path) -> Result<()> {
    let flag = dirty_flag(mount);
    if ctx.fs.symlink_metadata(&flag).is_ok() {
        return Ok(());
    }
    let now = secs(ctx.sys.now());
    write_flag(ctx, &flag, now, now)
}

/// Records on the dirty flag that the volume is in use now, for a volume
/// the link already points at. Writes reach the volume only through the
/// link, and the LaunchAgent comes by every minute while the Mac is awake,
/// so the last sighting before an unclean disconnect is at most about a
/// minute before it; recovery's window then reaches back from there (see
/// `recovery::run`). Anywhere else the flag may await a recovery, and a
/// newer sighting would hide the disconnect. A disconnect no run noticed
/// (the disk back at the same path within launchd's ten seconds between
/// runs) got no recovery before either; this sighting now also ends later
/// windows after it (see DESIGN.md, recovery).
///
/// # Errors
/// When there was no flag and it cannot be written. Rewriting an existing
/// one only logs a failure: an older sighting only widens a recovery, and
/// an error would fail every run of the agent, and `enable` with it.
fn mark_seen(ctx: &Ctx<'_>, mount: &Path) -> Result<()> {
    let flag = dirty_flag(mount);
    let Ok(text) = ctx.fs.read_to_string(&flag) else {
        return mark_dirty(ctx, mount);
    };
    let now = secs(ctx.sys.now());
    let since = flag_time(&text, "in use since").unwrap_or(now);
    if let Err(e) = write_flag(ctx, &flag, since, now) {
        ctx.log(&format!(
            "could not record the volume as seen in use: {}",
            e.message()
        ));
    }
    Ok(())
}

/// When the dirty flag says the volume was last seen in use; `None`, with
/// a log line, when it does not say.
fn last_seen(ctx: &Ctx<'_>, mount: &Path) -> Option<SystemTime> {
    // A time past what SystemTime holds is no sighting: adding it would panic
    // on every run while the recovery is owed.
    let seen = ctx
        .fs
        .read_to_string(&dirty_flag(mount))
        .ok()
        .and_then(|text| flag_time(&text, "seen"))
        .and_then(|s| UNIX_EPOCH.checked_add(Duration::from_secs(s)));
    if seen.is_none() {
        ctx.log(
            "the dirty flag records no time the volume was last seen in use, \
             so the newest write alone ends the window of recent files",
        );
    }
    seen
}

/// Process names of the set-up tools that may write through the link, in
/// any status: a tool being disabled can still be writing.
#[must_use]
pub fn writers(state: &State) -> Vec<&'static str> {
    names(state, |_| true)
}

/// The writers whose build must not see the folder change halfway.
#[must_use]
pub fn unmixable_writers(state: &State) -> Vec<&'static str> {
    names(state, |t| t.unsafe_to_mix)
}

fn names(state: &State, keep: impl Fn(&Tool) -> bool) -> Vec<&'static str> {
    let mut names: Vec<&'static str> = state
        .tools
        .keys()
        .filter_map(|id| tools::find(id))
        .filter(|t| keep(t))
        .flat_map(|t| t.writers.iter().copied())
        .collect();
    names.sort_unstable();
    names.dedup();
    names
}

/// Processes that keep a flip to the volume waiting.
///
/// # Errors
/// When `ps` or `lsof` fails.
pub fn busy(ctx: &Ctx<'_>, state: &State, local: &Path) -> Result<Vec<Proc>> {
    let mut procs = ctx.sys.processes_named(&writers(state))?;
    for p in ctx.sys.open_files_under(local)? {
        if !procs.contains(&p) {
            procs.push(p);
        }
    }
    procs.sort();
    Ok(procs)
}

/// Takes the lock and switches.
///
/// # Errors
/// When not set up, the lock is held too long, or a step fails.
pub fn run(ctx: &Ctx<'_>, wait: Duration) -> Result<Switch> {
    let state = ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, LOCK_TIMEOUT)?;
    run_locked(ctx, &state, wait)
}

/// Switches with the lock already held.
///
/// # Errors
/// When a step fails; recovery failure leaves the link on the local target.
pub fn run_locked(ctx: &Ctx<'_>, state: &State, wait: Duration) -> Result<Switch> {
    let volume = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    apply(ctx, state, volume, wait)
}

/// Switches for an already probed `volume`, with the lock held.
///
/// # Errors
/// When a step fails; recovery failure leaves the link where it was.
pub fn apply(ctx: &Ctx<'_>, state: &State, volume: Volume, wait: Duration) -> Result<Switch> {
    let local = ctx.paths.local_target();
    ensure_target(ctx, &local, state)?;
    let desired = desired_target(&ctx.paths, &volume);
    let from = current_link(ctx)?;
    let mut result = Switch {
        outcome: Outcome::Unchanged,
        from: from.clone(),
        to: desired.clone(),
        volume,
        recovery: None,
    };

    let Volume::Ready { mount, .. } = &result.volume else {
        if from.as_deref() != Some(desired.as_path()) {
            flip(ctx, &desired)?;
            result.outcome = Outcome::Flipped;
        }
        return Ok(result);
    };
    let mount = mount.clone();
    if from.as_deref() == Some(desired.as_path()) {
        ensure_target(ctx, &desired, state)?;
        mark_seen(ctx, &mount)?;
        return Ok(result);
    }

    // Moving onto the volume: only wait if tools may be writing locally now.
    if from.as_deref() == Some(local.as_path()) {
        let deadline = ctx.sys.now() + wait;
        loop {
            let procs = busy(ctx, state, &local)?;
            if procs.is_empty() {
                break;
            }
            if ctx.sys.now() >= deadline {
                ctx.log(&format!("switch deferred: busy {}", describe_procs(&procs)));
                result.to = local;
                result.outcome = Outcome::Deferred(procs);
                return Ok(result);
            }
            ctx.sys.sleep(POLL);
        }
    }

    if ctx.fs.symlink_metadata(&dirty_flag(&mount)).is_ok() {
        ctx.log(&format!(
            "{} was not ejected cleanly; recovering",
            mount.display()
        ));
        let seen = last_seen(ctx, &mount);
        result.recovery = Some(recovery::run(ctx, &mount, seen)?);
    }
    ensure_target(ctx, &desired, state)?;
    mark_dirty(ctx, &mount)?;
    flip(ctx, &desired)?;
    result.outcome = Outcome::Flipped;
    Ok(result)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::{Fs, RealFs};
    use crate::state::{Previous, Status, ToolRecord};
    use crate::testutil::{FailFs, FakeSys, MtimeOnly, Steps, TempDir, test_paths};
    use std::fs::{self, File, FileTimes};

    const MIN: Duration = Duration::from_mins(1);
    const HOUR: Duration = Duration::from_hours(1);
    const DAY: Duration = Duration::from_hours(24);

    struct World {
        dir: TempDir,
        paths: Paths,
        sys: FakeSys,
        state: State,
    }

    impl World {
        fn new() -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            let mut state = State::new("devcache".into());
            state.tools.insert(
                "go-build".into(),
                ToolRecord {
                    status: Status::Enabled,
                    var: "GOCACHE".into(),
                    previous: Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
            Self {
                dir,
                paths,
                sys,
                state,
            }
        }

        fn ctx<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
            Ctx {
                paths: self.paths.clone(),
                fs,
                sys: &self.sys,
                exe: PathBuf::from("/bin/dev-cache"),
            }
        }

        fn mount(&self) -> PathBuf {
            self.dir.path().join("vol")
        }

        fn ready(&self) -> Volume {
            fs::create_dir_all(self.mount()).unwrap();
            Volume::Ready {
                mount: self.mount(),
                uuid: "U".into(),
            }
        }

        fn external(&self) -> PathBuf {
            Paths::external_target(&self.mount())
        }

        fn switch(&self, volume: Volume, wait: Duration) -> Result<Switch> {
            apply(&self.ctx(&RealFs), &self.state, volume, wait)
        }

        fn link(&self) -> Option<PathBuf> {
            current_link(&self.ctx(&RealFs)).unwrap()
        }

        /// A switch at `at` in which recovery goes by the mtimes tests set.
        fn switch_at(&self, at: SystemTime, volume: Volume) -> Result<Switch> {
            self.sys.now.set(at);
            apply(&self.ctx(&MtimeOnly), &self.state, volume, Duration::ZERO)
        }

        /// A Go cache file written at `at`.
        fn cache_file(&self, name: &str, at: SystemTime) -> PathBuf {
            let path = self.external().join("go-build/00").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, "x").unwrap();
            File::options()
                .write(true)
                .open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(at))
                .unwrap();
            path
        }

        fn flag(&self) -> String {
            fs::read_to_string(dirty_flag(&self.mount())).unwrap()
        }

        fn log(&self) -> String {
            fs::read_to_string(self.paths.log_file()).unwrap_or_default()
        }
    }

    #[test]
    fn reads_the_times_the_flag_records() {
        let text = flag_text(100, 160);
        assert_eq!(flag_time(&text, "in use since"), Some(100));
        assert_eq!(flag_time(&text, "seen"), Some(160));
        let old = "in use since 100; cleared by `dev-cache eject`\n";
        assert_eq!(flag_time(old, "in use since"), Some(100));
        assert_eq!(flag_time(old, "seen"), None);
        for bad in [
            "",
            "in use sin",
            "in use since 1; seen",
            "x; seen x",
            "x; seen5",
        ] {
            assert_eq!(flag_time(bad, "seen"), None, "{bad}");
        }
    }

    #[test]
    fn the_agent_records_each_sighting_while_the_link_is_on_the_volume() {
        let w = World::new();
        let t0 = w.sys.now.get();
        let t = |d: Duration| secs(t0 + d);
        w.switch_at(t0, w.ready()).unwrap();
        assert_eq!(w.flag(), flag_text(t(Duration::ZERO), t(Duration::ZERO)));
        let s = w.switch_at(t0 + 5 * MIN, w.ready()).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert_eq!(w.flag(), flag_text(t(Duration::ZERO), t(5 * MIN)));
        // A flag in the old format gains a sighting and keeps its start.
        fs::write(
            dirty_flag(&w.mount()),
            "in use since 5; cleared by `dev-cache eject`\n",
        )
        .unwrap();
        w.switch_at(t0 + 10 * MIN, w.ready()).unwrap();
        assert_eq!(w.flag(), flag_text(5, t(10 * MIN)));
        // A flag gone missing is set again.
        fs::remove_file(dirty_flag(&w.mount())).unwrap();
        w.switch_at(t0 + 11 * MIN, w.ready()).unwrap();
        assert_eq!(w.flag(), flag_text(t(11 * MIN), t(11 * MIN)));
    }

    #[test]
    fn an_old_write_outlives_a_disconnect_long_after_it() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        // A week without writes, the volume seen all along; then pulled out
        // and back an hour later.
        w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
        w.switch_at(t0 + 7 * DAY, Volume::Absent).unwrap();
        let s = w.switch_at(t0 + 7 * DAY + HOUR, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 0);
        assert!(old.exists());
    }

    #[test]
    fn writes_in_the_minutes_before_the_last_sighting_go() {
        let w = World::new();
        let t0 = w.sys.now.get();
        let seen = t0 + 7 * DAY;
        w.switch_at(t0, w.ready()).unwrap();
        let earlier = w.cache_file("earlier-d", seen - 12 * MIN);
        let near = w.cache_file("near-d", seen - 5 * MIN);
        w.switch_at(seen, w.ready()).unwrap();
        w.switch_at(seen + MIN, Volume::Absent).unwrap();
        let s = w.switch_at(seen + HOUR, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!near.exists());
        assert!(earlier.exists());
    }

    #[test]
    fn writes_after_the_last_sighting_end_the_window() {
        // The agent missed its runs after the sighting; the writes went on.
        let w = World::new();
        let t0 = w.sys.now.get();
        let seen = t0 + DAY;
        w.switch_at(t0, w.ready()).unwrap();
        w.switch_at(seen, w.ready()).unwrap();
        let kept = w.cache_file("kept-d", seen + 15 * MIN);
        let cut = w.cache_file("cut-d", seen + 25 * MIN);
        let last = w.cache_file("last-d", seen + 30 * MIN);
        w.switch_at(seen + 31 * MIN, Volume::Absent).unwrap();
        let s = w.switch_at(seen + 2 * HOUR, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 2);
        assert!(kept.exists());
        assert!(!cut.exists() && !last.exists());
    }

    #[test]
    fn a_flag_without_a_sighting_leaves_the_newest_write_to_end_the_window() {
        for text in [
            // The old format, set after the write: its start is no sighting.
            "in use since {start}; cleared by `dev-cache eject`\n",
            // Damaged, hand-edited, or a time SystemTime cannot hold.
            "",
            "in use since {start}; seen soon",
            "in use since {start}; seen 18446744073709551615; cleared by `dev-cache eject`\n",
        ] {
            let w = World::new();
            let t0 = w.sys.now.get();
            w.switch_at(t0, w.ready()).unwrap();
            let old = w.cache_file("old-d", t0 + HOUR);
            let text = text.replace("{start}", &secs(t0 + DAY).to_string());
            fs::write(dirty_flag(&w.mount()), &text).unwrap();
            w.switch_at(t0 + 2 * DAY, Volume::Absent).unwrap();
            let s = w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
            assert_eq!(s.recovery.unwrap().recent, 1, "{text:?}");
            assert!(!old.exists(), "{text:?}");
            assert!(w.log().contains("records no time the volume was last seen"));
        }
    }

    #[test]
    fn a_sighting_later_than_the_clock_is_not_trusted() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        let old = w.cache_file("old-d", t0 + HOUR);
        // Seen "in a month": a clock that was wrong then. Trusting it, or
        // capping it at the current time, would keep a write the disconnect
        // may have cut short.
        fs::write(
            dirty_flag(&w.mount()),
            flag_text(secs(t0), secs(t0 + 30 * DAY)),
        )
        .unwrap();
        w.switch_at(t0 + 2 * HOUR, Volume::Absent).unwrap();
        let s = w.switch_at(t0 + 7 * DAY, w.ready()).unwrap();
        assert_eq!(s.recovery.unwrap().recent, 1);
        assert!(!old.exists());
        assert!(w.log().contains("last seen in use later than the clock"));
    }

    #[test]
    fn a_flag_awaiting_recovery_keeps_its_sighting() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        w.switch_at(t0 + MIN, Volume::Absent).unwrap();
        let before = w.flag();
        // Back while a Go build runs locally: the switch waits.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "go".into(),
        });
        let s = w.switch_at(t0 + DAY, w.ready()).unwrap();
        assert!(matches!(s.outcome, Outcome::Deferred(_)));
        assert_eq!(w.flag(), before);
        // Then verification fails: the link stays local.
        w.sys.procs.borrow_mut().clear();
        *w.sys.verify_error.borrow_mut() = Some("bad".into());
        assert!(w.switch_at(t0 + DAY + MIN, w.ready()).is_err());
        assert_eq!(w.flag(), before);
    }

    #[test]
    fn a_failed_sighting_is_logged_and_the_switch_goes_on() {
        let w = World::new();
        let t0 = w.sys.now.get();
        w.switch_at(t0, w.ready()).unwrap();
        // Count the steps of a run with the link on the volume; the flag is
        // written last.
        let steps = Steps::none();
        let failing = FailFs(steps.clone());
        w.sys.now.set(t0 + MIN);
        apply(&w.ctx(&failing), &w.state, w.ready(), Duration::ZERO).unwrap();
        let before = w.flag();
        steps.reset(Some(steps.count() - 1));
        w.sys.now.set(t0 + 2 * MIN);
        let s = apply(&w.ctx(&failing), &w.state, w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Unchanged);
        assert_eq!(w.flag(), before);
        let log = w.log();
        assert!(
            log.contains("could not record the volume as seen in use"),
            "{log}"
        );
        assert!(log.contains(DIRTY_NAME), "{log}");
    }

    #[test]
    fn first_switch_without_volume_links_local() {
        let w = World::new();
        let s = w.switch(Volume::Absent, Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.from, None);
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(w.paths.local_target().join("go-build").is_dir());
        assert!(s.lines().iter().any(|l| l.contains("now points to")));
        assert_eq!(
            s.to_json().get("outcome").unwrap().as_str(),
            Some("flipped")
        );
        // Idempotent.
        let again = w.switch(Volume::Absent, Duration::ZERO).unwrap();
        assert_eq!(again.outcome, Outcome::Unchanged);
        assert!(again.lines().iter().any(|l| l.contains("already points")));
    }

    #[test]
    fn first_switch_with_volume_goes_straight_to_it_even_when_busy() {
        let w = World::new();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 1,
            name: "go".into(),
        });
        let s = w.switch(w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(w.link(), Some(w.external()));
        assert!(w.external().join("go-build").is_dir());
        assert!(dirty_flag(&w.mount()).exists());
        let again = w.switch(w.ready(), Duration::ZERO).unwrap();
        assert_eq!(again.outcome, Outcome::Unchanged);
    }

    #[test]
    fn volume_gone_flips_local_at_once_even_when_busy() {
        let w = World::new();
        w.switch(w.ready(), Duration::ZERO).unwrap();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 1,
            name: "go".into(),
        });
        let s = w.switch(Volume::Absent, Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.from, Some(w.external()));
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn volume_back_waits_for_busy_processes() {
        let w = World::new();
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "go".into(),
        });
        w.sys.open.borrow_mut().push((
            w.paths.local_target().join("go-build/x"),
            Proc {
                pid: 9,
                name: "vim".into(),
            },
        ));
        // cargo is not set up here, so its build does not hold the switch.
        w.sys.procs.borrow_mut().push(Proc {
            pid: 8,
            name: "cargo".into(),
        });
        let s = w.switch(w.ready(), Duration::from_secs(5)).unwrap();
        assert_eq!(
            s.outcome,
            Outcome::Deferred(vec![
                Proc {
                    pid: 7,
                    name: "go".into()
                },
                Proc {
                    pid: 9,
                    name: "vim".into()
                }
            ])
        );
        assert_eq!(s.to, w.paths.local_target());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(s.lines().iter().any(|l| l.contains("go (7), vim (9)")));
        assert_eq!(
            s.to_json().get("busy").unwrap().as_array().unwrap().len(),
            2
        );
        assert!(
            !dirty_flag(&w.mount()).exists(),
            "nothing is written to the volume yet"
        );

        // The probe frees up while waiting.
        w.sys.procs.borrow_mut().clear();
        w.sys.open_for_calls.set(1);
        let s = w.switch(w.ready(), Duration::from_secs(10)).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(w.link(), Some(w.external()));
    }

    #[test]
    fn dirty_volume_is_recovered_before_flipping_back() {
        let w = World::new();
        // The file below gets a real change time: the sighting the switch
        // records must come from the same clock, as on a real Mac.
        w.sys.now.set(SystemTime::now());
        w.switch(w.ready(), Duration::ZERO).unwrap();
        let file = w.external().join("go-build/00/x-d");
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        fs::write(&file, "partial").unwrap();
        // Pulled out: flipped local; dirty flag stays on the volume.
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        let s = w.switch(w.ready(), Duration::ZERO).unwrap();
        assert_eq!(s.outcome, Outcome::Flipped);
        assert_eq!(s.recovery.as_ref().unwrap().recent, 1);
        assert!(!file.exists());
        assert!(s.lines().first().unwrap().starts_with("recovery:"));
        assert!(
            s.to_json()
                .get("recovery")
                .unwrap()
                .get("recent_files_deleted")
                .is_some()
        );
    }

    #[test]
    fn failed_verification_keeps_the_link_local() {
        let w = World::new();
        w.switch(w.ready(), Duration::ZERO).unwrap();
        w.switch(Volume::Absent, Duration::ZERO).unwrap();
        *w.sys.verify_error.borrow_mut() = Some("bad".into());
        assert!(w.switch(w.ready(), Duration::ZERO).is_err());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn never_replaces_a_real_folder() {
        let w = World::new();
        fs::create_dir_all(w.paths.link().join("data")).unwrap();
        let err = w.switch(Volume::Absent, Duration::ZERO).unwrap_err();
        assert!(err.message().contains("not a symlink"));
        assert!(w.paths.link().join("data").is_dir());
    }

    #[test]
    fn any_failed_step_leaves_a_working_link() {
        // Fail each changing step in turn while moving onto the volume; the
        // link always points at one complete target and a re-run finishes.
        for n in 0.. {
            let w = World::new();
            w.switch(Volume::Absent, Duration::ZERO).unwrap();
            let steps = Steps::failing_at(n);
            let failing = FailFs(steps.clone());
            let result = apply(&w.ctx(&failing), &w.state, w.ready(), Duration::ZERO);
            let link = w.link().unwrap();
            assert!(
                link == w.paths.local_target() || link == w.external(),
                "step {n}: {link:?}"
            );
            assert!(link.join("go-build").is_dir(), "step {n}");
            if result.is_ok() {
                assert!(n >= steps.count(), "step {n} should have failed");
                break;
            }
            w.switch(w.ready(), Duration::ZERO).unwrap();
            assert_eq!(w.link(), Some(w.external()));
        }
    }

    #[test]
    fn run_requires_state() {
        let w = World::new();
        assert!(
            run(&w.ctx(&RealFs), Duration::ZERO)
                .unwrap_err()
                .message()
                .contains("dev-cache init")
        );
        w.state.save(&RealFs, &w.paths).unwrap();
        // No real mount in the volumes folder: local.
        let s = run(&w.ctx(&RealFs), Duration::ZERO).unwrap();
        assert_eq!(s.volume, Volume::Absent);
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }
}
