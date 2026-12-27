use super::*;
use crate::fs::RealFs;
use crate::state::{Previous, Status, ToolRecord};
use crate::sys::Proc;
use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
use std::fs;
use std::os::unix::fs::symlink;

struct World {
    _dir: TempDir,
    paths: Paths,
    sys: FakeSys,
    state: State,
}

const MIN: Duration = Duration::from_mins(1);

impl World {
    /// Both `go-tmp` folders, the link on the local one, and a clock an hour
    /// ahead of the files made here.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.now.set(SystemTime::now() + 60 * MIN);
        let mut state = State::new("devcache".into());
        state.tools.insert(
            GO_TMP.into(),
            ToolRecord {
                status: Status::Enabled,
                var: "GOTMPDIR".into(),
                previous: Previous::GoEnv { value: None },
                enabled_at: None,
            },
        );
        let w = Self {
            _dir: dir,
            paths,
            sys,
            state,
        };
        fs::create_dir_all(w.local()).unwrap();
        fs::create_dir_all(w.external()).unwrap();
        symlink(w.paths.local_target(), w.paths.link()).unwrap();
        w
    }

    fn ctx<'a>(&'a self, fs: &'a dyn crate::fs::Fs) -> Ctx<'a> {
        Ctx {
            paths: self.paths.clone(),
            fs,
            sys: &self.sys,
            exe: PathBuf::from("/opt/dev-cache"),
        }
    }

    fn mount(&self) -> PathBuf {
        self.paths.volumes_dir().join("devcache")
    }

    fn local(&self) -> PathBuf {
        self.paths.local_target().join(GO_TMP)
    }

    fn external(&self) -> PathBuf {
        Paths::external_target(&self.mount()).join(GO_TMP)
    }

    fn sweep(&self) -> Swept {
        let volume = Volume::Ready {
            mount: self.mount(),
            uuid: "U".into(),
        };
        sweep(&self.ctx(&RealFs), &self.state, &volume)
    }

    /// `ps` shows a process that started `ago` before the clock.
    fn runs(&self, pid: u32, parent: u32, ago: Duration, name: &str, line: &str) {
        self.sys.commands.borrow_mut().push(CommandLine {
            pid,
            ppid: parent,
            started_at: secs(self.sys.now.get() - ago).unwrap(),
            name: name.into(),
            line: line.into(),
        });
    }
}

/// A work folder as Go leaves it.
fn work(folder: &Path, name: &str) -> PathBuf {
    let dir = folder.join(name);
    fs::create_dir_all(dir.join("b001")).unwrap();
    fs::write(dir.join("b001/x.test"), vec![1; 5000]).unwrap();
    dir
}

/// Marks `path` as changed at `at`.
fn touch(path: &Path, at: SystemTime) {
    let f = fs::File::open(path).unwrap();
    f.set_modified(at).unwrap();
}

#[test]
fn a_run_keeps_its_work_folder_across_the_move_onto_the_volume() {
    let w = World::new();
    let run = work(&w.local(), "go-build1");
    fs::write(w.local().join("file"), "x").unwrap();
    symlink("/nowhere", w.local().join("link")).unwrap();
    // A name taken on the volume is left alone.
    work(&w.local(), "go-build2");
    let taken = work(&w.external(), "go-build2");
    let target = Paths::external_target(&w.mount());
    flip_bridged(&w.ctx(&RealFs), &w.state, &target).unwrap();
    assert_eq!(fs::read_link(w.paths.link()).unwrap(), target);
    let through = w.paths.link().join("go-tmp/go-build1");
    assert_eq!(fs::read_link(&through).unwrap(), run);
    assert!(through.join("b001/x.test").is_file());
    assert_eq!(fs::read(w.external().join("file")).unwrap(), b"x");
    assert!(fs::symlink_metadata(w.external().join("link")).is_err());
    assert!(fs::symlink_metadata(&taken).unwrap().is_dir());
    // Go's own removal at the end takes the bridge only.
    fs::remove_file(&through).unwrap();
    assert!(run.is_dir());
}

#[test]
fn a_folder_made_between_the_bridges_and_the_move_is_bridged_too() {
    /// Makes a work folder right before the link moves.
    struct Races(PathBuf);
    impl crate::fs::Fs for Races {
        fn create_dir_all(&self, p: &Path) -> io::Result<()> {
            RealFs.create_dir_all(p)
        }
        fn write_atomic(&self, p: &Path, data: &[u8]) -> io::Result<()> {
            RealFs.write_atomic(p, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
            work(&self.0, "go-build9");
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            RealFs.remove_file(p)
        }
        fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
            RealFs.remove_dir_all(p)
        }
    }
    let w = World::new();
    let races = Races(w.local());
    let target = Paths::external_target(&w.mount());
    flip_bridged(&w.ctx(&races), &w.state, &target).unwrap();
    assert!(
        w.paths
            .link()
            .join("go-tmp/go-build9/b001/x.test")
            .is_file()
    );
}

#[test]
fn a_bridge_that_fails_does_not_keep_the_link() {
    let target = |w: &World| Paths::external_target(&w.mount());
    // The first step is the bridge, the second the link itself.
    for (step, moved) in [(0, true), (1, false)] {
        let w = World::new();
        work(&w.local(), "go-build1");
        let failing = FailFs(Steps::failing_at(step));
        let done = flip_bridged(&w.ctx(&failing), &w.state, &target(&w));
        assert_eq!(done.is_ok(), moved, "step {step}");
        let link = fs::read_link(w.paths.link()).unwrap();
        assert_eq!(link == target(&w), moved);
    }
    // No local folder to bridge from.
    let w = World::new();
    fs::remove_dir(w.local()).unwrap();
    flip_bridged(&w.ctx(&RealFs), &w.state, &target(&w)).unwrap();
}

#[test]
fn without_the_tool_nothing_is_bridged_or_cleared() {
    let mut w = World::new();
    w.state.tools.clear();
    let left = work(&w.local(), "go-build1");
    let target = Paths::external_target(&w.mount());
    flip_bridged(&w.ctx(&RealFs), &w.state, &target).unwrap();
    assert_eq!(fs::read_dir(w.external()).unwrap().count(), 0);
    assert_eq!(w.sweep(), Swept::default());
    assert!(left.is_dir());
}

#[test]
fn abandoned_folders_go_on_both_sides_with_their_bridges() {
    let w = World::new();
    let a = work(&w.local(), "go-build1");
    let b = work(&w.external(), "go-build2");
    let bridge = w.external().join("go-build1");
    symlink(&a, &bridge).unwrap();
    // What Go did not make: a test's own folder, a file, a link.
    let own = work(&w.local(), "TestServe123");
    let named = work(&w.external(), "go-build-cache");
    let file = w.external().join("go-build77");
    fs::write(&file, "x").unwrap();
    let foreign = w.external().join("go-build78");
    symlink("/nowhere/at/all", &foreign).unwrap();
    let s = w.sweep();
    assert_eq!((s.removed, s.bridges), (2, 1), "{s:?}");
    assert!(s.bytes >= 10_000 && s.failed.is_empty() && s.skipped.is_none());
    for left in [&own, &named, &file, &foreign] {
        assert!(fs::symlink_metadata(left).is_ok(), "{}", left.display());
    }
    for gone in [&a, &b, &bridge] {
        assert!(fs::symlink_metadata(gone).is_err(), "{}", gone.display());
    }
    assert!(w.local().is_dir() && w.external().is_dir());
    let line = &s.lines()[0];
    assert!(line.starts_with("go-tmp: removed 2 abandoned"), "{line}");
    assert_eq!(s.to_json().get("removed").and_then(Json::as_i64), Some(2));
    // Nothing left: neither `ps` nor `lsof` is asked again.
    let before = w.sys.lsof_runs.get();
    *w.sys.table_error.borrow_mut() = Some("ps failed".into());
    assert_eq!(w.sweep(), Swept::default());
    assert_eq!(w.sys.lsof_runs.get(), before);
}

#[test]
fn a_bridge_stays_while_its_folder_does() {
    let w = World::new();
    let run = work(&w.local(), "go-build1");
    let bridge = w.external().join("go-build1");
    symlink(&run, &bridge).unwrap();
    w.runs(
        5,
        1,
        50 * MIN,
        "x.test",
        "/h/go-tmp/go-build1/b001/x.test -v",
    );
    assert_eq!(w.sweep(), Swept::default());
    assert!(bridge.join("b001/x.test").is_file());
}

#[test]
fn without_a_ready_volume_only_the_local_folder_is_cleared() {
    let w = World::new();
    let a = work(&w.local(), "go-build1");
    let b = work(&w.external(), "go-build2");
    for volume in [
        Volume::Absent,
        Volume::Hung {
            mount: w.mount(),
            probe: w.sys.hung_probe(),
        },
    ] {
        let _ = sweep(&w.ctx(&RealFs), &w.state, &volume);
    }
    assert!(!a.exists() && b.is_dir());
}

#[test]
fn what_a_live_run_may_use_stays() {
    // Each case: what `ps` shows, and whether the folder stays.
    type Case = (&'static str, fn(&World), bool);
    let cases: [Case; 11] = [
        ("nothing runs", |_| {}, false),
        (
            "named by a command line, by a process younger than it",
            |w| {
                w.runs(
                    5,
                    1,
                    MIN,
                    "link",
                    "/go/link -o /x/go-tmp/go-build1/b001/x.test",
                );
            },
            true,
        ),
        (
            "a go command from before it",
            |w| w.runs(5, 1, 70 * MIN, "go", "go test ./..."),
            true,
        ),
        (
            "a go command from after it",
            |w| w.runs(5, 1, 40 * MIN, "go", "go test ./..."),
            false,
        ),
        (
            "a go command under another name",
            |w| w.runs(5, 1, 70 * MIN, "go1.27.3", "/h/bin/go1.27.3 test ./..."),
            true,
        ),
        (
            "a go run whose program serves",
            |w| {
                w.runs(5, 1, 70 * MIN, "go", "go run ./cmd/serve");
                w.runs(6, 5, 69 * MIN, "serve", "/c/go-build/ab/cd-d/serve");
            },
            false,
        ),
        (
            "a go run that still builds",
            |w| {
                w.runs(5, 1, 70 * MIN, "go", "/usr/local/go/bin/go run ./cmd/serve");
                w.runs(6, 5, MIN, "compile", "/go/pkg/tool/compile -p main");
            },
            true,
        ),
        (
            "a go run whose build cache is a program",
            |w| {
                w.runs(5, 1, 70 * MIN, "go", "go run ./cmd/serve");
                w.runs(6, 5, 69 * MIN, "cacher", "/h/bin/cacher /h/go-build");
            },
            true,
        ),
        (
            "a go run that fetches a module",
            |w| {
                w.runs(5, 1, 70 * MIN, "go", "go run ./cmd/serve");
                w.runs(6, 5, 69 * MIN, "git", "git fetch -f origin");
            },
            true,
        ),
        (
            "a go test whose test serves",
            |w| {
                w.runs(5, 1, 70 * MIN, "go", "go test ./e2e");
                w.runs(6, 5, 69 * MIN, "e2e", "/c/other");
            },
            true,
        ),
        (
            "a file open in it",
            |w| {
                let p = Proc {
                    pid: 9,
                    name: "tail".into(),
                };
                w.sys
                    .open_reading
                    .borrow_mut()
                    .push((w.local().join("go-build1/b001/x.test"), p));
            },
            true,
        ),
    ];
    for (what, set, stays) in cases {
        let w = World::new();
        let dir = work(&w.local(), "go-build1");
        set(&w);
        let s = w.sweep();
        assert_eq!(dir.is_dir(), stays, "{what}: {s:?}");
        assert_eq!(s.removed, usize::from(!stays), "{what}");
    }
}

#[test]
fn a_change_within_the_last_half_hour_keeps_an_entry() {
    let w = World::new();
    let now = w.sys.now.get();
    // Deep inside, on the folder itself, and ahead of the clock.
    let deep = work(&w.local(), "go-build1");
    touch(&deep.join("b001/x.test"), now - 29 * MIN);
    let itself = work(&w.local(), "go-build2");
    touch(&itself, now - 29 * MIN);
    let ahead = work(&w.local(), "go-build3");
    touch(&ahead.join("b001"), now + 5 * MIN);
    let old = work(&w.local(), "go-build4");
    touch(&old.join("b001/x.test"), now - 31 * MIN);
    assert_eq!(w.sweep().removed, 1);
    assert!(deep.is_dir() && itself.is_dir() && ahead.is_dir());
    assert!(!old.exists());
}

#[test]
fn a_ps_or_lsof_that_fails_clears_nothing_and_says_so() {
    let w = World::new();
    let dir = work(&w.local(), "go-build1");
    *w.sys.table_error.borrow_mut() = Some("ps did not end within 10s".into());
    let s = w.sweep();
    assert!(s.lines().is_empty());
    assert_eq!(
        s.failures(),
        ["go-tmp: nothing cleared: ps did not end within 10s"]
    );
    assert_eq!(w.sys.lsof_runs.get(), 0);
    *w.sys.table_error.borrow_mut() = None;
    *w.sys.open_error.borrow_mut() = Some("lsof failed".into());
    assert_eq!(w.sweep().skipped.as_deref(), Some("lsof failed"));
    assert!(dir.is_dir());
}

#[test]
fn an_entry_that_cannot_be_removed_is_named_and_the_rest_goes() {
    let w = World::new();
    let a = work(&w.local(), "go-build1");
    let b = work(&w.local(), "go-build2");
    let fs = FailFs(Steps::failing_at(0));
    let s = sweep(&w.ctx(&fs), &w.state, &Volume::Absent);
    assert_eq!(s.removed, 1);
    assert_eq!(s.failed[0].0, a);
    assert!(
        s.failures()[0].contains("go-build1: injected"),
        "{:?}",
        s.failures()
    );
    assert!(a.is_dir() && !b.exists());
}

#[test]
fn a_folder_swapped_for_a_link_is_not_followed() {
    let w = World::new();
    let elsewhere = w.paths.home().join("mine");
    let kept = work(&elsewhere, "go-build1");
    fs::remove_dir(w.local()).unwrap();
    symlink(&elsewhere, w.local()).unwrap();
    let s = w.sweep();
    assert_eq!((s.removed, s.failed.len()), (0, 1), "{s:?}");
    assert!(kept.is_dir());
}

#[test]
fn a_sweep_that_runs_long_leaves_the_rest_to_the_next() {
    /// Each removal takes three seconds, or each look into a package's
    /// folder six.
    struct Slow<'a>(&'a FakeSys, bool);
    impl crate::fs::Fs for Slow<'_> {
        fn create_dir_all(&self, p: &Path) -> io::Result<()> {
            RealFs.create_dir_all(p)
        }
        fn write_atomic(&self, p: &Path, data: &[u8]) -> io::Result<()> {
            RealFs.write_atomic(p, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, p: &Path) -> io::Result<()> {
            RealFs.remove_file(p)
        }
        fn remove_dir_all(&self, p: &Path) -> io::Result<()> {
            if !self.1 {
                self.0.now.set(self.0.now.get() + Duration::from_secs(3));
            }
            RealFs.remove_dir_all(p)
        }
        fn read_dir(&self, p: &Path) -> io::Result<Vec<PathBuf>> {
            if self.1 && p.ends_with("b001") {
                self.0.now.set(self.0.now.get() + Duration::from_secs(6));
            }
            RealFs.read_dir(p)
        }
    }
    let w = World::new();
    for n in 1..=3 {
        work(&w.local(), &format!("go-build{n}"));
    }
    let slow = Slow(&w.sys, false);
    let ctx = w.ctx(&slow);
    assert_eq!(sweep(&ctx, &w.state, &Volume::Absent).removed, 2);
    assert_eq!(sweep(&ctx, &w.state, &Volume::Absent).removed, 1);
    // The look alone takes too long: each run still gets one entry done.
    for n in 1..=2 {
        work(&w.local(), &format!("go-build{n}"));
    }
    let slow = Slow(&w.sys, true);
    let ctx = w.ctx(&slow);
    for _ in 1..=2 {
        assert_eq!(sweep(&ctx, &w.state, &Volume::Absent).removed, 1);
    }
}
