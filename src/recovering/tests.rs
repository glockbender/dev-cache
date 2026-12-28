use super::*;
use crate::fs::RealFs;
use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

struct World {
    dir: TempDir,
    paths: crate::paths::Paths,
    sys: FakeSys,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        Self { dir, paths, sys }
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
    let mut run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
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
    let shown = w.sys.notifications.borrow().clone();
    assert_eq!(
        shown[0].1,
        "Checking devcache, which was not ejected cleanly. This can take many minutes. To unplug \
         it now, run `dev-cache eject` first."
    );
    assert_eq!(shown.len(), 1);

    // The next goes by it.
    let mut run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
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
fn a_recovery_whose_disk_stops_answering_is_not_told_of_any_more() {
    let w = World::new();
    let ctx = w.ctx();
    let _lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    let mut run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
    w.pass(90);
    run.clean().unwrap();
    assert!(w.told().is_some());
    let hung = crate::volume::Volume::Hung {
        mount: "/Volumes/devcache".into(),
        probe: crate::sys::Probe {
            pid: 99,
            started: 1,
        },
    };
    crate::state::State::new("devcache".into())
        .save(&RealFs, &w.paths)
        .unwrap();
    watch::hand_over(&ctx, hung, crate::switch::By::Agent);
    assert_eq!(w.told(), None);
    assert_eq!(read(&ctx).0.took.check, Some(90), "for the next one");
    let state = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
    assert!(state.contains("disk not answering"), "{state}");
}

/// Set in the child process of the test below.
const CHILD: &str = "DEV_CACHE_TEST_RECOVERY_TAKEN_OVER";

#[test]
fn a_check_that_ends_after_the_takeover_tells_of_no_recovery() {
    // In a child: a takeover parks every other thread of its process, and
    // plain `cargo test` runs tests as threads of one.
    let child = "recovering::tests::taken_over_in_a_child";
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([child, "--exact", "--include-ignored", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "runs in a child process of a_check_that_ends_after_the_takeover_tells_of_no_recovery"]
fn taken_over_in_a_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
    let mount = Path::new("/Volumes/devcache");
    let (tx, rx) = std::sync::mpsc::channel();
    let (go_on, taken) = std::sync::mpsc::channel::<()>();
    std::thread::spawn(move || {
        let w = World::new();
        let ctx = w.ctx();
        let _lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
        let mut run = Run::start(&ctx, mount).unwrap();
        tx.send(Some((w.dir.path().to_path_buf(), w.paths.clone())))
            .unwrap();
        taken.recv().unwrap();
        let _ = run.clean();
        tx.send(None).unwrap();
    });
    let (dir, paths) = rx.recv().unwrap().unwrap();
    assert!(watch::WATCH.take_over(mount));
    let sys = FakeSys::new(paths.home(), Steps::none());
    taken_over(&Ctx {
        paths: paths.clone(),
        fs: &RealFs,
        sys: &sys,
        exe: PathBuf::from("/bin/dev-cache"),
    });
    go_on.send(()).unwrap();
    assert!(
        matches!(
            rx.recv_timeout(Duration::from_millis(500)),
            Err(std::sync::mpsc::RecvTimeoutError::Timeout)
        ),
        "it waits for the end of the process"
    );
    let kept = std::fs::read_to_string(paths.recovery_file()).unwrap();
    assert!(!kept.contains("step"), "{kept}");
    // The waiting thread never drops its world.
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_short_recovery_is_not_announced() {
    let w = World::new();
    let ctx = w.ctx();
    let mut run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
    run.clean().unwrap();
    run.done();
    w.sys.notifications.borrow_mut().clear();
    drop(Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap());
    assert!(w.sys.notifications.borrow().is_empty());
}

#[test]
fn a_record_left_by_a_process_that_ended_tells_of_no_recovery() {
    let w = World::new();
    let ctx = w.ctx();
    let run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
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
fn a_recovery_that_begins_again_each_minute_is_announced_and_failed_once_per_attach() {
    let w = World::new();
    let ctx = w.ctx();
    let mount = Path::new("/Volumes/devcache");
    let attach = |since| {
        *w.sys.attachment.borrow_mut() = Some(crate::sys::Attachment {
            boot: "B".into(),
            device: "disk9s1".into(),
            since,
        });
    };
    let shown = || w.sys.notifications.borrow().len();
    let bad = Error::new("damaged");
    for (since, expected) in [(1, 2), (2, 4)] {
        attach(since);
        for _ in 0..3 {
            Run::start(&ctx, mount).unwrap().failed(mount, &bad);
            assert_eq!(shown(), expected);
        }
    }
    // Gone during its check: that failed for this, and is no damage.
    attach(3);
    let mut run = Run::start(&ctx, mount).unwrap();
    *w.sys.attachment.borrow_mut() = None;
    run.failed(mount, &bad);
    assert_eq!(shown(), 5, "announced only");
}

fn wishes(w: &World) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(w.paths.eject_wanted_dir())
        .map(|d| {
            d.map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

#[test]
fn only_an_eject_that_runs_is_made_way_for() {
    let w = World::new();
    let ctx = w.ctx();
    assert!(!wanted(&ctx));
    let asked = Wanted::ask(&ctx);
    assert!(wanted(&ctx));
    // `ps` failing does not tell that it ended.
    w.sys.start_of_fails.borrow_mut().push(10);
    assert!(wanted(&ctx));
    w.sys.start_of_fails.borrow_mut().clear();
    // Another eject comes and is killed: the first still waits.
    let dir = w.paths.eject_wanted_dir();
    std::fs::write(dir.join("11-5"), "").unwrap();
    std::fs::write(dir.join("damaged"), "").unwrap();
    assert_eq!(wishes(&w).len(), 3);
    assert!(wanted(&ctx));
    assert_eq!(wishes(&w).len(), 1);
    drop(asked);
    assert!(!wanted(&ctx));
    // One whose `ps` failed as it asked is known by its pid.
    std::fs::write(dir.join("10-0"), "").unwrap();
    assert!(wanted(&ctx));
    // That pid used again since.
    let file = std::fs::File::options()
        .write(true)
        .open(dir.join("10-0"))
        .unwrap();
    file.set_modified(std::time::UNIX_EPOCH).unwrap();
    assert!(!wanted(&ctx));
    std::fs::write(dir.join("10-0"), "").unwrap();
    // The same pid, another process.
    std::fs::write(dir.join("10-1"), "").unwrap();
    std::fs::remove_file(dir.join("10-0")).unwrap();
    assert!(!wanted(&ctx));
    assert!(wishes(&w).is_empty());
}

#[test]
fn a_recovery_waits_for_the_answer_to_a_question_only_while_it_is_good() {
    let w = World::new();
    let ctx = w.ctx();
    let until = events::secs(w.sys.now.get()) + 120;
    hold_until(&ctx, until);
    assert!(wanted(&ctx));
    answered(&ctx, until);
    assert!(!wanted(&ctx));
    hold_until(&ctx, until);
    // A newer decision.
    moved_on(&ctx);
    assert!(wishes(&w).is_empty());
    // A clock set back since.
    hold_until(&ctx, until + 3600);
    assert!(!wanted(&ctx));
    hold_until(&ctx, until);
    w.pass(120);
    assert!(!wanted(&ctx));
    assert!(wishes(&w).is_empty());
}

#[test]
fn a_recovery_that_may_not_end_early_goes_on() {
    let w = World::new();
    let ctx = w.ctx();
    let mut run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
    let _asked = Wanted::ask(&ctx);
    assert!(run.look().unwrap_err().is_for_eject());
    run.go_to_the_end();
    run.look().unwrap();
    let _lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    run.clean().unwrap();
    let r = now(&ctx).unwrap();
    assert!(r.holds_up());
    let text = r.told_to_eject("devcache", events::secs(w.sys.now.get()));
    assert!(text.contains("cannot stop halfway"), "{text}");
    assert!(!text.contains("Eject stops that"), "{text}");
}

#[test]
fn what_an_action_of_agent_watch_waits_for_has_no_times() {
    let w = World::new();
    let ctx = w.ctx();
    let _lock = crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    let mut run = Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap();
    let text = now(&ctx).unwrap().told_to_queue("devcache");
    assert!(text.starts_with("Waiting: macOS is checking"), "{text}");
    run.clean().unwrap();
    let text = now(&ctx).unwrap().told_to_queue("devcache");
    assert!(text.contains("deleting cache files"), "{text}");
}

#[test]
fn what_is_kept_is_removed_with_dev_cache() {
    let w = World::new();
    let ctx = w.ctx();
    drop(Run::start(&ctx, Path::new("/Volumes/devcache")).unwrap());
    assert!(w.paths.recovery_file().exists());
    hold_until(&ctx, 1);
    remove(&ctx);
    assert!(!w.paths.recovery_file().exists());
    assert!(!w.paths.eject_wanted_dir().exists());
}
