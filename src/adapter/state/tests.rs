use super::*;
use crate::events::{Hang, Kind};
use crate::fs::{Fs, RealFs};
use crate::state::{Previous, ToolRecord};
use crate::testutil::{FakeSys, MtimeOnly, Steps, TempDir, test_paths};
use std::cell::Cell;
use std::io;
use std::time::{Duration, SystemTime};

const T0: i64 = 1_800_000_000;
const MIN: i64 = 60;

struct World {
    _dir: TempDir,
    paths: Paths,
    sys: FakeSys,
    state: State,
}

impl World {
    /// Set up with go-build, the LaunchAgent loaded, no volume.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.loaded.set(true);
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
        state.save(&RealFs, &paths).unwrap();
        Self {
            _dir: dir,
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

    fn at(&self, at: i64) {
        self.sys
            .now
            .set(SystemTime::UNIX_EPOCH + Duration::from_secs(at.unsigned_abs()));
    }

    fn mount(&self) -> PathBuf {
        self.paths.volumes_dir().join("devcache")
    }

    fn ready(&self) -> Volume {
        std::fs::create_dir_all(self.mount()).unwrap();
        Volume::Ready {
            mount: self.mount(),
            uuid: "U".into(),
        }
    }

    /// A LaunchAgent run at `at`, writing the file as it does at its end.
    fn run(&self, at: i64, volume: Volume) -> Switch {
        self.at(at);
        let ctx = self.ctx(&MtimeOnly);
        let s = switch::apply(&ctx, &self.state, volume, Duration::ZERO).unwrap();
        switch::note(&ctx, &s);
        let held_by = Some(held_after(&ctx, &self.state, &s));
        let run = Some(Run::Ended {
            started_at: at,
            ended_at: at,
            error: None,
        });
        write(
            &ctx,
            &Update {
                run,
                held_by,
                ..Update::default()
            },
        );
        s
    }

    fn write(&self, update: &Update) {
        write(&self.ctx(&RealFs), update);
    }

    fn file(&self) -> Json {
        let text = std::fs::read_to_string(self.paths.adapter_state_file()).unwrap();
        Json::parse(&text).unwrap()
    }

    fn at_path(&self, path: &[&str]) -> Json {
        let doc = self.file();
        let mut j = &doc;
        for key in path {
            j = j
                .get(key)
                .unwrap_or_else(|| panic!("{path:?}: {}", doc.to_pretty()));
        }
        j.clone()
    }

    fn line(&self) -> (String, String) {
        let s = |k| self.at_path(&["status", k]).as_str().unwrap().to_owned();
        (s("level"), s("line"))
    }

    /// `go` running as `pid`.
    fn go(&self, pid: u32) {
        self.sys.procs.borrow_mut().push(Proc {
            pid,
            name: "go".into(),
        });
        self.sys.run_proc(pid, 1, "/usr/local/go/bin/go");
    }

    fn log(&self) -> String {
        std::fs::read_to_string(self.paths.log_file()).unwrap_or_default()
    }
}

fn ran(started_at: i64, ended_at: i64, error: Option<(u8, &str)>) -> Update {
    Update {
        run: Some(Run::Ended {
            started_at,
            ended_at,
            error: error.map(|(c, e)| (c, e.to_owned())),
        }),
        ..Update::default()
    }
}

#[test]
fn nothing_is_written_until_set_up_and_removing_it_twice_is_fine() {
    let w = World::new();
    State::remove(&RealFs, &w.paths).unwrap();
    w.write(&Update::default());
    assert!(!w.paths.adapter_state_file().exists());
    w.state.save(&RealFs, &w.paths).unwrap();
    w.write(&Update::default());
    assert_eq!(w.at_path(&["contract"]), Json::Int(1));
    assert_eq!(w.at_path(&["program"]).as_str(), Some("/bin/dev-cache"));
    assert_eq!(w.at_path(&["setup"]).as_str(), Some("done"));
    assert_eq!(w.at_path(&["actions"]), Json::Arr(Vec::new()));
    remove(&w.ctx(&RealFs)).unwrap();
    assert!(!w.paths.adapter_state_file().exists());
    remove(&w.ctx(&RealFs)).unwrap();
}

#[test]
fn a_half_applied_tool_makes_the_setup_partial() {
    let mut w = World::new();
    w.state.tools.get_mut("go-build").unwrap().status = Status::Applying;
    w.state.save(&RealFs, &w.paths).unwrap();
    w.write(&Update::default());
    assert_eq!(w.at_path(&["setup"]).as_str(), Some("partial"));
}

#[test]
fn a_run_is_written_at_its_start_and_its_end_and_a_failed_one_says_why() {
    let w = World::new();
    w.at(T0);
    w.write(&Update {
        run: Some(Run::Started(T0)),
        ..Update::default()
    });
    assert_eq!(
        w.at_path(&["service", "last_run"]),
        Json::obj([("started_at", Json::Int(T0))]),
        "no end while it runs"
    );
    w.write(&ran(T0, T0 + 2, None));
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("enabled"));
    assert_eq!(w.at_path(&["service", "last_run", "exit"]), Json::Int(0));
    assert_eq!(w.at_path(&["status", "valid_for"]), Json::Int(180));

    w.write(&ran(T0 + 60, T0 + 61, Some((75, "the lock is held"))));
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("failed"));
    assert_eq!(
        w.at_path(&["service", "last_error"]).as_str(),
        Some("the lock is held")
    );
    assert_eq!(w.at_path(&["service", "last_run", "exit"]), Json::Int(75));
    assert!(w.file().get("status").unwrap().get("valid_for").is_none());
    // A run that starts after a failed one is still failed until it ends.
    w.write(&Update {
        run: Some(Run::Started(T0 + 120)),
        ..Update::default()
    });
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("failed"));
    // An action keeps the last run as it was.
    w.write(&Update {
        action: Some(Action {
            id: "eject",
            started_at: T0 + 121,
            ended: None,
        }),
        ..Update::default()
    });
    assert_eq!(
        w.at_path(&["service", "last_run", "started_at"]),
        Json::Int(T0 + 120)
    );
    w.write(&ran(T0 + 120, T0 + 122, None));
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("enabled"));
    assert_eq!(w.at_path(&["service", "last_error"]), Json::Null);

    w.sys.loaded.set(false);
    w.write(&Update::default());
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("failed"));
    assert!(
        w.at_path(&["service", "last_error"])
            .as_str()
            .unwrap()
            .contains("not loaded")
    );
}

#[test]
fn the_last_action_is_written_at_its_start_and_its_end_and_kept() {
    let w = World::new();
    let eject = |ended| Update {
        action: Some(Action {
            id: "eject-force",
            started_at: T0,
            ended,
        }),
        ..Update::default()
    };
    w.write(&eject(None));
    assert_eq!(
        w.at_path(&["last_action"]),
        Json::obj([
            ("id", Json::str("eject-force")),
            ("started_at", Json::Int(T0))
        ])
    );
    w.write(&eject(Some((T0 + 30, "refused", "x".repeat(300)))));
    assert_eq!(
        w.at_path(&["last_action", "outcome"]).as_str(),
        Some("refused")
    );
    assert_eq!(w.at_path(&["last_action", "ended_at"]), Json::Int(T0 + 30));
    let text = w.at_path(&["last_action", "text"]);
    assert_eq!(text.as_str().unwrap().chars().count(), 200, "clipped");
    assert!(text.as_str().unwrap().ends_with('…'));
    w.write(&ran(T0 + 60, T0 + 61, None));
    assert_eq!(
        w.at_path(&["last_action", "outcome"]).as_str(),
        Some("refused")
    );
}

#[test]
fn the_line_says_where_the_link_points_and_what_the_agent_waits_for() {
    let w = World::new();
    w.write(&Update::default());
    assert_eq!(
        w.line(),
        ("problem".into(), "Caches: ~/dev-cache is missing".into())
    );
    w.run(T0, Volume::Absent);
    assert_eq!(
        w.line(),
        ("ok".into(), "Caches: local — disk not attached".into())
    );
    assert_eq!(w.at_path(&["held_by"]), Json::Null);
    assert_eq!(
        w.at_path(&["facts"]).as_array().unwrap()[0],
        Json::obj([
            ("label", Json::str("Link")),
            (
                "value",
                Json::str(w.paths.local_target().display().to_string())
            )
        ])
    );
    w.go(7);
    w.run(T0 + MIN, w.ready());
    assert_eq!(
        w.line(),
        (
            "attention".into(),
            "Caches: local — waiting to switch".into()
        )
    );
    w.sys.procs.borrow_mut().clear();
    w.run(T0 + 2 * MIN, w.ready());
    assert_eq!(w.line(), ("ok".into(), "Caches: devcache".into()));
    w.run(T0 + 3 * MIN, Volume::Absent);
    let unusable = Volume::Unmarked { mount: w.mount() };
    w.run(T0 + 4 * MIN, unusable);
    assert_eq!(
        w.line(),
        ("problem".into(), "Caches: local — disk not usable".into())
    );
    w.run(
        T0 + 5 * MIN,
        Volume::Hung {
            mount: w.mount(),
            probe: w.sys.hung_probe(),
        },
    );
    assert_eq!(
        w.line(),
        (
            "problem".into(),
            "Caches: local — disk not answering".into()
        )
    );
}

#[test]
fn a_recovery_held_by_a_writer_says_so_and_since_when() {
    let w = World::new();
    w.run(T0, w.ready());
    w.run(T0 + MIN, Volume::Absent);
    w.go(7);
    let s = w.run(T0 + 2 * MIN, w.ready());
    assert!(s.recovery_waits);
    assert_eq!(
        w.line(),
        (
            "attention".into(),
            "Caches: local — waiting for recovery".into()
        )
    );
    assert_eq!(
        w.at_path(&["held_by"]),
        Json::obj([
            ("reason", Json::str("recovery")),
            ("since", Json::Int(T0 + 2 * MIN)),
            (
                "list",
                Json::Arr(vec![Json::obj([
                    ("pid", Json::Int(7)),
                    ("started_at", Json::Int(1_000_007)),
                    ("name", Json::str("go")),
                    ("mode", Json::str("running")),
                    ("path", Json::Null),
                    ("stoppable", Json::Bool(false)),
                ])])
            ),
        ])
    );
    w.run(T0 + 3 * MIN, w.ready());
    assert_eq!(
        w.at_path(&["held_by", "since"]),
        Json::Int(T0 + 2 * MIN),
        "kept while the reason stays"
    );
    w.sys.procs.borrow_mut().clear();
    w.run(T0 + 4 * MIN, w.ready());
    assert_eq!(w.at_path(&["held_by"]), Json::Null);
    w.go(8);
    w.run(T0 + 5 * MIN, w.ready());
    assert_eq!(w.at_path(&["held_by", "reason"]).as_str(), Some("in_use"));
    assert_eq!(
        w.at_path(&["held_by", "since"]),
        Json::Int(T0 + 5 * MIN),
        "a new reason starts anew"
    );
}

#[test]
fn a_holder_that_is_no_set_up_tool_is_named_by_the_file_it_holds() {
    let w = World::new();
    w.run(T0, Volume::Absent);
    let vim = Proc {
        pid: 9,
        name: "vim".into(),
    };
    w.sys.run_proc(9, 1, "/usr/bin/vim");
    let file = w.paths.local_target().join("go-build/x");
    w.sys.open.borrow_mut().push((file.clone(), vim));
    // Gone from `ps` by the time the list is made: left out.
    w.sys.open.borrow_mut().push((
        file.clone(),
        Proc {
            pid: 11,
            name: "gone".into(),
        },
    ));
    w.run(T0 + MIN, w.ready());
    let list = w.at_path(&["held_by", "list"]);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0].get("mode").unwrap().as_str(), Some("write"));
    assert_eq!(
        list[0].get("path").unwrap().as_str(),
        Some(file.to_str().unwrap())
    );
}

#[test]
fn a_failed_lsof_holds_the_switch_without_asking_lsof_again() {
    let w = World::new();
    w.run(T0, Volume::Absent);
    *w.sys.open_error.borrow_mut() = Some("lsof: status 1".into());
    w.go(7);
    w.run(T0 + MIN, w.ready());
    assert_eq!(w.at_path(&["held_by", "reason"]).as_str(), Some("switch"));
    assert_eq!(
        w.at_path(&["held_by", "lsof_failed"]).as_str(),
        Some("lsof: status 1")
    );
    assert_eq!(w.at_path(&["held_by", "list"]).as_array().unwrap().len(), 1);
    let facts = w.at_path(&["facts"]);
    assert!(
        facts
            .to_pretty()
            .contains("a list of open files (lsof: status 1)")
    );
    assert!(!w.log().contains("held by:"), "{}", w.log());
}

#[test]
fn the_list_of_holders_is_capped() {
    let w = World::new();
    w.run(T0, w.ready());
    for pid in 100..180 {
        w.go(pid);
    }
    w.run(T0 + MIN, w.ready());
    assert_eq!(
        w.at_path(&["held_by", "list"]).as_array().unwrap().len(),
        MAX_HOLDERS
    );
}

#[test]
fn a_detach_names_the_run_that_last_saw_the_volume_in_use() {
    let w = World::new();
    w.run(T0, w.ready());
    w.go(7);
    w.run(T0 + MIN, w.ready());
    assert_eq!(w.at_path(&["held_by", "reason"]).as_str(), Some("in_use"));
    // A process that ended before the table was read holds nothing.
    w.sys.table.borrow_mut().retain(|p| p.pid != 7);
    w.run(T0 + MIN + 30, w.ready());
    assert_eq!(w.at_path(&["held_by"]), Json::Null);
    w.sys.procs.borrow_mut().clear();
    w.run(T0 + 2 * MIN, Volume::Absent);
    assert_eq!(
        w.at_path(&["unclean_detach"]),
        Json::obj([
            ("seen_at", Json::Int(T0 + MIN + 30)),
            ("noticed_at", Json::Int(T0 + 2 * MIN)),
            ("recovered_at", Json::Null),
        ])
    );
    w.run(T0 + 3 * MIN, Volume::Absent);
    w.run(T0 + 4 * MIN, w.ready());
    assert_eq!(
        w.at_path(&["unclean_detach", "recovered_at"]),
        Json::Int(T0 + 4 * MIN)
    );
    // A clean eject leaves the record of the last unclean one.
    let before = w.at_path(&["unclean_detach"]);
    w.run(T0 + 5 * MIN, w.ready());
    std::fs::remove_file(w.paths.link()).unwrap();
    std::os::unix::fs::symlink(w.paths.local_target(), w.paths.link()).unwrap();
    w.run(T0 + 6 * MIN, Volume::Absent);
    assert_eq!(w.at_path(&["unclean_detach"]), before);
}

#[test]
fn a_disk_attached_again_unnoticed_is_an_unclean_detach_too() {
    let w = World::new();
    w.run(T0, w.ready());
    let ev = Events::load(&RealFs, &w.paths);
    assert_eq!(ev.seen_in_use, Some(T0));
    let mut ev = ev;
    ev.record(T0 + MIN, Kind::Detached, "gone");
    assert_eq!(
        ev.unclean,
        Some(events::Unclean {
            seen_at: Some(T0),
            noticed_at: T0 + MIN,
            recovered_at: None,
        })
    );
    ev.record(T0 + 2 * MIN, Kind::Recovered, "back");
    ev.record(T0 + 3 * MIN, Kind::Recovered, "again");
    assert_eq!(
        ev.unclean.unwrap().recovered_at,
        Some(T0 + 2 * MIN),
        "the first recovery of it"
    );
    ev.save(&RealFs, &w.paths).unwrap();
    assert_eq!(Events::load(&RealFs, &w.paths).unclean, ev.unclean);
}

/// The real file system, failing each write of Agent Watch's state file
/// after the first `ok`, and each change of the link when `link` is set.
struct Failing {
    ok: Cell<usize>,
    link: bool,
}

impl Failing {
    const fn new(ok: usize, link: bool) -> Self {
        Self {
            ok: Cell::new(ok),
            link,
        }
    }
}

impl Fs for Failing {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        if path.ends_with("agentwatch-state.json") {
            let ok = self.ok.get();
            if ok == 0 {
                return Err(io::Error::other("disk full"));
            }
            self.ok.set(ok - 1);
        }
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        if self.link {
            return Err(io::Error::other("read-only home"));
        }
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir_all(path)
    }
}

struct Quiet;

impl crate::output::Prompt for Quiet {
    fn interactive(&self) -> bool {
        false
    }
    fn ask(&self, _: &str) -> io::Result<String> {
        unreachable!()
    }
}

impl World {
    fn agent(&self, fs: &dyn Fs) -> crate::error::Result<crate::output::Report> {
        crate::cli::execute(&self.ctx(fs), &crate::cli::Command::Agent, &Quiet)
    }

    fn link_target(&self) -> PathBuf {
        std::fs::read_link(self.paths.link()).unwrap()
    }
}

#[test]
fn a_file_that_cannot_be_written_never_fails_the_agent() {
    let w = World::new();
    let report = w.agent(&Failing::new(0, false)).unwrap();
    assert_eq!(report.exit_code, 0);
    assert!(!w.paths.adapter_state_file().exists());
    assert!(w.log().contains("disk full"), "{}", w.log());
    assert_eq!(w.link_target(), w.paths.local_target(), "it still switched");
    // With the file system back, the run is written.
    w.agent(&RealFs).unwrap();
    assert_eq!(w.at_path(&["service", "last_run", "exit"]), Json::Int(0));
}

#[test]
fn a_run_cut_short_leaves_its_start() {
    let w = World::new();
    w.at(T0);
    w.agent(&Failing::new(1, false)).unwrap();
    assert_eq!(
        w.at_path(&["service", "last_run"]),
        Json::obj([("started_at", Json::Int(T0))])
    );
}

#[test]
fn a_failed_run_is_written_with_its_exit_code_and_why() {
    let w = World::new();
    let err = w.agent(&Failing::new(usize::MAX, true)).unwrap_err();
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("failed"));
    assert_eq!(
        w.at_path(&["service", "last_run", "exit"]),
        Json::Int(i64::from(err.exit_code()))
    );
    assert!(
        w.at_path(&["service", "last_error"])
            .as_str()
            .unwrap()
            .contains("read-only home")
    );
}

#[test]
fn a_hang_found_before_keeps_the_line_on_it() {
    let w = World::new();
    w.run(T0, Volume::Absent);
    let mut ev = Events::load(&RealFs, &w.paths);
    ev.hang = Some(Hang {
        since: T0,
        mount: w.mount(),
        probe: w.sys.hung_probe(),
        left_volume: false,
    });
    ev.save(&RealFs, &w.paths).unwrap();
    w.write(&Update::default());
    assert_eq!(w.line().0, "problem");
}

/// The real file system, which fails the test on any read under the
/// volumes folder or behind the link: the link itself may be read, not
/// followed.
struct NoVolume {
    volumes: PathBuf,
    link: PathBuf,
}

impl NoVolume {
    /// `follows`: the read goes through a link at `path`.
    fn check(&self, path: &Path, follows: bool) {
        let behind = if follows {
            path.starts_with(&self.link)
        } else {
            path != self.link && path.starts_with(&self.link)
        };
        assert!(
            !path.starts_with(&self.volumes) && !behind,
            "touched {}",
            path.display()
        );
    }
}

impl Fs for NoVolume {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, _: &Path, link: &Path) -> io::Result<()> {
        panic!("symlink {}", link.display())
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        panic!("rmdir {}", path.display())
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.check(path, true);
        RealFs.read_to_string(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.check(path, false);
        RealFs.read_link(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.check(path, false);
        RealFs.symlink_metadata(path)
    }
    fn metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.check(path, true);
        RealFs.metadata(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.check(path, true);
        RealFs.read_dir(path)
    }
}

#[test]
fn writing_the_file_never_reads_the_volume_or_behind_the_link() {
    let w = World::new();
    w.go(7);
    w.run(T0, w.ready());
    let guard = NoVolume {
        volumes: w.paths.volumes_dir().to_path_buf(),
        link: w.paths.link(),
    };
    let ctx = w.ctx(&guard);
    write(
        &ctx,
        &Update {
            run: Some(Run::Started(T0 + MIN)),
            ..Update::default()
        },
    );
    write(
        &ctx,
        &Update {
            action: Some(Action {
                id: "eject",
                started_at: T0 + MIN,
                ended: None,
            }),
            ..Update::default()
        },
    );
    assert_eq!(w.line(), ("ok".into(), "Caches: devcache".into()));
    assert_eq!(w.at_path(&["held_by", "reason"]).as_str(), Some("in_use"));
}
