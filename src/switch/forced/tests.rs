use std::cell::Cell;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use super::*;
use crate::events::{Events, Kind};
use crate::fs::RealFs;
use crate::state::{Previous, Status, ToolRecord};
use crate::switch::{self, dirty_flag};
use crate::sys::{ProcInfo, Signal};
use crate::testutil::{FakeSys, Pulled, Steps, TableChange, TempDir, test_paths};

struct World {
    _dir: TempDir,
    sys: FakeSys,
    paths: Paths,
    state: State,
    /// Where the volume is mounted.
    at: PathBuf,
}

impl World {
    /// Go and Cargo set up, the volume attached in the volumes folder,
    /// where it is found on a Mac, the link local.
    fn new() -> Self {
        Self::with_tools(&["go-build", "cargo-build"])
    }
    fn with_tools(ids: &[&str]) -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mut state = State::new("devcache".into());
        for id in ids {
            state.tools.insert(
                (*id).into(),
                ToolRecord {
                    status: Status::Enabled,
                    var: String::new(),
                    previous: Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
        }
        let at = paths.volumes_dir().join("devcache");
        let w = Self {
            _dir: dir,
            sys,
            paths,
            state,
            at,
        };
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        std::fs::create_dir_all(w.mount()).unwrap();
        w
    }
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            paths: self.paths.clone(),
            fs: &RealFs,
            sys: &self.sys,
            exe: PathBuf::from("/x"),
        }
    }
    /// [`World::new`], with the settings saved: Agent Watch's file is
    /// written only once set up.
    fn saved() -> Self {
        let w = Self::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        w
    }
    /// Pulls the disk.
    fn pull(&self) {
        std::fs::remove_dir_all(self.mount()).unwrap();
    }
    /// The disk attached since `since`, for the dirty flag to name.
    fn attached_since(&self, since: u64) {
        *self.sys.attachment.borrow_mut() = Some(crate::sys::Attachment {
            boot: "B-1".into(),
            device: "disk9s1".into(),
            since,
        });
    }
    /// A file system where the disk is pulled at the next write of `file`.
    fn pulled_at(&self, file: Option<PathBuf>) -> Pulled {
        Pulled {
            mount: self.mount(),
            at_write: file.into(),
        }
    }
    /// How often an event of `kind` was recorded.
    fn count(&self, kind: Kind) -> usize {
        let events = self.events().events;
        events.iter().filter(|e| e.kind == kind).count()
    }
    /// The outcome and text of the action in Agent Watch's file.
    fn action(&self) -> (String, String) {
        let doc = std::fs::read_to_string(self.paths.adapter_state_file()).unwrap();
        let doc = Json::parse(&doc).unwrap();
        let action = doc.get("last_action").unwrap();
        let of = |key| action.get(key).and_then(Json::as_str).unwrap().to_owned();
        (of("outcome"), of("text"))
    }
    fn mount(&self) -> PathBuf {
        self.at.clone()
    }
    fn ready(&self) -> Volume {
        Volume::Ready {
            mount: self.mount(),
            uuid: "U".into(),
        }
    }
    fn external(&self) -> PathBuf {
        Paths::external_target(&self.mount())
    }
    fn link(&self) -> Option<PathBuf> {
        current_link(&self.ctx()).unwrap()
    }
    fn force(&self, confirm: Confirm<'_>) -> Result<Switch> {
        force(&self.ctx(), &self.state, self.ready(), confirm)
    }
    fn events(&self) -> Events {
        Events::load(&RealFs, &self.paths)
    }
    /// cargo (7) building through rustc (8).
    fn cargo_building(&self) {
        self.sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
        self.sys
            .run_proc(8, 7, "/Users/me/.rustup/toolchains/x/bin/rustc");
    }
    /// go (3) running, and a file open under the local target.
    fn go_running(&self) {
        self.sys.run_proc(3, 1, "/usr/local/go/bin/go");
        self.sys.open.borrow_mut().push((
            self.paths.local_target().join("go-build/x"),
            Proc {
                pid: 3,
                name: "go".into(),
            },
        ));
    }
}

/// The service stopped by `adapter stop`: its record, and no property list.
fn stop_service(paths: &Paths) {
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    std::fs::write(paths.service_stopped(), "{}").unwrap();
}

fn answering(answer: bool, asked: &Cell<usize>) -> impl Fn(&[Holding]) -> Result<bool> + '_ {
    move |_| {
        asked.set(asked.get() + 1);
        Ok(answer)
    }
}

fn never(_: &[Holding]) -> Result<bool> {
    panic!("asked")
}

fn code(s: &Switch) -> Option<String> {
    s.to_json()
        .get("code")
        .and_then(Json::as_str)
        .map(str::to_owned)
}

#[test]
fn it_stops_cargo_and_flips_while_go_runs_without_listing_open_files() {
    let w = World::new();
    w.cargo_building();
    w.go_running();
    // The compiler ends at its own SIGINT, not with cargo's.
    w.sys.ends_at.borrow_mut().insert(8, Some(Signal::Int));
    let asked = Cell::new(0);
    let s = w.force(&answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(w.link(), Some(w.external()));
    assert_eq!(asked.get(), 1);
    // The build as a whole, as Ctrl-C stops it; go is left running.
    assert_eq!(
        *w.sys.signals.borrow(),
        vec![(7, Signal::Int), (8, Signal::Int)]
    );
    assert_eq!(w.sys.lsof_runs.get(), 0, "no lsof without a recovery owed");
    assert!(dirty_flag(&w.mount()).exists());
    let json = s.to_json();
    assert_eq!(json.get("forced").unwrap().as_bool(), Some(true));
    assert_eq!(code(&s), None);
    assert_eq!(json.get("stopped").unwrap().as_array().unwrap().len(), 1);
    let lines = s.lines();
    assert!(
        lines
            .iter()
            .any(|l| l == "switch --force stopped cargo (7), writing"),
        "{lines:?}"
    );
    let ev = w.events();
    let text = &ev.last(Kind::Attached).unwrap().text;
    // go ran across the move: named, so that a failure it had is not
    // chased as a bug.
    assert!(
        text.ends_with(
            "It was moved by switch --force, which stopped cargo (7), writing. Go commands \
             that ran across the move may fail once; rerun them: go (3)."
        ),
        "{text}"
    );
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with("moved at ")
                && l.contains(" while these Go commands ran: go (3);")),
        "{lines:?}"
    );
    let stopped = ev.stopped.as_ref().unwrap();
    let first = &stopped.get("processes").unwrap().as_array().unwrap()[0];
    assert_eq!(first.get("name").unwrap().as_str(), Some("cargo"));
}

#[test]
fn with_nothing_holding_it_flips_unasked() {
    let w = World::new();
    w.go_running();
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert!(w.sys.signals.borrow().is_empty());
    let ev = w.events();
    let text = &ev.last(Kind::Attached).unwrap().text;
    assert!(
        text.ends_with(
            "It was moved by switch --force. Go commands that ran across the move may fail once; \
             rerun them: go (3)."
        ),
        "{text}"
    );
    assert!(w.events().stopped.is_none());
}

#[test]
fn tart_holds_it_too_and_hugging_face_does_not() {
    let w = World::with_tools(&["tart", "huggingface", "uv"]);
    w.sys.run_proc(5, 1, "/opt/homebrew/bin/tart");
    w.sys.run_proc(6, 1, "/usr/bin/python3");
    let asked = Cell::new(0);
    let s = w.force(&answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(*w.sys.signals.borrow(), vec![(5, Signal::Int)]);
}

#[test]
fn a_vm_that_go_test_boots_is_named_with_the_go_command_that_started_it() {
    let w = World::with_tools(&["go-build", "tart"]);
    w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
    w.sys.run_proc(4, 3, "/opt/homebrew/bin/tart");
    let listed = std::cell::RefCell::new(Vec::new());
    let ask = |holders: &[Holding]| {
        listed.replace(holders.iter().map(Holding::line).collect());
        Ok(true)
    };
    let s = w.force(&ask).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(
        *listed.borrow(),
        [
            "tart (4) building, started by go (3)",
            "go (3), which started tart (4)"
        ]
    );
}

#[test]
fn a_refusal_over_a_vm_go_started_runs_no_lsof_for_agent_watch() {
    // Without a recovery owed, a forced switch runs no lsof: Agent Watch's
    // record takes the holders it surveyed. The LaunchAgent waits for the
    // VM, not for the go command that started it.
    let w = World::with_tools(&["go-build", "tart"]);
    // Agent Watch's file is written only for a set-up dev-cache.
    w.state.save(&RealFs, &w.paths).unwrap();
    w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
    w.sys.run_proc(4, 3, "/opt/homebrew/bin/tart");
    let asked = Cell::new(0);
    let s = w.force(&answering(false, &asked)).unwrap();
    assert!(
        matches!(&s.outcome, Outcome::Deferred(p) if p.len() == 2),
        "{s:?}"
    );
    assert_eq!(w.sys.lsof_runs.get(), 0);
    let text = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
    let doc = Json::parse(&text).unwrap();
    let list = doc.get("held_by").unwrap().get("list").unwrap();
    let named: Vec<(&str, &str, bool, bool)> = list
        .as_array()
        .unwrap()
        .iter()
        .map(|h| {
            (
                h.get("name").unwrap().as_str().unwrap(),
                h.get("mode").unwrap().as_str().unwrap(),
                h.get("path") == Some(&Json::Null),
                h.get("stoppable").unwrap().as_bool().unwrap(),
            )
        })
        .collect();
    assert_eq!(named, [("tart", "running", true, false)]);
}

/// Seconds since 1970 now: before a flip that comes after.
fn now() -> i64 {
    let since = SystemTime::now().duration_since(UNIX_EPOCH).unwrap();
    i64::try_from(since.as_secs()).unwrap()
}

/// A Cargo process, started at `started_at`, that the `read`th look at
/// the process table from now finds.
fn cargo_at(w: &World, read: usize, pid: u32, started_at: i64) {
    w.sys.table_changes.borrow_mut().push((
        w.sys.table_reads.get() + read,
        TableChange::Start(ProcInfo {
            pid,
            ppid: 1,
            uid: 501,
            started_at,
            path: "/Users/me/.cargo/bin/cargo".into(),
        }),
    ));
}

#[test]
fn a_build_started_between_the_last_look_and_the_flip_is_reported_not_stopped() {
    let w = World::new();
    // The look after the flip, the second, finds one started before the
    // flip, and one a day after it.
    let before = now();
    cargo_at(&w, 2, 7, before);
    cargo_at(&w, 2, 9, before + 86_400);
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert!(w.sys.signals.borrow().is_empty(), "not stopped");
    let f = s.forced.as_ref().unwrap();
    assert_eq!(
        f.late,
        Late::Found(vec![Proc {
            pid: 7,
            name: "cargo".into()
        }])
    );
    assert_eq!(code(&s), None);
    let json = s.to_json();
    assert_eq!(json.get("late").unwrap().as_array().unwrap().len(), 1);
    let lines = s.lines();
    assert!(
        lines.iter().any(|l| l.contains(
            "cargo (7) started just before the move and was not stopped; what it builds"
        )),
        "{lines:?}"
    );
    let ev = w.events();
    let attached = ev.last(Kind::Attached).unwrap();
    assert!(
        attached
            .text
            .contains(" Note: cargo (7) started just before the move"),
        "{}",
        attached.text
    );
}

#[test]
fn with_no_look_before_the_flip_no_build_is_called_late() {
    let w = World::new();
    // Nothing is looked for when the link is missing.
    std::fs::remove_file(w.paths.link()).unwrap();
    w.cargo_building();
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(s.forced.as_ref().unwrap().late, Late::Nothing);
    assert!(
        !s.lines().iter().any(|l| l.contains("just before")),
        "{:?}",
        s.lines()
    );
}

#[test]
fn a_look_after_the_flip_that_fails_is_reported_as_unknown() {
    let w = World::new();
    // The third read: after the look that clears the way and the one before
    // the flip.
    w.sys.table_changes.borrow_mut().push((
        w.sys.table_reads.get() + 3,
        TableChange::Fails("ps: timed out".into()),
    ));
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    let f = s.forced.as_ref().unwrap();
    assert!(
        matches!(&f.late, Late::Unknown(why) if why.contains("timed out")),
        "{f:?}"
    );
    assert_eq!(s.to_json().get("late"), Some(&Json::Null));
    assert!(
        s.lines()
            .iter()
            .any(|l| l.contains("could not look for a build started just before the move")),
        "{:?}",
        s.lines()
    );
}

#[test]
fn a_refusal_keeps_the_link_local_and_lists_the_holders() {
    let w = World::new();
    w.cargo_building();
    let asked = Cell::new(0);
    let s = w.force(&answering(false, &asked)).unwrap();
    assert_eq!(asked.get(), 1);
    assert!(matches!(&s.outcome, Outcome::Deferred(p) if p.len() == 2));
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(w.sys.signals.borrow().is_empty());
    assert_eq!(code(&s), Some("held".to_owned()));
    let holders = s.forced.as_ref().unwrap().holders.clone();
    let names: Vec<&str> = holders.iter().map(|h| h.proc.name.as_str()).collect();
    assert_eq!(names, ["cargo", "rustc"]);
    assert!(holders.iter().all(|h| h.mode == force::Mode::Running));
    let lines = s.lines();
    assert!(
        lines[0].starts_with(
            "not switched, these still hold the move: cargo (7) building; rustc (8) building, \
             started by cargo (7). "
        ),
        "{lines:?}"
    );
    assert!(w.events().last(Kind::Deferred).is_some());
    assert_eq!(w.sys.lsof_runs.get(), 0);
}

#[test]
fn a_holder_it_never_stops_refuses_it_unasked() {
    let w = World::new();
    // Another user's build.
    w.sys.table.borrow_mut().push(ProcInfo {
        pid: 7,
        ppid: 1,
        uid: 502,
        started_at: 1_000_007,
        path: "/Users/other/.cargo/bin/cargo".into(),
    });
    let s = w.force(&never).unwrap();
    assert_eq!(code(&s), Some("held".to_owned()));
    assert!(!s.forced.as_ref().unwrap().holders[0].stoppable);
    assert_eq!(w.link(), Some(w.paths.local_target()));
}

#[test]
fn one_that_outlives_its_stop_refuses_it_and_is_recorded() {
    let w = World::new();
    w.cargo_building();
    w.sys.ends_at.borrow_mut().insert(7, None);
    w.sys.ends_at.borrow_mut().insert(8, None);
    let asked = Cell::new(0);
    let s = w.force(&answering(true, &asked)).unwrap();
    assert_eq!(asked.get(), 1, "not asked again about what it stopped");
    assert_eq!(code(&s), Some("held".to_owned()));
    assert_eq!(w.link(), Some(w.paths.local_target()));
    let sent: Vec<Signal> = w.sys.signals.borrow().iter().map(|(_, s)| *s).collect();
    assert!(sent.contains(&Signal::Kill), "{sent:?}");
    assert_eq!(s.forced.as_ref().unwrap().stopped.len(), 1);
    assert!(w.events().stopped.is_some());
}

#[test]
fn builds_that_keep_starting_refuse_it_after_three_stops() {
    let w = World::new();
    w.cargo_building();
    let next = Cell::new(20);
    let asked = Cell::new(0);
    let confirm = |_: &[Holding]| {
        asked.set(asked.get() + 1);
        w.sys.run_proc(next.get(), 1, "/Users/me/.cargo/bin/cargo");
        next.set(next.get() + 1);
        Ok(true)
    };
    let s = w.force(&confirm).unwrap();
    assert_eq!(asked.get(), 3);
    assert_eq!(code(&s), Some("held".to_owned()));
    let holders = &s.forced.as_ref().unwrap().holders;
    assert_eq!(holders[0].proc.pid, 22);
    assert_eq!(s.forced.as_ref().unwrap().stopped.len(), 3);
}

#[test]
fn a_stop_cut_short_by_ps_fails_and_records_what_got_a_signal() {
    let w = World::new();
    w.cargo_building();
    w.sys.ps_fails_after_a_signal.set(true);
    let asked = Cell::new(0);
    w.force(&answering(true, &asked)).unwrap_err();
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(w.events().stopped.is_some());
}

/// The link back on the local target with the volume's flag set: a
/// recovery is owed.
fn owing(w: &World) {
    switch::apply(&w.ctx(), &w.state, w.ready(), Duration::ZERO).unwrap();
    switch::flip(&w.ctx(), &w.paths.local_target()).unwrap();
    assert!(dirty_flag(&w.mount()).exists());
}

#[test]
fn with_a_recovery_owed_a_failed_lsof_refuses_it() {
    let w = World::new();
    owing(&w);
    *w.sys.open_error.borrow_mut() = Some("lsof timed out".into());
    let s = w.force(&never).unwrap();
    assert!(matches!(&s.outcome, Outcome::Deferred(p) if p.is_empty()));
    assert_eq!(s.lsof_failed.as_deref(), Some("lsof timed out"));
    assert!(s.recovery_waits);
    assert_eq!(code(&s), Some("held".to_owned()));
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(dirty_flag(&w.mount()).exists());
}

#[test]
fn with_a_recovery_owed_a_writer_there_holds_it_until_stopped() {
    let w = World::new();
    owing(&w);
    w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
    w.sys.open.borrow_mut().push((
        w.external().join("go-build/x"),
        Proc {
            pid: 3,
            name: "go".into(),
        },
    ));
    let asked = Cell::new(0);
    let s = w.force(&answering(false, &asked)).unwrap();
    let holders = &s.forced.as_ref().unwrap().holders;
    assert_eq!(holders[0].mode, force::Mode::Write);
    assert_eq!(holders[0].path.as_deref(), Some(w.external().as_path()));
    assert!(s.recovery_waits);
    assert_eq!(w.link(), Some(w.paths.local_target()));
    let s = w.force(&answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert!(s.recovery.is_some());
    assert_eq!(*w.sys.signals.borrow(), vec![(3, Signal::Int)]);
    assert_eq!(w.link(), Some(w.external()));
}

#[test]
fn with_a_recovery_owed_a_test_writing_in_go_tmp_holds_nothing() {
    let w = World::new();
    owing(&w);
    w.sys.run_proc(3, 1, "/v/go-tmp/go-build1/b001/serve.test");
    w.sys.open.borrow_mut().push((
        w.external().join("go-tmp/go-build1/b001/testlog.txt"),
        Proc {
            pid: 3,
            name: "serve.test".into(),
        },
    ));
    let asked = Cell::new(0);
    let s = w.force(&answering(false, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert!(s.recovery.is_some());
    assert_eq!(asked.get(), 0);
    assert!(w.sys.signals.borrow().is_empty());
}

#[test]
fn with_a_recovery_owed_a_writer_ps_does_not_show_yet_is_looked_for_again() {
    let w = World::new();
    owing(&w);
    // Found by lsof, missing from the table read before it.
    w.sys.open.borrow_mut().push((
        w.external().join("go-build/x"),
        Proc {
            pid: 3,
            name: "go".into(),
        },
    ));
    let before = w.sys.lsof_runs.get();
    let s = w.force(&never).unwrap();
    assert!(matches!(&s.outcome, Outcome::Deferred(p) if p[0].pid == 3));
    assert_eq!(code(&s), Some("held".to_owned()));
    assert!(s.recovery.is_none(), "nothing recovered under it");
    // One lsof for each of the forced switch's rounds; Agent Watch's record
    // then asks lsof where go holds its file, under the local folder and
    // the volume's, rather than calling it running.
    assert_eq!(w.sys.lsof_runs.get() - before, ROUNDS + 3);
    // Once ps shows it, it is asked about.
    w.sys.run_proc(3, 1, "/usr/local/go/bin/go");
    let asked = Cell::new(0);
    let s = w.force(&answering(false, &asked)).unwrap();
    assert_eq!(asked.get(), 1);
    assert_eq!(s.forced.as_ref().unwrap().holders[0].proc.pid, 3);
}

#[test]
fn a_disk_attached_again_unnoticed_waits_for_cargo_as_switch_does_and_names_it() {
    use crate::sys::Attachment;
    let w = World::new();
    let attach = |since| {
        *w.sys.attachment.borrow_mut() = Some(Attachment {
            boot: "B-1".into(),
            device: "disk9s1".into(),
            since,
        });
    };
    attach(1);
    assert_eq!(w.force(&never).unwrap().outcome, Outcome::Flipped);
    attach(2);
    w.cargo_building();
    w.sys.procs.borrow_mut().push(Proc {
        pid: 7,
        name: "cargo".into(),
    });
    let s = w.force(&never).unwrap();
    assert!(s.reattached);
    assert!(matches!(&s.outcome, Outcome::Deferred(p) if p[0].pid == 7));
    assert_eq!(w.link(), Some(w.external()), "never moved under the build");
    assert!(w.sys.signals.borrow().is_empty());
    assert_eq!(code(&s), Some("held".to_owned()));
    let f = s.forced.as_ref().unwrap();
    assert!(f.waits);
    assert_eq!(f.holders.len(), 1);
    assert_eq!(f.holders[0].proc.pid, 7);
    let lines = s.lines();
    assert!(
        lines
            .iter()
            .any(|l| l.contains("stops no build for the recovery")),
        "{lines:?}"
    );
    assert!(
        !lines.iter().any(|l| l.starts_with("not switched")),
        "{lines:?}"
    );
    let promised = |s: &Switch| s.lines().join("\n").contains("the LaunchAgent runs it");
    assert!(promised(&s));
    // Stopped, no run of it follows.
    stop_service(&w.paths);
    let s = w.force(&never).unwrap();
    assert!(s.forced.as_ref().unwrap().waits);
    assert!(!promised(&s), "{:?}", s.lines());
    assert!(
        s.lines()
            .iter()
            .any(|l| l.contains("run it again once they end")),
        "{:?}",
        s.lines()
    );
}

#[test]
fn a_volume_it_may_not_switch_to_is_recorded_for_agent_watch() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    let err = force(&w.ctx(), &w.state, Volume::Absent, &never).unwrap_err();
    assert!(err.message().starts_with("not switched"), "{err}");
    let file = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
    assert!(file.contains("switch failed"), "{file}");
}

#[test]
fn on_the_volume_already_it_stops_nothing() {
    let w = World::new();
    switch::apply(&w.ctx(), &w.state, w.ready(), Duration::ZERO).unwrap();
    w.cargo_building();
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Unchanged);
    assert!(w.sys.signals.borrow().is_empty());
}

#[test]
fn it_refuses_a_volume_that_is_not_ready_and_changes_nothing() {
    let w = World::new();
    let hung = Volume::Hung {
        mount: w.mount(),
        probe: w.sys.hung_probe(),
    };
    for volume in [Volume::Absent, hung] {
        let e = force(&w.ctx(), &w.state, volume, &never).unwrap_err();
        assert!(e.message().starts_with("not switched: "), "{e}");
        assert!(e.message().ends_with("~/dev-cache is left as it is"), "{e}");
    }
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(w.events().events.is_empty());
}

#[test]
fn a_volume_that_does_not_answer_is_left_and_recorded_as_by_the_plain_switch() {
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(Paths::external_target(&mount)).unwrap();
    w.state.save(&RealFs, &w.paths).unwrap();
    std::fs::remove_file(w.paths.link()).unwrap();
    std::os::unix::fs::symlink(Paths::external_target(&mount), w.paths.link()).unwrap();
    w.sys.hung.borrow_mut().push(mount);
    *w.sys.waits.internal_slow.borrow_mut() = vec![true];
    let waiting = w.sys.hung_probe();
    let e = run(&w.ctx(), &never).unwrap_err();
    assert!(e.message().starts_with("not switched: "), "{e}");
    assert_eq!(w.link(), Some(w.paths.local_target()));
    let hang = w.events().hang.unwrap();
    assert_eq!((hang.probe, hang.left_volume), (waiting, true));
    // The probe still waits: the next one starts none beside it.
    w.sys.probe_still_waiting.set(true);
    run(&w.ctx(), &never).unwrap_err();
    assert_eq!(w.sys.probes.get(), 1);
}

/// Keeps each version of Agent Watch's state file as it is written.
struct Writes<'a> {
    file: PathBuf,
    seen: &'a std::cell::RefCell<Vec<Json>>,
}

impl crate::fs::Fs for Writes<'_> {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        if path == self.file {
            let text = String::from_utf8_lossy(data);
            self.seen.borrow_mut().push(Json::parse(&text).unwrap());
        }
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
}

#[test]
fn the_state_file_records_it_as_an_action_ended_in_the_write_of_the_switch() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    w.cargo_building();
    let seen = std::cell::RefCell::new(Vec::new());
    let fs = Writes {
        file: w.paths.adapter_state_file(),
        seen: &seen,
    };
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let asked = Cell::new(0);
    let s = force(&ctx, &w.state, w.ready(), &answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    let seen = seen.borrow();
    let field = |doc: &Json, key: &str| {
        doc.get("last_action")
            .and_then(|a| a.get(key))
            .and_then(Json::as_str)
            .map(str::to_owned)
    };
    // Its start, then its end with the switch: no write between them
    // finds it ended `failed`.
    assert_eq!(seen.len(), 2, "{seen:?}");
    assert_eq!(field(&seen[0], "id").as_deref(), Some("switch-force"));
    assert_eq!(field(&seen[0], "outcome"), None);
    assert_eq!(field(&seen[1], "id").as_deref(), Some("switch-force"));
    assert_eq!(field(&seen[1], "outcome").as_deref(), Some("done"));
    assert!(
        field(&seen[1], "text")
            .unwrap()
            .contains("switch --force stopped cargo (7)"),
        "{seen:?}"
    );
    assert_eq!(seen[1].get("held_by"), Some(&Json::Null));
}

#[test]
fn with_the_link_on_the_volume_only_the_switch_is_recorded() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    w.force(&never).unwrap();
    assert_eq!(w.link(), Some(w.external()));
    let doc = |w: &World| {
        let text = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
        Json::parse(&text).unwrap()
    };
    let first = doc(&w);
    // Forced again with the link already there: nothing to move.
    w.force(&never).unwrap();
    assert_eq!(doc(&w).get("last_action"), first.get("last_action"));
    assert_eq!(
        first
            .get("last_action")
            .and_then(|a| a.get("id"))
            .and_then(Json::as_str),
        Some("switch-force")
    );
}

#[test]
fn a_refusal_ends_the_action_refused() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    w.cargo_building();
    let asked = Cell::new(0);
    let s = w.force(&answering(false, &asked)).unwrap();
    assert!(matches!(s.outcome, Outcome::Deferred(_)));
    let text = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
    let doc = Json::parse(&text).unwrap();
    let action = doc.get("last_action").unwrap();
    assert_eq!(
        action.get("id").and_then(Json::as_str),
        Some("switch-force")
    );
    assert_eq!(
        action.get("outcome").and_then(Json::as_str),
        Some("refused")
    );
}

#[test]
fn a_cancel_starts_no_look_and_no_recovery() {
    // Cancelled before its first look: not even a `ps`.
    let w = World::new();
    std::fs::write(dirty_flag(&w.mount()), "dirty\n").unwrap();
    let reads = w.sys.table_reads.get();
    w.sys.cancel_from.set(Some(w.sys.cancel_looks.get() + 1));
    let e = w.force(&never).unwrap_err();
    assert!(e.message().contains("not switched: cancelled"), "{e}");
    assert_eq!(w.sys.table_reads.get(), reads, "no ps after the cancel");
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(dirty_flag(&w.mount()).exists());
    // Cancelled while the look that found nothing ran: the recovery it
    // would start next does not.
    let w = World::new();
    std::fs::write(dirty_flag(&w.mount()), "dirty\n").unwrap();
    let reads = w.sys.table_reads.get();
    w.sys.cancel_from.set(Some(w.sys.cancel_looks.get() + 2));
    let e = w.force(&never).unwrap_err();
    assert!(e.message().contains("not switched: cancelled"), "{e}");
    assert!(w.sys.table_reads.get() > reads, "it looked");
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(dirty_flag(&w.mount()).exists(), "not recovered");
}

/// Cancels every look from the moment the link moves to `to`.
struct CancelAtFlip<'a> {
    sys: &'a FakeSys,
    to: PathBuf,
}

impl crate::fs::Fs for CancelAtFlip<'_> {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        if target == self.to {
            self.sys.cancel_from.set(Some(0));
        }
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
}

#[test]
fn a_cancel_once_the_link_moved_records_the_switch_in_full() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    w.cargo_building();
    let fs = CancelAtFlip {
        sys: &w.sys,
        to: w.external(),
    };
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let asked = Cell::new(0);
    let s = force(&ctx, &w.state, w.ready(), &answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(w.link(), Some(w.external()));
    assert_eq!(w.sys.cancel_from.get(), Some(0), "cancelled at the flip");
    // Recorded as without the cancel: the event naming what was stopped,
    // and the action done.
    let ev = w.events();
    let text = &ev.last(Kind::Attached).unwrap().text;
    assert!(text.contains("which stopped cargo (7)"), "{text}");
    let doc = Json::parse(&std::fs::read_to_string(w.paths.adapter_state_file()).unwrap()).unwrap();
    let action = doc.get("last_action").unwrap();
    assert_eq!(action.get("outcome").and_then(Json::as_str), Some("done"));
    assert_eq!(doc.get("held_by"), Some(&Json::Null));
}

/// At the first removal under `under` (a recovery deleting what was
/// written lately), notes whether the event file names what was stopped
/// yet, and with `cancel` cancels every look from then on.
struct AtRecovery<'a> {
    sys: &'a FakeSys,
    paths: &'a Paths,
    under: PathBuf,
    cancel: bool,
    /// Whether cargo starts a build there, in the local folder.
    build: bool,
    stopped_then: Cell<Option<bool>>,
}

impl crate::fs::Fs for AtRecovery<'_> {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        if path.starts_with(&self.under) && self.stopped_then.get().is_none() {
            let ev = Events::load(&RealFs, self.paths);
            self.stopped_then.set(Some(ev.stopped.is_some()));
            if self.cancel {
                self.sys.cancel_from.set(Some(0));
            }
            if self.build {
                self.sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
            }
        }
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    // The test's clock dates the files: the kernel's change time is real.
    fn change_time(&self) -> fn(&std::fs::Metadata) -> Option<SystemTime> {
        |_| None
    }
}

/// [`owing`], with a file written lately on the volume, by the test's
/// clock, which the recovery deletes.
fn owing_with_a_recent_file(w: &World) -> PathBuf {
    owing(w);
    let recent = w.external().join("go-build/recent");
    std::fs::create_dir_all(recent.parent().unwrap()).unwrap();
    std::fs::write(&recent, "x").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&recent)
        .unwrap()
        .set_times(std::fs::FileTimes::new().set_modified(w.sys.now.get()))
        .unwrap();
    recent
}

#[test]
fn what_it_stopped_is_recorded_before_the_recovery_starts() {
    let w = World::new();
    let recent = owing_with_a_recent_file(&w);
    w.cargo_building();
    let fs = AtRecovery {
        sys: &w.sys,
        paths: &w.paths,
        under: w.external(),
        cancel: false,
        build: false,
        stopped_then: Cell::new(None),
    };
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let asked = Cell::new(0);
    let s = force(&ctx, &w.state, w.ready(), &answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert!(!recent.exists(), "recovered");
    // A process killed during the recovery, minutes long, would leave the
    // record of the stopped build unwritten otherwise.
    assert_eq!(fs.stopped_then.get(), Some(true));
}

#[test]
fn a_cancel_after_the_recovery_records_what_it_deleted() {
    let w = World::new();
    let recent = owing_with_a_recent_file(&w);
    let fs = AtRecovery {
        sys: &w.sys,
        paths: &w.paths,
        under: w.external(),
        cancel: true,
        build: false,
        stopped_then: Cell::new(None),
    };
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let e = force(&ctx, &w.state, w.ready(), &never).unwrap_err();
    assert!(e.message().contains("not switched: cancelled"), "{e}");
    assert!(!recent.exists(), "recovered");
    assert_eq!(w.link(), Some(w.paths.local_target()));
    let ev = w.events();
    let text = &ev.last(Kind::Recovered).unwrap().text;
    assert!(text.contains("recently written files deleted"), "{text}");
}

#[test]
fn a_cancel_that_defers_it_after_the_recovery_records_what_it_deleted() {
    let w = World::new();
    let recent = owing_with_a_recent_file(&w);
    // A build starts during the recovery; the cancel comes during the look
    // that finds it, and the question is declined for it.
    let fs = AtRecovery {
        sys: &w.sys,
        paths: &w.paths,
        under: w.external(),
        cancel: false,
        build: true,
        stopped_then: Cell::new(None),
    };
    // A detach a run noticed: the recovery's time goes with it.
    let mut ev = w.events();
    ev.record(1, Kind::Detached, "detached");
    ev.save(&RealFs, &w.paths).unwrap();
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let cancelled = |_: &[Holding]| {
        w.sys.cancel_from.set(Some(0));
        Ok(false)
    };
    let _ = force(&ctx, &w.state, w.ready(), &cancelled);
    assert!(!recent.exists(), "recovered");
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(!dirty_flag(&w.mount()).exists(), "no second recovery owed");
    let ev = w.events();
    let text = &ev.last(Kind::Recovered).expect("recovery recorded").text;
    assert!(text.contains("recently written files deleted"), "{text}");
    assert!(ev.unclean.as_ref().unwrap().recovered_at.is_some());
}

#[test]
fn what_it_stops_is_recorded_once_the_first_signals_went_out() {
    let w = World::new();
    w.cargo_building();
    // Neither ends before SIGKILL: the ladder takes all three steps.
    w.sys.ends_at.borrow_mut().insert(7, Some(Signal::Kill));
    w.sys.ends_at.borrow_mut().insert(8, Some(Signal::Kill));
    *w.sys.file_at_signal.borrow_mut() = Some(w.paths.events_file());
    let asked = Cell::new(0);
    let s = w.force(&answering(true, &asked)).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    let read = w.sys.read_at_signal.borrow();
    let at_term = read
        .iter()
        .find(|(signal, _)| *signal == Signal::Term)
        .and_then(|(_, text)| text.as_deref())
        .expect("the event file at SIGTERM");
    let ev = Json::parse(at_term).unwrap();
    let stopped = ev.get("stopped").and_then(|s| s.get("processes"));
    assert!(
        stopped
            .and_then(Json::as_array)
            .is_some_and(|p| !p.is_empty()),
        "{at_term}"
    );
}

#[test]
fn with_the_service_stopped_it_says_to_eject_before_unplugging() {
    let advice = "~/dev-cache stays on the devcache disk: run `dev-cache eject` before \
                  unplugging it";
    let said = |w: &World, s: &Switch| {
        let doc = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap_or_default();
        (s.lines().iter().any(|l| l == advice), doc.contains(advice))
    };
    // A running service moves the link itself when the disk goes.
    let w = World::saved();
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(said(&w, &s), (false, false), "{:?}", s.lines());
    // Stopped, nothing does: said for the move, and in Agent Watch's file.
    let w = World::saved();
    stop_service(&w.paths);
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Flipped);
    assert_eq!(said(&w, &s), (true, true), "{:?}", s.lines());
    // Again, with the link there already.
    let s = w.force(&never).unwrap();
    assert_eq!(s.outcome, Outcome::Unchanged);
    assert!(said(&w, &s).0, "{:?}", s.lines());
    // Refused, the link is on this Mac: nothing to eject.
    let w = World::saved();
    stop_service(&w.paths);
    w.cargo_building();
    let s = w.force(&answering(false, &Cell::new(0))).unwrap();
    assert!(matches!(s.outcome, Outcome::Deferred(_)));
    assert!(!said(&w, &s).0, "{:?}", s.lines());
}

const NO_DISK: &str = "not switched: the devcache disk is no longer mounted";

#[test]
fn a_disk_pulled_before_the_link_left_it_ends_the_switch_with_an_error() {
    // With Cargo set up, the switch looks at the disk before it leaves it;
    // without, it leaves it at once and fails on the way back.
    for tools in [&["go-build", "cargo-build"][..], &["go-build"]] {
        let w = World::with_tools(tools);
        w.attached_since(1);
        w.force(&never).unwrap();
        // Attached again unnoticed, and pulled right after the switch found it.
        w.attached_since(2);
        let fs = w.pulled_at(Some(dirty_flag(&w.mount())));
        let ctx = Ctx { fs: &fs, ..w.ctx() };
        let err = force(&ctx, &w.state, w.ready(), &never).unwrap_err();
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let at = format!(
            "; ~/dev-cache points to {}",
            w.paths.local_target().display()
        );
        assert!(err.message().starts_with(NO_DISK), "{err}");
        assert!(err.message().ends_with(&at), "{err}");
        // The detach is recorded, once: the next run finds the link local.
        assert_eq!(w.count(Kind::Detached), 1);
        let s = switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        note(&w.ctx(), &s, By::Agent);
        assert_eq!(w.count(Kind::Detached), 1);
    }
}

#[test]
fn a_disk_pulled_while_the_holders_are_stopped_is_named_as_the_reason() {
    let w = World::saved();
    w.cargo_building();
    let fs = w.pulled_at(None);
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let pull = |_: &[Holding]| {
        w.pull();
        Ok(true)
    };
    let err = force(&ctx, &w.state, w.ready(), &pull).unwrap_err();
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert!(err.message().starts_with(&format!("{NO_DISK} (")), "{err}");
    let (outcome, text) = w.action();
    assert_eq!(outcome, "refused");
    assert!(text.starts_with(NO_DISK), "{text}");
    // The link was not on the disk: no command lost it.
    assert_eq!(w.count(Kind::Detached), 0);
    assert!(w.events().stopped.is_some());
}

#[test]
fn a_switch_put_off_without_its_disk_ends_in_an_error_not_waiting() {
    let w = World::saved();
    w.cargo_building();
    // Another build starts once the first is agreed to; the disk goes while
    // the question about it stands, and the answer is no.
    let asked = Cell::new(0);
    let answer = |_: &[Holding]| {
        asked.set(asked.get() + 1);
        if asked.get() == 1 {
            w.sys.run_proc(11, 1, "/Users/me/.cargo/bin/cargo");
            return Ok(true);
        }
        w.pull();
        Ok(false)
    };
    let err = w.force(&answer).unwrap_err();
    assert_eq!(asked.get(), 2);
    assert_eq!(
        err.message(),
        format!(
            "{NO_DISK}; ~/dev-cache points to {}",
            w.paths.local_target().display()
        )
    );
    let (outcome, text) = w.action();
    assert_eq!(outcome, "refused");
    assert!(text.starts_with(NO_DISK), "{text}");
    // Nothing waits for the builds, and what was stopped is recorded.
    assert!(w.events().events.is_empty(), "{:?}", w.events().events);
    assert!(w.events().stopped.is_some());
}

#[test]
fn put_off_without_its_disk_it_records_the_recovery_and_the_detach_before() {
    // Recovered, then put off for a build started meanwhile.
    let w = World::new();
    owing_with_a_recent_file(&w);
    let fs = AtRecovery {
        sys: &w.sys,
        paths: &w.paths,
        under: w.external(),
        cancel: false,
        build: true,
        stopped_then: Cell::new(None),
    };
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let no = |_: &[Holding]| {
        w.pull();
        Ok(false)
    };
    let err = force(&ctx, &w.state, w.ready(), &no).unwrap_err();
    assert!(err.message().starts_with(NO_DISK), "{err}");
    assert_eq!(w.count(Kind::Recovered), 1);
    assert_eq!(w.count(Kind::Deferred), 0);
    // Left for a detach no run noticed, then put off before the recovery.
    let w = World::with_tools(&["tart"]);
    w.attached_since(1);
    w.force(&never).unwrap();
    w.attached_since(2);
    w.sys.run_proc(5, 1, "/opt/homebrew/bin/tart");
    let no = |_: &[Holding]| {
        w.pull();
        Ok(false)
    };
    let err = w.force(&no).unwrap_err();
    assert!(err.message().starts_with(NO_DISK), "{err}");
    assert_eq!(w.link(), Some(w.paths.local_target()));
    assert_eq!(w.count(Kind::Detached), 1);
    assert_eq!(w.count(Kind::Deferred), 0);
}

#[test]
fn put_off_by_a_failed_lsof_without_its_disk_it_tells_both() {
    let w = World::saved();
    owing(&w);
    w.cargo_building();
    let pull = |_: &[Holding]| {
        w.pull();
        *w.sys.open_error.borrow_mut() = Some("lsof timed out".into());
        Ok(true)
    };
    let err = w.force(&pull).unwrap_err();
    let said = format!("{NO_DISK} (lsof timed out); ~/dev-cache points to ");
    assert!(err.message().starts_with(&said), "{err}");
    assert_eq!(w.action().0, "refused");
}

#[test]
fn a_folder_left_after_the_pull_hides_it_unless_the_switch_waits_to_leave_the_disk() {
    // With Cargo set up, the switch looks for the disk's own folder before
    // it leaves it.
    for (tools, told) in [
        (&["go-build", "cargo-build"][..], true),
        (&["go-build"], false),
    ] {
        let w = World::with_tools(tools);
        w.attached_since(1);
        w.force(&never).unwrap();
        w.attached_since(2);
        let fs = Left(w.pulled_at(Some(dirty_flag(&w.mount()))));
        let ctx = Ctx { fs: &fs, ..w.ctx() };
        let err = force(&ctx, &w.state, w.ready(), &never).unwrap_err();
        assert_eq!(err.message().starts_with(NO_DISK), told, "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert_eq!(w.count(Kind::Detached), 1);
    }
}

#[test]
fn a_cancel_goes_before_a_missing_disk() {
    let w = World::saved();
    w.cargo_building();
    let cancel = |_: &[Holding]| {
        w.pull();
        w.sys.cancel_from.set(Some(0));
        Ok(true)
    };
    let err = w.force(&cancel).unwrap_err();
    assert!(
        err.message().starts_with("not switched: cancelled"),
        "{err}"
    );
    assert_eq!(w.action().0, "cancelled");
}

#[test]
fn with_the_disk_there_another_error_stays_that_error() {
    let w = World::saved();
    *w.sys.table_error.borrow_mut() = Some("ps failed".into());
    let err = w.force(&never).unwrap_err();
    assert_eq!(err.message(), "ps failed");
    assert_eq!(w.action(), ("failed".into(), "ps failed".into()));
    // Mounted under another of its names, as a recovery may leave it.
    let w = World::saved();
    w.cargo_building();
    let fs = w.pulled_at(None);
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let moved = |_: &[Holding]| {
        std::fs::rename(w.mount(), w.paths.volumes_dir().join("devcache 1")).unwrap();
        Ok(true)
    };
    let err = force(&ctx, &w.state, w.ready(), &moved).unwrap_err();
    assert!(!err.message().contains("no longer mounted"), "{err}");
    assert_eq!(w.action().0, "failed");
}

#[test]
fn stopped_an_error_says_to_eject_only_while_the_link_is_on_the_disk() {
    use crate::sys::Attachment;
    // A disk attached again unnoticed: the switch fails before it leaves
    // the disk, or once it left it and recorded the detach.
    for left in [false, true] {
        let w = World::saved();
        let attach = |since| {
            *w.sys.attachment.borrow_mut() = Some(Attachment {
                boot: "B-1".into(),
                device: "disk9s1".into(),
                since,
            });
        };
        attach(1);
        assert_eq!(w.force(&never).unwrap().outcome, Outcome::Flipped);
        attach(2);
        stop_service(&w.paths);
        if left {
            *w.sys.verify_error.borrow_mut() = Some("pulled".into());
        } else {
            *w.sys.procs_error.borrow_mut() = Some((0, "ps failed".into()));
        }
        let err = w.force(&never).unwrap_err();
        assert_eq!(w.link() == Some(w.paths.local_target()), left, "{err}");
        let advice = "run `dev-cache eject` before unplugging it";
        assert_eq!(err.to_string().contains(advice), !left, "{err}");
        let doc = std::fs::read_to_string(w.paths.adapter_state_file()).unwrap();
        // With the link on the disk no action is recorded, only the switch.
        assert!(!doc.contains(advice), "{doc}");
        let detached = w.events().events.iter().any(|e| e.kind == Kind::Detached);
        assert_eq!(detached, left);
    }
}

/// [`Pulled`], with an empty folder left where the disk was.
struct Left(Pulled);

impl crate::fs::Fs for Left {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        if path.starts_with(&self.0.mount) && !dirty_flag(&self.0.mount).exists() {
            return Err(std::io::ErrorKind::PermissionDenied.into());
        }
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        self.0.write_atomic(path, data)?;
        std::fs::create_dir_all(&self.0.mount)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        self.0.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        self.0.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        self.0.remove_dir_all(path)
    }
}

/// The real file system, where no flag can be written on the volume.
struct NoFlag;

impl crate::fs::Fs for NoFlag {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        if path.ends_with(crate::paths::DIRTY_NAME) {
            return Err(std::io::Error::other("disk full"));
        }
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
}

#[test]
fn an_error_with_the_link_on_the_disk_says_to_eject_when_the_service_is_stopped() {
    let w = World::saved();
    w.force(&never).unwrap();
    std::fs::remove_file(dirty_flag(&w.mount())).unwrap();
    let fails = || {
        let ctx = Ctx {
            fs: &NoFlag,
            ..w.ctx()
        };
        let err = force(&ctx, &w.state, w.ready(), &never).unwrap_err();
        assert!(err.message().contains("disk full"), "{err}");
        assert_eq!(w.link(), Some(w.external()));
        assert!(!err.message().contains('…'), "{err}");
        err.message().contains("run `dev-cache eject`")
    };
    assert!(!fails());
    stop_service(&w.paths);
    assert!(fails());
}

#[test]
fn with_the_service_stopped_no_launchagent_is_promised() {
    // Also with no eject note: the link's disk may be gone, and the volume
    // attached under another name.
    let forced = |service_stopped| Forced {
        waits: true,
        service_stopped,
        ..Forced::default()
    };
    let said = |f: &Forced| f.lines().join("\n");
    assert!(said(&forced(false)).contains("the LaunchAgent runs it"));
    let stopped = said(&forced(true));
    assert!(
        !stopped.contains("LaunchAgent") && stopped.contains("run it again once they end"),
        "{stopped}"
    );
}
