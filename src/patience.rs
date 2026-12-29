//! Telling a volume that does not answer from a Mac that is slow as a whole.
//!
//! A probe is a child process, so on an overloaded Mac it may answer late
//! though the disk works. The link leaves a volume only after a comparison
//! with the internal disk (see DESIGN.md, "A volume that does not answer");
//! [`judge`] makes it, for the switch's first look and the hang watcher.

use std::path::Path;
use std::time::Duration;

use crate::app::Ctx;
use crate::events::Events;
use crate::sys::{PROBE_TIMEOUT, Probe, Sys};
use crate::volume;

/// How long a silent volume is given before the link leaves it, in looks at
/// the internal disk. Not in seconds: a stall of dev-cache itself is no time
/// the volume had.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Patience {
    /// How many times in a row the internal disk answers.
    pub answers: u32,
    /// How many looks in all, however slow the internal disk is.
    pub looks: u32,
}

impl Default for Patience {
    fn default() -> Self {
        // `answers` make 19 s, past the slowest answers seen from a working
        // disk, and with the takeover fit in the 30 s a command waits for
        // the lock. `looks` make some two minutes, past a stall of the whole
        // system seen to last over a minute.
        Self {
            answers: 5,
            looks: 30,
        }
    }
}

/// How often the internal disk is probed while the volume is silent.
const AGAIN: Duration = Duration::from_secs(4);

/// An answer that takes this long gets a line in the log.
const SLOW: Duration = Duration::from_secs(1);

/// How often the volumes folder is listed meanwhile.
const LISTED: Duration = Duration::from_millis(500);

/// What came of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The volume answered, however late.
    Answers,
    /// It is no longer listed in the volumes folder.
    Gone,
    /// It does not answer, and the link should leave it.
    Hung(Probe),
    /// Told to stop looking.
    Stopped,
}

/// The probe of `mount` recorded with its hang, while it still waits: no
/// second one is started beside it.
#[must_use]
pub fn left_waiting(sys: &dyn Sys, ev: &Events, mount: &Path) -> Option<Probe> {
    ev.hang
        .as_ref()
        .filter(|h| h.mount == mount && sys.probe_waiting(h.probe))
        .map(|h| h.probe)
}

/// Whether the internal disk answers in time, probed as the volume is. A
/// probe that cannot be started tells of a system in trouble.
fn internal_answers(ctx: &Ctx<'_>) -> bool {
    ctx.sys
        .probe_internal(&ctx.paths.state_file(), PROBE_TIMEOUT)
        .unwrap_or(false)
}

/// Probes `mount` and, while it is silent, the internal disk, until it is
/// clear what does not answer.
///
/// One probe of the volume waits throughout.
/// `stop` is asked meanwhile whether to stop. Touches nothing of the volume
/// itself.
pub fn judge(ctx: &Ctx<'_>, mount: &Path, stop: &dyn Fn() -> bool) -> Verdict {
    // The link was to leave it already.
    if let Some(probe) = left_waiting(ctx.sys, &Events::load(ctx.fs, &ctx.paths), mount) {
        return Verdict::Hung(probe);
    }
    let Patience { answers, looks } = ctx.sys.patience();
    let name = mount.display();
    let mut end = None;
    let (mut next_probe, mut next_list) = (PROBE_TIMEOUT, PROBE_TIMEOUT);
    // The looks at the internal disk, its answers in a row, and whether the
    // last was late.
    let (mut looked, mut in_a_row, mut slow_before) = (0, 0, None);
    let mut took = Duration::ZERO;
    let probe = ctx.sys.probe_volume(mount, &mut |waited| {
        took = waited;
        if stop() {
            end = Some(End::Stopped);
        } else if waited >= next_list {
            next_list = waited + LISTED;
            if !volume::listed(ctx.fs, &ctx.paths, mount) {
                end = Some(End::Gone);
            }
        }
        if end.is_none() && waited >= next_probe {
            next_probe = waited + AGAIN;
            let slow = !internal_answers(ctx);
            looked += 1;
            in_a_row = if slow { 0 } else { in_a_row + 1 };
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
            if in_a_row >= answers || looked >= looks {
                end = Some(End::Hung(waited));
            }
        }
        end.is_none()
    });
    match (end, probe) {
        (Some(End::Stopped), _) => Verdict::Stopped,
        (Some(End::Gone), _) => Verdict::Gone,
        (Some(End::Hung(waited)), Ok(Some(p))) => {
            ctx.log(&format!(
                "{name} did not answer for {} s{}; leaving it",
                waited.as_secs(),
                if in_a_row >= answers {
                    ", while the internal disk did"
                } else {
                    " on a Mac that is slow as a whole"
                }
            ));
            Verdict::Hung(p)
        }
        // A probe that cannot be started tells nothing.
        _ => {
            if slow_before.is_some() {
                ctx.log(&format!("{name} answered after all"));
            }
            if took >= SLOW {
                ctx.log(&format!(
                    "{name} took {:.1} s to answer",
                    took.as_secs_f64()
                ));
            }
            Verdict::Answers
        }
    }
}

/// Why a probe was given up.
#[derive(Debug, Clone, Copy)]
enum End {
    Stopped,
    Gone,
    Hung(Duration),
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, OnWait, Steps, TempDir, test_paths};
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::rc::Rc;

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
        fn judge(&self, stop: &dyn Fn() -> bool) -> (Verdict, u64) {
            let start = self.sys.now.get();
            let verdict = judge(&self.ctx(), &self.mount, stop);
            let took = self.sys.now.get().duration_since(start).unwrap();
            assert!(self.sys.probes.get() <= 1, "one probe waits throughout");
            (verdict, took.as_secs())
        }

        fn internal(&self, slow: &[bool]) {
            *self.sys.waits.internal_slow.borrow_mut() = slow.to_vec();
        }

        fn answers_after(&self, after: Duration) {
            self.sys.waits.answers_after.set(Some(after));
        }

        fn on_wait(&self, f: impl Fn(&FakeSys, Duration) + 'static) {
            *self.sys.waits.on_wait.borrow_mut() = Some(OnWait(Box::new(f)));
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.paths.log_file()).unwrap_or_default()
        }
    }

    #[test]
    fn a_silent_volume_beside_a_fast_internal_disk_is_left_after_the_bound() {
        let w = World::new();
        let (verdict, took) = w.judge(&|| false);
        assert!(matches!(verdict, Verdict::Hung(_)), "{verdict:?}");
        assert_eq!(took, 19);
        assert!(
            w.log().contains("while the internal disk did"),
            "{}",
            w.log()
        );
    }

    #[test]
    fn a_late_answer_is_an_answer() {
        // 4.3 s as measured on a working disk; the longer ones as long as
        // the Mac may keep a probe waiting.
        for (millis, slow) in [
            (4_300, false),
            (4_300, true),
            (7_000, true),
            (18_500, false),
            (60_000, true),
            (115_000, true),
        ] {
            let w = World::new();
            w.internal(&[slow]);
            w.answers_after(Duration::from_millis(millis));
            assert_eq!(w.judge(&|| false).0, Verdict::Answers, "{millis}, {slow}");
        }
    }

    #[test]
    fn a_slow_answer_is_logged_with_its_time_and_a_quick_one_not() {
        for (millis, told) in [
            (900, ""),
            (1_500, " took 1.4 s to answer\n"),
            (4_300, " took 4.2 s to answer\n"),
        ] {
            let w = World::new();
            w.answers_after(Duration::from_millis(millis));
            assert_eq!(w.judge(&|| false).0, Verdict::Answers);
            let log = w.log();
            assert!(log.ends_with(told), "{millis}: {log}");
            assert_eq!(log.contains(" took "), !told.is_empty(), "{log}");
        }
        // One given up on has a line of its own.
        let w = World::new();
        assert!(matches!(w.judge(&|| false).0, Verdict::Hung(_)));
        assert!(!w.log().contains(" to answer"), "{}", w.log());
    }

    #[test]
    fn while_both_are_slow_the_look_goes_on_up_to_the_bound() {
        let w = World::new();
        w.internal(&[true]);
        let (verdict, took) = w.judge(&|| false);
        assert!(matches!(verdict, Verdict::Hung(_)), "{verdict:?}");
        assert_eq!(took, 122);
        assert!(w.log().contains("slow as a whole"), "{}", w.log());

        // The Mac recovers, and the volume still does not answer: it gets
        // its time from then on.
        let w = World::new();
        w.internal(&[true, true, false, true, false]);
        let (verdict, took) = w.judge(&|| false);
        assert!(matches!(verdict, Verdict::Hung(_)), "{verdict:?}");
        assert!((35..45).contains(&took), "{took}");
    }

    #[test]
    fn a_stall_of_dev_cache_itself_is_no_time_the_volume_had() {
        // The second stall alone is longer than a look may take.
        for (stall, slow) in [(60, false), (150, false), (150, true)] {
            let w = World::new();
            w.internal(&[slow]);
            let stalled = Cell::new(false);
            w.on_wait(move |sys, waited| {
                if waited >= 5 * SEC && !stalled.replace(true) {
                    sys.now.set(sys.now.get() + stall * SEC);
                }
            });
            w.answers_after((stall + 12) * SEC);
            assert_eq!(w.judge(&|| false).0, Verdict::Answers, "{stall}, {slow}");
        }
    }

    #[test]
    fn a_probe_recorded_with_its_hang_is_not_joined_by_another() {
        let w = World::new();
        let probe = w.sys.hung_probe();
        let ev = Events {
            hang: Some(crate::events::Hang {
                since: 1,
                mount: w.mount.clone(),
                probe,
                left_volume: true,
            }),
            ..Events::default()
        };
        ev.save(&RealFs, &w.paths).unwrap();
        w.sys.probe_still_waiting.set(true);
        assert_eq!(w.judge(&|| false), (Verdict::Hung(probe), 0));
        assert_eq!(w.sys.probes.get(), 0);
    }

    #[test]
    fn a_volume_that_goes_while_its_probe_waits_is_gone_at_once() {
        let w = World::new();
        let mount = w.mount.clone();
        w.on_wait(move |_, waited| {
            if waited >= 6 * SEC {
                let _ = std::fs::remove_dir(&mount);
            }
        });
        assert_eq!(w.judge(&|| false), (Verdict::Gone, 6));
    }

    #[test]
    fn a_volume_named_since_the_process_began_is_judged_as_well() {
        // `init --volume` held the lock this process waited for.
        let mut w = World::new();
        w.paths = w.paths.clone().with_volume_name("before");
        assert!(matches!(w.judge(&|| false).0, Verdict::Hung(_)));
    }

    #[test]
    fn a_volumes_folder_that_cannot_be_listed_tells_of_no_detach() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        let folder = w.paths.volumes_dir().to_path_buf();
        let mode = |m| std::fs::set_permissions(&folder, std::fs::Permissions::from_mode(m));
        mode(0o000).unwrap();
        let verdict = w.judge(&|| false).0;
        mode(0o755).unwrap();
        assert!(matches!(verdict, Verdict::Hung(_)), "{verdict:?}");
    }

    #[test]
    fn a_stop_ends_the_look_and_blames_nothing() {
        for (at, slow) in [(1, false), (9, false), (9, true)] {
            let w = World::new();
            w.internal(&[slow]);
            let stopped = Rc::new(Cell::new(false));
            let set = Rc::clone(&stopped);
            w.on_wait(move |_, waited| set.set(waited >= at * SEC));
            let (verdict, took) = w.judge(&|| stopped.get());
            assert_eq!(verdict, Verdict::Stopped);
            // Within one probe of the internal disk.
            assert!(took <= u64::from(at) + PROBE_TIMEOUT.as_secs(), "{took}");
        }
    }
}
