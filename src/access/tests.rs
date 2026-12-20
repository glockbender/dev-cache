use super::*;
use crate::state::State as Setup;
use crate::sys::ProcInfo;
use crate::testutil::{CERT, FakeSys, Steps, TempDir, test_paths};
use std::cell::Cell;
use std::os::unix::fs::PermissionsExt as _;

fn ctx<'a>(paths: &Paths, sys: &'a FakeSys) -> Ctx<'a> {
    Ctx {
        paths: paths.clone(),
        fs: &RealFs,
        sys,
        exe: PathBuf::from("/a/dev-cache"),
    }
}

fn set_up(ctx: &Ctx<'_>) {
    ctx.save(&Setup::new("devcache".to_owned())).unwrap();
}

fn recorded(ctx: &Ctx<'_>, state: State, certificate: Option<&str>, changed_at: i64) {
    Record {
        state,
        certificate: certificate.map(str::to_owned),
        changed_at: Some(changed_at),
    }
    .save(ctx.fs, &ctx.paths)
    .unwrap();
}

/// The job, once started, writes `outcome` and `text` as the probe would.
fn job_answers(sys: &FakeSys, paths: &Paths, outcome: &str, text: &str) {
    let [_, result, _] = paths.access_probe_files();
    let json = Json::obj([("outcome", Json::str(outcome)), ("text", Json::str(text))]);
    *sys.job_writes.borrow_mut() = Some((result, json.to_line()));
}

fn no_probe_files(paths: &Paths) {
    for file in paths.access_probe_files() {
        assert!(!file.exists(), "{} is left", file.display());
    }
}

fn never() {
    panic!("told that it waits");
}

#[test]
fn without_a_record_every_switch_may_reach_the_volume() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    // No record, no `codesign`: an install from before grants.
    *sys.certificate.borrow_mut() = Err("codesign ran".to_owned());
    assert_eq!(closed(&ctx(&paths, &sys)), None);
}

#[test]
fn a_grant_opens_the_gate_only_for_the_certificate_it_names() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    recorded(&ctx, State::Granted, Some(CERT), 5);
    assert_eq!(closed(&ctx), None);
    // Hex in any case: Agent Watch writes capitals, codesign small letters.
    recorded(&ctx, State::Granted, Some(&CERT.to_ascii_lowercase()), 5);
    assert_eq!(closed(&ctx), None);
    recorded(&ctx, State::Granted, Some("0000"), 5);
    assert!(closed(&ctx).unwrap().contains("another certificate"));
    recorded(&ctx, State::Granted, None, 5);
    assert!(closed(&ctx).unwrap().contains("another certificate"));
    // Ad hoc then and now: nothing to tell them apart by.
    *sys.certificate.borrow_mut() = Ok(None);
    assert_eq!(closed(&ctx), None);
    *sys.certificate.borrow_mut() = Err("codesign failed".to_owned());
    assert!(closed(&ctx).unwrap().contains("codesign failed"));
    *sys.certificate.borrow_mut() = Ok(Some(CERT.to_owned()));
    recorded(&ctx, State::Denied, Some(CERT), 5);
    assert!(closed(&ctx).unwrap().contains("denied"));
    recorded(&ctx, State::Needed, None, 5);
    assert!(closed(&ctx).unwrap().contains("not been granted"));
}

#[test]
fn a_record_that_cannot_be_read_counts_as_needed() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    for text in [
        "not json",
        r#"{"version": 2, "state": "granted", "certificate_sha1": null}"#,
        r#"{"version": 1, "state": "maybe"}"#,
    ] {
        std::fs::write(paths.access_file(), text).unwrap();
        assert_eq!(
            Record::load(ctx.fs, &paths),
            Some(Record {
                state: State::Needed,
                certificate: None,
                changed_at: None,
            }),
            "{text}"
        );
        assert!(closed(&ctx).is_some(), "{text}");
    }
    let json = Record::load(ctx.fs, &paths).unwrap().to_json(Some(9));
    assert_eq!(json.get("changed_at"), Some(&Json::Null));
    assert_eq!(json.get("not_answering_since"), Some(&Json::Int(9)));
}

#[test]
fn a_sandbox_records_access_at_once_without_a_job() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    assert_eq!(grant(&ctx, true, &never).unwrap(), Outcome::Granted);
    assert!(sys.jobs.borrow().is_empty());
    let record = Record::load(ctx.fs, &paths).unwrap();
    assert_eq!(record.state, State::Granted);
    assert_eq!(record.certificate.as_deref(), Some(CERT));
    assert_eq!(record.changed_at, Some(events::secs(sys.now.get())));
    // Agent Watch's state file carries it at once.
    let doc = Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap();
    let access = doc.get("access").unwrap();
    assert_eq!(access.get("state").and_then(Json::as_str), Some("granted"));
    assert_eq!(
        access.get("certificate_sha1").and_then(Json::as_str),
        Some(CERT)
    );
}

#[test]
fn what_the_probe_job_finds_is_recorded_and_the_job_removed() {
    for (found, outcome, state) in [
        ("granted", Outcome::Granted, State::Granted),
        ("denied", Outcome::Denied, State::Denied),
    ] {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = ctx(&paths, &sys);
        set_up(&ctx);
        job_answers(&sys, &paths, found, "it answered");
        assert_eq!(grant(&ctx, false, &never).unwrap(), outcome, "{found}");
        // The job runs this program, as launchd runs the LaunchAgent.
        let jobs = sys.jobs.borrow();
        assert_eq!(jobs.len(), 1);
        let [_, result, _] = paths.access_probe_files();
        for arg in [
            "/a/dev-cache".to_owned(),
            PROBE_ARG.to_owned(),
            paths.volumes_dir().display().to_string(),
            "devcache".to_owned(),
            result.display().to_string(),
            format!("<string>{AGENT_LABEL}.access-probe</string>"),
        ] {
            assert!(jobs[0].contains(&arg), "{arg} in {}", jobs[0]);
        }
        assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
        no_probe_files(&paths);
        let record = Record::load(ctx.fs, &paths).unwrap();
        assert_eq!(record.state, state, "{found}");
        assert_eq!(record.certificate.as_deref(), Some(CERT));
        // The LaunchAgent goes to the volume, or off it, at once.
        assert_eq!(sys.kickstarts.get(), 1, "{found}");
    }
}

#[test]
fn no_volume_or_a_failure_records_nothing() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    job_answers(&sys, &paths, "no_volume", "none");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::NoVolume);
    job_answers(
        &sys,
        &paths,
        "failed",
        "cannot read /Volumes/devcache: I/O error",
    );
    let err = grant(&ctx, false, &never).unwrap_err();
    assert!(err.message().contains("I/O error"), "{err:?}");
    assert_eq!(sys.jobs_stopped.borrow().len(), 2);
    no_probe_files(&paths);
    assert_eq!(Record::load(ctx.fs, &paths), None);
    assert_eq!(sys.kickstarts.get(), 0);
}

#[test]
fn nobody_answering_is_given_up_after_five_minutes() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    // What a job left before is no answer: it may be another volume's.
    let [_, result, _] = paths.access_probe_files();
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    std::fs::write(&result, r#"{"outcome": "granted", "text": ""}"#).unwrap();
    let start = sys.now.get();
    let told = Cell::new(0);
    let waiting = || told.set(told.get() + 1);
    assert_eq!(grant(&ctx, false, &waiting).unwrap(), Outcome::Unanswered);
    // Told once, after the moment a granted access takes.
    assert_eq!(told.get(), 1);
    let waited = sys.now.get().duration_since(start).unwrap();
    assert!(
        waited >= WAIT && waited < WAIT + Duration::from_secs(1),
        "{waited:?}"
    );
    assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
    no_probe_files(&paths);
    assert_eq!(Record::load(ctx.fs, &paths), None);
    // A LaunchAgent run finds the volume not answering, while the question
    // waits, and leaves it.
    assert_eq!(sys.kickstarts.get(), 1);
}

#[test]
fn a_job_that_launchd_keeps_takes_nothing_from_the_answer() {
    for answered in [true, false] {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = ctx(&paths, &sys);
        set_up(&ctx);
        *sys.job_stop_error.borrow_mut() = Some("launchd still has it".to_owned());
        if answered {
            job_answers(&sys, &paths, "granted", "");
            assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
            assert_eq!(Record::load(ctx.fs, &paths).unwrap().state, State::Granted);
        } else {
            assert_eq!(grant(&ctx, false, &|| ()).unwrap(), Outcome::Unanswered);
        }
        assert_eq!(sys.kickstarts.get(), 1, "{answered}");
        let log = std::fs::read_to_string(paths.log_file()).unwrap();
        assert!(log.contains("grant-access: launchd still has it"), "{log}");
        // Its files stay for the next run, which tells their owner is gone.
        let [plist, _, owner] = paths.access_probe_files();
        assert!(plist.exists() && owner.exists(), "{answered}");
    }
}

#[test]
fn a_job_that_cannot_start_leaves_nothing_behind() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    *sys.job_error.borrow_mut() = Some("bootstrap failed".to_owned());
    let err = grant(&ctx, false, &never).unwrap_err();
    assert!(err.message().contains("bootstrap failed"), "{err:?}");
    assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
    no_probe_files(&paths);
}

#[test]
fn a_grant_access_still_waiting_is_left_alone_and_a_stopped_one_cleaned_up() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    sys.table.borrow_mut().push(ProcInfo {
        pid: 77,
        ppid: 1,
        uid: 501,
        started_at: 1_000_500,
        path: "/a/dev-cache".to_owned(),
    });
    let [plist, result, owner] = paths.access_probe_files();
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    std::fs::write(&plist, "plist").unwrap();
    std::fs::write(&owner, r#"{"pid": 77, "started_at": 1000501}"#).unwrap();
    assert!(!clean(&ctx).unwrap());
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Busy);
    assert!(sys.jobs.borrow().is_empty());
    assert!(sys.jobs_stopped.borrow().is_empty());
    assert!(plist.exists() && owner.exists());
    // A later process with its pid is another one; so is a file that
    // names none.
    for text in [r#"{"pid": 77, "started_at": 1000400}"#, "{}"] {
        std::fs::write(&plist, "plist").unwrap();
        std::fs::write(&result, "{}").unwrap();
        std::fs::write(&owner, text).unwrap();
        assert!(clean(&ctx).unwrap(), "{text}");
        no_probe_files(&paths);
    }
    assert_eq!(sys.jobs_stopped.borrow().len(), 2);
    // Nothing left: nothing to do, and no `launchctl`.
    assert!(clean(&ctx).unwrap());
    assert_eq!(sys.jobs_stopped.borrow().len(), 2);
}

#[test]
fn a_grant_keeps_since_when_access_is_what_it_is() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    // Granted before, for another certificate: still granted, now for this
    // one, since then.
    recorded(&ctx, State::Granted, Some("0000"), 5);
    job_answers(&sys, &paths, "granted", "");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
    let record = Record::load(ctx.fs, &paths).unwrap();
    assert_eq!(record.certificate.as_deref(), Some(CERT));
    assert_eq!(record.changed_at, Some(5));
    job_answers(&sys, &paths, "denied", "");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Denied);
    let record = Record::load(ctx.fs, &paths).unwrap();
    assert_eq!(record.changed_at, Some(events::secs(sys.now.get())));
}

#[test]
fn the_probe_tells_a_denial_from_other_errors() {
    let dir = TempDir::new();
    assert_eq!(found(&[], "devcache").0, "no_volume");
    assert_eq!(found(&[dir.path().to_path_buf()], "devcache").0, "granted");
    // A folder's own permissions give EACCES, not macOS's EPERM.
    let shut = dir.path().join("shut");
    std::fs::create_dir(&shut).unwrap();
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o000)).unwrap();
    let (outcome, text) = found(std::slice::from_ref(&shut), "devcache");
    std::fs::set_permissions(&shut, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(outcome, "failed", "{text}");
    let (outcome, text) = found(&[dir.path().join("missing")], "devcache");
    assert_eq!(outcome, "failed", "{text}");
}

#[test]
fn the_probe_writes_what_it_found() {
    let dir = TempDir::new();
    // A folder with the name is no mount point: no volume.
    std::fs::create_dir(dir.path().join("devcache")).unwrap();
    let result = dir.path().join("result.json");
    answer(dir.path(), "devcache", &result);
    assert_eq!(
        read_result(&RealFs, &result).map(|(o, _)| o).as_deref(),
        Some("no_volume")
    );
    // macOS's Preboot volume is one, and anyone may list it.
    answer(Path::new("/System/Volumes"), "Preboot", &result);
    assert_eq!(
        read_result(&RealFs, &result).map(|(o, _)| o).as_deref(),
        Some("granted")
    );
}
