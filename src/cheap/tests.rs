use super::*;
use crate::cli::{Command, execute};
use crate::output::Terminal;
use crate::paths::Paths;
use crate::state::State;
use crate::sys::Attachment;
use crate::testutil::{FakeSys, Mounted, Steps, TempDir, test_paths};
use crate::volume::marker_text;
use std::fs;
use std::path::PathBuf;

struct World {
    dir: TempDir,
    paths: Paths,
    sys: FakeSys,
    fs: Mounted,
    exe: PathBuf,
}

const SEC: Duration = Duration::from_secs(1);

impl World {
    /// The link on the volume and a full run that found all in order.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mount = paths.volumes_dir().join("devcache");
        fs::create_dir_all(Paths::external_target(&mount)).unwrap();
        fs::write(mount.join(crate::paths::MARKER_NAME), marker_text("U-1")).unwrap();
        sys.uuids.borrow_mut().insert(mount.clone(), "U-1".into());
        fs::create_dir_all(paths.state_dir()).unwrap();
        State::new("devcache".into())
            .save(&Mounted(mount.clone()), &paths)
            .unwrap();
        let exe = dir.path().join("dev-cache");
        fs::write(&exe, "v1").unwrap();
        let w = Self {
            fs: Mounted(mount),
            dir,
            paths,
            sys,
            exe,
        };
        assert!(w.full(), "the first moves the link");
        assert!(w.full(), "the second finds nothing to do, and records it");
        w
    }

    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            paths: self.paths.clone(),
            fs: &self.fs,
            sys: &self.sys,
            exe: self.exe.clone(),
        }
    }

    /// Runs the agent; whether that was a full run, failed ones included.
    fn full(&self) -> bool {
        execute(&self.ctx(), &Command::Agent, &Terminal)
            .map_or(true, |r| r.json.get("nothing_new").is_none())
    }

    fn mount(&self) -> &Path {
        &self.fs.0
    }

    fn pass(&self, time: Duration) {
        self.sys.now.set(self.sys.now.get() + time);
    }

    fn link(&self) -> PathBuf {
        fs::read_link(self.paths.link()).unwrap()
    }
}

/// `change` makes the next run a full one, and nothing else did.
fn goes_full(what: &str, change: impl FnOnce(&World)) -> World {
    let w = World::new();
    assert!(!w.full(), "{what}: before it");
    change(&w);
    assert!(w.full(), "{what}");
    w
}

#[test]
fn a_run_with_nothing_new_starts_nothing_and_writes_nothing() {
    let w = World::new();
    let flag = w.mount().join(crate::paths::DIRTY_NAME);
    let of = |p: &Path| {
        (
            fs::metadata(p).unwrap().ino(),
            fs::metadata(p).unwrap().len(),
        )
    };
    let before = (of(&flag), of(&w.paths.log_file()), w.sys.probes.get());
    let children = w.sys.table_reads.get();
    w.pass(29 * SEC);
    // Whatever would look at the volume waits for ever.
    w.sys.hung.borrow_mut().push(w.mount().to_path_buf());
    let r = execute(&w.ctx(), &Command::Agent, &Terminal).unwrap();
    assert_eq!((r.lines.len(), r.exit_code), (0, 0));
    assert_eq!(r.json.get("nothing_new").unwrap().as_bool(), Some(true));
    assert_eq!(
        (of(&flag), of(&w.paths.log_file()), w.sys.probes.get()),
        before
    );
    assert_eq!(w.sys.table_reads.get(), children);
    // It does not put off the next full run.
    w.pass(SEC);
    w.sys.hung.borrow_mut().clear();
    assert!(w.full());
}

#[test]
fn the_full_runs_record_counts_the_cheap_ones() {
    let w = World::new();
    let count = || {
        let text = fs::read_to_string(w.paths.last_run_file()).unwrap();
        Json::parse(&text)
            .unwrap()
            .get("cheap_runs")
            .unwrap()
            .as_i64()
    };
    assert_eq!(count(), Some(0));
    for total in [2, 4] {
        assert!(!w.full() && !w.full());
        w.pass(31 * SEC);
        assert!(w.full());
        assert_eq!(count(), Some(total));
        assert!(!w.paths.cheap_runs_file().exists());
    }
}

#[test]
fn a_disk_pulled_since_makes_a_full_run_that_moves_the_link() {
    let w = goes_full("pulled", |w| fs::remove_dir_all(w.mount()).unwrap());
    assert_eq!(w.link(), w.paths.local_target());
    // The link local: nothing wakes the agent there for nothing.
    assert!(w.full() && w.full());
}

#[test]
fn a_disk_pulled_and_attached_again_since_is_recovered() {
    // The same name, and another device node.
    for (device, since) in [("disk9s1", 2), ("disk12s1", 1)] {
        let w = goes_full("attached again", |w| {
            *w.sys.attachment.borrow_mut() = Some(Attachment {
                boot: "boot-1".into(),
                device: device.into(),
                since,
            });
        });
        let log = fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("detached and attached again"), "{log}");
        assert_eq!(w.link(), Paths::external_target(w.mount()));
    }
}

#[test]
fn whatever_else_a_run_goes_by_makes_a_full_one() {
    goes_full("another volume", |w| {
        fs::create_dir(w.paths.volumes_dir().join("devcache 1")).unwrap();
    });
    goes_full("the link moved", |w| {
        fs::remove_file(w.paths.link()).unwrap();
        std::os::unix::fs::symlink(w.paths.local_target(), w.paths.link()).unwrap();
    });
    goes_full("no link", |w| fs::remove_file(w.paths.link()).unwrap());
    goes_full("another program", |w| fs::write(&w.exe, "v2.0").unwrap());
    goes_full("settings", |w| {
        let text = fs::read_to_string(w.paths.state_file()).unwrap();
        w.ctx()
            .fs
            .write_atomic(&w.paths.state_file(), text.as_bytes())
            .unwrap();
    });
    goes_full("access", |w| {
        fs::write(w.paths.access_file(), "{}").unwrap();
    });
    goes_full("its time is up", |w| w.pass(30 * SEC));
    goes_full("the clock went back", |w| {
        w.sys.now.set(w.sys.now.get() - SEC);
    });
    goes_full("a damaged record", |w| {
        fs::write(w.paths.last_run_file(), "{").unwrap();
    });
    goes_full("no record", |w| {
        fs::remove_file(w.paths.last_run_file()).unwrap();
    });
    goes_full("a command that took the lock", |w| {
        drop(crate::lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap());
    });
}

#[test]
fn a_run_that_left_something_undone_is_followed_by_a_full_one() {
    let w = World::new();
    // The disk's node cannot be found.
    let known = w.sys.attachment.take();
    assert!(w.full() && w.full());
    *w.sys.attachment.borrow_mut() = known;
    // A failed run.
    w.pass(31 * SEC);
    let link = w.paths.link();
    fs::remove_file(&link).unwrap();
    fs::create_dir(&link).unwrap();
    assert!(execute(&w.ctx(), &Command::Agent, &Terminal).is_err());
    assert!(!w.paths.last_run_file().exists());
}

#[test]
fn what_changed_during_a_run_is_not_recorded_as_seen() {
    let w = World::new();
    w.pass(31 * SEC);
    let look = Look::now(&w.ctx());
    fs::create_dir(w.paths.volumes_dir().join("other")).unwrap();
    fs::remove_file(w.paths.last_run_file()).unwrap();
    look.record(&w.ctx(), w.mount());
    assert!(!w.paths.last_run_file().exists());
}

#[test]
fn a_new_worktree_makes_a_full_run_until_its_checkout_is_done() {
    let repo = |w: &World| w.dir.path().join("repo/.git/worktrees");
    let watching = |w: &World, at: PathBuf| {
        swiftpm::Registry {
            repos: vec![at],
            ..Default::default()
        }
        .save(&w.fs, &w.paths)
        .unwrap();
        Look::now(&w.ctx()).record(&w.ctx(), w.mount());
    };
    let new = |w: &World| Look::now(&w.ctx()).nothing_new(&w.ctx());
    let w = World::new();
    watching(&w, w.dir.path().join("repo"));
    assert!(new(&w), "no worktree yet");
    fs::create_dir_all(repo(&w).join("a")).unwrap();
    assert!(!new(&w), "its folder made");
    watching(&w, w.dir.path().join("repo"));
    assert!(new(&w));
    fs::write(repo(&w).join("a/index"), "").unwrap();
    assert!(!new(&w), "its files written");
    // On a volume it could not be looked at without touching that.
    watching(&w, w.mount().join("repo"));
    assert!(!new(&w));
}
