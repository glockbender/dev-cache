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
    // A build for three looks, then a file held for eight: long enough
    // for a listing five seconds after the build's.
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
    sys.open_for_calls.set(8);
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
fn switch_force_names_the_build_that_holds_a_disk_back_under_another_name() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = local_with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    let old = paths.volumes_dir().join("devcache 7/dev-cache");
    std::fs::remove_file(paths.link()).unwrap();
    std::os::unix::fs::symlink(old, paths.link()).unwrap();
    let holders = || {
        let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
        let holders = result(&ask).get("holders").and_then(Json::as_array);
        holders.map_or(0, <[Json]>::len)
    };
    assert_eq!(holders(), 0, "a clean disk is taken at once");
    let flag = external.parent().unwrap().join(paths::DIRTY_NAME);
    std::fs::write(flag, "in use since 1; seen 1; x\n").unwrap();
    assert_eq!(holders(), 1);
}

#[test]
fn switch_force_whose_disk_is_pulled_while_it_stops_a_build_ends_no_volume() {
    // Also when another build, not covered by the token, starts meanwhile:
    // there is nothing left to ask about.
    for another in [false, true] {
        let (w, paths) = set_up();
        let sys = FakeSys::new(&w.home(), Steps::none());
        let (_, external) = local_with_cargo(&paths, &sys);
        let mount = external.parent().unwrap().to_path_buf();
        let fs = crate::testutil::Pulled {
            mount: mount.clone(),
            at_write: None.into(),
        };
        sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
        let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
        let token = field(result(&ask), "token").unwrap();
        // Ends in the grace after its SIGINT, in which the disk goes.
        sys.ends_at
            .borrow_mut()
            .insert(7, Some(crate::sys::Signal::Term));
        *sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |sys| {
            std::fs::remove_dir_all(&mount).unwrap();
            if another {
                sys.run_proc(11, 1, "/Users/me/.cargo/bin/cargo");
            }
        })));
        let out = w.run_in(&confirmed_switch(token), &fs, &sys, &|_| ());
        let reply = result(&out);
        assert_eq!(out.exit_code, 1);
        assert_eq!(field(reply, "outcome"), Some("refused"), "{out:?}");
        assert_eq!(field(reply, "code"), Some("no_volume"), "{out:?}");
        let text = field(reply, "text").unwrap();
        assert!(text.starts_with("not switched: the devcache disk is no longer mounted"));
        assert!(tokens(&paths).is_empty(), "{:?}", tokens(&paths));
        assert_eq!(
            std::fs::read_link(paths.link()).unwrap(),
            paths.local_target()
        );
        let action = last_action(&paths);
        assert_eq!(field(&action, "outcome"), Some("refused"));
        let kept = field(&action, "text").unwrap().trim_end_matches('…');
        assert!(text.starts_with(kept), "{kept}");
        let events = crate::events::Events::load(&RealFs, &paths);
        assert!(events.events.is_empty(), "{:?}", events.events);
        assert!(events.stopped.is_some());
    }
}

#[test]
fn a_missing_disk_and_the_older_one_to_eject_are_both_told_by_switch_force() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (_, external) = local_with_cargo(&paths, &sys);
    // The link is still on a disk set up before, attached too.
    let old = paths.volumes_dir().join("old/dev-cache");
    std::fs::create_dir_all(&old).unwrap();
    RealFs.replace_symlink(&old, &paths.link()).unwrap();
    std::fs::write(paths.service_stopped(), "{\"program\":\"/a/dev-cache\"}").unwrap();
    let _ = std::fs::remove_file(paths.agent_plist());
    // Pulled once the action's start is recorded.
    let fs = crate::testutil::Pulled {
        mount: external.parent().unwrap().to_path_buf(),
        at_write: Some(paths.adapter_state_file()).into(),
    };
    let (token, _) = token::issue(&ctx_of(&paths, &fs, &sys), "switch-force", &[]).unwrap();
    let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(field(reply, "code"), Some("no_volume"), "{out:?}");
    let text = field(reply, "text").unwrap();
    // Both whole in the text, which is short; the rest in a `log` line.
    assert_eq!(
        text,
        "not switched: the devcache disk is no longer mounted; ~/dev-cache stays on the old disk: \
         run Repair (`dev-cache doctor --fix`) before unplugging it"
    );
    assert_eq!(field(&last_action(&paths), "text"), Some(text));
    let logs = logs(&out);
    assert!(
        matches!(logs[..], [l] if l.starts_with("not switched: the devcache disk is no longer \
                                                mounted (create ")
            && l.ends_with("volumes/old/dev-cache")),
        "{logs:?}"
    );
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
    // Behind any other run, the LaunchAgent's say, it waits, then goes on.
    let (w, paths) = set_up();
    held_by(&paths, &["agent"]);
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let sys = FakeSys::new(&w.home(), Steps::none());
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&SWITCH, &RealFs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
        if let Some(lock) = lock.borrow_mut().take() {
            lock.unlock().unwrap();
        }
    });
    assert!(
        field(&told.borrow()[0], "text")
            .unwrap()
            .starts_with("Waiting for another dev-cache run: "),
        "{told:?}"
    );
    assert_eq!(field(result(&out), "code"), Some("no_volume"), "{out:?}");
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

const PRUNE: [&str; 5] = ["run", "prune-local", "--json", "--contract", "1"];

/// `run prune-local --confirm <token>`.
fn confirmed_prune(token: &str) -> [&str; 7] {
    [
        "run",
        "prune-local",
        "--confirm",
        token,
        "--json",
        "--contract",
        "1",
    ]
}

/// A file in Cargo's and Go's local folders; the local folder.
fn with_local_tools(paths: &Paths) -> PathBuf {
    let local = paths.local_target();
    std::fs::create_dir_all(local.join("cargo-build/ab/cdef")).unwrap();
    std::fs::write(local.join("cargo-build/ab/cdef/lib.rlib"), vec![2; 50_000]).unwrap();
    std::fs::create_dir_all(local.join("go-build/00")).unwrap();
    std::fs::write(local.join("go-build/00/a"), vec![1; 10_000]).unwrap();
    local
}

/// The text of each `log` line.
fn logs(out: &Output) -> Vec<&str> {
    out.lines
        .iter()
        .filter(|l| field(l, "type") == Some("log"))
        .filter_map(|l| field(l, "text"))
        .collect()
}

fn last_action(paths: &Paths) -> Json {
    state_doc(paths).get("last_action").unwrap().clone()
}

/// [`crate::testutil::Mounted`], whose removals under `under` fail for a
/// file named `fail`, or, with `cancel`, are followed by a cancel.
/// A `prune-local` token for `tools`, bound to the link as it is.
fn prune_token(ctx: &Ctx<'_>, tools: &[&str]) -> String {
    let link = run::prune_local::link_seen(ctx).unwrap();
    run::prune_local::issue(ctx, tools, &link).unwrap().0
}

/// Moves the link to the local folder and back, once, as the size walk
/// looks at the tool folder `at`.
struct FlipsWhileMeasured<'a> {
    inner: crate::testutil::Mounted,
    paths: &'a Paths,
    at: PathBuf,
    back: PathBuf,
    flipped: std::cell::Cell<bool>,
}

impl Fs for FlipsWhileMeasured<'_> {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.inner.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.inner.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        if path == self.at && !self.flipped.replace(true) {
            let link = self.paths.link();
            self.inner
                .replace_symlink(&self.paths.local_target(), &link)?;
            self.inner.replace_symlink(&self.back, &link)?;
        }
        self.inner.symlink_metadata(path)
    }
}

struct Hooked<'a> {
    inner: crate::testutil::Mounted,
    sys: &'a FakeSys,
    under: PathBuf,
    cancel: bool,
    fail: Option<&'a str>,
}

impl Hooked<'_> {
    fn removing(&self, path: &Path, remove: impl FnOnce() -> io::Result<()>) -> io::Result<()> {
        if !path.starts_with(&self.under) {
            return remove();
        }
        if self.fail.is_some_and(|name| path.ends_with(name)) {
            return Err(io::Error::other("refused"));
        }
        remove()?;
        if self.cancel && self.sys.cancel_from.get().is_none() {
            self.sys
                .cancel_from
                .set(Some(self.sys.cancel_looks.get() + 1));
        }
        Ok(())
    }
}

impl Fs for Hooked<'_> {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.inner.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.inner.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.inner.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.removing(path, || self.inner.remove_file(path))
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.removing(path, || self.inner.remove_dir_all(path))
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.inner.symlink_metadata(path)
    }
}

#[test]
fn prune_local_asks_with_the_sizes_then_empties_the_folders_its_token_names() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    std::fs::write(local.join("notes.txt"), "x").unwrap();
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let reply = result(&ask);
    assert_eq!(ask.exit_code, 0);
    assert_eq!(
        field(reply, "outcome"),
        Some("needs_confirmation"),
        "{ask:?}"
    );
    let text = field(reply, "text").unwrap();
    assert!(text.starts_with("Delete "), "{text}");
    assert!(
        text.ends_with(&format!(
            "from {} for good? Each tool rebuilds or downloads what it misses.",
            local.display()
        )),
        "{text}"
    );
    assert_eq!(reply.get("holders"), Some(&Json::Arr(Vec::new())));
    let sizes = logs(&ask);
    assert_eq!(sizes.len(), 3, "{sizes:?}");
    assert!(sizes[0].starts_with("cargo-build: ") && sizes[0].ends_with(" KiB"));
    assert!(sizes[1].starts_with("go-build: "), "{sizes:?}");
    assert_eq!(
        sizes[2],
        format!(
            "left alone: {}: not a tool's folder",
            local.join("notes.txt").display()
        )
    );
    // Asking deleted nothing, and wrote nothing.
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    assert_eq!(
        std::fs::read_to_string(paths.adapter_state_file()).unwrap(),
        PREVIOUS_STATE
    );
    // A tool's folder that appears after the question is not on its list.
    std::fs::create_dir_all(local.join("uv")).unwrap();
    std::fs::write(local.join("uv/x"), "x").unwrap();
    let token = field(reply, "token").unwrap();
    let out = w.run_in(&confirmed_prune(token), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some("done"), "{out:?}");
    assert!(
        field(reply, "text")
            .unwrap()
            .ends_with("; the tool folders stay")
    );
    let freed = logs(&out);
    assert!(
        freed[0].starts_with("cargo-build: ") && freed[0].ends_with(" freed"),
        "{freed:?}"
    );
    assert!(!local.join("cargo-build/ab").exists());
    assert!(!local.join("go-build/00").exists());
    assert!(local.join("cargo-build").is_dir());
    assert!(local.join("uv/x").exists());
    let action = last_action(&paths);
    assert_eq!(field(&action, "id"), Some("prune-local"));
    assert_eq!(field(&action, "outcome"), Some("done"));
    assert!(tokens(&paths).is_empty(), "{:?}", tokens(&paths));
}

#[test]
fn prune_local_off_the_disk_is_refused_and_records_nothing() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    let out = w.run_in(&PRUNE, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(result(&out), "code"), Some("no_volume"), "{out:?}");
    let (fs, _) = local_with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let ctx = ctx_of(&paths, &fs, &sys);
    let token = prune_token(&ctx, &["cargo-build"]);
    for args in [&PRUNE[..], &confirmed_prune(&token)[..]] {
        let out = w.run_in(args, &fs, &sys, &|_| ());
        let reply = result(&out);
        assert_eq!(field(reply, "outcome"), Some("refused"), "{out:?}");
        assert_eq!(field(reply, "code"), Some("off_volume"));
        assert!(
            field(reply, "text")
                .unwrap()
                .starts_with("The caches are not on the devcache disk: ~/dev-cache points to ")
        );
    }
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    assert!(tokens(&paths).is_empty(), "{:?}", tokens(&paths));
    assert_eq!(
        std::fs::read_to_string(paths.adapter_state_file()).unwrap(),
        PREVIOUS_STATE
    );
}

#[test]
fn prune_local_is_held_by_what_works_in_the_local_folder_and_stops_none() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    sys.run_proc(40, 1, "/usr/bin/vim");
    let vim = Proc {
        pid: 40,
        name: "vim".into(),
    };
    sys.open
        .borrow_mut()
        .push((local.join("go-build/00/a"), vim));
    // Cargo started long before the link last moved.
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    let out = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(reply, "code"), Some("held"), "{out:?}");
    let text = field(reply, "text").unwrap();
    assert!(text.starts_with("not pruned: vim (40)"), "{text}");
    let told = told_holders(&out.lines[0]);
    assert_eq!(told, [(40, "write".to_owned()), (7, "running".to_owned())]);
    let holders = reply.get("holders").unwrap().as_array().unwrap();
    assert!(
        holders
            .iter()
            .all(|h| h.get("stoppable") == Some(&Json::Bool(false))),
        "{holders:?}"
    );
    assert!(tokens(&paths).is_empty(), "{:?}", tokens(&paths));
    // Without a list of open files, nothing is asked.
    *sys.open_error.borrow_mut() = Some("lsof: status 1".into());
    let out = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some("failed"), "{out:?}");
    assert!(field(reply, "text").unwrap().contains("(lsof: status 1)"));
    assert!(local.join("go-build/00/a").exists());
    assert!(sys.signals.borrow().is_empty());
}

#[test]
fn a_cancel_while_prune_local_looks_for_holders_names_none() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    sys.run_proc(40, 1, "/usr/bin/vim");
    let vim = Proc {
        pid: 40,
        name: "vim".into(),
    };
    sys.open
        .borrow_mut()
        .push((local.join("go-build/00/a"), vim));
    let out = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "code"), Some("held"), "{out:?}");
    // Its last look comes once `lsof` and `ps` found them: cancelled there.
    sys.cancel_from.set(Some(sys.cancel_looks.replace(0)));
    let lsof_runs = sys.lsof_runs.replace(0);
    let out = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(out.exit_code, 130);
    assert_eq!(field(reply, "outcome"), Some("cancelled"), "{out:?}");
    assert!(reply.get("holders").is_none(), "{reply:?}");
    // The `lsof` that found them, and none to name them.
    assert_eq!(sys.lsof_runs.get(), lsof_runs - 1);
}

#[test]
fn a_confirmed_prune_local_cancelled_while_it_looks_names_none_and_records_it() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let ctx = ctx_of(&paths, &fs, &sys);
    let tools = ["cargo-build", "go-build"];
    let first = prune_token(&ctx, &tools);
    let second = prune_token(&ctx, &tools);
    sys.run_proc(40, 1, "/usr/bin/vim");
    let vim = Proc {
        pid: 40,
        name: "vim".into(),
    };
    sys.open
        .borrow_mut()
        .push((local.join("go-build/00/a"), vim));
    sys.cancel_looks.set(0);
    let out = w.run_in(&confirmed_prune(&first), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "code"), Some("held"), "{out:?}");
    // Its last look comes once `lsof` and `ps` found them: cancelled there.
    sys.cancel_from.set(Some(sys.cancel_looks.replace(0)));
    let lsof_runs = sys.lsof_runs.replace(0);
    let out = w.run_in(&confirmed_prune(&second), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(out.exit_code, 130, "{out:?}");
    assert_eq!(field(reply, "outcome"), Some("cancelled"));
    assert!(
        !out.lines
            .iter()
            .any(|l| field(l, "type") == Some("holders")),
        "{out:?}"
    );
    assert_eq!(sys.lsof_runs.get(), lsof_runs - 1);
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    assert_eq!(field(&last_action(&paths), "outcome"), Some("cancelled"));
}

#[test]
fn prune_local_looks_again_once_confirmed() {
    use crate::sys::Proc;
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    sys.run_proc(40, 1, "/usr/bin/vim");
    let vim = Proc {
        pid: 40,
        name: "vim".into(),
    };
    sys.open
        .borrow_mut()
        .push((local.join("go-build/00/a"), vim));
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(field(reply, "code"), Some("held"), "{out:?}");
    assert_eq!(told_holders(&out.lines[0]), [(40, "write".to_owned())]);
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    let action = last_action(&paths);
    assert_eq!(field(&action, "id"), Some("prune-local"));
    assert_eq!(field(&action, "outcome"), Some("refused"));
}

#[test]
fn prune_local_asks_without_the_lock_and_deletes_only_behind_a_run_not_an_eject() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    held_by(
        &paths,
        &["adapter", "run", "eject", "--json", "--contract", "1"],
    );
    let lock = flock(&paths);
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    assert_eq!(
        field(result(&ask), "outcome"),
        Some("needs_confirmation"),
        "{ask:?}"
    );
    let token = field(result(&ask), "token").unwrap();
    let out = w.run_in(&confirmed_prune(token), &fs, &sys, &|_| ());
    assert_eq!(out.exit_code, 75, "{out:?}");
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    drop(lock);
    // Behind any other run, the LaunchAgent's say, it waits, then deletes.
    // Freed once it says so: the fake clock its waits move would outrun the
    // token's two minutes in a few real milliseconds.
    held_by(&paths, &["agent"]);
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let ctx = ctx_of(&paths, &fs, &sys);
    let token = prune_token(&ctx, &["cargo-build"]);
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
        if let Some(lock) = lock.borrow_mut().take() {
            lock.unlock().unwrap();
        }
    });
    assert!(
        field(&told.borrow()[0], "text")
            .unwrap()
            .starts_with("Waiting for another dev-cache run: "),
        "{told:?}"
    );
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    assert!(!local.join("cargo-build/ab/cdef/lib.rlib").exists());
}

#[test]
fn prune_local_asks_again_for_a_token_expired_waiting_or_of_another_action() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    let expires_at = result(&ask).get("expires_at").unwrap().as_i64().unwrap();
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| {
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
    let ctx = ctx_of(&paths, &fs, &sys);
    let (eject_token, _) = token::issue(&ctx, "eject-force", &[]).unwrap();
    let out = w.run_in(&confirmed_prune(&eject_token), &fs, &sys, &|_| ());
    assert_eq!(
        field(result(&out), "outcome"),
        Some("needs_confirmation"),
        "{out:?}"
    );
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
}

#[test]
fn prune_local_confirms_after_a_switch_that_left_the_link_on_the_disk() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    // The LaunchAgent runs every minute, within each token's two minutes.
    let ctx = ctx_of(&paths, &fs, &sys);
    crate::switch::run(&ctx, std::time::Duration::ZERO).unwrap();
    assert_eq!(std::fs::read_link(paths.link()).unwrap(), external);
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    assert!(!local.join("cargo-build/ab/cdef/lib.rlib").exists());
}

#[test]
fn prune_local_asks_again_once_the_link_moved_since_the_question() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    // Ejected and attached again within the two minutes, even in the same
    // second: what was written to the local folder meanwhile was not shown.
    let ctx = ctx_of(&paths, &fs, &sys);
    crate::switch::flip(&ctx, &paths.local_target()).unwrap();
    crate::switch::flip(&ctx, &external).unwrap();
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    assert_eq!(
        field(result(&out), "outcome"),
        Some("needs_confirmation"),
        "{out:?}"
    );
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    // Its new token, with the link where it was, deletes.
    let token = field(result(&out), "token").unwrap().to_owned();
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    assert!(!local.join("cargo-build/ab/cdef/lib.rlib").exists());
}

#[test]
fn a_prune_local_token_binds_the_link_as_it_was_before_the_sizes() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (inner, external) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let fs = FlipsWhileMeasured {
        inner,
        paths: &paths,
        at: local.join("cargo-build"),
        back: external,
        flipped: std::cell::Cell::new(false),
    };
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    assert!(fs.flipped.get());
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    assert_eq!(
        field(result(&out), "outcome"),
        Some("needs_confirmation"),
        "{out:?}"
    );
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
}

#[test]
fn a_cancelled_prune_local_keeps_what_it_deleted_and_records_its_end() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (mounted, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let fs = Hooked {
        inner: mounted,
        sys: &sys,
        under: local.clone(),
        cancel: true,
        fail: None,
    };
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(out.exit_code, 130);
    assert_eq!(field(reply, "outcome"), Some("cancelled"), "{out:?}");
    assert_eq!(
        field(reply, "text").map(str::to_owned),
        Some(format!(
            "Cancelled: 0 B freed in {}; what was not deleted stays",
            local.display()
        ))
    );
    assert!(!local.join("cargo-build/ab/cdef/lib.rlib").exists());
    assert!(local.join("go-build/00/a").exists());
    let action = last_action(&paths);
    assert_eq!(field(&action, "id"), Some("prune-local"));
    assert_eq!(field(&action, "outcome"), Some("cancelled"));
}

#[test]
fn a_file_prune_local_cannot_remove_ends_it_failed_naming_how_many() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (mounted, _) = with_cargo(&paths, &sys);
    let local = with_local_tools(&paths);
    let fs = Hooked {
        inner: mounted,
        sys: &sys,
        under: local.clone(),
        cancel: false,
        fail: Some("lib.rlib"),
    };
    let ask = w.run_in(&PRUNE, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    let out = w.run_in(&confirmed_prune(&token), &fs, &sys, &|_| ());
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some("failed"), "{out:?}");
    let text = field(reply, "text").unwrap();
    assert!(
        text.contains(&format!(
            ", but 1 item could not be deleted, as {}: refused",
            local.join("cargo-build/ab/cdef/lib.rlib").display()
        )),
        "{text}"
    );
    assert!(!local.join("go-build/00").exists());
    let action = last_action(&paths);
    assert_eq!(field(&action, "outcome"), Some("failed"));
}

#[test]
fn switch_force_with_the_service_stopped_says_to_eject_before_unplugging() {
    let advice = "~/dev-cache stays on the devcache disk: run `dev-cache eject` before \
                  unplugging it";
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = local_with_cargo(&paths, &sys);
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    std::fs::write(paths.service_stopped(), "{\"program\":\"/a/dev-cache\"}").unwrap();
    let _ = std::fs::remove_file(paths.agent_plist());
    let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    // The caches are still on this Mac: nothing to eject.
    assert!(!field(result(&ask), "text").unwrap().contains(advice));
    let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    assert_eq!(std::fs::read_link(paths.link()).unwrap(), external);
    assert!(
        field(result(&out), "text").unwrap().starts_with(advice),
        "{out:?}"
    );
    let doc = state_doc(&paths);
    let recorded = field(doc.get("last_action").unwrap(), "text").unwrap();
    // First: the text is cut, and what it stopped can be long.
    assert!(recorded.starts_with(advice), "{recorded}");
    // Asked again, with nothing left to move.
    let again = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    assert_eq!(field(result(&again), "outcome"), Some("done"), "{again:?}");
    assert!(
        field(result(&again), "text").unwrap().starts_with(advice),
        "{again:?}"
    );
}

/// A disk that takes no dirty flag, for a switch that fails right before
/// it moves the link.
struct NoFlag(crate::testutil::Mounted);

impl Fs for NoFlag {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        if path.ends_with(paths::DIRTY_NAME) {
            return Err(io::Error::other(format!(
                "{}the disk is full",
                "a long reason, ".repeat(20)
            )));
        }
        self.0.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.0.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.0.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.0.remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.0.symlink_metadata(path)
    }
}

#[test]
fn a_long_error_of_switch_force_and_what_to_do_before_unplugging_both_fit() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = local_with_cargo(&paths, &sys);
    let fs = NoFlag(fs);
    // The link is still on a disk set up before, attached too.
    let old = paths.volumes_dir().join("old/dev-cache");
    std::fs::create_dir_all(&old).unwrap();
    RealFs.replace_symlink(&old, &paths.link()).unwrap();
    std::fs::write(paths.service_stopped(), "{\"program\":\"/a/dev-cache\"}").unwrap();
    let _ = std::fs::remove_file(paths.agent_plist());
    let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("failed"), "{out:?}");
    assert_eq!(std::fs::read_link(paths.link()).unwrap(), old);
    let text = field(result(&out), "text").unwrap();
    let end = "the disk is full; ~/dev-cache stays on the old disk: run Repair (`dev-cache \
               doctor --fix`) before unplugging it";
    assert!(text.starts_with('…') && text.ends_with(end), "{text}");
    assert!(text.chars().count() <= 200, "{text}");
    // All of the error, once.
    let logs: Vec<&str> = out
        .lines
        .iter()
        .filter(|l| field(l, "type") == Some("log"))
        .filter_map(|l| field(l, "text"))
        .collect();
    assert!(
        matches!(logs[..], [l] if l.starts_with("write ") && l.ends_with("the disk is full")),
        "{logs:?}"
    );
    let doc = state_doc(&paths);
    let recorded = field(doc.get("last_action").unwrap(), "text");
    assert_eq!(recorded, Some(text));
}

/// The volume attached, set up, with the link local and a recovery owed.
fn owed(paths: &Paths, sys: &FakeSys) -> crate::testutil::Mounted {
    let (fs, _) = local_with_cargo(paths, sys);
    let mount = paths.volumes_dir().join("devcache");
    std::fs::write(crate::switch::dirty_flag(&mount), "dirty\n").unwrap();
    fs
}

fn switched(ctx: &Ctx<'_>) -> crate::error::Result<crate::switch::Switch> {
    let _lock = crate::lock::acquire(&ctx.paths, ctx.sys, std::time::Duration::ZERO).unwrap();
    let state = State::load(ctx.fs, &ctx.paths).unwrap().unwrap();
    crate::switch::run_for_agent(ctx, &state)
}

/// The line of the state file, and whether it offers an eject.
fn line_and_eject(paths: &Paths) -> (String, bool) {
    let doc = state_doc(paths);
    let line = field(doc.get("status").unwrap(), "line")
        .unwrap()
        .to_owned();
    let actions = doc.get("actions").unwrap().as_array().unwrap().to_vec();
    let eject = actions
        .iter()
        .find(|a| field(a, "id") == Some("eject"))
        .unwrap();
    (line, eject.get("enabled") == Some(&Json::Bool(true)))
}

#[test]
fn agent_watch_offers_an_eject_from_the_start_of_a_recovery() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let fs = owed(&paths, &sys);
    let ctx = ctx_of(&paths, &fs, &sys);
    // As the run that noticed the pull left it.
    let mut ev = crate::events::Events::load(&RealFs, &paths);
    ev.situation = Some("absent".into());
    ev.save(&RealFs, &paths).unwrap();
    state::write(&ctx, &state::Update::default());
    assert_eq!(
        line_and_eject(&paths),
        ("Caches: local — disk not attached".into(), false)
    );
    // A disk that did not answer since, and does now.
    ev.hang = Some(crate::events::Hang {
        since: 1,
        mount: paths.volumes_dir().join("devcache"),
        probe: crate::sys::Probe {
            pid: 99,
            started: 1,
        },
        left_volume: false,
    });
    ev.save(&RealFs, &paths).unwrap();
    let during = std::rc::Rc::new(std::cell::RefCell::new(None));
    let (seen, at) = (during.clone(), paths.clone());
    *sys.on_verify.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
        *seen.borrow_mut() = Some(line_and_eject(&at));
        let mut ev = crate::events::Events::load(&RealFs, &at);
        ev.hang = None;
        ev.save(&RealFs, &at).unwrap();
        std::fs::create_dir_all(at.eject_wanted_dir()).unwrap();
        std::fs::write(at.eject_wanted_dir().join("10-0"), "").unwrap();
    })));
    assert!(switched(&ctx).unwrap_err().is_for_eject());
    assert_eq!(
        during.borrow_mut().take(),
        Some(("Caches: local — checking the disk".into(), true))
    );
    // An eject refused after that can be tried again.
    assert_eq!(
        line_and_eject(&paths),
        ("Caches: local — disk to be checked".into(), true)
    );
}

#[test]
fn no_recovery_begins_between_the_question_of_eject_force_and_its_answer() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let fs = owed(&paths, &sys);
    let ctx = ctx_of(&paths, &fs, &sys);
    let ask = w.run_in(&ASK, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    assert!(switched(&ctx).unwrap_err().is_for_eject());
    let confirmed = [
        "run",
        "eject-force",
        "--confirm",
        &token,
        "--json",
        "--contract",
        "1",
    ];
    let out = w.run_in(&confirmed, &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
    let wishes = std::fs::read_dir(paths.eject_wanted_dir()).unwrap().count();
    assert_eq!(wishes, 0);
    // Unanswered, the question holds a recovery up for as long as its
    // token is good.
    w.run_in(&ASK, &fs, &sys, &|_| ());
    assert!(switched(&ctx).unwrap_err().is_for_eject());
    sys.now
        .set(sys.now.get() + std::time::Duration::from_secs(120));
    assert!(switched(&ctx).unwrap().recovery.is_some());
}

#[test]
fn a_switch_force_whose_recovery_an_eject_stops_is_cancelled_not_failed() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let fs = owed(&paths, &sys);
    let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
    let token = field(result(&ask), "token").unwrap().to_owned();
    let dir = paths.eject_wanted_dir();
    let at = paths.clone();
    *sys.on_verify.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |_| {
        // Under way, not over.
        assert_eq!(last_action(&at).get("ended_at"), None);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("10-0"), "").unwrap();
    })));
    let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"), "{out:?}");
    assert_eq!(field(&last_action(&paths), "outcome"), Some("cancelled"));
}

#[test]
fn an_eject_that_waits_keeps_a_switch_force_from_stopping_anything_a_question_does_not() {
    for (wish, outcome, signals) in [("10-0", "cancelled", 0), ("until", "done", 1)] {
        let (w, paths) = set_up();
        let sys = FakeSys::new(&w.home(), Steps::none());
        let fs = owed(&paths, &sys);
        sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
        let ask = w.run_in(&SWITCH, &fs, &sys, &|_| ());
        let token = field(result(&ask), "token").unwrap().to_owned();
        let until = crate::events::secs(sys.now.get()) + 60;
        let name = wish.replace("until", &format!("until-{until}"));
        std::fs::create_dir_all(paths.eject_wanted_dir()).unwrap();
        std::fs::write(paths.eject_wanted_dir().join(name), "").unwrap();
        let out = w.run_in(&confirmed_switch(&token), &fs, &sys, &|_| ());
        assert_eq!(field(result(&out), "outcome"), Some(outcome), "{out:?}");
        assert_eq!(sys.signals.borrow().len(), signals, "{wish}");
    }
}
