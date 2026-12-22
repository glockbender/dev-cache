//! Tests of the forced stop. Every signal goes to the fake system.

use super::*;
use crate::fs::RealFs;
use crate::paths::Paths;
use crate::sys::Holder;
use crate::testutil::{FakeSys, Steps, TableChange, TempDir, test_paths};

struct World {
    _dir: TempDir,
    sys: FakeSys,
    paths: Paths,
}

impl World {
    /// This process (pid 10) was started by a shell, 9.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.run_proc(9, 1, "/bin/zsh");
        Self {
            _dir: dir,
            sys,
            paths,
        }
    }
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            paths: self.paths.clone(),
            fs: &RealFs,
            sys: &self.sys,
            exe: PathBuf::from("/x"),
        }
    }
    /// Surveys `held` (pid, how), files under /v, and `running` builds.
    fn survey(&self, held: &[(u32, Hold)], running: &[u32]) -> Survey {
        let table = self.sys.table.borrow().clone();
        let named = |pid: u32| {
            let name = table
                .iter()
                .find(|p| p.pid == pid)
                .map_or("gone", ProcInfo::name);
            proc(pid, name)
        };
        let holders = Holders {
            list: held
                .iter()
                .map(|(pid, hold)| Holder {
                    proc: named(*pid),
                    hold: *hold,
                    path: PathBuf::from(format!("/v/{pid}")),
                })
                .collect(),
            cwd: [(300, PathBuf::from("/Users/me/proj"))].into(),
        };
        let running: Vec<Proc> = running.iter().map(|pid| named(*pid)).collect();
        survey(&self.ctx(), &table, &holders, &running)
    }
    fn plan(&self, seeds: &[(u32, bool)]) -> Survey {
        let held: Vec<(u32, Hold)> = seeds
            .iter()
            .map(|(pid, wrote)| (*pid, if *wrote { Hold::Write } else { Hold::Read }))
            .collect();
        self.survey(&held, &[])
    }
    fn targets(&self, seeds: &[(u32, bool)]) -> Vec<Target> {
        let s = self.plan(seeds);
        assert!(s.protected().is_empty(), "protected: {s:?}");
        s.targets().to_vec()
    }
    fn signals(&self) -> Vec<(u32, Signal)> {
        self.sys.signals.borrow().clone()
    }
    fn ends_at(&self, pid: u32, at: Option<Signal>) {
        self.sys.ends_at.borrow_mut().insert(pid, at);
    }
}

fn proc(pid: u32, name: &str) -> Proc {
    Proc {
        pid,
        name: name.into(),
    }
}

/// A Cargo build in a terminal: cargo 300 and its compiler 301, and an
/// editor 400 started by launchd.
fn build(w: &World) {
    w.sys.run_proc(200, 1, "/bin/zsh");
    w.sys.run_proc(300, 200, "/Users/me/.cargo/bin/cargo");
    w.sys
        .run_proc(301, 300, "/Users/me/.rustup/toolchains/x/bin/rustc");
    w.sys.run_proc(400, 1, "/usr/bin/vim");
}

#[test]
fn a_compiler_is_stopped_through_its_build() {
    let w = World::new();
    build(&w);
    let t = w.targets(&[(301, false), (400, false)]);
    assert_eq!(t.len(), 2);
    assert_eq!(t[0].proc, proc(300, "cargo"));
    assert!(t[0].wrote, "a build counts as a writer");
    assert_eq!(t[0].folder, Some(PathBuf::from("/Users/me/proj")));
    assert_eq!(t[0].line(), "cargo (300) in /Users/me/proj, writing");
    assert_eq!(t[1].proc, proc(400, "vim"));
    assert!(!t[1].wrote);
    assert_eq!(t[1].line(), "vim (400)");
    let json = targets_json(&t);
    let Json::Arr(items) = &json else {
        panic!("{json:?}")
    };
    assert_eq!(items[1].get("folder"), Some(&Json::Null));
    assert_eq!(items[0].get("wrote").unwrap().as_bool(), Some(true));
    // Two compilers of one build make one target.
    w.sys
        .run_proc(302, 300, "/Users/me/.rustup/toolchains/x/bin/rustc");
    assert_eq!(w.targets(&[(301, false), (302, true)]).len(), 1);
}

#[test]
fn never_plans_to_stop_dev_cache_its_callers_other_users_or_the_system() {
    let w = World::new();
    w.sys.run_proc(500, 1, "/usr/local/bin/dev-cache");
    w.sys.run_proc(
        501,
        1,
        "/System/Library/CoreServices/Finder.app/Contents/MacOS/Finder",
    );
    w.sys.run_proc(502, 1, "/usr/bin/vim");
    w.sys.table.borrow_mut().last_mut().unwrap().uid = 502;
    // One program in each of the system's folders.
    w.sys.run_proc(503, 1, "/usr/libexec/trustd");
    w.sys.run_proc(504, 1, "/usr/sbin/cfprefsd");
    w.sys.run_proc(505, 1, "/sbin/mount_apfs");
    w.sys
        .run_proc(506, 1, "/Library/Apple/System/Library/helper");
    // pid 1 at a path no folder rule covers: only its pid protects it.
    w.sys.run_proc(1, 0, "/usr/local/bin/init");
    for pid in [1, 9, 10, 500, 501, 502, 503, 504, 505, 506] {
        let s = w.plan(&[(pid, false)]);
        assert_eq!(s.protected().len(), 1, "{pid}: {s:?}");
        assert!(s.targets().is_empty(), "{pid}");
    }
    // When this process is not in the table, its user is not known.
    build(&w);
    assert!(w.plan(&[(400, false)]).protected().is_empty());
    let me = w
        .sys
        .table
        .borrow()
        .iter()
        .position(|p| p.pid == 10)
        .unwrap();
    let mine = w.sys.table.borrow_mut().remove(me);
    assert!(!w.plan(&[(400, false)]).protected().is_empty());
    // Run as root (`sudo`), it lets nothing through, root's own processes
    // included.
    w.sys.table.borrow_mut().push(ProcInfo { uid: 0, ..mine });
    for p in w.sys.table.borrow_mut().iter_mut().filter(|p| p.pid == 400) {
        p.uid = 0;
    }
    assert!(!w.plan(&[(400, false)]).protected().is_empty());
}

#[test]
fn a_build_script_left_behind_by_cargo_is_stopped_with_it() {
    let w = World::new();
    build(&w);
    // The build script, holding nothing, outlives cargo at SIGINT,
    // orphaned, until it gets a SIGINT of its own.
    w.sys.run_proc(
        302,
        300,
        "/Users/me/proj/target/debug/build/a/build-script-build",
    );
    w.ends_at(302, Some(Signal::Int));
    let t = w.targets(&[(301, true)]);
    let stopped = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(
        w.signals().contains(&(302, Signal::Int)),
        "{:?}",
        w.signals()
    );
    assert!(stopped.followed.iter().any(|p| p.pid == 302));
    assert!(!w.sys.table.borrow().iter().any(|p| p.pid == 302));
}

#[test]
fn a_process_started_by_a_build_that_then_ends_is_stopped() {
    let w = World::new();
    build(&w);
    // cargo outlives SIGINT, starts 303 while it winds down, and ends on
    // its own, leaving 303 orphaned: only the wait between signals sees
    // whose it was.
    w.ends_at(300, None);
    w.ends_at(303, Some(Signal::Term));
    let t = w.targets(&[(301, true)]);
    let reads = w.sys.table_reads.get();
    w.sys.table_changes.borrow_mut().extend([
        (
            reads + 2,
            TableChange::Start(ProcInfo {
                pid: 303,
                ppid: 300,
                uid: 501,
                started_at: 1_000_303,
                path: "/Users/me/.cargo/bin/cargo-cleanup".into(),
            }),
        ),
        (reads + 3, TableChange::End(300)),
    ]);
    let _ = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(
        w.signals().contains(&(303, Signal::Term)),
        "{:?}",
        w.signals()
    );
}

#[test]
fn a_build_that_runs_dev_cache_is_not_its_target() {
    let w = World::new();
    // `go run ./cmd/dev-cache eject --force`: go is this process's caller.
    w.sys.table.borrow_mut()[0].ppid = 8;
    w.sys.run_proc(8, 9, "/usr/local/go/bin/go");
    w.sys.run_proc(600, 8, "/usr/local/go/pkg/tool/compile");
    let t = w.targets(&[(600, true)]);
    assert_eq!(t[0].proc, proc(600, "compile"));
    // A process that ended before the plan is left out.
    assert!(w.targets(&[(999, true)]).is_empty());
}

#[test]
fn every_process_signalled_by_name_is_on_the_list_confirmed() {
    let w = World::new();
    w.sys.run_proc(200, 1, "/bin/zsh");
    w.sys.run_proc(300, 200, "/usr/local/go/bin/go");
    w.sys.run_proc(301, 300, "/usr/local/go/pkg/tool/compile");
    w.sys.run_proc(400, 1, "/usr/bin/vim");
    w.sys.run_proc(500, 200, "/usr/bin/less");
    let s = w.survey(
        &[(301, Hold::Write), (400, Hold::Mapped), (500, Hold::Cwd)],
        &[],
    );
    let listed: Vec<(u32, Mode, bool)> = s
        .holders
        .iter()
        .map(|h| (h.proc.pid, h.mode, h.stoppable))
        .collect();
    assert_eq!(
        listed,
        vec![
            (301, Mode::Write, true),
            (400, Mode::Mapped, true),
            // A working folder is left alone: the volume is unmounted under it.
            (500, Mode::Cwd, false),
            // go holds nothing itself, and is signalled for its compiler.
            (300, Mode::Running, true),
        ]
    );
    assert!(s.protected().is_empty());
    let signalled: Vec<u32> = s.targets().iter().map(|t| t.proc.pid).collect();
    assert_eq!(signalled, vec![300, 400]);
    assert_eq!(s.targets()[0].started_at, 1_000_300);
    // go holds nothing itself: it is named for what it started.
    assert_eq!(
        s.holders[3].line(),
        "go (300), which started compile (301), in /Users/me/proj"
    );
    assert_eq!(
        s.holders[0].line(),
        "compile (301) writing, started by go (300)"
    );
    assert_eq!(s.holders[1].line(), "vim (400) with a file mapped");
    let json = holdings_json(&s.holders);
    let Json::Arr(items) = &json else {
        panic!("{json:?}")
    };
    assert_eq!(items[1].get("mode").unwrap().as_str(), Some("mapped"));
    assert_eq!(items[1].get("path").unwrap().as_str(), Some("/v/400"));
    assert_eq!(items[3].get("path"), Some(&Json::Null));
    // The JSON names the driver a compiler is stopped through, and whom a
    // driver listed for others started.
    let by = items[0].get("started_by").unwrap();
    assert_eq!(by.get("pid"), Some(&Json::Int(300)));
    assert_eq!(by.get("name").unwrap().as_str(), Some("go"));
    assert_eq!(
        items[0].get("started").unwrap().as_array().unwrap().len(),
        0
    );
    assert_eq!(items[3].get("started_by"), Some(&Json::Null));
    let started = items[3].get("started").unwrap().as_array().unwrap();
    assert_eq!(started[0].get("pid"), Some(&Json::Int(301)));
    assert_eq!(started[0].get("name").unwrap().as_str(), Some("compile"));
    // A driver working in the volume is stopped for its compiler, and
    // listed so.
    let s = w.survey(&[(301, Hold::Write), (300, Hold::Cwd)], &[]);
    assert_eq!(
        s.holders
            .iter()
            .map(|h| (h.proc.pid, h.mode, h.stoppable))
            .collect::<Vec<_>>(),
        vec![(301, Mode::Write, true), (300, Mode::Cwd, true)]
    );
    // A build eject waits for is listed once, as running, though it also
    // holds a file.
    let s = w.survey(&[(300, Hold::Write)], &[300]);
    assert_eq!(s.holders.len(), 1);
    assert_eq!(s.holders[0].mode, Mode::Running);
    assert!(s.targets()[0].wrote);
}

#[test]
fn what_works_in_the_volume_under_a_process_stopped_is_listed_as_stopped() {
    let w = World::new();
    w.sys.run_proc(200, 1, "/bin/zsh");
    w.sys.run_proc(300, 200, "/usr/local/go/bin/go");
    w.sys.run_proc(301, 300, "/usr/local/go/pkg/tool/compile");
    // Under go, a test binary, and under it a shell it started; a pager
    // the terminal started beside go.
    w.sys.run_proc(310, 300, "/tmp/go-build1/b001/x.test");
    w.sys.run_proc(311, 310, "/bin/sh");
    w.sys.run_proc(500, 200, "/usr/bin/less");
    let s = w.survey(
        &[(301, Hold::Write), (311, Hold::Cwd), (500, Hold::Cwd)],
        &[],
    );
    let listed: Vec<(u32, bool, Option<u32>)> = s
        .holders
        .iter()
        .map(|h| {
            (
                h.proc.pid,
                h.stoppable,
                h.started_by.as_ref().map(|p| p.pid),
            )
        })
        .collect();
    assert_eq!(
        listed,
        vec![
            (301, true, Some(300)),
            // The stop reaches it through go: it is not left running.
            (311, true, Some(300)),
            (500, false, None),
            (300, true, None),
        ]
    );
    // And the stop does signal it, as listed.
    let stopped = stop(&w.ctx(), s.targets(), "eject --force", &|| ());
    assert!(stopped.followed.iter().any(|p| p.pid == 311));
    assert!(!stopped.followed.iter().any(|p| p.pid == 500));
}

#[test]
fn a_build_that_ends_at_sigint_gets_nothing_more() {
    let w = World::new();
    build(&w);
    let t = w.targets(&[(301, true)]);
    // The compiler ends at its own SIGINT, not with cargo's.
    w.ends_at(301, Some(Signal::Int));
    let before = w.sys.now.get();
    let stopped = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(stopped.signalled && stopped.error.is_none());
    assert_eq!(w.signals(), vec![(300, Signal::Int), (301, Signal::Int)]);
    assert!(w.sys.now.get().duration_since(before).unwrap() < GRACE);
    let pids: Vec<u32> = stopped.followed.iter().map(|p| p.pid).collect();
    assert_eq!(pids, vec![300, 301]);
}

#[test]
fn the_ladder_waits_before_each_stronger_signal() {
    let w = World::new();
    build(&w);
    // A cargo and a compiler that ignore SIGINT, as in a background job of
    // a script.
    w.ends_at(300, Some(Signal::Kill));
    w.ends_at(301, Some(Signal::Term));
    let t = w.targets(&[(301, true)]);
    let before = w.sys.now.get();
    let _ = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert_eq!(
        w.signals(),
        vec![
            (300, Signal::Int),
            (301, Signal::Int),
            (300, Signal::Term),
            (301, Signal::Term),
            (300, Signal::Kill),
        ]
    );
    assert!(w.sys.now.get().duration_since(before).unwrap() >= GRACE * 2);
    assert!(w.sys.table.borrow().iter().all(|p| p.pid != 300));
}

#[test]
fn a_cancelled_stop_sends_no_stronger_signal_nor_waits_its_grace() {
    let w = World::new();
    build(&w);
    w.ends_at(300, Some(Signal::Kill));
    w.ends_at(301, Some(Signal::Kill));
    let t = w.targets(&[(301, true)]);
    // Cancel during the first grace period, after SIGINT went out.
    w.sys.cancel_from.set(Some(2));
    let before = w.sys.now.get();
    let stopped = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(stopped.signalled);
    assert_eq!(w.signals(), vec![(300, Signal::Int), (301, Signal::Int)]);
    assert!(w.sys.now.get().duration_since(before).unwrap() < GRACE);
}

#[test]
fn what_a_build_started_is_stopped_after_it() {
    let w = World::new();
    build(&w);
    // The compiler outlives cargo, and every signal.
    w.ends_at(301, None);
    let t = w.targets(&[(301, true), (400, false)]);
    let _ = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert_eq!(
        w.signals(),
        vec![
            (300, Signal::Int),
            (301, Signal::Int),
            (400, Signal::Int),
            (301, Signal::Term),
            (301, Signal::Kill),
        ]
    );
}

#[test]
fn only_what_the_guard_allows_is_followed() {
    let w = World::new();
    build(&w);
    // A helper of another user under the build.
    w.sys.run_proc(302, 300, "/usr/local/bin/helper");
    w.sys.table.borrow_mut().last_mut().unwrap().uid = 0;
    w.ends_at(302, None);
    let t = w.targets(&[(301, true)]);
    let _ = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(w.signals().iter().all(|(pid, _)| *pid != 302));
}

#[test]
fn a_process_that_got_a_stopped_ones_pid_is_left_alone() {
    let w = World::new();
    build(&w);
    let t = w.targets(&[(400, false)]);
    w.sys.table.borrow_mut().retain(|p| p.pid != 400);
    w.sys.run_proc(400, 1, "/usr/bin/vim");
    w.sys.table.borrow_mut().last_mut().unwrap().started_at = 1;
    let _ = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(w.signals().is_empty());
}

#[test]
fn a_pid_taken_or_freed_after_the_snapshot_is_not_signalled() {
    // vim ends after the ladder's `ps`, and another process gets its pid,
    // or none does.
    for since in [Some(1), None] {
        let w = World::new();
        build(&w);
        let t = w.targets(&[(400, false)]);
        w.sys.started_since.borrow_mut().insert(400, since);
        let stopped = stop(&w.ctx(), &t, "eject --force", &|| ());
        assert!(w.signals().is_empty(), "{since:?}");
        assert!(!stopped.signalled && stopped.error.is_none(), "{since:?}");
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("vim (400) ended before SIGINT"), "{log}");
        assert!(!log.contains("sent SIGINT"), "{log}");
    }
}

#[test]
fn a_ps_that_fails_inside_a_batch_logs_what_was_sent() {
    let w = World::new();
    build(&w);
    let t = w.targets(&[(301, true)]);
    w.sys.start_of_fails.borrow_mut().push(301);
    let stopped = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert_eq!(w.signals(), vec![(300, Signal::Int)]);
    assert!(stopped.signalled && stopped.error.is_some());
    let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
    assert!(log.contains("sent SIGINT to cargo (300)"), "{log}");
}

#[test]
fn a_ps_that_fails_right_before_a_signal_ends_the_stop() {
    let w = World::new();
    build(&w);
    let t = w.targets(&[(400, false)]);
    w.sys.start_of_fails.borrow_mut().push(400);
    let stopped = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert!(w.signals().is_empty());
    assert!(!stopped.signalled);
    let e = stopped.error.expect("the failed ps");
    assert!(e.message().contains("ps -p did not end"), "{e:?}");
}

#[test]
fn a_failed_signal_is_logged_and_the_ladder_goes_on() {
    let w = World::new();
    build(&w);
    let t = w.targets(&[(400, false)]);
    *w.sys.signal_error.borrow_mut() = Some("Operation not permitted".into());
    let _ = stop(&w.ctx(), &t, "eject --force", &|| ());
    assert_eq!(w.signals().len(), 3);
    let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
    assert!(
        log.contains("could not send SIGKILL to vim (400): Operation not permitted"),
        "{log}"
    );
}
