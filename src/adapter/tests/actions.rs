//! The `run` actions' `holders` lines and the contract's 64 KB caps, and
//! the actions `switch-force` and `prune-local`.

use super::*;

/// Each line within the contract's 64 KB, its newline included.
fn within_the_cap(lines: &[Json]) {
    for line in lines {
        let size = line.to_line().len() + 1;
        assert!(
            size <= 64 * 1024,
            "{size}: {}",
            field(line, "type").unwrap_or("")
        );
    }
}

#[test]
fn status_prints_a_state_file_too_long_for_a_line_within_it() {
    let (w, paths) = set_up();
    // As an older dev-cache could leave it: 100 KB of holders.
    let list: Vec<Json> = (0..50)
        .map(|pid| {
            Json::obj([
                ("pid", Json::Int(pid)),
                ("path", Json::str("/y/".repeat(700))),
            ])
        })
        .collect();
    let doc = Json::obj([
        (
            "status",
            Json::obj([("line", Json::str("Caches: devcache"))]),
        ),
        (
            "held_by",
            Json::obj([("reason", Json::str("switch")), ("list", Json::Arr(list))]),
        ),
    ]);
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    std::fs::write(paths.adapter_state_file(), doc.to_pretty()).unwrap();
    let out = w.run(&["status", "--json", "--contract", "1"]);
    assert_eq!(out.exit_code, 0);
    within_the_cap(&out.lines);
    let state = out.lines[0].get("state").unwrap();
    assert_eq!(
        state
            .get("status")
            .and_then(|s| s.get("line"))
            .and_then(Json::as_str),
        Some("Caches: devcache")
    );
}

#[test]
fn a_lock_holder_with_a_long_command_line_is_told_within_the_cap() {
    let (w, paths) = set_up();
    // A command whose name takes 100 KB on the line: a character JSON
    // escapes to six bytes, 17,000 times.
    let long = "\u{1}".repeat(17_000);
    held_by(&paths, &[&long]);
    let lock = flock(&paths);
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(lock);
    });
    let sys = FakeSys::new(&w.home(), Steps::none());
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&EJECT, &RealFs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
    });
    release.join().unwrap();
    let told = told.borrow();
    assert_eq!(told.len(), 1, "{told:?}");
    within_the_cap(&told);
    within_the_cap(&out.lines);
    assert!(
        field(&told[0], "text")
            .unwrap()
            .starts_with("Waiting for another dev-cache run")
    );
}

/// [`mounted_volume`], with Cargo's build folder set up.
fn with_cargo(paths: &Paths, sys: &FakeSys) -> (crate::testutil::Mounted, PathBuf) {
    use crate::state::{Previous, Status, ToolRecord};
    let mounted = mounted_volume(paths, sys);
    let mut state = State::load(&RealFs, paths).unwrap().unwrap();
    state.tools.insert(
        "cargo-build".into(),
        ToolRecord {
            status: Status::Enabled,
            var: "CARGO_TARGET_DIR".into(),
            previous: Previous::EnvVar {
                launchctl: None,
                zshenv_line: String::new(),
            },
            enabled_at: None,
        },
    );
    state.save(&RealFs, paths).unwrap();
    mounted
}

/// Each holder of a `holders` line, by pid and mode.
fn told_holders(line: &Json) -> Vec<(i64, String)> {
    assert_eq!(field(line, "type"), Some("holders"), "{line:?}");
    let pid = |h: &Json| match h.get("pid") {
        Some(Json::Int(n)) => *n,
        other => panic!("{other:?}"),
    };
    line.get("holders")
        .and_then(Json::as_array)
        .unwrap()
        .iter()
        .map(|h| (pid(h), field(h, "mode").unwrap().to_owned()))
        .collect()
}

#[test]
fn run_eject_tells_whom_it_waits_for_each_time_that_changes() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = with_cargo(&paths, &sys);
    // A build for three looks, then a file held for two.
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    sys.procs.borrow_mut().push(Proc {
        pid: 7,
        name: "cargo".into(),
    });
    sys.procs_for_calls.set(3);
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    let go = Proc {
        pid: 30,
        name: "go".into(),
    };
    sys.open
        .borrow_mut()
        .push((external.join("go-build/x"), go));
    sys.open_for_calls.set(2);
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&EJECT, &fs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
    });
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    let told: Vec<_> = told.borrow().iter().map(told_holders).collect();
    // The build, named from `ps`; then the file's holder, named by `lsof`;
    // then none, as the eject goes on.
    let running = || (7, "running".to_owned());
    let writing = || (30, "write".to_owned());
    assert_eq!(told, [vec![running()], vec![writing()], vec![]]);
}

#[test]
fn a_wait_tells_the_same_holders_once_and_its_refusal_does_not_repeat_them() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = mounted_volume(&paths, &sys);
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    let go = Proc {
        pid: 30,
        name: "go".into(),
    };
    sys.open
        .borrow_mut()
        .push((external.join("go-build/x"), go));
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&EJECT, &fs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
    });
    let reply = result(&out);
    assert_eq!(field(reply, "code"), Some("held"), "{out:?}");
    let told = told.borrow();
    // Looked at each second for 30 s: told once, listed with few `ps`.
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told_holders(&told[0]), [(30, "write".to_owned())]);
    assert!(sys.table_reads.get() < 10, "{}", sys.table_reads.get());
    // The result names them; no line repeats them.
    assert_eq!(reply.get("holders"), told[0].get("holders"));
    assert!(
        out.lines
            .iter()
            .all(|l| field(l, "type") != Some("holders")),
        "{out:?}"
    );
}

#[test]
fn a_refusal_names_its_holders_in_a_line_when_they_differ_from_those_told() {
    use crate::sys::{Proc, ProcInfo};
    use crate::testutil::TableChange;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = mounted_volume(&paths, &sys);
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    let holds = |pid, name: &str, file| {
        let proc = Proc {
            pid,
            name: name.into(),
        };
        sys.open.borrow_mut().push((external.join(file), proc));
    };
    holds(30, "go", "go-build/x");
    // vim holds a file all along, but `ps` shows it only once the first
    // holders were told: the wait's own `lsof` saw no change, the
    // refusal's listing finds it.
    holds(31, "vim", "go-build/y");
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&EJECT, &fs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
        let vim = ProcInfo {
            pid: 31,
            ppid: 1,
            uid: 501,
            started_at: 1_000_031,
            path: "/usr/bin/vim".into(),
        };
        let next = sys.table_reads.get() + 1;
        sys.table_changes
            .borrow_mut()
            .push((next, TableChange::Start(vim)));
    });
    assert_eq!(field(result(&out), "code"), Some("held"), "{out:?}");
    let told = told.borrow();
    assert_eq!(told.len(), 1, "{told:?}");
    assert_eq!(told_holders(&told[0]), [(30, "write".to_owned())]);
    let lines: Vec<&Json> = out
        .lines
        .iter()
        .filter(|l| field(l, "type") == Some("holders"))
        .collect();
    assert_eq!(lines.len(), 1, "{out:?}");
    assert_eq!(
        told_holders(lines[0]),
        [(30, "write".to_owned()), (31, "write".to_owned())]
    );
}

const SWITCH: [&str; 5] = ["run", "switch-force", "--json", "--contract", "1"];

/// `run switch-force --confirm <token>`.
fn confirmed_switch(token: &str) -> [&str; 7] {
    [
        "run",
        "switch-force",
        "--confirm",
        token,
        "--json",
        "--contract",
        "1",
    ]
}

/// [`with_cargo`], with the link on the local folder.
fn local_with_cargo(paths: &Paths, sys: &FakeSys) -> (crate::testutil::Mounted, PathBuf) {
    let (fs, external) = with_cargo(paths, sys);
    std::fs::create_dir_all(paths.local_target()).unwrap();
    RealFs
        .replace_symlink(&paths.local_target(), &paths.link())
        .unwrap();
    (fs, external)
}

fn ctx_of<'a>(paths: &Paths, fs: &'a dyn Fs, sys: &'a FakeSys) -> Ctx<'a> {
    Ctx {
        paths: paths.clone(),
        fs,
        sys,
        exe: PathBuf::from("/a/dev-cache"),
    }
}

fn state_doc(paths: &Paths) -> Json {
    Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap()
}

/// The tokens stored, by file name.
fn tokens(paths: &Paths) -> Vec<String> {
    std::fs::read_dir(paths.state_dir().join("confirm"))
        .map(|d| {
            d.map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn switch_force_asks_first_then_stops_the_build_its_token_covers_and_moves_the_link() {
    use crate::sys::Signal;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = local_with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let reply = result(&ask);
    assert_eq!(ask.exit_code, 0);
    assert_eq!(
        field(reply, "outcome"),
        Some("needs_confirmation"),
        "{ask:?}"
    );
    assert_eq!(
        field(reply, "text"),
        Some("Move the caches to the devcache disk now, stopping 1 process?")
    );
    let holders = reply.get("holders").unwrap().as_array().unwrap();
    assert_eq!(holders.len(), 1, "{holders:?}");
    assert_eq!(holders[0].get("pid"), Some(&Json::Int(7)));
    assert_eq!(field(&holders[0], "mode"), Some("running"));
    assert_eq!(holders[0].get("stoppable"), Some(&Json::Bool(true)));
    // Asking changed nothing, and wrote nothing.
    assert_eq!(
        std::fs::read_link(paths.link()).unwrap(),
        paths.local_target()
    );
    assert!(sys.signals.borrow().is_empty());
    assert_eq!(
        std::fs::read_to_string(paths.adapter_state_file()).unwrap(),
        PREVIOUS_STATE
    );
    let token = field(reply, "token").unwrap();
    let out = w.run_in(&confirmed_switch(token), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    assert_eq!(*sys.signals.borrow(), [(7, Signal::Int)]);
    assert_eq!(std::fs::read_link(paths.link()).unwrap(), external);
    let doc = state_doc(&paths);
    let action = doc.get("last_action").unwrap();
    assert_eq!(field(action, "id"), Some("switch-force"));
    assert_eq!(field(action, "outcome"), Some("done"));
    assert!(action.get("ended_at").is_some());
    // Used once.
    assert!(tokens(&paths).is_empty(), "{:?}", tokens(&paths));
}

#[test]
fn switch_force_with_the_caches_on_the_disk_is_done_changing_nothing() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    let (token, _) = token::issue(&ctx_of(&paths, &fs, &sys), "switch-force", &[]).unwrap();
    for args in [&SWITCH[..], &confirmed_switch(&token)[..]] {
        let out = w.run_in(args, &fs, &sys, &|_| ());
        let reply = result(&out);
        assert_eq!(field(reply, "outcome"), Some("done"), "{out:?}");
        assert_eq!(
            field(reply, "text"),
            Some("The caches are already on the devcache disk; nothing was changed")
        );
    }
    assert_eq!(std::fs::read_link(paths.link()).unwrap(), external);
    assert!(sys.signals.borrow().is_empty());
    assert!(tokens(&paths).is_empty(), "{:?}", tokens(&paths));
    assert_eq!(
        std::fs::read_to_string(paths.adapter_state_file()).unwrap(),
        PREVIOUS_STATE
    );
}

#[test]
fn switch_force_is_held_by_a_build_it_never_stops() {
    use crate::sys::ProcInfo;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = local_with_cargo(&paths, &sys);
    // Another user's build.
    sys.table.borrow_mut().push(ProcInfo {
        pid: 7,
        ppid: 1,
        uid: 502,
        started_at: 1_000_007,
        path: "/Users/other/.cargo/bin/cargo".into(),
    });
    let out = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(reply, "code"), Some("held"), "{out:?}");
    assert!(
        field(reply, "text")
            .unwrap()
            .starts_with("not switched: cargo (7) hold the move and are never stopped")
    );
    let held = reply.get("holders").unwrap().as_array().unwrap();
    assert_eq!(held[0].get("stoppable"), Some(&Json::Bool(false)));
    assert_eq!(field(&out.lines[0], "type"), Some("holders"));
    assert!(tokens(&paths).is_empty());
    assert!(sys.signals.borrow().is_empty());
}

#[test]
fn switch_force_asks_again_for_a_build_its_token_does_not_cover() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = local_with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    let ctx = ctx_of(&paths, &fs, &sys);
    // Issued when nothing held the move; and one of another action's.
    let (empty, _) = token::issue(&ctx, "switch-force", &[]).unwrap();
    let (other, _) = token::issue(&ctx, "eject-force", &[]).unwrap();
    for token in [empty, other] {
        let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
        let reply = result(&out);
        assert_eq!(
            field(reply, "outcome"),
            Some("needs_confirmation"),
            "{out:?}"
        );
        let holders = reply.get("holders").unwrap().as_array().unwrap();
        assert_eq!(holders[0].get("pid"), Some(&Json::Int(7)));
        assert_ne!(field(reply, "token"), Some(token.as_str()));
    }
    assert!(sys.signals.borrow().is_empty());
    assert_eq!(
        std::fs::read_link(paths.link()).unwrap(),
        paths.local_target()
    );
    // Asked again having changed nothing: the last action stands.
    let previous = Json::parse(PREVIOUS_STATE).unwrap();
    assert_eq!(
        state_doc(&paths).get("last_action"),
        previous.get("last_action")
    );
}

#[test]
fn a_cancelled_switch_force_stops_no_more_moves_nothing_and_records_only_its_end() {
    use crate::sys::Signal;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = local_with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    // It outlives SIGINT: uncancelled, SIGTERM would follow.
    sys.ends_at.borrow_mut().insert(7, Some(Signal::Term));
    let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    // A cancel comes with the first signal: no second, no flip.
    sys.cancel_at_signal.set(true);
    let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(out.exit_code, 130);
    assert_eq!(field(reply, "outcome"), Some("cancelled"), "{out:?}");
    assert_eq!(*sys.signals.borrow(), [(7, Signal::Int)]);
    assert_eq!(
        std::fs::read_link(paths.link()).unwrap(),
        paths.local_target()
    );
    // What it stopped is recorded; the switch is not.
    let ev = crate::events::Events::load(&RealFs, &paths);
    assert!(ev.stopped.is_some());
    let doc = state_doc(&paths);
    assert_eq!(doc.get("held_by"), Some(&Json::Null));
    let line = doc.get("status").and_then(|s| s.get("line")).unwrap();
    assert!(!format!("{line:?}").contains("failed"), "{line:?}");
    let action = doc.get("last_action").unwrap();
    assert_eq!(field(action, "id"), Some("switch-force"));
    assert_eq!(field(action, "outcome"), Some("cancelled"));
}

#[test]
fn switch_force_queues_behind_any_run_but_an_eject_and_an_eject_waits_for_it() {
    // Behind an eject: once that one ends, the disk is gone.
    let (w, paths) = set_up();
    held_by(
        &paths,
        &["adapter", "run", "eject", "--json", "--contract", "1"],
    );
    let lock = flock(&paths);
    let sys = FakeSys::new(&w.home(), Steps::none());
    let out = w.run_in(&SWITCH, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 75, "{out:?}");
    drop(lock);
    // A confirmed switch-force holding the lock is waited for.
    let (w, paths) = set_up();
    let token = "0123456789abcdef0123456789abcdef";
    let mut command = vec!["adapter"];
    command.extend(confirmed_switch(token));
    held_by(&paths, &command);
    let lock = flock(&paths);
    let release = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(lock);
    });
    let sys = FakeSys::new(&w.home(), Steps::none());
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&EJECT, &RealFs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
    });
    release.join().unwrap();
    assert_eq!(
        field(&told.borrow()[0], "text"),
        Some("Waiting for another dev-cache run: another Agent Watch action, pid 10")
    );
    assert_eq!(field(result(&out), "code"), Some("no_volume"), "{out:?}");
}

#[test]
fn while_a_recovery_is_owed_switch_force_asks_about_writers_on_the_disk() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = local_with_cargo(&paths, &sys);
    let mount = paths.volumes_dir().join("devcache");
    std::fs::write(crate::switch::dirty_flag(&mount), "dirty\n").unwrap();
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    let go = Proc {
        pid: 30,
        name: "go".into(),
    };
    sys.open
        .borrow_mut()
        .push((external.join("go-build/x"), go));
    let out = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(
        field(reply, "outcome"),
        Some("needs_confirmation"),
        "{out:?}"
    );
    assert_eq!(
        told_holders(&Json::obj([
            ("type", Json::str("holders")),
            ("holders", reply.get("holders").unwrap().clone()),
        ])),
        [(30, "write".to_owned())]
    );
    // Without a list of open files, nothing is asked.
    *sys.open_error.borrow_mut() = Some("lsof: status 1".into());
    let out = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some("failed"), "{out:?}");
    assert!(field(reply, "text").unwrap().contains("lsof: status 1"));
    assert!(sys.signals.borrow().is_empty());
}

#[test]
fn a_switch_force_token_that_expires_waiting_for_the_lock_asks_again() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = local_with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    let expires_at = result(&ask).get("expires_at").unwrap().as_i64().unwrap();
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| {
        sys.now.set(
            std::time::UNIX_EPOCH
                + std::time::Duration::from_secs(u64::try_from(expires_at).unwrap()),
        );
        if let Some(lock) = lock.borrow_mut().take() {
            lock.unlock().unwrap();
        }
    });
    assert_eq!(
        field(result(&out), "outcome"),
        Some("needs_confirmation"),
        "{out:?}"
    );
    assert!(sys.signals.borrow().is_empty());
    assert_eq!(
        std::fs::read_link(paths.link()).unwrap(),
        paths.local_target()
    );
}
