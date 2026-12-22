//! Telling a volume that does not answer from a Mac that is slow as a whole.
//!
//! A probe is a child process, so on an overloaded Mac it may answer late
//! though the disk works. The link leaves a volume only after a comparison
//! with the internal disk (see DESIGN.md, "A volume that does not answer");
//! [`judge`] makes it, for the switch's first look and the hang watcher.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::Ctx;
use crate::events::{self, Events};
use crate::json::Json;
use crate::sys::{PROBE_TIMEOUT, Probe, Sys};
use crate::volume;

/// How long a silent volume is given before the link leaves it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patience {
    /// While the internal disk answers.
    pub alone: Duration,
    /// In all, however slow the internal disk is.
    pub total: Duration,
}

impl Default for Patience {
    fn default() -> Self {
        // `alone` is past the slowest answers seen from a working disk, and
        // with the takeover fits in the 30 s a command waits for the lock.
        // `total` is past a stall of the whole system seen to last over a
        // minute.
        Self {
            alone: Duration::from_secs(20),
            total: Duration::from_secs(120),
        }
    }
}

/// How often the internal disk is probed while the volume is silent.
const AGAIN: Duration = Duration::from_secs(5);

/// How often the volumes folder is listed meanwhile.
const LISTED: Duration = Duration::from_millis(500);

/// A record of slow looks whose last one is older is another episode's:
/// runs start a minute apart.
const FRESH: i64 = 120;

/// How many looks in a row the switches' bound takes: fewer that far apart
/// have a sleep or failed runs between them, not a volume seen silent.
const LOOKS: i64 = 3;

/// Who judges the volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Judge {
    /// A switch's first look, which ends once the whole Mac proves slow:
    /// the next run looks again, and the lock is free meanwhile.
    FirstLook,
    /// The hang watcher, which goes on: the command it guards may be
    /// progressing.
    Watcher,
}

/// What came of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The volume answered, however late.
    Answers,
    /// It is no longer listed in the volumes folder.
    Gone,
    /// It does not answer, and the link should leave it.
    Hung(Probe),
    /// The internal disk is slow too, or was moments ago: nothing is known
    /// of the volume.
    Slow(Probe),
    /// Told to stop looking.
    Stopped,
}

/// The switches' looks that found the volume silent and the Mac slow, in
/// the event file.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Slow {
    /// When the first one's probe started, in seconds since 1970.
    since: i64,
    /// The last.
    seen: i64,
    /// How many there were.
    looks: i64,
    mount: PathBuf,
    /// The last one's probe, which may have outlived its kill.
    probe: Probe,
}

impl Slow {
    /// The record for `mount`, unless it is an earlier episode's.
    fn of(ev: &Events, mount: &Path, now: i64) -> Option<Self> {
        let json = ev.slow.as_ref()?;
        let int = |key: &str| json.get(key).and_then(Json::as_i64);
        let slow = Self {
            since: int("since")?,
            seen: int("seen")?,
            looks: int("looks")?,
            mount: PathBuf::from(json.get("mount")?.as_str()?),
            probe: Probe {
                pid: u32::try_from(int("probe")?).ok()?,
                started: int("probe_started")?,
            },
        };
        (slow.mount == mount && (0..=FRESH).contains(&(now - slow.seen))).then_some(slow)
    }

    fn to_json(&self) -> Json {
        Json::obj([
            ("since", Json::Int(self.since)),
            ("seen", Json::Int(self.seen)),
            ("looks", Json::Int(self.looks)),
            ("mount", Json::str(self.mount.display().to_string())),
            ("probe", Json::Int(i64::from(self.probe.pid))),
            ("probe_started", Json::Int(self.probe.started)),
        ])
    }
}

/// Records in the event file a switch's look at `mount` that found the
/// whole Mac slow.
pub fn note(ctx: &Ctx<'_>, mount: &Path, probe: Probe) {
    let mut ev = Events::load(ctx.fs, &ctx.paths);
    if ev.from_newer_version() {
        return;
    }
    let now = events::secs(ctx.sys.now());
    let before = Slow::of(&ev, mount, now);
    let slow = Slow {
        since: before.as_ref().map_or(probe.started, |s| s.since),
        seen: now,
        looks: before.map_or(1, |s| s.looks.saturating_add(1)),
        mount: mount.to_path_buf(),
        probe,
    };
    ev.slow = Some(slow.to_json());
    // It could tell whether it may reach the volume.
    ev.access_unknown = None;
    if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
        ctx.log(&format!("could not record that the Mac is slow: {e}"));
    }
}

/// The probe of `mount` an earlier run gave up and that still waits: no
/// second one is started beside it.
#[must_use]
pub fn left_waiting(sys: &dyn Sys, ev: &Events, mount: &Path) -> Option<Probe> {
    ev.hang
        .as_ref()
        .filter(|h| h.mount == mount)
        .map(|h| h.probe)
        .or_else(|| Slow::of(ev, mount, events::secs(sys.now())).map(|s| s.probe))
        .filter(|p| sys.probe_waiting(*p))
}

/// Whether the internal disk answers in time, probed as the volume is. A
/// probe that cannot be started tells of a system in trouble.
fn internal_answers(ctx: &Ctx<'_>) -> bool {
    ctx.sys
        .probe_internal(&ctx.paths.state_file(), PROBE_TIMEOUT)
        .unwrap_or(false)
}

fn listed(ctx: &Ctx<'_>, mount: &Path) -> bool {
    volume::candidates(ctx.fs, &ctx.paths)
        .iter()
        .any(|m| m == mount)
}

/// Whether the switches' looks, `before` and the one under way, have found
/// the volume silent for `total`.
fn overdue(ctx: &Ctx<'_>, before: Option<&Slow>, total: Duration) -> bool {
    // By the clock: the looks are runs apart.
    before.is_some_and(|s| {
        let passed = events::secs(ctx.sys.now()) - s.since;
        s.looks + 1 >= LOOKS && u64::try_from(passed).is_ok_and(|p| p >= total.as_secs())
    })
}

/// [`judge`] by `probe`, which an earlier run left waiting.
fn judge_waiting(
    ctx: &Ctx<'_>,
    mount: &Path,
    probe: Probe,
    before: Option<&Slow>,
    stop: &dyn Fn() -> bool,
) -> Verdict {
    let Patience { alone, total } = ctx.sys.patience();
    let answers = internal_answers(ctx);
    let now = events::secs(ctx.sys.now());
    let age = now - probe.started;
    // From the last time the internal disk was slow, as in one look.
    let fair_from = before.map_or(probe.started, |s| s.seen.max(probe.started));
    let waited = u64::try_from(now - fair_from).is_ok_and(|a| a >= alone.as_secs());
    if stop() {
        Verdict::Stopped
    } else if !listed(ctx, mount) {
        Verdict::Gone
    } else if (answers && waited) || overdue(ctx, before, total) {
        ctx.log(&format!(
            "{} has not answered for {age} s; leaving it",
            mount.display()
        ));
        Verdict::Hung(probe)
    } else {
        Verdict::Slow(probe)
    }
}

/// Probes `mount` and, while it is silent, the internal disk, until it is
/// clear what does not answer. `stop` is asked throughout whether to stop.
/// Touches nothing of the volume itself.
pub fn judge(ctx: &Ctx<'_>, mount: &Path, who: Judge, stop: &dyn Fn() -> bool) -> Verdict {
    let Patience { alone, total } = ctx.sys.patience();
    let name = mount.display();
    let ev = Events::load(ctx.fs, &ctx.paths);
    let before = Slow::of(&ev, mount, events::secs(ctx.sys.now()));
    if let Some(probe) = left_waiting(ctx.sys, &ev, mount) {
        // The link was to leave it already.
        if ev.hang.is_some_and(|h| h.probe == probe) {
            return Verdict::Hung(probe);
        }
        return judge_waiting(ctx, mount, probe, before.as_ref(), stop);
    }

    let mut end = None;
    // From when on the internal disk answered throughout.
    let mut fair_from = Duration::ZERO;
    let (mut next_probe, mut next_list) = (PROBE_TIMEOUT, PROBE_TIMEOUT);
    let mut slow_before = None;
    let probe = ctx.sys.probe_volume(mount, &mut |waited| {
        let list = waited >= next_list;
        if list {
            next_list = waited + LISTED;
        }
        end = if stop() {
            Some(End::Stopped)
        } else if waited < PROBE_TIMEOUT {
            None
        } else if list && !listed(ctx, mount) {
            Some(End::Gone)
        } else {
            None
        };
        if end.is_none() && waited >= next_probe {
            next_probe = waited + AGAIN;
            let slow = !internal_answers(ctx);
            if slow {
                fair_from = waited + PROBE_TIMEOUT;
            }
            if slow_before != Some(slow) {
                slow_before = Some(slow);
                ctx.log(&format!(
                    "{name} has not answered for {} s; the internal disk {}",
                    waited.as_secs(),
                    if slow {
                        "is slow too, so the whole Mac is: staying on the volume"
                    } else {
                        "answers: looking on"
                    }
                ));
            }
            if slow && who == Judge::FirstLook {
                end = Some(if overdue(ctx, before.as_ref(), total) {
                    End::Hung(waited)
                } else {
                    End::Slow
                });
            }
        }
        // Only after a look at the internal disk.
        if end.is_none()
            && slow_before.is_some()
            && (waited >= total || waited.saturating_sub(fair_from) >= alone)
        {
            end = Some(End::Hung(waited));
        }
        end.is_none()
    });
    match (end, probe) {
        (Some(End::Stopped), _) => Verdict::Stopped,
        (Some(End::Gone), _) => Verdict::Gone,
        // A probe that cannot be started tells nothing.
        (_, Err(_) | Ok(None)) | (None, _) => {
            if slow_before.is_some() {
                ctx.log(&format!("{name} answered after all"));
            }
            Verdict::Answers
        }
        (Some(End::Slow), Ok(Some(p))) => Verdict::Slow(p),
        (Some(End::Hung(waited)), Ok(Some(p))) => {
            ctx.log(&format!(
                "{name} did not answer for {} s{}; leaving it",
                waited.as_secs(),
                if slow_before == Some(true) {
                    " on a Mac that is slow as a whole"
                } else {
                    ", while the internal disk did"
                }
            ));
            Verdict::Hung(p)
        }
    }
}

/// Why a probe was given up.
#[derive(Debug, Clone, Copy)]
enum End {
    Stopped,
    Gone,
    Slow,
    Hung(Duration),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, OnWait, Steps, TempDir, test_paths};
    use std::cell::Cell;

    const SEC: Duration = Duration::from_secs(1);

    /// A volume whose probe never answers, on an internal disk that does.
    struct World {
        _dir: TempDir,
        paths: crate::paths::Paths,
        sys: FakeSys,
        mount: PathBuf,
    }

    impl World {
        fn new() -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            let mount = paths.volumes_dir().join("devcache");
            std::fs::create_dir_all(&mount).unwrap();
            sys.hung.borrow_mut().push(mount.clone());
            Self {
                _dir: dir,
                paths,
                sys,
                mount,
            }
        }

        fn ctx(&self) -> Ctx<'_> {
            Ctx {
                paths: self.paths.clone(),
                fs: &RealFs,
                sys: &self.sys,
                exe: PathBuf::from("/a/dev-cache"),
            }
        }

        /// The verdict, and how many seconds it took.
        fn judge(&self, who: Judge) -> (Verdict, u64) {
            let start = self.sys.now.get();
            let verdict = judge(&self.ctx(), &self.mount, who, &|| false);
            let took = self.sys.now.get().duration_since(start).unwrap();
            (verdict, took.as_secs())
        }

        fn internal(&self, slow: &[bool]) {
            *self.sys.waits.internal_slow.borrow_mut() = slow.to_vec();
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.paths.log_file()).unwrap_or_default()
        }
    }

    const BOTH: [Judge; 2] = [Judge::FirstLook, Judge::Watcher];

    #[test]
    fn a_silent_volume_beside_a_fast_internal_disk_is_left_after_the_bound() {
        for who in BOTH {
            let w = World::new();
            let (verdict, took) = w.judge(who);
            assert!(matches!(verdict, Verdict::Hung(_)), "{who:?}: {verdict:?}");
            assert_eq!(took, 20, "{who:?}");
            assert_eq!(w.sys.probes.get(), 1, "one probe waits throughout");
            assert!(
                w.log().contains("while the internal disk did"),
                "{}",
                w.log()
            );
        }
    }

    #[test]
    fn a_late_answer_is_an_answer() {
        // As measured on a working disk: 4.3 s, with the internal disk's
        // probe slow or not by then.
        for who in BOTH {
            for slow in [false, true] {
                let w = World::new();
                w.internal(&[slow]);
                w.sys
                    .waits
                    .answers_after
                    .set(Some(Duration::from_millis(4300)));
                assert_eq!(w.judge(who).0, Verdict::Answers, "{who:?}, {slow}");
            }
            let w = World::new();
            w.sys.waits.answers_after.set(Some(19 * SEC));
            assert_eq!(w.judge(who), (Verdict::Answers, 19), "{who:?}");
        }
    }

    #[test]
    fn the_watcher_stays_while_both_are_slow_up_to_the_bound() {
        let w = World::new();
        w.internal(&[true]);
        let (verdict, took) = w.judge(Judge::Watcher);
        assert!(matches!(verdict, Verdict::Hung(_)), "{verdict:?}");
        assert!((120..=123).contains(&took), "{took}");
        assert!(w.log().contains("slow as a whole"), "{}", w.log());

        // The Mac recovers, and the volume still does not answer: it gets
        // its time from then on.
        let w = World::new();
        w.internal(&[true, true, true, false]);
        let (verdict, took) = w.judge(Judge::Watcher);
        assert!(matches!(verdict, Verdict::Hung(_)), "{verdict:?}");
        assert!((35..60).contains(&took), "{took}");

        // Both recover.
        let w = World::new();
        w.internal(&[true]);
        w.sys.waits.answers_after.set(Some(100 * SEC));
        assert_eq!(w.judge(Judge::Watcher).0, Verdict::Answers);
    }

    #[test]
    fn a_first_look_ends_when_both_are_slow_and_later_ones_reach_the_bound() {
        let w = World::new();
        w.internal(&[true]);
        for at in [0, 60] {
            let (verdict, took) = w.judge(Judge::FirstLook);
            let Verdict::Slow(probe) = verdict else {
                panic!("at {at} s: {verdict:?}");
            };
            assert_eq!(took, 6);
            note(&w.ctx(), &w.mount, probe);
            w.sys.now.set(w.sys.now.get() + 54 * SEC);
        }
        assert!(matches!(w.judge(Judge::FirstLook).0, Verdict::Hung(_)));

        // Not once the last look is another episode's.
        w.sys.now.set(w.sys.now.get() + 130 * SEC);
        assert!(matches!(w.judge(Judge::FirstLook).0, Verdict::Slow(_)));
    }

    #[test]
    fn two_looks_far_apart_do_not_make_the_bound() {
        let w = World::new();
        w.internal(&[true]);
        // The second starts 120 s after the first: a sleep, or a run that
        // failed, lay between them.
        for gap in [114, 0] {
            let Verdict::Slow(probe) = w.judge(Judge::FirstLook).0 else {
                panic!("not slow");
            };
            note(&w.ctx(), &w.mount, probe);
            w.sys.now.set(w.sys.now.get() + gap * SEC);
        }
        assert!(matches!(w.judge(Judge::FirstLook).0, Verdict::Hung(_)));
    }

    #[test]
    fn a_probe_that_outlived_its_kill_is_not_joined_by_another() {
        let w = World::new();
        w.internal(&[true]);
        let Verdict::Slow(probe) = w.judge(Judge::FirstLook).0 else {
            panic!("not slow");
        };
        note(&w.ctx(), &w.mount, probe);
        w.sys.probe_still_waiting.set(true);
        assert_eq!(w.judge(Judge::FirstLook).0, Verdict::Slow(probe));
        // The Mac recovered: the volume gets its time from then on, however
        // long the probe has waited.
        w.sys.now.set(w.sys.now.get() + 60 * SEC);
        assert_eq!(w.judge(Judge::FirstLook).0, Verdict::Slow(probe));
        note(&w.ctx(), &w.mount, probe);
        w.internal(&[false]);
        w.sys.now.set(w.sys.now.get() + 4 * SEC);
        assert_eq!(w.judge(Judge::FirstLook).0, Verdict::Slow(probe));
        w.sys.now.set(w.sys.now.get() + 16 * SEC);
        assert_eq!(w.judge(Judge::FirstLook).0, Verdict::Hung(probe));
        assert_eq!(w.sys.probes.get(), 1);
        std::fs::remove_dir(&w.mount).unwrap();
        assert_eq!(w.judge(Judge::FirstLook).0, Verdict::Gone);
    }

    #[test]
    fn a_volume_that_goes_while_its_probe_waits_is_gone_at_once() {
        for who in BOTH {
            let w = World::new();
            let mount = w.mount.clone();
            *w.sys.waits.on_wait.borrow_mut() = Some(OnWait(Box::new(move |_, waited| {
                if waited >= 7 * SEC {
                    let _ = std::fs::remove_dir(&mount);
                }
            })));
            assert_eq!(w.judge(who), (Verdict::Gone, 7), "{who:?}");
        }
    }

    #[test]
    fn a_stop_ends_the_look_and_blames_nothing() {
        for (at, slow) in [(1, false), (9, false), (9, true)] {
            let w = World::new();
            w.internal(&[slow]);
            let stopped = std::rc::Rc::new(Cell::new(false));
            let set = std::rc::Rc::clone(&stopped);
            *w.sys.waits.on_wait.borrow_mut() = Some(OnWait(Box::new(move |_, waited| {
                set.set(waited >= at * SEC);
            })));
            let start = w.sys.now.get();
            let verdict = judge(&w.ctx(), &w.mount, Judge::Watcher, &|| stopped.get());
            assert_eq!(verdict, Verdict::Stopped);
            // Within one probe of the internal disk.
            let took = w.sys.now.get().duration_since(start).unwrap();
            assert!(took <= at * SEC + PROBE_TIMEOUT, "{took:?}");
        }
    }
}
