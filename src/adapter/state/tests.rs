use super::*;
use crate::events::{Hang, Kind};
use crate::fs::{Fs, RealFs};
use crate::state::{Previous, ToolRecord};
use crate::testutil::{FailFs, FakeSys, MtimeOnly, Steps, TempDir, test_paths};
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
    /// Set up with go-build, the LaunchAgent installed and loaded, no
    /// volume.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.loaded.set(true);
        std::fs::create_dir_all(paths.launch_agents_dir()).unwrap();
        std::fs::write(paths.agent_plist(), "<plist/>").unwrap();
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
        switch::note(&ctx, &s, switch::By::Agent);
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

    /// Also set up with cargo-build, whose builds hold the switch.
    fn with_cargo(mut self) -> Self {
        self.state.tools.insert(
            "cargo-build".into(),
            ToolRecord {
                status: Status::Enabled,
                var: "CARGO_BUILD_BUILD_DIR".into(),
                previous: Previous::GoEnv { value: None },
                enabled_at: None,
            },
        );
        self.state.save(&RealFs, &self.paths).unwrap();
        self
    }

    /// `cargo` running as `pid`: a build the switch waits for.
    fn cargo(&self, pid: u32) {
        self.sys.procs.borrow_mut().push(Proc {
            pid,
            name: "cargo".into(),
        });
        self.sys.run_proc(pid, 1, "/Users/me/.cargo/bin/cargo");
    }

    /// `go` running as `pid`: in use on the volume, holding no switch.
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

    /// A file that says `go` holds the volume, as a run long ago left it.
    fn held_long_ago(&self) {
        std::fs::create_dir_all(self.paths.state_dir()).unwrap();
        std::fs::write(
            self.paths.adapter_state_file(),
            r#"{"held_by": {"reason": "in_use", "since": 1, "list": [{"pid": 7}]}}"#,
        )
        .unwrap();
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
    assert_eq!(
        w.at_path(&["actions"]),
        Json::Arr(vec![
            Json::obj([("id", Json::str("eject")), ("enabled", Json::Bool(true))]),
            Json::obj([
                ("id", Json::str("eject-force")),
                ("enabled", Json::Bool(true))
            ]),
            Json::obj([("id", Json::str("doctor")), ("enabled", Json::Bool(true))]),
            Json::obj([
                ("id", Json::str("switch-force")),
                ("enabled", Json::Bool(true))
            ]),
            Json::obj([
                ("id", Json::str("prune-local")),
                ("enabled", Json::Bool(false)),
                ("reason", Json::str("The caches are not on the disk")),
            ]),
        ])
    );
    remove(&w.ctx(&RealFs));
    assert!(!w.paths.adapter_state_file().exists());
    remove(&w.ctx(&RealFs));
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
    // Failing, it still runs every minute and rewrites the line.
    assert_eq!(w.at_path(&["status", "valid_for"]), Json::Int(180));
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

    // Not loaded, nothing rewrites the line: it goes stale.
    w.sys.loaded.set(false);
    w.write(&Update::default());
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("stopped"));
    assert_eq!(w.at_path(&["service", "last_error"]), Json::Null);
    assert_eq!(w.at_path(&["status", "valid_for"]), Json::Int(180));
    assert!(
        w.at_path(&["advice"])
            .as_str()
            .unwrap()
            .contains("not loaded")
    );
    assert_eq!(
        w.at_path(&["repair_reason"]).as_str(),
        Some("The LaunchAgent is not loaded")
    );
    assert_eq!(w.at_path(&["setup"]).as_str(), Some("done"));

    // Stopped by `adapter stop`: stopped as asked, nothing to repair.
    let ctx = w.ctx(&RealFs);
    w.sys.loaded.set(true);
    assert!(crate::agent::stop(&ctx).unwrap());
    w.write(&Update::default());
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("stopped"));
    assert_eq!(w.at_path(&["advice"]), Json::Null);
    assert_eq!(w.at_path(&["repair_reason"]), Json::Null);
    assert_eq!(w.at_path(&["setup"]).as_str(), Some("done"));
    // A stop that left its job loaded says so.
    w.sys.loaded.set(true);
    w.write(&Update::default());
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("stopped"));
    assert!(
        w.at_path(&["advice"])
            .as_str()
            .unwrap()
            .contains("Stop again")
    );
    assert_eq!(w.at_path(&["repair_reason"]), Json::Null);

    // No service at all: a setup cut short before it installed one.
    std::fs::remove_file(w.paths.service_stopped()).unwrap();
    w.sys.loaded.set(false);
    w.write(&Update::default());
    assert_eq!(w.at_path(&["setup"]).as_str(), Some("partial"));
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("stopped"));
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
fn an_action_that_never_wrote_its_end_is_ended_as_failed_by_the_next_writer() {
    let w = World::new();
    let eject = |started_at| Update {
        action: Some(Action {
            id: "eject",
            started_at,
            ended: None,
        }),
        ..Update::default()
    };
    w.at(T0);
    w.write(&eject(T0));
    w.at(T0 + 90);
    w.write(&ran(T0 + 60, T0 + 61, None));
    assert_eq!(
        w.at_path(&["last_action", "outcome"]).as_str(),
        Some("failed")
    );
    assert_eq!(w.at_path(&["last_action", "ended_at"]), Json::Int(T0 + 90));
    assert_eq!(w.at_path(&["last_action", "started_at"]), Json::Int(T0));
    assert!(
        w.at_path(&["last_action", "text"])
            .as_str()
            .unwrap()
            .contains("stopped")
    );
    // Ended once, it keeps that end.
    w.at(T0 + 150);
    w.write(&Update::default());
    assert_eq!(w.at_path(&["last_action", "ended_at"]), Json::Int(T0 + 90));
    // The start of the next one is not ended.
    w.write(&eject(T0 + 150));
    assert!(
        w.file()
            .get("last_action")
            .unwrap()
            .get("ended_at")
            .is_none()
    );
}

#[test]
fn restoring_an_action_that_never_ended_closes_it_as_failed() {
    let w = World::new();
    let ctx = w.ctx(&RealFs);
    let starting = |id, started_at| Update {
        action: Some(Action {
            id,
            started_at,
            ended: None,
        }),
        ..Update::default()
    };
    w.at(T0);
    w.write(&starting("eject", T0));
    w.at(T0 + 30);
    let previous = start_action(&ctx, &starting("eject-force", T0 + 30));
    w.at(T0 + 60);
    restore_action(&ctx, previous);

    assert_eq!(w.at_path(&["last_action", "id"]).as_str(), Some("eject"));
    assert_eq!(w.at_path(&["last_action", "started_at"]), Json::Int(T0));
    assert_eq!(
        w.at_path(&["last_action", "outcome"]).as_str(),
        Some("failed")
    );
    assert_eq!(w.at_path(&["last_action", "ended_at"]), Json::Int(T0 + 60));
}

#[test]
fn a_switch_rewrites_what_holds_the_volume_even_when_it_fails() {
    let w = World::new();
    w.held_long_ago();
    // No volume, and a home where the link cannot be made.
    let failing = Failing::new(10, true);
    assert!(switch::run_locked(&w.ctx(&failing), &w.state, Duration::ZERO).is_err());
    assert_eq!(w.at_path(&["held_by"]), Json::Null);
    w.held_long_ago();
    let s = switch::run_locked(&w.ctx(&RealFs), &w.state, Duration::ZERO).unwrap();
    assert_eq!(s.volume, Volume::Absent);
    assert_eq!(w.at_path(&["held_by"]), Json::Null);
    // With the link local, a failed switch is not "disk not attached":
    // here its first step fails.
    let failing = FailFs(Steps::failing_at(0));
    assert!(switch::run_locked(&w.ctx(&failing), &w.state, Duration::ZERO).is_err());
    assert_eq!(
        w.line(),
        ("problem".into(), "Caches: local — switch failed".into())
    );
    // A LaunchAgent run that failed says so until one ends well.
    w.write(&ran(T0, T0 + 1, Some((1, "launchctl failed"))));
    assert_eq!(
        w.line(),
        ("problem".into(), "Caches: local — last run failed".into())
    );
    w.write(&Update::default());
    assert_eq!(w.line().1, "Caches: local — last run failed");
    w.write(&ran(T0 + 60, T0 + 61, None));
    assert_eq!(
        w.line(),
        ("ok".into(), "Caches: local — disk not attached".into())
    );
}

#[test]
fn without_a_switch_the_tools_running_hold_a_link_on_the_volume() {
    let w = World::new();
    w.go(7);
    let ctx = w.ctx(&RealFs);
    assert!(matches!(held_now(&ctx, &w.state), Held::Nothing), "no link");
    w.ready();
    let target = Paths::external_target(&w.mount());
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, w.paths.link()).unwrap();
    assert!(matches!(
        held_now(&ctx, &w.state),
        Held::By {
            reason: "in_use",
            ..
        }
    ));
    std::fs::remove_file(w.paths.link()).unwrap();
    std::os::unix::fs::symlink(w.paths.local_target(), w.paths.link()).unwrap();
    assert!(matches!(held_now(&ctx, &w.state), Held::Nothing), "local");
}

#[test]
fn a_link_left_on_a_silent_volume_is_held_as_before() {
    let w = World::new();
    w.go(7);
    w.ready();
    let target = Paths::external_target(&w.mount());
    std::fs::create_dir_all(&target).unwrap();
    std::os::unix::fs::symlink(&target, w.paths.link()).unwrap();
    let slow = Volume::Slow {
        mount: w.mount(),
        probe: Some(w.sys.hung_probe()),
    };
    w.run(T0, slow);
    assert_eq!(
        w.at_path(&["held_by", "reason"]).as_str(),
        Some("in_use"),
        "what uses the volume does not vanish for a run"
    );
}

#[test]
fn the_line_says_where_the_link_points_and_what_the_agent_waits_for() {
    let w = World::new().with_cargo();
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
    w.cargo(7);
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
    let w = World::new().with_cargo();
    w.run(T0, w.ready());
    w.run(T0 + MIN, Volume::Absent);
    w.cargo(7);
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
                    ("name", Json::str("cargo")),
                    ("mode", Json::str("running")),
                    ("path", Json::Null),
                    ("stoppable", Json::Bool(false)),
                    ("started_by", Json::Null),
                    ("started", Json::Arr(Vec::new())),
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
fn a_go_command_holding_a_recovery_is_named_by_the_file_it_writes() {
    // Go holds no switch by running: only through a file it writes on the
    // volume before its recovery, the file Agent Watch shows.
    let w = World::new();
    w.run(T0, w.ready());
    w.run(T0 + MIN, Volume::Absent);
    w.go(8);
    let file = Paths::external_target(&w.mount()).join("go-build/x");
    w.sys.open.borrow_mut().push((
        file.clone(),
        Proc {
            pid: 8,
            name: "go".into(),
        },
    ));
    let s = w.run(T0 + 2 * MIN, w.ready());
    assert!(s.recovery_waits);
    let list = w.at_path(&["held_by", "list"]);
    let list = list.as_array().unwrap();
    assert_eq!(list.len(), 1, "{list:?}");
    assert_eq!(list[0].get("name").unwrap().as_str(), Some("go"));
    assert_eq!(list[0].get("mode").unwrap().as_str(), Some("write"));
    assert_eq!(
        list[0].get("path").unwrap().as_str(),
        Some(file.to_str().unwrap())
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
    let file = w.paths.local_target().join("huggingface/x");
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
    let w = World::new().with_cargo();
    w.run(T0, Volume::Absent);
    *w.sys.open_error.borrow_mut() = Some("lsof: status 1".into());
    w.cargo(7);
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
fn a_run_that_fails_before_its_switch_rewrites_what_holds_the_volume() {
    let mut w = World::new();
    w.state.tools.insert(
        "tart".into(),
        ToolRecord {
            status: Status::Enabled,
            var: "TART_HOME".into(),
            previous: Previous::EnvVar {
                launchctl: None,
                zshenv_line: String::new(),
            },
            enabled_at: None,
        },
    );
    w.state.save(&RealFs, &w.paths).unwrap();
    // Its first step, setting TART_HOME for apps again, fails.
    w.sys = FakeSys::new(w.paths.home(), Steps::failing_at(0));
    w.sys.loaded.set(true);
    w.held_long_ago();
    assert!(w.agent(&RealFs).is_err());
    assert_eq!(w.at_path(&["service", "state"]).as_str(), Some("failed"));
    assert_eq!(w.at_path(&["held_by"]), Json::Null);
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

#[test]
fn access_is_written_once_granted_with_since_when_the_volume_does_not_answer() {
    let w = World::new();
    w.at(T0);
    w.write(&Update::default());
    // An install from before grants: no field, as the contract reads it.
    assert!(w.file().get("access").is_none());
    std::fs::write(
        w.paths.access_file(),
        r#"{"version": 1, "state": "granted", "requirement": "x", "certificate_sha1": "ABC", "changed_at": 7}"#,
    )
    .unwrap();
    w.write(&Update::default());
    let Json::Obj(pairs) = w.file() else {
        panic!("not an object")
    };
    let keys: Vec<&str> = pairs.iter().map(|(k, _)| k.as_str()).collect();
    let at = keys.iter().position(|k| *k == "access").unwrap();
    assert_eq!(keys[at + 1], "advice");
    assert_eq!(
        w.at_path(&["access"]),
        Json::obj([
            ("state", Json::str("granted")),
            ("requirement", Json::str("x")),
            ("certificate_sha1", Json::str("ABC")),
            ("changed_at", Json::Int(7)),
            ("not_answering_since", Json::Null),
        ])
    );
    let mut ev = Events::load(&RealFs, &w.paths);
    ev.hang = Some(Hang {
        since: T0 - MIN,
        mount: w.mount(),
        probe: w.sys.hung_probe(),
        left_volume: true,
    });
    ev.save(&RealFs, &w.paths).unwrap();
    w.write(&Update::default());
    assert_eq!(
        w.at_path(&["access", "not_answering_since"]),
        Json::Int(T0 - MIN)
    );
}

#[test]
fn eject_is_offered_as_the_last_switch_found_the_volume() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    let eject = |w: &World| {
        let actions = w.at_path(&["actions"]);
        let eject = &actions.as_array().unwrap()[0];
        assert_eq!(eject.get("id").and_then(Json::as_str), Some("eject"));
        let reason = eject
            .get("reason")
            .and_then(Json::as_str)
            .map(str::to_owned);
        assert_eq!(
            eject.get("enabled"),
            Some(&Json::Bool(reason.is_none())),
            "{eject:?}"
        );
        // Forced or not, alike.
        let force = &actions.as_array().unwrap()[1];
        assert_eq!(force.get("id").and_then(Json::as_str), Some("eject-force"));
        assert_eq!(
            (force.get("enabled"), force.get("reason")),
            (eject.get("enabled"), eject.get("reason"))
        );
        reason
    };
    w.run(T0, w.ready());
    assert_eq!(eject(&w), None);
    w.run(T0, Volume::Absent);
    assert_eq!(eject(&w).as_deref(), Some("The disk is not attached"));
    w.run(T0, Volume::NoAccess { mount: w.mount() });
    assert_eq!(eject(&w).as_deref(), Some("Disk access is needed"));
    // Nor is checking the setup, which `adapter run` refuses then too.
    assert_eq!(
        w.at_path(&["actions"]).as_array().unwrap()[2],
        Json::obj([
            ("id", Json::str("doctor")),
            ("enabled", Json::Bool(false)),
            ("reason", Json::str("Disk access is needed")),
        ])
    );
    w.run(T0, w.ready());
    w.run(T0, Volume::Denied { mount: w.mount() });
    assert_eq!(eject(&w).as_deref(), Some("macOS denies disk access"));
    w.run(
        T0,
        Volume::Hung {
            mount: w.mount(),
            probe: w.sys.hung_probe(),
        },
    );
    assert_eq!(eject(&w).as_deref(), Some("The disk does not answer"));
    // Checking the setup is offered with access.
    let actions = w.at_path(&["actions"]);
    assert_eq!(
        actions.as_array().unwrap()[2],
        Json::obj([("id", Json::str("doctor")), ("enabled", Json::Bool(true))])
    );
}

#[test]
fn the_file_stays_within_the_64_kb_agent_watch_reads() {
    let w = World::new();
    // 50 holders, each holding a file by a path of 1,800 bytes: about
    // 100 KB as the file is written.
    let holder = |pid: u32| Holding {
        proc: Proc {
            pid,
            name: "vim".into(),
        },
        started_at: T0,
        mode: Mode::Write,
        path: Some(PathBuf::from("/x/".repeat(600))),
        stoppable: false,
        folder: None,
        started_by: None,
        started: Vec::new(),
    };
    w.write(&Update {
        held_by: Some(Held::By {
            reason: "switch",
            list: (1..=50).map(holder).collect(),
            lsof_failed: None,
        }),
        ..Update::default()
    });
    let text = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
    assert!(text.len() <= 64 * 1024, "{}", text.len());
    let list = w.at_path(&["held_by", "list"]);
    let list = list.as_array().unwrap();
    // Whole holders went from the end; those kept are as they were.
    assert!((10..50).contains(&list.len()), "{}", list.len());
    assert_eq!(list.first(), Some(&holder(1).to_json()));
    assert_eq!(
        list.last(),
        Some(&holder(u32::try_from(list.len()).unwrap()).to_json())
    );
    // The rest of the file is whole.
    assert_eq!(w.at_path(&["held_by", "reason"]).as_str(), Some("switch"));
}

#[test]
fn moving_the_caches_is_offered_off_the_disk_and_clearing_the_local_folder_on_it() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    let reason = |w: &World, id: &str| {
        let actions = w.at_path(&["actions"]);
        let entry = actions
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a.get("id").and_then(Json::as_str) == Some(id))
            .unwrap_or_else(|| panic!("{id}: {actions:?}"))
            .clone();
        let reason = entry
            .get("reason")
            .and_then(Json::as_str)
            .map(str::to_owned);
        assert_eq!(entry.get("enabled"), Some(&Json::Bool(reason.is_none())));
        reason
    };
    w.run(T0, w.ready());
    assert_eq!(
        reason(&w, "switch-force").as_deref(),
        Some("The caches are on the disk")
    );
    assert_eq!(reason(&w, "prune-local"), None);
    w.run(T0, Volume::Absent);
    assert_eq!(
        reason(&w, "switch-force").as_deref(),
        Some("The disk is not attached")
    );
    assert_eq!(
        reason(&w, "prune-local").as_deref(),
        Some("The caches are not on the disk")
    );
    w.run(T0, Volume::NoAccess { mount: w.mount() });
    for id in ["switch-force", "prune-local"] {
        assert_eq!(reason(&w, id).as_deref(), Some("Disk access is needed"));
    }
    w.run(T0, w.ready());
    w.run(T0, Volume::Denied { mount: w.mount() });
    for id in ["switch-force", "prune-local"] {
        assert_eq!(reason(&w, id).as_deref(), Some("macOS denies disk access"));
    }
}
