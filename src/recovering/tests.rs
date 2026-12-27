use std::path::PathBuf;

use super::*;
use crate::fs::RealFs;
use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

struct World {
    _dir: TempDir,
    paths: crate::paths::Paths,
    sys: FakeSys,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        Self {
            _dir: dir,
            paths,
            sys,
        }
    }

    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            paths: self.paths.clone(),
            fs: &RealFs,
            sys: &self.sys,
            exe: PathBuf::from("/bin/dev-cache"),
        }
    }

    fn pass(&self, secs: u64) {
        self.sys
            .now
            .set(self.sys.now.get() + Duration::from_secs(secs));
    }

    fn told(&self) -> Option<String> {
        let ctx = self.ctx();
        now(&ctx).map(|r| r.describe("devcache", events::secs(self.sys.now.get())))
    }
}

#[test]
fn a_recovery_is_told_of_while_it_runs_and_timed_for_the_next() {
    let w = World::new();
    let ctx = w.ctx();
    let lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    assert_eq!(w.told(), None);
    let mut run = Run::start(&ctx).unwrap();
    w.pass(90);
    let text = w.told().unwrap();
    assert!(text.contains("step 1 of 2"), "{text}");
    assert!(text.contains("running for 90 s, how long"), "{text}");
    assert!(text.contains("run `dev-cache eject`"), "{text}");
    run.clean().unwrap();
    w.pass(600);
    let text = w.told().unwrap();
    assert!(text.contains("step 2 of 2"), "{text}");
    run.done();
    assert_eq!(w.told(), None);
    // Of unknown length, it was announced, in the same words.
    let shown = w.sys.notifications.borrow().clone();
    assert_eq!(shown.len(), 1);
    assert!(shown[0].1.contains("step 1 of 2"), "{shown:?}");

    // The next goes by it.
    let mut run = Run::start(&ctx).unwrap();
    w.pass(90);
    assert!(w.told().unwrap().contains("about 10 min left"));
    run.clean().unwrap();
    w.pass(550);
    assert!(w.told().unwrap().contains("about 50 s left"));
    w.pass(100);
    let text = w.told().unwrap();
    assert!(
        text.contains("longer than last time, which took 10 min"),
        "{text}"
    );
    let r = now(&ctx).unwrap();
    assert_eq!(r.to_json().get("step").unwrap().as_str(), Some("clean"));
    drop(run);
    drop(lock);
}

#[test]
fn a_short_recovery_is_not_announced() {
    let w = World::new();
    let ctx = w.ctx();
    let mut run = Run::start(&ctx).unwrap();
    run.clean().unwrap();
    run.done();
    w.sys.notifications.borrow_mut().clear();
    drop(Run::start(&ctx).unwrap());
    assert!(w.sys.notifications.borrow().is_empty());
}

#[test]
fn a_record_left_by_a_process_that_ended_tells_of_no_recovery() {
    let w = World::new();
    let ctx = w.ctx();
    let run = Run::start(&ctx).unwrap();
    // Nobody holds the lock.
    assert_eq!(w.told(), None);
    // Held since, by a process with the same pid.
    w.pass(5);
    let _lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    assert_eq!(w.told(), None);
    drop(run);
    std::fs::write(w.paths.recovery_file(), "not json").unwrap();
    assert_eq!(w.told(), None);
}

#[test]
fn only_an_eject_that_runs_is_made_way_for() {
    let w = World::new();
    let ctx = w.ctx();
    let file = w.paths.eject_wanted_file();
    assert!(!wanted(&ctx));
    let asked = Wanted::ask(&ctx);
    assert!(wanted(&ctx));
    // `ps` failing does not tell that it ended.
    w.sys.start_of_fails.borrow_mut().push(10);
    assert!(wanted(&ctx));
    w.sys.start_of_fails.borrow_mut().clear();
    // Another eject asked since: its wish stays.
    std::fs::write(&file, "11 5\n").unwrap();
    drop(asked);
    assert!(file.exists());
    // That one is gone.
    assert!(!wanted(&ctx));
    assert!(!file.exists());
    std::fs::write(&file, "damaged").unwrap();
    assert!(!wanted(&ctx));
    drop(Wanted::ask(&ctx));
    assert!(!file.exists());
}

#[test]
fn what_an_action_of_agent_watch_waits_for_has_no_times() {
    let w = World::new();
    let ctx = w.ctx();
    let _lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    let mut run = Run::start(&ctx).unwrap();
    let text = now(&ctx).unwrap().told_to_queue("devcache");
    assert!(text.starts_with("Waiting: macOS is checking"), "{text}");
    run.clean().unwrap();
    let text = now(&ctx).unwrap().told_to_queue("devcache");
    assert!(text.contains("deleting files"), "{text}");
}

#[test]
fn what_is_kept_is_removed_with_dev_cache() {
    let w = World::new();
    let ctx = w.ctx();
    drop(Run::start(&ctx).unwrap());
    assert!(w.paths.recovery_file().exists());
    remove(&ctx);
    assert!(!w.paths.recovery_file().exists());
}
