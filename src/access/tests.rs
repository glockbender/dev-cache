use super::*;
use crate::state::State as Setup;
use crate::sys::JobInfo;
use crate::testutil::{CERT, FakeSys, REQUIREMENT, Steps, TempDir, test_paths};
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

fn recorded(ctx: &Ctx<'_>, state: State, requirement: Option<&str>, changed_at: i64) {
    Record {
        state,
        requirement: requirement.map(str::to_owned),
        certificate: Some(CERT.to_owned()),
        changed_at: Some(changed_at),
    }
    .save(ctx.fs, &ctx.paths)
    .unwrap();
}

/// The job, once started, answers `outcome` and `text` as the probe would.
fn job_answers(sys: &FakeSys, outcome: &str, text: &str) {
    *sys.job_answer.borrow_mut() = Some((outcome.to_owned(), text.to_owned()));
}

fn signed(requirement: Option<&str>) -> Designated {
    Designated {
        requirement: requirement.map(str::to_owned),
        certificate: None,
    }
}

fn ended(runs: u32, last_exit: &str) -> JobInfo {
    JobInfo {
        running: false,
        runs,
        last_exit: last_exit.to_owned(),
    }
}

fn no_probe_files(paths: &Paths) {
    for file in paths.access_probe_files() {
        assert!(!file.exists(), "{} is left", file.display());
    }
}

fn loaded(paths: &Paths) -> Option<Record> {
    Record::load(&RealFs, paths).unwrap()
}

fn closed(gate: Gate) -> String {
    match gate {
        Gate::Closed(why) => why,
        other => panic!("{other:?}"),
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
    *sys.designated.borrow_mut() = Err("codesign ran".to_owned());
    assert_eq!(gate(&ctx(&paths, &sys)), Gate::Open);
}

#[test]
fn a_grant_opens_the_gate_only_for_the_requirement_it_names() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    recorded(&ctx, State::Granted, Some(REQUIREMENT), 5);
    assert_eq!(gate(&ctx), Gate::Open);
    // The requirement counts, not the certificate: a Developer ID one names
    // none, and each ad-hoc build is a program of its own.
    let otherwise = [
        "identifier \"x\" and certificate leaf[subject.OU] = ABCDE12345",
        "cdhash H\"35cf\"",
    ];
    for other in otherwise {
        recorded(&ctx, State::Granted, Some(other), 5);
        assert!(closed(gate(&ctx)).contains("signed otherwise"), "{other}");
    }
    recorded(&ctx, State::Granted, None, 5);
    assert!(closed(gate(&ctx)).contains("/a/dev-cache is signed otherwise"));
    // Not signed then, nor now.
    *sys.designated.borrow_mut() = Ok(signed(None));
    assert_eq!(gate(&ctx), Gate::Open);
    *sys.designated.borrow_mut() = Ok(signed(Some(otherwise[1])));
    recorded(&ctx, State::Granted, Some(otherwise[1]), 5);
    assert_eq!(gate(&ctx), Gate::Open);
    // A `codesign` that fails or hangs tells nothing.
    *sys.designated.borrow_mut() = Err("codesign did not end within 5s".to_owned());
    match gate(&ctx) {
        Gate::Unknown(why) => assert!(why.contains("did not end"), "{why}"),
        other => panic!("{other:?}"),
    }
    // A denial or no grant closes it without asking `codesign`.
    recorded(&ctx, State::Denied, Some(otherwise[1]), 5);
    assert!(closed(gate(&ctx)).contains("denied"));
    recorded(&ctx, State::Needed, None, 5);
    assert!(closed(gate(&ctx)).contains("not been granted"));
}

#[test]
fn a_record_that_cannot_be_read_tells_nothing() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    for (text, says) in [
        ("not json", "not a record"),
        (
            r#"{"version": 2, "state": "granted", "requirement": null}"#,
            "not a record",
        ),
        (
            r#"{"version": 1, "state": "maybe", "requirement": null}"#,
            "not a record",
        ),
        // Written before the requirement was compared: `null` would be a
        // program not signed at all.
        (
            r#"{"version": 1, "state": "granted", "certificate_sha1": null, "changed_at": 1}"#,
            "names no designated requirement",
        ),
    ] {
        std::fs::write(paths.access_file(), text).unwrap();
        let why = Record::load(ctx.fs, &paths).unwrap_err();
        assert!(why.contains(says), "{why}");
        match gate(&ctx) {
            Gate::Unknown(why) => assert!(why.contains("access.json"), "{why}"),
            other => panic!("{text}: {other:?}"),
        }
        // Agent Watch is shown it as needed: a grant-access writes it anew.
        let shown = Record::shown(ctx.fs, &paths).unwrap();
        assert_eq!(shown.state, State::Needed, "{text}");
        let json = shown.to_json(Some(9));
        // No requirement Agent Watch could take for one granted.
        assert_eq!(json.get("requirement"), Some(&Json::Null));
        assert_eq!(json.get("changed_at"), Some(&Json::Null));
        assert_eq!(json.get("not_answering_since"), Some(&Json::Int(9)));
    }
    // Nor does one that cannot be read at all.
    std::fs::remove_file(paths.access_file()).unwrap();
    std::fs::create_dir(paths.access_file()).unwrap();
    match gate(&ctx) {
        Gate::Unknown(why) => assert!(why.contains("access.json: Is a directory"), "{why}"),
        other => panic!("{other:?}"),
    }
    assert_eq!(Record::shown(ctx.fs, &paths).unwrap().state, State::Needed);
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
    let record = loaded(&paths).unwrap();
    assert_eq!(record.state, State::Granted);
    assert_eq!(record.requirement.as_deref(), Some(REQUIREMENT));
    assert_eq!(record.certificate.as_deref(), Some(CERT));
    assert_eq!(record.changed_at, Some(events::secs(sys.now.get())));
    // Agent Watch's state file carries it at once.
    let doc = Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap();
    let access = doc.get("access").unwrap();
    assert_eq!(access.get("state").and_then(Json::as_str), Some("granted"));
    assert_eq!(
        access.get("requirement").and_then(Json::as_str),
        Some(REQUIREMENT)
    );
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
        job_answers(&sys, found, "it answered");
        assert_eq!(grant(&ctx, false, &never).unwrap(), outcome, "{found}");
        // The job runs this program, as launchd runs the LaunchAgent.
        let jobs = sys.jobs.borrow();
        assert_eq!(jobs.len(), 1);
        let [_, result] = paths.access_probe_files();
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
        let record = loaded(&paths).unwrap();
        assert_eq!(record.state, state, "{found}");
        assert_eq!(record.requirement.as_deref(), Some(REQUIREMENT));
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
    job_answers(&sys, "no_volume", "none");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::NoVolume);
    job_answers(&sys, "failed", "cannot read /Volumes/devcache: I/O error");
    let err = grant(&ctx, false, &never).unwrap_err();
    assert!(err.message().contains("I/O error"), "{err:?}");
    assert_eq!(sys.jobs_stopped.borrow().len(), 2);
    no_probe_files(&paths);
    assert_eq!(loaded(&paths), None);
    assert_eq!(sys.kickstarts.get(), 0);
}

#[test]
fn nobody_answering_is_given_up_after_five_minutes() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    let start = sys.now.get();
    let told = Cell::new(0);
    let waiting = || told.set(told.get() + 1);
    // The job runs, as while macOS asks.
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
    assert_eq!(loaded(&paths), None);
    // A LaunchAgent run finds the volume not answering, while the question
    // waits, and leaves it.
    assert_eq!(sys.kickstarts.get(), 1);
}

#[test]
fn only_the_answer_of_this_run_counts() {
    let dir = TempDir::new();
    let file = dir.path().join("result.json");
    std::fs::write(
        &file,
        r#"{"token": "1-2", "outcome": "granted", "text": "it answered"}"#,
    )
    .unwrap();
    assert_eq!(
        read_result(&RealFs, &file, "1-2"),
        Some(("granted".to_owned(), "it answered".to_owned()))
    );
    // An earlier job's, still blocked by a question when this one started.
    assert_eq!(read_result(&RealFs, &file, "3-4"), None);
    std::fs::write(&file, r#"{"outcome": "granted", "text": ""}"#).unwrap();
    assert_eq!(read_result(&RealFs, &file, "1-2"), None);
}

#[test]
fn a_job_that_cannot_answer_fails_at_once() {
    let starting = JobInfo {
        running: false,
        runs: 1,
        last_exit: "(never exited)".to_owned(),
    };
    for (job, says, from, within) in [
        // It ran and ended: it could not write, or did not get that far.
        (
            Some(ended(1, "1")),
            "ended without an answer (exit code 1)",
            Duration::ZERO,
            QUIET,
        ),
        (
            Some(ended(1, "signal Killed: 9")),
            "ended without an answer (signal Killed: 9)",
            Duration::ZERO,
            QUIET,
        ),
        // launchd dropped it.
        (None, "no longer has", Duration::ZERO, QUIET),
        // launchd never started it, or did not get it running: no exit
        // code yet, so not taken for one that ended.
        (
            Some(ended(0, "(never exited)")),
            "did not start",
            START,
            START + QUIET,
        ),
        (Some(starting), "did not start", START, START + QUIET),
    ] {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = ctx(&paths, &sys);
        set_up(&ctx);
        sys.job_dropped.set(job.is_none());
        *sys.job_started.borrow_mut() = job;
        let start = sys.now.get();
        let err = grant(&ctx, false, &|| ()).unwrap_err();
        assert!(err.message().contains(says), "{err:?}");
        let waited = sys.now.get().duration_since(start).unwrap();
        assert!(from <= waited && waited < within, "{says}: {waited:?}");
        // The job it started, and only that, is removed.
        assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
        no_probe_files(&paths);
        assert_eq!(loaded(&paths), None);
    }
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
            job_answers(&sys, "granted", "");
            assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
            assert_eq!(loaded(&paths).unwrap().state, State::Granted);
        } else {
            assert_eq!(grant(&ctx, false, &|| ()).unwrap(), Outcome::Unanswered);
        }
        assert_eq!(sys.kickstarts.get(), 1, "{answered}");
        let log = std::fs::read_to_string(paths.log_file()).unwrap();
        assert!(log.contains("grant-access: launchd still has it"), "{log}");
        // Its files stay for the next run, which removes them with it.
        let [plist, _] = paths.access_probe_files();
        assert!(plist.exists(), "{answered}");
    }
}

#[test]
fn a_job_that_cannot_start_leaves_nothing_behind_but_a_job_launchd_has() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    *sys.job_error.borrow_mut() = Some("bootstrap failed".to_owned());
    let err = grant(&ctx, false, &never).unwrap_err();
    assert!(err.message().contains("bootstrap failed"), "{err:?}");
    // Not started: no job of its own to remove.
    assert!(sys.jobs_stopped.borrow().is_empty());
    no_probe_files(&paths);

    // Given up on, but loaded all the same: the property list stays, and
    // the next LaunchAgent run removes both once its process ended.
    *sys.job_error.borrow_mut() = Some("launchctl did not end within 10s".to_owned());
    *sys.job_started.borrow_mut() = Some(ended(1, "0"));
    grant(&ctx, false, &never).unwrap_err();
    assert!(sys.jobs_stopped.borrow().is_empty());
    let [plist, _] = paths.access_probe_files();
    assert!(plist.exists());
    clean(&ctx).unwrap();
    assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
    no_probe_files(&paths);
}

#[test]
fn a_second_grant_access_leaves_the_first_ones_job_alone() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    // The first one holds the claim, and its job and files are there.
    let first = claim(&ctx).unwrap().unwrap();
    *sys.job.borrow_mut() = Some(JobInfo {
        running: true,
        runs: 1,
        last_exit: "(never exited)".to_owned(),
    });
    let [plist, result] = paths.access_probe_files();
    std::fs::write(&plist, "plist").unwrap();
    std::fs::write(&result, "{}").unwrap();
    // It waits a moment, as a LaunchAgent run that removes a job left
    // behind holds the claim that long, then gives up.
    let start = sys.now.get();
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Busy);
    let waited = sys.now.get().duration_since(start).unwrap();
    assert!(
        CLAIM_WAIT <= waited && waited < CLAIM_WAIT + Duration::from_secs(1),
        "{waited:?}"
    );
    // Nor does a LaunchAgent run touch them.
    clean(&ctx).unwrap();
    assert!(sys.jobs.borrow().is_empty());
    assert!(sys.jobs_stopped.borrow().is_empty());
    assert!(plist.exists() && result.exists());
    drop(first);
    assert!(claim(&ctx).unwrap().is_some());
}

#[test]
fn a_job_left_behind_is_removed_once_its_process_ended() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    let [plist, result] = paths.access_probe_files();
    written(&plist, sys.now.get());
    // Its process still waits for an answer, or launchd is starting it:
    // launchd would wait for it, so it is left, and a grant-access cannot
    // start its own.
    for running in [true, false] {
        *sys.job.borrow_mut() = Some(JobInfo {
            running,
            runs: 1,
            last_exit: "(never exited)".to_owned(),
        });
        clean(&ctx).unwrap();
        assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Busy);
        assert!(sys.jobs.borrow().is_empty());
        assert!(sys.jobs_stopped.borrow().is_empty());
        assert!(plist.exists());
    }
    // Answered or not, once it ended it goes, with its files.
    *sys.job.borrow_mut() = Some(ended(1, "0"));
    std::fs::write(&result, "{}").unwrap();
    clean(&ctx).unwrap();
    assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
    no_probe_files(&paths);
    // Files without a job go without `launchctl bootout`.
    std::fs::write(&plist, "plist").unwrap();
    clean(&ctx).unwrap();
    assert_eq!(sys.jobs_stopped.borrow().len(), 1);
    no_probe_files(&paths);
    // Without the property list there is no job: nothing runs, and no
    // lock file is made.
    std::fs::remove_file(paths.access_probe_lock()).unwrap();
    *sys.job.borrow_mut() = Some(ended(1, "0"));
    let looks = sys.access_looks.get();
    clean(&ctx).unwrap();
    assert_eq!(sys.access_looks.get(), looks);
    assert!(!paths.access_probe_lock().exists());
}

/// Writes a probe job's property list, as if `at`.
fn written(plist: &Path, at: std::time::SystemTime) {
    std::fs::write(plist, "plist").unwrap();
    File::options()
        .write(true)
        .open(plist)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

#[test]
fn a_job_left_behind_that_never_ends_goes_once_nothing_waits_for_it() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    let [plist, _] = paths.access_probe_files();
    let started = sys.now.get();
    let waiting = || {
        Some(JobInfo {
            running: true,
            runs: 1,
            last_exit: "(never exited)".to_owned(),
        })
    };
    // Within what a grant-access waits for it, it is left.
    written(&plist, started);
    *sys.job.borrow_mut() = waiting();
    sys.now.set(started + WAIT - Duration::from_secs(1));
    clean(&ctx).unwrap();
    assert!(sys.jobs_stopped.borrow().is_empty());
    // Past that, nothing waits for its answer: a LaunchAgent run removes
    // it, with its files.
    sys.now.set(started + WAIT);
    clean(&ctx).unwrap();
    assert_eq!(*sys.jobs_stopped.borrow(), [probe_label()]);
    no_probe_files(&paths);
    let log = std::fs::read_to_string(paths.log_file()).unwrap();
    assert!(log.contains("which has not ended"), "{log}");
    // And so does a grant-access, which then asks with a job of its own.
    written(&plist, started);
    *sys.job.borrow_mut() = waiting();
    job_answers(&sys, "granted", "");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
    assert_eq!(
        sys.jobs_stopped.borrow().len(),
        3,
        "the old job, then its own"
    );
    // One whose property list is gone: when it started is unknown.
    *sys.job.borrow_mut() = waiting();
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
}

#[test]
fn a_job_left_behind_that_cannot_be_stopped_is_tried_again_after_the_wait() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    // The property list is written anew on the real clock.
    sys.now.set(std::time::SystemTime::now());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    let [plist, _] = paths.access_probe_files();
    written(&plist, sys.now.get() - WAIT);
    *sys.job.borrow_mut() = Some(JobInfo {
        running: true,
        runs: 1,
        last_exit: "(never exited)".to_owned(),
    });
    *sys.job_stop_error.borrow_mut() = Some("launchctl bootout did not end within 15s".to_owned());
    clean(&ctx).unwrap_err();
    assert_eq!(sys.jobs_stopped.borrow().len(), 1);
    assert!(plist.exists());
    // Not at every LaunchAgent run: each try may cost 15 s under the lock.
    clean(&ctx).unwrap();
    assert_eq!(sys.jobs_stopped.borrow().len(), 1);
    sys.now.set(std::time::SystemTime::now() + WAIT);
    clean(&ctx).unwrap_err();
    assert_eq!(sys.jobs_stopped.borrow().len(), 2);
}

#[test]
fn a_grant_replaces_a_record_that_cannot_be_read() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    std::fs::write(paths.access_file(), "not json").unwrap();
    job_answers(&sys, "granted", "");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
    assert_eq!(gate(&ctx), Gate::Open);
}

#[test]
fn a_grant_keeps_since_when_access_is_what_it_is() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    set_up(&ctx);
    // Granted before, to a program signed otherwise: still granted, now
    // for this one, since then.
    recorded(&ctx, State::Granted, Some("cdhash H\"35cf\""), 5);
    job_answers(&sys, "granted", "");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Granted);
    let record = loaded(&paths).unwrap();
    assert_eq!(record.requirement.as_deref(), Some(REQUIREMENT));
    assert_eq!(record.changed_at, Some(5));
    job_answers(&sys, "denied", "");
    assert_eq!(grant(&ctx, false, &never).unwrap(), Outcome::Denied);
    let record = loaded(&paths).unwrap();
    assert_eq!(record.changed_at, Some(events::secs(sys.now.get())));
}

#[test]
fn the_probe_tells_a_denial_from_other_errors() {
    let mount = Path::new("/Volumes/devcache");
    assert_eq!(verdict(mount, Ok(())).0, "granted");
    // What macOS gives a program it denied, on the volume or its mount point.
    let (outcome, text) = verdict(mount, Err(std::io::Error::from_raw_os_error(EPERM)));
    assert_eq!(outcome, "denied", "{text}");
    // A folder's own permissions give EACCES.
    let (outcome, text) = verdict(mount, Err(std::io::Error::from_raw_os_error(13)));
    assert_eq!(outcome, "failed", "{text}");

    // Denied already at the mount point: not taken for a volume that is
    // not there.
    let dir = TempDir::new();
    let paths = Paths::new(
        PathBuf::from("/"),
        dir.path().to_path_buf(),
        "devcache".to_owned(),
    );
    let mount = dir.path().join("devcache");
    std::fs::create_dir(&mount).unwrap();
    let (outcome, text) = found(&Refused(mount), &paths);
    assert_eq!(outcome, "denied", "{text}");
}

/// The real file system, where macOS refuses to look at `0`.
struct Refused(PathBuf);

impl Fs for Refused {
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
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
        if path == self.0 {
            return Err(std::io::Error::from_raw_os_error(EPERM));
        }
        RealFs.symlink_metadata(path)
    }
}

#[test]
fn the_probe_looks_only_at_mount_points_with_the_name() {
    let dir = TempDir::new();
    let volumes = dir.path();
    let paths = Paths::new(
        PathBuf::from("/"),
        volumes.to_path_buf(),
        "devcache".to_owned(),
    );
    assert_eq!(found(&RealFs, &paths).0, "no_volume");
    // A folder with the name is no mount point: no volume.
    std::fs::create_dir(volumes.join("devcache")).unwrap();
    assert_eq!(found(&RealFs, &paths).0, "no_volume");
    // One that cannot be looked at is not taken for none.
    std::fs::set_permissions(volumes, std::fs::Permissions::from_mode(0o400)).unwrap();
    let (outcome, text) = found(&RealFs, &paths);
    std::fs::set_permissions(volumes, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(outcome, "failed", "{text}");
}

#[test]
fn the_probe_writes_what_it_found() {
    let dir = TempDir::new();
    let result = dir.path().join("result.json");
    answer(dir.path(), "devcache", &result, "1-2").unwrap();
    assert_eq!(
        read_result(&RealFs, &result, "1-2")
            .map(|(o, _)| o)
            .as_deref(),
        Some("no_volume")
    );
    // macOS's Preboot volume is one, and anyone may list it.
    answer(Path::new("/System/Volumes"), "Preboot", &result, "3-4").unwrap();
    assert_eq!(
        read_result(&RealFs, &result, "3-4")
            .map(|(o, _)| o)
            .as_deref(),
        Some("granted")
    );
    // One it cannot write fails the job.
    let err = answer(
        dir.path(),
        "devcache",
        &dir.path().join("no/result.json"),
        "5",
    )
    .unwrap_err();
    assert!(err.message().contains("result.json"), "{err:?}");
}

/// What `status` and `doctor` say of access, and `doctor`'s exit.
fn said(ctx: &Ctx<'_>) -> (Option<String>, Option<String>, bool) {
    let status = status::run(ctx).unwrap();
    let lines = status.lines();
    let line = lines.iter().find_map(|l| l.strip_prefix("disk access: "));
    assert_eq!(
        status.to_json().get("access").unwrap().as_str(),
        line,
        "{lines:?}"
    );
    let doctor = crate::doctor::run(ctx, false).unwrap();
    let mut checks = doctor.checks.iter().filter(|c| c.name == "disk access");
    let check = checks.next();
    assert!(check.is_none_or(|c| c.level == crate::doctor::Level::Warn));
    assert_eq!(checks.next(), None);
    (
        line.map(str::to_owned),
        check.map(|c| c.detail.clone()),
        doctor.healthy(),
    )
}

#[test]
fn status_and_doctor_say_why_the_launchagent_keeps_off_the_disk() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    crate::ops::init(&ctx, &crate::ops::InitOptions::default()).unwrap();
    // Without a record nothing is said, and no `codesign` runs.
    sys.designated_of.borrow_mut().clear();
    assert_eq!(said(&ctx), (None, None, true));
    assert!(sys.designated_of.borrow().is_empty());
    recorded(&ctx, State::Granted, Some(REQUIREMENT), 5);
    assert_eq!(said(&ctx), (None, None, true));

    let command = "with the disk attached and you at the Mac, run `dev-cache adapter \
                   grant-access --json --contract 1`";
    let off = "so the LaunchAgent does not use the disk";
    let expect = |text: String| {
        let (status, doctor, healthy) = said(&ctx);
        assert_eq!(status.as_deref(), Some(text.as_str()));
        assert_eq!(doctor.as_deref(), Some(text.as_str()));
        // A warning: the caches work, on this Mac.
        assert!(healthy);
    };
    recorded(&ctx, State::Needed, None, 5);
    expect(format!(
        "dev-cache has not been granted access to removable volumes, {off}: {command}"
    ));
    recorded(&ctx, State::Denied, Some(REQUIREMENT), 5);
    expect(format!(
        "macOS denied dev-cache access to removable volumes, {off}: allow it in System Settings \
         > Privacy & Security > Files & Folders > dev-cache > Removable Volumes, then, {command}"
    ));
    recorded(&ctx, State::Granted, Some("cdhash H\"35cf\""), 5);
    expect(format!(
        "/a/dev-cache is signed otherwise than the dev-cache that was granted access to removable \
         volumes, {off}: {command}"
    ));
    // Stopped, nothing follows a grant by itself.
    recorded(&ctx, State::Needed, None, 5);
    std::fs::rename(paths.agent_plist(), paths.home().join("list")).unwrap();
    std::fs::write(paths.service_stopped(), "{\"program\":\"/a/dev-cache\"}").unwrap();
    expect(format!(
        "dev-cache has not been granted access to removable volumes, {off}: {command}. The \
         service is stopped: Repair (`dev-cache doctor --fix`) or Start then moves the link"
    ));
    std::fs::remove_file(paths.service_stopped()).unwrap();
    std::fs::rename(paths.home().join("list"), paths.agent_plist()).unwrap();
    std::fs::write(paths.access_file(), "not json").unwrap();
    expect(format!(
        "cannot tell whether dev-cache may access removable volumes: {} is not a record this \
         dev-cache reads, so no switch changes anything: {command}",
        paths.access_file().display()
    ));
}

#[test]
fn status_judges_the_access_of_the_program_the_launchagent_runs() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let installed = ctx(&paths, &sys);
    crate::ops::init(&installed, &crate::ops::InitOptions::default()).unwrap();
    recorded(&installed, State::Granted, Some(REQUIREMENT), 5);
    sys.designated_of.borrow_mut().clear();
    // Run from another build, which was granted nothing.
    let other = Ctx {
        exe: PathBuf::from("/target/debug/dev-cache"),
        ..ctx(&paths, &sys)
    };
    assert_eq!(status::run(&other).unwrap().access, None);
    assert_eq!(*sys.designated_of.borrow(), [PathBuf::from("/a/dev-cache")]);
}

#[test]
fn without_access_nothing_says_the_switch_waits_for_builds() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let mount = paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    sys.uuids.borrow_mut().insert(mount.clone(), "U".to_owned());
    let attached = crate::testutil::Mounted(mount.clone());
    let ctx = Ctx {
        fs: &attached,
        ..ctx(&paths, &sys)
    };
    let options = crate::ops::InitOptions {
        adopt: crate::ops::Adopt::Unasked,
        ..crate::ops::InitOptions::default()
    };
    crate::ops::init(&ctx, &options).unwrap();
    RealFs
        .replace_symlink(&paths.local_target(), &paths.link())
        .unwrap();
    let target = Paths::external_target(&mount);
    let pending = |ctx: &Ctx<'_>| {
        let lines = status::run(ctx).unwrap().lines();
        lines.into_iter().find(|l| l.starts_with("switch pending"))
    };
    let link = |ctx: &Ctx<'_>| {
        let checks = crate::doctor::run(ctx, false).unwrap().checks;
        checks.into_iter().find(|c| c.name == "link").unwrap()
    };
    assert_eq!(
        pending(&ctx),
        Some(format!(
            "switch pending: should point to {}",
            target.display()
        ))
    );
    assert!(link(&ctx).detail.contains("the switch waits"));
    recorded(&ctx, State::Needed, None, 5);
    assert_eq!(
        pending(&ctx),
        Some(format!(
            "switch pending: should point to {}; it waits for disk access",
            target.display()
        ))
    );
    let off = format!(
        "~/dev-cache -> {}, not on the disk until dev-cache has access to it",
        paths.local_target().display()
    );
    assert_eq!(link(&ctx).level, crate::doctor::Level::Warn);
    assert_eq!(link(&ctx).detail, off);
    // Stopped, a grant alone moves nothing.
    std::fs::rename(paths.agent_plist(), paths.home().join("list")).unwrap();
    std::fs::write(paths.service_stopped(), "{}").unwrap();
    let then = "; Repair or Start then moves it";
    assert!(
        pending(&ctx)
            .unwrap()
            .ends_with(&format!("for disk access{then}"))
    );
    assert_eq!(link(&ctx).detail, format!("{off}{then}"));
    std::fs::remove_file(paths.service_stopped()).unwrap();
    std::fs::rename(paths.home().join("list"), paths.agent_plist()).unwrap();
    // A `codesign` that failed this once keeps nothing off: what the switch
    // waits for stays the reason.
    recorded(&ctx, State::Granted, Some(REQUIREMENT), 5);
    *sys.designated.borrow_mut() = Err("codesign did not end within 5s".to_owned());
    assert!(!pending(&ctx).unwrap().contains("access"));
    assert!(link(&ctx).detail.contains("the switch waits"));
    // With the LaunchAgent's program gone, that is what holds it.
    let other = Ctx {
        exe: "/b/dev-cache".into(),
        paths: paths.clone(),
        ..ctx
    };
    let see = "see `disk access`";
    for state in [State::Granted, State::Needed] {
        recorded(&ctx, state, Some(REQUIREMENT), 5);
        assert!(pending(&other).unwrap().ends_with(&format!("; {see}")));
        assert_eq!(
            link(&other).detail,
            format!("~/dev-cache -> {}, {see}", paths.local_target().display())
        );
    }
    // Leaving a disk that is gone needs no access.
    recorded(&ctx, State::Needed, None, 5);
    std::fs::remove_dir_all(&mount).unwrap();
    RealFs.replace_symlink(&target, &paths.link()).unwrap();
    let ctx = Ctx { fs: &RealFs, ..ctx };
    assert_eq!(
        pending(&ctx),
        Some(format!(
            "switch pending: should point to {}",
            paths.local_target().display()
        ))
    );
}

#[test]
fn a_look_at_the_signature_that_fails_advises_no_grant() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = ctx(&paths, &sys);
    crate::ops::init(&ctx, &crate::ops::InitOptions::default()).unwrap();
    recorded(&ctx, State::Granted, Some(REQUIREMENT), 5);
    *sys.designated.borrow_mut() = Err("codesign did not end within 5s".to_owned());
    let failed = "cannot tell whether dev-cache may access removable volumes: codesign did not \
                  end within 5s; only this look failed, and";
    assert_eq!(
        missing(&ctx),
        Some(Missing {
            text: format!("{failed} the LaunchAgent's next run looks again"),
            keeps_off: false,
            stopped: false,
            gone: false,
        })
    );
    // Switches found the same, the first of them a while ago.
    let now = events::secs(sys.now.get());
    let unknown = |since: Option<i64>| {
        let mut ev = Events::load(&RealFs, &paths);
        ev.access_unknown = since
            .map(|since| Json::obj([("since", Json::Int(since)), ("text", Json::str("codesign"))]));
        ev.save(&RealFs, &paths).unwrap();
    };
    unknown(Some(now - 12 * 60));
    assert_eq!(
        missing(&ctx),
        Some(Missing {
            text: "cannot tell whether dev-cache may access removable volumes: codesign did not \
                   end within 5s. Switches could not tell either, the first of them 12 min ago, \
                   and change nothing until one can; the LaunchAgent's next run looks again"
                .to_owned(),
            keeps_off: true,
            stopped: false,
            gone: false,
        })
    );
    unknown(None);
    assert!(!missing(&ctx).unwrap().keeps_off);
    std::fs::remove_file(paths.agent_plist()).unwrap();
    std::fs::write(paths.service_stopped(), "{\"program\":\"/a/dev-cache\"}").unwrap();
    assert_eq!(
        missing(&ctx).unwrap().text,
        format!("{failed} the next switch looks again")
    );
}

/// What is said with the LaunchAgent running the copy in the folder `name`:
/// both commands name it by `word`, given its path.
fn advises_the_copy_in(name: &str, word: impl Fn(&str) -> String) {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let theirs = paths.home().join(name).join("dev-cache");
    let word = word(&theirs.display().to_string());
    std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    std::fs::write(&theirs, "").unwrap();
    let installed = Ctx {
        exe: theirs,
        ..ctx(&paths, &sys)
    };
    crate::ops::init(&installed, &crate::ops::InitOptions::default()).unwrap();
    let asked = ctx(&paths, &sys);
    recorded(&asked, State::Needed, None, 5);
    let text = missing(&asked).unwrap().text;
    let command = format!("run `{word} adapter grant-access --json --contract 1`");
    assert!(text.ends_with(&command), "{text}");
    // Stopped, the repair is that copy's too.
    agent::stop(&installed).unwrap();
    let text = missing(&asked).unwrap().text;
    let repair = format!("Repair (`{word} doctor --fix`)");
    assert!(text.contains(&command) && text.contains(&repair), "{text}");
}

#[test]
fn the_command_advised_is_the_copy_s_the_launchagent_runs() {
    advises_the_copy_in("theirs", str::to_owned);
}

#[test]
fn a_space_in_the_copy_s_path_is_quoted_in_the_command_advised() {
    advises_the_copy_in("Library/Application Support/x", |p| format!("'{p}'"));
}

#[test]
fn an_apostrophe_in_the_copy_s_path_is_quoted_in_the_command_advised() {
    advises_the_copy_in("it's", |p| format!("'{}'", p.replace("it's", r"it'\''s")));
}

#[test]
fn a_launchagent_whose_program_is_gone_is_advised_no_command() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let theirs = paths.home().join("theirs/dev-cache");
    let installed = Ctx {
        exe: theirs.clone(),
        ..ctx(&paths, &sys)
    };
    crate::ops::init(&installed, &crate::ops::InitOptions::default()).unwrap();
    let asked = ctx(&paths, &sys);
    recorded(&asked, State::Needed, None, 5);
    let gone = format!(
        "The program the LaunchAgent runs, {}, is gone: install dev-cache there again",
        theirs.display()
    );
    let m = missing(&asked).unwrap();
    assert!(m.keeps_off && m.text.ends_with(&gone), "{}", m.text);
    assert!(!m.text.contains("grant-access"), "{}", m.text);
    recorded(&asked, State::Granted, Some(REQUIREMENT), 5);
    *sys.designated.borrow_mut() = Err("No such file or directory".to_owned());
    let m = missing(&asked).unwrap();
    assert!(m.keeps_off && m.text.ends_with(&gone), "{}", m.text);
}
