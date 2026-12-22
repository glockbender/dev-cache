use super::*;
use crate::fs::RealFs;
use crate::testutil::{FakeSys, Steps, TempDir};
use std::collections::BTreeMap;
use std::io;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};

/// Fails on reads of the volume, and on writes outside the cancel
/// directory: everywhere for a command that never registers for a cancel.
struct Guard {
    volumes: PathBuf,
    link: PathBuf,
    cancel_dir: Option<PathBuf>,
}

impl Guard {
    /// Fails on any look under its folders or the real `/Volumes`,
    /// before it happens.
    fn check(&self, path: &Path) {
        assert!(
            !path.starts_with(&self.volumes)
                && !path.starts_with(&self.link)
                && !path.starts_with("/Volumes"),
            "touched {}",
            path.display()
        );
    }
}

impl Fs for Guard {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        assert_eq!(self.cancel_dir.as_deref(), Some(path));
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        assert_eq!(path.parent(), self.cancel_dir.as_deref());
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, _: &Path, link: &Path) -> io::Result<()> {
        panic!("symlink {}", link.display())
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        assert_eq!(path.parent(), self.cancel_dir.as_deref());
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        panic!("rmdir {}", path.display())
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.check(path);
        RealFs.read_to_string(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.check(path);
        RealFs.read_link(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.check(path);
        RealFs.symlink_metadata(path)
    }
    fn metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.check(path);
        RealFs.metadata(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.check(path);
        RealFs.read_dir(path)
    }
}

/// A home, a volumes folder and an environment for `adapter`.
struct World {
    dir: TempDir,
    env: BTreeMap<String, String>,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), home.display().to_string());
        env.insert(
            "DEV_CACHE_VOLUMES_DIR".to_owned(),
            dir.path().join("volumes").display().to_string(),
        );
        env.insert("PATH".to_owned(), "/nonexistent".to_owned());
        Self { dir, env }
    }

    fn home(&self) -> PathBuf {
        self.dir.path().join("home")
    }

    fn set(&mut self, key: &str, value: &str) {
        self.env.insert(key.to_owned(), value.to_owned());
    }

    /// A guard for `args`: only `run` and `grant-access` register for a
    /// cancel, and `cancel` marks one.
    fn guard(&self, args: &[&str]) -> Guard {
        let registers = matches!(args.first(), Some(&("run" | "grant-access" | "cancel")));
        Guard {
            volumes: self.dir.path().join("volumes"),
            link: self.home().join("dev-cache"),
            cancel_dir: Paths::from_env(|k| self.env.get(k).cloned())
                .ok()
                .filter(|_| registers)
                .map(|p| p.cancel_dir()),
        }
    }

    fn run(&self, args: &[&str]) -> Output {
        self.run_with(args, &self.guard(args))
    }

    /// [`World::run`] with the file system `fs`.
    fn run_with(&self, args: &[&str], fs: &dyn Fs) -> Output {
        let sys = FakeSys::new(&self.home(), Steps::none());
        self.run_in(args, fs, &sys, &|line| panic!("progress {line:?}"))
    }

    /// [`World::run`] with `fs` and `sys`, passing progress to `progress`.
    fn run_in(
        &self,
        args: &[&str],
        fs: &dyn Fs,
        sys: &dyn Sys,
        progress: &dyn Fn(&Json),
    ) -> Output {
        let args: Vec<String> = args.iter().map(|&a| a.to_owned()).collect();
        let env = Env {
            get: &|k| self.env.get(k).cloned(),
            fs,
            sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        run(&args, &env, progress)
    }
}

/// An executable file `name` in `dir`.
fn program(dir: &Path, name: &str) -> PathBuf {
    std::fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    std::fs::write(&path, "#!/bin/sh\n").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn result(out: &Output) -> &Json {
    let last = out.lines.last().unwrap();
    assert_eq!(last.get("type").unwrap().as_str(), Some("result"));
    last
}

fn field<'a>(json: &'a Json, key: &str) -> Option<&'a str> {
    json.get(key).and_then(Json::as_str)
}

#[test]
fn each_way_to_end_pairs_its_exit_code_with_its_outcome_and_code() {
    let w = World::new();
    let cases: [(&[&str], u8, &str, Option<&str>); 15] = [
        (&["describe", "--json", "--contract", "1"], 0, "done", None),
        (&[], 2, "refused", Some("arguments")),
        (&["describe", "--json"], 2, "refused", Some("arguments")),
        (
            &["describe", "--json", "--contract"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["describe", "--json", "--contract", "one"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["describe", "--contract", "1"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["describe", "--json", "--contract", "1", "--x"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["run", "--json", "--contract", "1"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["run", "eject", "--json", "--contract", "1"],
            1,
            "refused",
            Some("not_set_up"),
        ),
        (
            &["run", "nope", "--json", "--contract", "1"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["run", "eject", "doctor", "--json", "--contract", "1"],
            2,
            "refused",
            Some("arguments"),
        ),
        (
            &["cancel", "--json", "--contract", "1"],
            2,
            "refused",
            Some("arguments"),
        ),
        // A version it does not speak wins over every other mistake.
        (
            &["nope", "--contract", "2"],
            64,
            "refused",
            Some("contract"),
        ),
        (
            &["run", "eject", "--json", "--contract", "2"],
            64,
            "refused",
            Some("contract"),
        ),
        (
            &["describe", "--x", "--contract", "2"],
            64,
            "refused",
            Some("contract"),
        ),
    ];
    for (args, exit, outcome, code) in cases {
        let out = w.run(args);
        let r = result(&out);
        assert_eq!(out.exit_code, exit, "{args:?}: {}", r.to_line());
        assert_eq!(field(r, "outcome"), Some(outcome), "{args:?}");
        assert_eq!(field(r, "code"), code, "{args:?}");
        assert!(!field(r, "text").unwrap().is_empty());
    }
    let out = w.run(&["setup", "--json", "--contract", "1"]);
    assert!(
        field(result(&out), "text")
            .unwrap()
            .contains("no `adapter setup` yet")
    );
}

#[test]
fn describe_names_the_programs_it_found_by_their_files() {
    let mut w = World::new();
    let bin = w.dir.path().join("bin");
    let go = program(&bin, "go");
    let cargo = program(&w.home().join(".cargo/bin"), "cargo");
    w.set("PATH", &bin.display().to_string());
    let out = w.run(&["describe", "--json", "--contract", "1"]);
    assert_eq!(out.exit_code, 0);
    assert_eq!(out.lines.len(), 2);
    let d = &out.lines[0];
    assert_eq!(field(d, "type"), Some("describe"));
    assert_eq!(d.get("contract").unwrap().as_i64(), Some(CONTRACT));
    assert_eq!(
        field(d.get("tool").unwrap(), "version"),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(d.get("sandbox").unwrap().as_bool(), Some(true));
    assert_eq!(field(d.get("service").unwrap(), "label"), Some(AGENT_LABEL));
    // What `run` does, with the ids Agent Watch accepts.
    let actions = d.get("actions").unwrap().as_array().unwrap();
    let ids: Vec<&str> = actions.iter().filter_map(|a| field(a, "id")).collect();
    assert_eq!(ids, ["eject", "eject-force", "doctor"]);
    for a in actions {
        let id = field(a, "id").unwrap();
        assert!(
            id.len() <= 32
                && id
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
            "{id}"
        );
        assert_eq!(a.get("touches_removable_volume"), Some(&Json::Bool(true)));
        assert!(!field(a, "title").unwrap().is_empty());
    }
    assert_eq!(actions[0].get("deferrable"), Some(&Json::Bool(true)));
    assert_eq!(actions[0].get("menu"), Some(&Json::Bool(true)));
    // Forcing asks first, and may stop processes.
    assert_eq!(
        actions[1].get("may_stop_processes"),
        Some(&Json::Bool(true))
    );
    assert_eq!(actions[1].get("deferrable"), None);
    assert_eq!(actions[2].get("menu"), None);
    // The access step `grant-access` takes; no setup step until dev-cache
    // backs one. The hook is optional, and left out.
    let access = d.get("access").unwrap();
    assert_eq!(field(access, "kind"), Some("removable_volumes"));
    assert_eq!(field(access, "title"), Some("Access to removable volumes"));
    assert_eq!(d.get("setup"), Some(&Json::Null));
    assert!(d.get("agent_hook").is_none());
    let reqs = d.get("requirements").unwrap().as_array().unwrap();
    let by = |name: &str| {
        reqs.iter()
            .find(|r| field(r, "program") == Some(name))
            .unwrap()
    };
    assert_eq!(field(by("go"), "found"), go.to_str());
    assert_eq!(field(by("cargo"), "found"), cargo.to_str());
    // None in the test home; where installers put it, this Mac may have one.
    let rustup = field(by("rustup"), "found").map(PathBuf::from);
    assert!(rustup.is_none_or(|p| !p.starts_with(w.dir.path())));
    let ids = |r: &Json| -> Vec<String> {
        r.get("needed_for")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .map(|i| i.as_str().unwrap().to_owned())
            .collect()
    };
    assert_eq!(ids(by("go")), ["go-build", "go-mod"]);
    assert_eq!(ids(by("cargo")), ["cargo-build"]);
    assert!(by("rustup").get("needed_for").is_none());
    assert_eq!(ids(by("git")), ["swiftpm"]);
    // CARGO_HOME moves Cargo's folder.
    let moved = program(&w.dir.path().join("cargo-home/bin"), "rustup");
    w.set(
        "CARGO_HOME",
        &w.dir.path().join("cargo-home").display().to_string(),
    );
    let out = w.run(&["describe", "--json", "--contract", "1"]);
    let reqs = out.lines[0]
        .get("requirements")
        .unwrap()
        .as_array()
        .unwrap();
    assert_eq!(field(&reqs[2], "found"), moved.to_str());
}

#[test]
fn describe_never_looks_on_the_volume_or_behind_the_link() {
    let mut w = World::new();
    let on_volume = w.dir.path().join("volumes/devcache/bin");
    let behind_link = w.home().join("dev-cache/go/bin");
    program(&on_volume, "go");
    program(&behind_link, "cargo");
    w.set(
        "PATH",
        &format!("{}:{}", on_volume.display(), behind_link.display()),
    );
    // The guard fails the test on any read there.
    let out = w.run(&["describe", "--json", "--contract", "1"]);
    assert_eq!(out.exit_code, 0);
}

#[test]
fn a_sandbox_that_is_not_an_absolute_folder_is_refused() {
    for value in [
        "",
        "relative/dir",
        "/",
        "//.",
        "/tmp/../",
        "/tmp/a\u{FFFD}b",
    ] {
        let mut w = World::new();
        w.set(paths::ADAPTER_SANDBOX_ENV, value);
        for command in ["describe", "status"] {
            let out = w.run(&[command, "--json", "--contract", "1"]);
            assert_eq!(out.exit_code, 1, "{value:?} {command}");
            assert_eq!(field(result(&out), "code"), Some("sandbox"));
        }
    }
}

#[test]
fn a_sandbox_moves_the_volumes_folder_too() {
    let mut w = World::new();
    let sandbox = w.dir.path().join("aw");
    w.set(paths::ADAPTER_SANDBOX_ENV, &sandbox.display().to_string());
    let get = |k: &str| w.env.get(k).cloned();
    let paths = Paths::from_env(get).unwrap();
    assert_eq!(paths.volumes_dir(), sandbox.join("Volumes"));
    // Its programs there are not looked at either, nor those on a real
    // volume.
    let on_volume = sandbox.join("Volumes/devcache/bin");
    program(&on_volume, "go");
    w.set(
        "PATH",
        &format!("{}:/Volumes/devcache/bin", on_volume.display()),
    );
    let guard = Guard {
        volumes: sandbox.join("Volumes"),
        link: w.home().join("dev-cache"),
        cancel_dir: None,
    };
    let out = w.run_with(&["describe", "--json", "--contract", "1"], &guard);
    let reqs = out.lines[0]
        .get("requirements")
        .unwrap()
        .as_array()
        .unwrap();
    assert_ne!(field(&reqs[0], "found"), on_volume.join("go").to_str());
}

#[test]
fn describe_without_a_home_fails() {
    let mut w = World::new();
    w.env.remove("HOME");
    let out = w.run(&["describe", "--json", "--contract", "1"]);
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(result(&out), "outcome"), Some("failed"));
}

#[test]
fn status_prints_the_state_file_and_says_when_there_is_none() {
    let w = World::new();
    let status = || w.run(&["status", "--json", "--contract", "1"]);
    let out = status();
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(result(&out), "code"), Some("not_set_up"));
    let dir = w.home().join("Library/Application Support/dev-cache");
    std::fs::create_dir_all(&dir).unwrap();
    let paths = Paths::from_env(|k| w.env.get(k).cloned()).unwrap();
    State::new("devcache".into()).save(&RealFs, &paths).unwrap();
    let out = status();
    assert_eq!(out.exit_code, 0);
    assert!(
        field(result(&out), "text")
            .unwrap()
            .starts_with("no state written yet")
    );
    let file = dir.join("agentwatch-state.json");
    std::fs::write(&file, r#"{"status": {"line": "Caches: devcache"}}"#).unwrap();
    let out = status();
    assert_eq!(out.exit_code, 0);
    assert_eq!(field(&out.lines[0], "type"), Some("state"));
    assert_eq!(
        field(
            out.lines[0].get("state").unwrap().get("status").unwrap(),
            "line"
        ),
        Some("Caches: devcache")
    );
    assert_eq!(field(result(&out), "text"), Some("Caches: devcache"));
    std::fs::write(&file, "{").unwrap();
    let out = status();
    assert_eq!(
        (out.exit_code, field(result(&out), "outcome")),
        (1, Some("failed"))
    );
    std::fs::remove_file(&file).unwrap();
    std::fs::create_dir(&file).unwrap();
    let out = status();
    assert_eq!(
        (out.exit_code, field(result(&out), "outcome")),
        (1, Some("failed"))
    );
}

#[test]
fn every_line_is_one_line_of_json() {
    let w = World::new();
    for args in [
        &["describe", "--json", "--contract", "1"][..],
        &["status", "--json", "--contract", "1"][..],
        &["x"][..],
    ] {
        for line in w.run(args).lines {
            let text = line.to_line();
            assert!(!text.contains('\n'));
            assert_eq!(Json::parse(&text).unwrap(), line);
        }
    }
}

const GRANT: [&str; 4] = ["grant-access", "--json", "--contract", "1"];

#[test]
fn grant_access_checks_its_answers_file_and_needs_one_before_setup() {
    let w = World::new();
    let out = w.run(&GRANT);
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(result(&out), "code"), Some("not_set_up"));
    let file = w.dir.path().join("answers.json");
    let with_answers = [
        "grant-access",
        "--answers",
        file.to_str().unwrap(),
        "--json",
        "--contract",
        "1",
    ];
    // Wrong answers are refused, naming the question; the file is only
    // read, and nothing of the volumes is.
    for (text, says) in [
        (None, "answers.json"),
        (Some("[1]"), "not a JSON object"),
        (
            Some("{\"volume\": 3}"),
            "Volume name: the answer is not text",
        ),
        (Some("{\"volume\": \"\"}"), "Volume name: it is empty"),
        (
            Some("{\"volume\": \"..\"}"),
            "Volume name: it cannot be `..`",
        ),
        (
            Some("{\"volume\": \"a/b\"}"),
            "Volume name: it cannot contain '/'",
        ),
    ] {
        match text {
            Some(text) => std::fs::write(&file, text).unwrap(),
            None => {
                let _ = std::fs::remove_file(&file);
            }
        }
        let out = w.run(&with_answers);
        assert_eq!(out.exit_code, 1, "{text:?}");
        assert_eq!(field(result(&out), "code"), Some("answers"), "{text:?}");
        assert!(
            field(result(&out), "text").unwrap().contains(says),
            "{text:?}: {:?}",
            field(result(&out), "text")
        );
    }
    for args in [
        &["grant-access", "--json", "--contract", "1", "--answers"][..],
        &[
            "describe",
            "--answers",
            "a.json",
            "--json",
            "--contract",
            "1",
        ],
    ] {
        let out = w.run(args);
        assert_eq!(out.exit_code, 2, "{args:?}");
        assert_eq!(field(result(&out), "code"), Some("arguments"));
    }
}

#[test]
fn grant_access_asks_on_the_volume_the_answers_name_else_the_settings_one() {
    let w = World::new();
    let paths = Paths::from_env(|k| w.env.get(k).cloned()).unwrap();
    let file = w.dir.path().join("answers.json");
    let probed = |args: &[&str]| {
        let sys = FakeSys::new(&w.home(), Steps::none());
        *sys.job_answer.borrow_mut() = Some(("granted".to_owned(), "ok".to_owned()));
        let out = w.run_in(args, &RealFs, &sys, &|_| ());
        assert_eq!(field(result(&out), "outcome"), Some("done"), "{args:?}");
        let jobs = sys.jobs.borrow();
        let plist = jobs.last().unwrap();
        plist
            .split("<string>__access-probe</string>")
            .nth(1)
            .and_then(|rest| rest.split("<string>").nth(2))
            .and_then(|arg| arg.split_once("</string>"))
            .map(|(name, _)| name.to_owned())
            .unwrap()
    };
    let with_answers = [
        "grant-access",
        "--answers",
        file.to_str().unwrap(),
        "--json",
        "--contract",
        "1",
    ];
    // Before setup: the step comes first, with setup's answers.
    std::fs::write(&file, r#"{"tools": ["go-build"], "volume": "Ext & Co"}"#).unwrap();
    assert_eq!(probed(&with_answers), "Ext &amp; Co");
    assert!(paths.access_file().exists());
    // Without the question answered, the name init takes by default.
    std::fs::write(&file, "{}").unwrap();
    assert_eq!(probed(&with_answers), "devcache");
    // Set up: the settings' name, unless the answers change it.
    State::new("mine".to_owned()).save(&RealFs, &paths).unwrap();
    assert_eq!(probed(&GRANT), "mine");
    assert_eq!(probed(&with_answers), "mine");
    std::fs::write(&file, r#"{"volume": "next"}"#).unwrap();
    assert_eq!(probed(&with_answers), "next");
}

#[test]
fn grant_access_in_a_test_copy_is_done_at_once() {
    // Agent Watch's test copy, and dev-cache's own tests.
    for var in [paths::ADAPTER_SANDBOX_ENV, "DEV_CACHE_SANDBOX"] {
        let mut w = World::new();
        State::new("devcache".to_owned())
            .save(
                &RealFs,
                &Paths::from_env(|k| w.env.get(k).cloned()).unwrap(),
            )
            .unwrap();
        w.set(var, &w.dir.path().join("sandbox").display().to_string());
        let sys = FakeSys::new(&w.home(), Steps::none());
        let out = w.run_in(&GRANT, &RealFs, &sys, &|line| panic!("progress {line:?}"));
        assert_eq!(out.exit_code, 0, "{var}");
        assert_eq!(field(result(&out), "outcome"), Some("done"), "{var}");
        assert!(sys.jobs.borrow().is_empty(), "{var}");
        let text = std::fs::read_to_string(
            w.home()
                .join("Library/Application Support/dev-cache/access.json"),
        )
        .unwrap();
        assert!(text.contains("granted"), "{var}: {text}");
    }
}

#[test]
fn each_way_grant_access_ends_pairs_its_exit_code_with_its_outcome_and_code() {
    let w = World::new();
    let paths = Paths::from_env(|k| w.env.get(k).cloned()).unwrap();
    State::new("devcache".to_owned())
        .save(&RealFs, &paths)
        .unwrap();
    let answers = |found: &str| {
        let sys = FakeSys::new(&w.home(), Steps::none());
        *sys.job_answer.borrow_mut() = Some((found.to_owned(), format!("it said {found}")));
        sys
    };
    for (found, exit, outcome, code) in [
        ("granted", 0, "done", None),
        ("denied", 1, "refused", Some("denied")),
        ("no_volume", 1, "refused", Some("no_volume")),
        ("failed", 1, "failed", None),
    ] {
        let out = w.run_in(&GRANT, &RealFs, &answers(found), &|line| {
            panic!("progress {line:?}")
        });
        assert_eq!(out.exit_code, exit, "{found}");
        assert_eq!(field(result(&out), "outcome"), Some(outcome), "{found}");
        assert_eq!(field(result(&out), "code"), code, "{found}");
    }
    // Where to allow it after a denial.
    let out = w.run_in(&GRANT, &RealFs, &answers("denied"), &|_| ());
    assert!(
        field(result(&out), "text")
            .unwrap()
            .contains("Privacy & Security")
    );
    let out = w.run_in(&GRANT, &RealFs, &answers("failed"), &|_| ());
    assert_eq!(field(result(&out), "text"), Some("it said failed"));

    // Answered, but another run keeps the lock for 5 minutes: busy, and
    // the denial recorded before stays.
    let held = crate::lock::acquire(
        &paths,
        &crate::sys::RealSys::new(None),
        std::time::Duration::ZERO,
    )
    .unwrap();
    let sys = answers("granted");
    let before = sys.now.get();
    let out = w.run_in(&GRANT, &RealFs, &sys, &|_| ());
    let waited = sys.now.get().duration_since(before).unwrap().as_secs();
    assert_eq!(waited, 300);
    assert_eq!(out.exit_code, 75);
    assert_eq!(field(result(&out), "code"), Some("busy"));
    assert!(
        field(result(&out), "text")
            .unwrap()
            .contains("not recorded")
    );
    drop(held);
    let record = std::fs::read_to_string(paths.access_file()).unwrap();
    assert!(record.contains("denied"), "{record}");

    // Nobody answers: told once that it waits, then given up.
    let told = std::cell::RefCell::new(Vec::new());
    let sys = FakeSys::new(&w.home(), Steps::none());
    let out = w.run_in(&GRANT, &RealFs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
    });
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(result(&out), "outcome"), Some("failed"));
    assert_eq!(field(result(&out), "code"), Some("unanswered"));
    let told = told.borrow();
    assert_eq!(told.len(), 1);
    assert_eq!(field(&told[0], "type"), Some("progress"));
    assert_eq!(
        field(&told[0], "text"),
        Some("Waiting for your answer in the macOS dialog")
    );

    // The job an earlier one started still waits: busy.
    let [plist, _] = paths.access_probe_files();
    std::fs::write(&plist, "plist").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&plist)
        .unwrap()
        .set_modified(sys.now.get())
        .unwrap();
    *sys.job.borrow_mut() = Some(crate::sys::JobInfo {
        running: true,
        runs: 1,
        last_exit: "(never exited)".to_owned(),
    });
    let out = w.run_in(&GRANT, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 75);
    assert_eq!(field(result(&out), "code"), Some("busy"));
    assert!(field(result(&out), "text").unwrap().contains("earlier"));
}

const EJECT: [&str; 5] = ["run", "eject", "--json", "--contract", "1"];
/// `eject-force` without a token: it only asks.
const ASK: [&str; 5] = ["run", "eject-force", "--json", "--contract", "1"];
const PREVIOUS_STATE: &str = concat!(
    r#"{"last_action":{"id":"eject","started_at":1,"ended_at":2,"#,
    r#""outcome":"done","text":"Ejected devcache"}}"#,
);

/// A world set up for the volume `devcache`, and its paths.
fn set_up() -> (World, Paths) {
    let w = World::new();
    let paths = Paths::from_env(|k| w.env.get(k).cloned()).unwrap();
    State::new("devcache".to_owned())
        .save(&RealFs, &paths)
        .unwrap();
    (w, paths)
}

/// Writes who holds the lock, as one with `args` would, for the fake
/// system's own process (pid 10).
fn held_by(paths: &Paths, args: &[&str]) {
    let sys = FakeSys::new(paths.home(), Steps::none());
    let record = Json::obj([
        ("pid", Json::Int(10)),
        ("started_at", Json::Int(sys.started_at(10).unwrap())),
        (
            "command",
            Json::Arr(args.iter().map(|&a| Json::str(a)).collect()),
        ),
        ("since", Json::Int(1)),
    ]);
    std::fs::write(paths.lock_holder_file(), record.to_line()).unwrap();
}

/// The lock, taken as `flock(1)` would, without the hang watcher.
fn flock(paths: &Paths) -> std::fs::File {
    let file = std::fs::File::create(paths.lock_file()).unwrap();
    file.lock().unwrap();
    file
}

#[test]
fn run_needs_setup_and_access_and_the_volume() {
    let w = World::new();
    let out = w.run(&EJECT);
    assert_eq!(field(result(&out), "code"), Some("not_set_up"));
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    // No disk: nothing to eject.
    let out = w.run_in(&EJECT, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 1);
    assert_eq!(field(result(&out), "code"), Some("no_volume"));
    // Without access for this program, macOS would ask in its name.
    std::fs::create_dir_all(paths.state_dir()).unwrap();
    for (record, end, code) in [
        (
            r#"{"version": 1, "state": "denied", "requirement": null, "certificate_sha1": null, "changed_at": 1}"#,
            "refused",
            Some("no_access"),
        ),
        (
            r#"{"version": 1, "state": "granted", "requirement": "other", "certificate_sha1": null, "changed_at": 1}"#,
            "refused",
            Some("no_access"),
        ),
        ("not json", "failed", None),
    ] {
        std::fs::write(paths.access_file(), record).unwrap();
        for args in [&EJECT[..], &["run", "doctor", "--json", "--contract", "1"]] {
            let out = w.run_in(args, &RealFs, &sys, &|_| ());
            assert_eq!(out.exit_code, 1, "{record}");
            assert_eq!(field(result(&out), "outcome"), Some(end), "{record}");
            assert_eq!(field(result(&out), "code"), code, "{record}");
        }
    }
}

#[test]
fn run_doctor_tells_each_check_as_a_log_line() {
    let (w, _) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let out = w.run_in(
        &["run", "doctor", "--json", "--contract", "1"],
        &RealFs,
        &sys,
        &|line| panic!("progress {line:?}"),
    );
    let (logs, last) = out.lines.split_at(out.lines.len() - 1);
    assert!(!logs.is_empty());
    for line in logs {
        assert_eq!(field(line, "type"), Some("log"));
        assert!(matches!(
            field(line, "level"),
            Some("info" | "warning" | "error")
        ));
    }
    // No link yet: a check fails, and the result names it.
    assert!(logs.iter().any(|l| field(l, "level") == Some("error")));
    assert_eq!(field(&last[0], "outcome"), Some("failed"));
    assert!(field(&last[0], "text").unwrap().starts_with("Failing: "));
    assert_eq!(out.exit_code, 1);
}

#[test]
fn run_doctor_cancelled_during_its_checks_ends_cancelled() {
    let (w, _) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    // The look before the checks passes; the one after them sees it.
    sys.cancel_from.set(Some(2));
    let out = w.run_in(
        &["run", "doctor", "--json", "--contract", "1"],
        &RealFs,
        &sys,
        &|line| panic!("progress {line:?}"),
    );
    assert_eq!(out.lines.len(), 1, "{out:?}");
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    assert_eq!(out.exit_code, 130);
}

#[test]
fn run_eject_waits_for_the_lock_telling_whom_it_waits_for() {
    // Asking too: the service writes the volume's flags under the lock,
    // and caught at that it would be a holder never stopped.
    for args in [EJECT, ASK] {
        let (w, paths) = set_up();
        held_by(&paths, &["agent"]);
        let lock = flock(&paths);
        let release = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(300));
            drop(lock);
        });
        let sys = FakeSys::new(&w.home(), Steps::none());
        let told = std::cell::RefCell::new(Vec::new());
        let out = w.run_in(&args, &RealFs, &sys, &|line| {
            told.borrow_mut().push(line.clone());
        });
        release.join().unwrap();
        // Told once, though it looked again every second.
        let told = told.borrow();
        assert_eq!(told.len(), 1, "{args:?}: {told:?}");
        assert_eq!(field(&told[0], "type"), Some("progress"));
        assert_eq!(
            field(&told[0], "text"),
            Some("Waiting for another dev-cache run: the service")
        );
        // Then it ran: no disk.
        assert_eq!(field(result(&out), "code"), Some("no_volume"), "{args:?}");
    }
}

#[test]
fn run_eject_does_not_wait_for_another_eject() {
    let (w, paths) = set_up();
    held_by(
        &paths,
        &[
            "adapter",
            "run",
            "eject-force",
            "--confirm",
            "0a1b",
            "--json",
        ],
    );
    let _lock = flock(&paths);
    let sys = FakeSys::new(&w.home(), Steps::none());
    for args in [EJECT, ASK] {
        let out = w.run_in(&args, &RealFs, &sys, &|line| panic!("progress {line:?}"));
        assert_eq!(out.exit_code, 75, "{args:?}");
        assert_eq!(field(result(&out), "code"), Some("busy"), "{args:?}");
        assert_eq!(
            field(result(&out), "text"),
            Some("Another eject is running: another Agent Watch action, pid 10")
        );
    }
    assert!(!paths.state_dir().join("confirm").exists());
}

#[test]
fn a_queued_eject_uses_the_setup_access_and_copy_at_lock_acquisition() {
    for args in [EJECT, ASK] {
        queued_rereads(&args);
    }
}

fn queued_rereads(args: &[&str]) {
    for (change, code, volume) in [
        ("uninstall", "not_set_up", None),
        ("new volume", "no_volume", Some("new-volume")),
        ("denied", "no_access", None),
        ("new copy", "other_copy", None),
        ("loaded copy", "other_copy", None),
    ] {
        let (w, paths) = set_up();
        let sys = FakeSys::new(&w.home(), Steps::none());
        let lock = std::cell::RefCell::new(Some(flock(&paths)));
        let out = w.run_in(args, &RealFs, &sys, &|_| {
            match change {
                "uninstall" => std::fs::remove_file(paths.state_file()).unwrap(),
                "new volume" => State::new("new-volume".into())
                    .save(&RealFs, &paths)
                    .unwrap(),
                "denied" => std::fs::write(
                    paths.access_file(),
                    r#"{"version":1,"state":"denied","requirement":null}"#,
                )
                .unwrap(),
                "new copy" => install_other_copy(&paths),
                _ => {
                    std::fs::create_dir_all(paths.launch_agents_dir()).unwrap();
                    std::fs::write(
                        paths.agent_plist(),
                        crate::agent::plist_text(Path::new("/a/dev-cache"), &paths, &[]),
                    )
                    .unwrap();
                    *sys.agent_program.borrow_mut() = Some("/other/dev-cache".into());
                }
            }
            lock.borrow_mut().take().unwrap().unlock().unwrap();
        });
        let result = result(&out);
        assert_eq!(field(result, "code"), Some(code), "{args:?} {change}");
        if let Some(volume) = volume {
            assert!(field(result, "text").unwrap().contains(volume));
        }
        assert!(sys.unmounted.borrow().is_empty());
    }
}

#[test]
fn an_asking_eject_force_is_waited_for_not_taken_for_an_eject() {
    let (w, paths) = set_up();
    held_by(&paths, &["adapter", "run", "eject-force", "--json"]);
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
    assert_eq!(field(result(&out), "code"), Some("no_volume"));
}

#[test]
fn a_cancel_while_the_asking_step_looks_asks_nothing() {
    for (cancel_from, outcome) in [(Some(3), "cancelled"), (None, "needs_confirmation")] {
        let (w, paths) = set_up();
        let sys = FakeSys::new(&w.home(), Steps::none());
        let (fs, _) = mounted_volume(&paths, &sys);
        // The looks before it: as the run starts, and once it holds the lock.
        sys.cancel_from.set(cancel_from);
        let out = w.run_in(&ASK, &fs, &sys, &|_| ());
        assert_eq!(field(result(&out), "outcome"), Some(outcome), "{out:?}");
        let tokens = std::fs::read_dir(paths.state_dir().join("confirm"))
            .map_or(0, |d| d.filter_map(Result::ok).count());
        assert_eq!(tokens, usize::from(cancel_from.is_none()), "{outcome}");
        // Cancelled once the probe ended: no survey.
        assert_eq!(sys.lsof_runs.get(), usize::from(cancel_from.is_none()));
    }
}

#[test]
fn a_cancel_while_the_asking_step_finds_no_volume_ends_cancelled() {
    let (w, _) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    // The looks before it: as the run starts, and once it holds the lock.
    sys.cancel_from.set(Some(3));
    let out = w.run_in(&ASK, &RealFs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"), "{out:?}");
}

fn install_other_copy(paths: &Paths) {
    std::fs::create_dir_all(paths.launch_agents_dir()).unwrap();
    std::fs::write(
        paths.agent_plist(),
        crate::agent::plist_text(Path::new("/other/dev-cache"), paths, &[]),
    )
    .unwrap();
}

#[test]
fn grant_access_checks_cancellation_before_a_copy_that_took_over_during_the_prompt() {
    for (other, cancelled, exit, outcome, code) in [
        (true, false, 1, "refused", Some("other_copy")),
        (true, true, 130, "cancelled", None),
        (false, true, 130, "cancelled", None),
    ] {
        let (w, paths) = set_up();
        let sys = FakeSys::new(&w.home(), Steps::none());
        let mark = paths.cancel_mark(10, 1_000_010);
        let out = w.run_in(&GRANT, &RealFs, &sys, &|_| {
            assert!(mark.with_extension("running").exists());
            if other {
                install_other_copy(&paths);
            }
            if cancelled {
                std::fs::write(&mark, "").unwrap();
            }
            let jobs = sys.jobs.borrow();
            let (args, _) = jobs.last().unwrap().split_once("</array>").unwrap();
            let (_, last) = args.rsplit_once("<string>").unwrap();
            let (token, _) = last.split_once("</string>").unwrap();
            let [_, answer] = paths.access_probe_files();
            std::fs::write(
                answer,
                format!(r#"{{"token":"{token}","outcome":"granted","text":"ok"}}"#),
            )
            .unwrap();
        });
        assert_eq!(field(result(&out), "outcome"), Some(outcome));
        assert_eq!(field(result(&out), "code"), code);
        assert_eq!(out.exit_code, exit);
        assert!(!paths.access_file().exists());
        assert!(!mark.with_extension("running").exists());
        assert_eq!(sys.jobs_stopped.borrow().len(), 1);
        // A cancel starts a run as no answer does; another copy's service
        // is not this copy's to start.
        assert_eq!(sys.kickstarts.get(), usize::from(!other));
    }
}

#[test]
fn an_eject_refused_for_holders_gives_them_in_a_line_and_in_its_result() {
    use crate::eject::{Detail, Eject};
    use crate::force::{Holding, Mode};
    use crate::sys::Proc;
    let mount = PathBuf::from("/V/devcache");
    let go = Proc {
        pid: 7,
        name: "go".to_owned(),
    };
    let holding = Holding {
        proc: go.clone(),
        started_at: 3,
        mode: Mode::Write,
        // Long enough that the list must be cut to fit a line.
        path: Some(mount.join("dev-cache/go-build").join("é".repeat(300))),
        stoppable: true,
        folder: None,
        started_by: None,
        started: Vec::new(),
    };
    let mut detail = Detail::default();
    detail.holders = vec![holding; 150];
    let (end, text, lines) = run::ended(&Eject::Busy(mount.clone(), vec![go], detail));
    let End::Held(holders) = &end else {
        panic!("{end:?}")
    };
    // Cut to fit a line, at most 64 KB with the text.
    let kept = holders.as_array().unwrap().len();
    assert!((50..150).contains(&kept), "{kept}");
    assert_eq!(
        lines,
        [Json::obj([
            ("type", Json::str("holders")),
            ("holders", holders.clone()),
        ])]
    );
    let line = end.result(&text);
    assert_eq!(field(&line, "outcome"), Some("refused"));
    assert_eq!(field(&line, "code"), Some("held"));
    assert_eq!(line.get("holders"), Some(holders));
    assert!(line.to_line().len() < 64 * 1024);
    assert!(lines[0].to_line().len() < 64 * 1024);
    assert_eq!(end.exit_code(), 1);
    let (end, _, lines) = run::ended(&Eject::Ejected(mount, Detail::default()));
    assert_eq!((end, lines), (End::Done, Vec::new()));
}

#[test]
fn a_long_text_is_cut_at_a_character() {
    assert_eq!(clip("short", 10), "short");
    let cut = clip(&"é".repeat(10), 8);
    assert_eq!(cut, "éé…");
    assert!(cut.len() <= 8);
    let line = End::Failed.result(&"x".repeat(100_000)).to_line();
    assert!(line.len() < 5000, "{}", line.len());
}

#[test]
fn a_copy_the_service_does_not_run_changes_nothing_but_checks() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    std::fs::create_dir_all(paths.launch_agents_dir()).unwrap();
    let theirs = Path::new("/opt/homebrew/bin/dev-cache");
    std::fs::write(
        paths.agent_plist(),
        crate::agent::plist_text(theirs, &paths, &[]),
    )
    .unwrap();
    for args in [&EJECT[..], &["grant-access", "--json", "--contract", "1"]] {
        let out = w.run_in(args, &RealFs, &sys, &|line| panic!("progress {line:?}"));
        let r = result(&out);
        assert_eq!(out.exit_code, 1, "{args:?}");
        assert_eq!(field(r, "code"), Some("other_copy"), "{args:?}");
        assert!(
            field(r, "text")
                .unwrap()
                .contains("/opt/homebrew/bin/dev-cache")
        );
    }
    // Checking is not refused.
    let out = w.run_in(
        &["run", "doctor", "--json", "--contract", "1"],
        &RealFs,
        &sys,
        &|_| (),
    );
    assert_ne!(field(result(&out), "code"), Some("other_copy"));
    // The service's own copy goes on: no disk.
    std::fs::write(
        paths.agent_plist(),
        crate::agent::plist_text(Path::new("/a/dev-cache"), &paths, &[]),
    )
    .unwrap();
    let out = w.run_in(&EJECT, &RealFs, &sys, &|_| ());
    assert_eq!(field(result(&out), "code"), Some("no_volume"));
}

fn cancel_args(pid: &str) -> [&str; 6] {
    ["cancel", "--pid", pid, "--json", "--contract", "1"]
}

#[test]
fn cancel_finds_a_finished_eject_while_its_result_is_being_emitted() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, _) = mounted_volume(&paths, &sys);
    let env = Env {
        get: &|k| w.env.get(k).cloned(),
        fs: &fs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    let canceller = FakeSys::new(&w.home(), Steps::none());
    canceller.own_pid.set(20);
    canceller.run_proc(20, 1, "/a/dev-cache");
    let mark = paths.cancel_mark(10, 1_000_010);
    let ask_to_cancel = || w.run_in(&cancel_args("10"), &RealFs, &canceller, &|_| ());
    let args = EJECT.map(str::to_owned);
    let out = run_with_output(&args, &env, &|_| (), |lines| {
        assert_eq!(field(lines.last().unwrap(), "outcome"), Some("done"));
        let out = ask_to_cancel();
        assert_eq!(field(result(&out), "outcome"), Some("done"), "{out:?}");
        assert!(mark.exists());
    });
    assert_eq!(out.exit_code, 0);
    assert!(!mark.exists());
    let out = ask_to_cancel();
    assert_eq!(field(result(&out), "code"), Some("not_running"));
}

#[test]
fn cancel_refuses_an_unregistered_command_and_a_reused_pid() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    sys.run_proc(20, 1, "/usr/local/bin/dev-cache");
    for start in [None, Some(1_000_019)] {
        if let Some(start) = start {
            std::fs::create_dir_all(paths.cancel_dir()).unwrap();
            std::fs::write(paths.cancel_mark(20, start).with_extension("running"), "").unwrap();
        }
        let out = w.run_in(&cancel_args("20"), &RealFs, &sys, &|_| ());
        assert_eq!(
            field(result(&out), "code"),
            Some("not_running"),
            "{start:?}"
        );
        assert!(!paths.cancel_mark(20, 1_000_020).exists());
    }
}

#[test]
fn a_process_stays_cancelled_after_observing_its_mark() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let mark = paths.cancel_mark(10, 1_000_010);
    std::fs::create_dir_all(paths.cancel_dir()).unwrap();
    sys.cancel_on(mark.clone());
    assert!(!sys.cancelled());
    std::fs::write(&mark, "").unwrap();
    assert!(sys.cancelled());
    std::fs::remove_file(mark).unwrap();
    assert!(sys.cancelled());
}

struct OnCancelListing<F>(F);

impl<F: Fn()> Fs for OnCancelListing<F> {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.0();
        RealFs.read_dir(path)
    }
}

#[test]
fn cancel_preserves_marks_published_during_listing_and_staging_files() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    sys.run_proc(20, 1, "/usr/local/bin/dev-cache");
    std::fs::create_dir_all(paths.cancel_dir()).unwrap();
    std::fs::write(
        paths.cancel_mark(20, 1_000_020).with_extension("running"),
        "",
    )
    .unwrap();
    let staging = paths.cancel_dir().join(".30-1000030.tmp-20-0");
    std::fs::write(&staging, "").unwrap();
    let mark = paths.cancel_mark(30, 1_000_030);
    let fs = OnCancelListing(|| {
        sys.run_proc(30, 1, "/usr/local/bin/dev-cache");
        std::fs::write(&mark, "").unwrap();
    });
    let out = w.run_in(&cancel_args("20"), &fs, &sys, &|_| ());
    assert_eq!(field(result(&out), "outcome"), Some("done"));
    assert!(mark.exists());
    assert!(staging.exists());
}

#[test]
fn cancel_marks_only_a_dev_cache_of_this_user_and_forgets_ended_ones() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    sys.run_proc(20, 1, "/usr/local/bin/dev-cache");
    sys.run_proc(21, 1, "/bin/sleep");
    sys.run_proc(22, 1, "/opt/other/dev-cache");
    sys.table.borrow_mut().last_mut().unwrap().uid = 0;
    let quiet = |_: &Json| panic!("progress");
    // Only published files of processes that ended go.
    std::fs::create_dir_all(paths.cancel_dir()).unwrap();
    for name in [
        "30-5",
        "x",
        "20-1",
        "20-1.running",
        "20-1000020.running",
        "21-1000021.running",
        "22-1000022.running",
        "10-1000010.running",
    ] {
        std::fs::write(paths.cancel_dir().join(name), "").unwrap();
    }
    let out = w.run_in(&cancel_args("20"), &RealFs, &sys, &quiet);
    assert_eq!(
        (out.exit_code, field(result(&out), "outcome")),
        (0, Some("done"))
    );
    let mut marks: Vec<String> = std::fs::read_dir(paths.cancel_dir())
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    marks.sort();
    assert_eq!(
        marks,
        [
            "10-1000010.running",
            "20-1000020",
            "20-1000020.running",
            "21-1000021.running",
            "22-1000022.running",
            "x"
        ]
    );
    // Gone, another program, another user's, this very one.
    for pid in ["4242", "21", "22", "10"] {
        let out = w.run_in(&cancel_args(pid), &RealFs, &sys, &quiet);
        assert_eq!(out.exit_code, 1, "{pid}");
        assert_eq!(field(result(&out), "code"), Some("not_running"), "{pid}");
    }
    for bad in [
        &["cancel", "--json", "--contract", "1"][..],
        &cancel_args("0"),
        &cancel_args("x"),
    ] {
        assert_eq!(w.run_in(bad, &RealFs, &sys, &quiet).exit_code, 2, "{bad:?}");
    }
}

#[test]
fn a_run_cancelled_before_it_starts_changes_nothing() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    // As `cancel --pid 10` leaves it for this fake process.
    let mark = paths.cancel_mark(10, 1_000_010);
    std::fs::create_dir_all(paths.cancel_dir()).unwrap();
    std::fs::write(&mark, "").unwrap();
    for action in ["eject", "eject-force", "doctor"] {
        std::fs::write(&mark, "").unwrap();
        let out = w.run_in(
            &["run", action, "--json", "--contract", "1"],
            &RealFs,
            &sys,
            &|line| panic!("progress {line:?}"),
        );
        assert_eq!(out.exit_code, 130, "{action}");
        let r = result(&out);
        assert_eq!(field(r, "outcome"), Some("cancelled"));
        assert_eq!(field(r, "text"), Some("Cancelled: nothing was changed"));
        // Its mark is removed once it ended as asked.
        assert!(!mark.exists(), "{action}");
    }
}

#[test]
fn a_run_waiting_for_the_lock_ends_when_cancelled() {
    for args in [EJECT, ASK] {
        cancelled_while_waiting(&args);
    }
}

fn cancelled_while_waiting(args: &[&str]) {
    let (w, paths) = set_up();
    let file = paths.adapter_state_file();
    std::fs::write(&file, PREVIOUS_STATE).unwrap();
    held_by(&paths, &["agent"]);
    let _lock = flock(&paths);
    let mark = paths.cancel_mark(10, 1_000_010);
    let sys = FakeSys::new(&w.home(), Steps::none());
    let sender = FakeSys::new(&w.home(), Steps::none());
    sender.run_proc(20, 1, "/usr/local/bin/dev-cache");
    sender.own_pid.set(20);
    let told = std::cell::RefCell::new(Vec::new());
    let out = w.run_in(args, &RealFs, &sys, &|line| {
        told.borrow_mut().push(line.clone());
        let out = w.run_in(&cancel_args("10"), &RealFs, &sender, &|_| ());
        assert_eq!(field(result(&out), "outcome"), Some("done"));
    });
    assert_eq!(out.exit_code, 130, "{:?}", out.lines);
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    assert_eq!(told.borrow().len(), 1);
    assert!(!mark.exists());
    assert!(!mark.with_extension("running").exists());
    assert_eq!(std::fs::read_to_string(file).unwrap(), PREVIOUS_STATE);
}

#[test]
fn an_eject_cancelled_after_taking_the_lock_records_cancelled() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    // Let the preflight check pass and cancel at the first check with the lock.
    sys.cancel_from.set(Some(2));
    let out = w.run_in(&EJECT, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 130);
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    let doc = Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap();
    let action = doc.get("last_action").unwrap();
    assert_eq!(field(action, "id"), Some("eject"));
    assert_eq!(field(action, "outcome"), Some("cancelled"));
    assert!(action.get("ended_at").is_some());
}

#[test]
fn an_eject_cancelled_under_the_lock_of_another_copy_writes_nothing() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let file = paths.adapter_state_file();
    std::fs::write(&file, PREVIOUS_STATE).unwrap();
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let mark = paths.cancel_mark(10, 1_000_010);
    // Cancelled as the lock comes free, after another copy took the service.
    let out = w.run_in(&EJECT, &RealFs, &sys, &|_| {
        if let Some(lock) = lock.borrow_mut().take() {
            install_other_copy(&paths);
            std::fs::write(&mark, "").unwrap();
            lock.unlock().unwrap();
        }
    });
    assert_eq!(out.exit_code, 130);
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    assert_eq!(std::fs::read_to_string(file).unwrap(), PREVIOUS_STATE);
}

fn mounted_volume(paths: &Paths, sys: &FakeSys) -> (crate::testutil::Mounted, PathBuf) {
    let mount = paths.volumes_dir().join("devcache");
    let external = Paths::external_target(&mount);
    std::fs::create_dir_all(&external).unwrap();
    std::fs::write(
        mount.join(paths::MARKER_NAME),
        crate::volume::marker_text("U"),
    )
    .unwrap();
    sys.uuids.borrow_mut().insert(mount.clone(), "U".to_owned());
    RealFs.replace_symlink(&external, &paths.link()).unwrap();
    (crate::testutil::Mounted(mount), external)
}

#[test]
fn a_fresh_confirmation_without_a_stop_checks_where_the_link_ends() {
    for link_missing in [false, true] {
        let (w, paths) = set_up();
        let sys = FakeSys::new(&w.home(), Steps::none());
        let (fs, external) = mounted_volume(&paths, &sys);
        if link_missing {
            std::fs::remove_file(paths.link()).unwrap();
        }
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &fs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
        let (token, _) = token::issue(&ctx, "eject-force", &[]).unwrap();
        sys.run_proc(30, 1, "/usr/local/go/bin/go");
        sys.open.borrow_mut().push((
            external.join("go-build/x"),
            crate::sys::Proc {
                pid: 30,
                name: "go".to_owned(),
            },
        ));
        let out = w.run_in(
            &[
                "run",
                "eject-force",
                "--confirm",
                &token,
                "--json",
                "--contract",
                "1",
            ],
            &fs,
            &sys,
            &|_| (),
        );
        assert_eq!(field(result(&out), "outcome"), Some("needs_confirmation"));
        let doc =
            Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap();
        let action = doc.get("last_action").unwrap();
        let expected_link = if link_missing {
            assert_eq!(field(action, "outcome"), Some("refused"));
            paths.local_target()
        } else {
            let previous = Json::parse(PREVIOUS_STATE).unwrap();
            assert_eq!(Some(action), previous.get("last_action"));
            external
        };
        assert_eq!(std::fs::read_link(paths.link()).unwrap(), expected_link);
        assert!(sys.signals.borrow().is_empty());
    }
}

#[test]
fn a_renewed_question_without_a_token_fails_in_the_state_file_too() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = mounted_volume(&paths, &sys);
    let ctx = Ctx {
        paths: paths.clone(),
        fs: &fs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    let (token, _) = token::issue(&ctx, "eject-force", &[]).unwrap();
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    sys.open.borrow_mut().push((
        external.join("go-build/x"),
        crate::sys::Proc {
            pid: 30,
            name: "go".to_owned(),
        },
    ));
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let out = w.run_in(
        &[
            "run",
            "eject-force",
            "--confirm",
            &token,
            "--json",
            "--contract",
            "1",
        ],
        &fs,
        &sys,
        &|line| {
            // Told it waits for the lock, the token is claimed: no new one
            // can be stored. The holders it waits for come after.
            if field(line, "type") != Some("progress") {
                return;
            }
            let confirm = paths.state_dir().join("confirm");
            std::fs::remove_dir_all(&confirm).unwrap();
            std::fs::write(&confirm, "").unwrap();
            lock.borrow_mut().take().unwrap().unlock().unwrap();
        },
    );
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some("failed"), "{out:?}");
    let doc = Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap();
    let action = doc.get("last_action").unwrap();
    assert_eq!(field(action, "outcome"), Some("failed"));
    assert_eq!(field(action, "text"), field(reply, "text"));
}

#[test]
fn a_holder_that_comes_during_the_stop_is_asked_about() {
    // One never stopped ends it `held`, as the asking step does.
    for (program, outcome) in [
        ("/usr/bin/python3", "needs_confirmation"),
        ("/usr/libexec/backupd", "refused"),
    ] {
        came_during_the_stop(program, outcome);
    }
}

fn came_during_the_stop(program: &str, outcome: &str) {
    use crate::sys::{Proc, Signal};
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = mounted_volume(&paths, &sys);
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    sys.open.borrow_mut().push((
        external.join("go-build/x"),
        Proc {
            pid: 30,
            name: "go".to_owned(),
        },
    ));
    let first = w.run_in(
        &["run", "eject-force", "--json", "--contract", "1"],
        &fs,
        &sys,
        &|_| (),
    );
    let token = field(result(&first), "token").unwrap();
    // Not shown, it starts writing while go is stopped.
    sys.run_proc(40, 1, program);
    sys.open_after_signal.borrow_mut().push((
        external.join("go-mod/y"),
        Proc {
            pid: 40,
            name: program.rsplit('/').next().unwrap().to_owned(),
        },
    ));
    let out = w.run_in(
        &[
            "run",
            "eject-force",
            "--confirm",
            token,
            "--json",
            "--contract",
            "1",
        ],
        &fs,
        &sys,
        &|_| (),
    );
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some(outcome), "{out:?}");
    let asked: Vec<i64> = reply
        .get("holders")
        .and_then(Json::as_array)
        .unwrap()
        .iter()
        .filter_map(|h| h.get("pid").and_then(Json::as_i64))
        .collect();
    assert_eq!(asked, [40]);
    assert_eq!(*sys.signals.borrow(), [(30, Signal::Int)]);
    assert!(sys.unmounted.borrow().is_empty());
}

#[test]
fn what_a_confirmed_holder_started_and_outlived_the_stop_ends_held() {
    use crate::sys::{Proc, Signal};
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = mounted_volume(&paths, &sys);
    sys.run_proc(30, 1, "/usr/local/go/bin/go");
    sys.open.borrow_mut().push((
        external.join("go-build/x"),
        Proc {
            pid: 30,
            name: "go".to_owned(),
        },
    ));
    let first = w.run_in(
        &["run", "eject-force", "--json", "--contract", "1"],
        &fs,
        &sys,
        &|_| (),
    );
    let token = field(result(&first), "token").unwrap();
    // go starts a test binary after the question, which hangs in the
    // kernel: no signal ends it, and launchd takes it when go ends.
    sys.run_proc(31, 30, "/tmp/go-build1/b001/x.test");
    sys.ends_at.borrow_mut().insert(31, None);
    sys.open.borrow_mut().push((
        external.join("go-build/y"),
        Proc {
            pid: 31,
            name: "x.test".to_owned(),
        },
    ));
    let out = w.run_in(
        &[
            "run",
            "eject-force",
            "--confirm",
            token,
            "--json",
            "--contract",
            "1",
        ],
        &fs,
        &sys,
        &|_| (),
    );
    let reply = result(&out);
    assert_eq!(field(reply, "outcome"), Some("refused"), "{out:?}");
    assert_eq!(field(reply, "code"), Some("held"));
    let signals = sys.signals.borrow();
    assert!(signals.contains(&(31, Signal::Kill)), "{signals:?}");
}

struct HolderAfterFlip<'a> {
    mounted: &'a crate::testutil::Mounted,
    sys: &'a FakeSys,
}

impl Fs for HolderAfterFlip<'_> {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.mounted.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.mounted.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.mounted.replace_symlink(target, link)?;
        self.sys.run_proc(30, 1, "/usr/local/go/bin/go");
        self.sys.open.borrow_mut().push((
            self.mounted.0.join("dev-cache/go-build/x"),
            crate::sys::Proc {
                pid: 30,
                name: "go".into(),
            },
        ));
        Ok(())
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.mounted.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.mounted.remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        self.mounted.symlink_metadata(path)
    }
}

#[test]
fn a_fresh_confirmation_after_stopping_a_build_records_the_refusal() {
    use crate::state::{Previous, Status, ToolRecord};
    use crate::sys::{Proc, Signal};
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (mounted, _) = mounted_volume(&paths, &sys);
    let fs = HolderAfterFlip {
        mounted: &mounted,
        sys: &sys,
    };
    let mut state = State::load(&fs, &paths).unwrap().unwrap();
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
    state.save(&fs, &paths).unwrap();
    std::fs::write(paths.adapter_state_file(), PREVIOUS_STATE).unwrap();
    sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    sys.procs.borrow_mut().push(Proc {
        pid: 7,
        name: "cargo".into(),
    });
    let first = w.run_in(
        &["run", "eject-force", "--json", "--contract", "1"],
        &fs,
        &sys,
        &|_| (),
    );
    let token = field(result(&first), "token").unwrap();
    let out = w.run_in(
        &[
            "run",
            "eject-force",
            "--confirm",
            token,
            "--json",
            "--contract",
            "1",
        ],
        &fs,
        &sys,
        &|_| (),
    );
    assert_eq!(field(result(&out), "outcome"), Some("needs_confirmation"));
    assert_eq!(*sys.signals.borrow(), [(7, Signal::Int)]);
    assert_eq!(
        std::fs::read_link(paths.link()).unwrap(),
        paths.local_target()
    );
    assert!(sys.unmounted.borrow().is_empty());
    let doc = Json::parse(&std::fs::read_to_string(paths.adapter_state_file()).unwrap()).unwrap();
    let action = doc.get("last_action").unwrap();
    assert_eq!(field(action, "outcome"), Some("refused"));
    assert_eq!(field(action, "id"), Some("eject-force"));
    assert!(action.get("ended_at").is_some());
    assert!(field(action, "text").unwrap().starts_with("not ejected: "));
}

#[test]
fn a_confirmation_that_expires_waiting_for_the_lock_asks_again() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let (fs, external) = mounted_volume(&paths, &sys);
    let state_file = paths.adapter_state_file();
    std::fs::write(&state_file, PREVIOUS_STATE).unwrap();
    let ctx = Ctx {
        paths: paths.clone(),
        fs: &fs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    let (token, expires_at) = token::issue(&ctx, "eject-force", &[]).unwrap();
    let lock = std::cell::RefCell::new(Some(flock(&paths)));
    let out = w.run_in(
        &[
            "run",
            "eject-force",
            "--confirm",
            &token,
            "--json",
            "--contract",
            "1",
        ],
        &fs,
        &sys,
        &|_| {
            sys.now.set(
                std::time::UNIX_EPOCH
                    + std::time::Duration::from_secs(u64::try_from(expires_at).unwrap()),
            );
            lock.borrow_mut().take().unwrap().unlock().unwrap();
        },
    );
    let result = result(&out);
    assert_eq!(field(result, "outcome"), Some("needs_confirmation"));
    assert_ne!(field(result, "token"), Some(token.as_str()));
    assert_eq!(result.get("holders").unwrap().as_array().unwrap().len(), 0);
    assert_eq!(std::fs::read_to_string(state_file).unwrap(), PREVIOUS_STATE);
    assert_eq!(std::fs::read_link(paths.link()).unwrap(), external);
    assert!(sys.signals.borrow().is_empty());
    assert!(sys.unmounted.borrow().is_empty());
}

#[test]
fn a_claimed_token_cannot_be_used_again_even_if_cleanup_fails() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let mut ctx = Ctx {
        paths,
        fs: &RealFs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    let (token, _) = token::issue(&ctx, "eject-force", &[]).unwrap();
    let fs = crate::testutil::FailFs(Steps::failing_at(0));
    ctx.fs = &fs;
    assert!(
        token::take(&ctx, &token, "eject-force")
            .unwrap()
            .holders
            .is_empty()
    );
    assert_eq!(token::take(&ctx, &token, "eject-force"), None);
}

#[test]
fn the_token_sweep_removes_only_what_ended_or_expired() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    sys.run_proc(20, 1, "/usr/local/bin/dev-cache");
    let ctx = Ctx {
        paths,
        fs: &RealFs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    let (token, expires_at) = token::issue(&ctx, "eject-force", &[]).unwrap();
    let dir = ctx.paths.state_dir().join("confirm");
    let claimed =
        |at: i64| format!(r#"{{"command":"eject-force","expires_at":{at},"holders":[]}}"#);
    let kept = [
        // Its writer, 20, still runs.
        (dir.join(format!(".{token}.tmp-20-0")), String::new()),
        // Being taken, and still good.
        (dir.join(format!("{token}.claimed-20")), claimed(expires_at)),
    ];
    let other = "0123456789abcdef0123456789abcdef";
    let gone = [
        // Its writer, 21, ended mid-write.
        (dir.join(format!(".{token}.tmp-21-3")), String::new()),
        // Taken by a process that ended before removing it, and expired.
        (
            dir.join(format!("{other}.claimed-21")),
            claimed(expires_at - token::LIFE),
        ),
    ];
    for (path, text) in kept.iter().chain(&gone) {
        std::fs::write(path, text).unwrap();
    }
    token::issue(&ctx, "eject-force", &[]).unwrap();
    for (path, _) in &kept {
        assert!(path.exists(), "{}", path.display());
    }
    for (path, _) in &gone {
        assert!(!path.exists(), "{}", path.display());
    }
}

#[test]
fn a_run_clears_what_ended_commands_left_in_the_cancel_folder() {
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    sys.run_proc(20, 1, "/usr/local/bin/dev-cache");
    let dir = paths.cancel_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let kept = ["20-1000020.running", ".20-1000020.tmp-20-0", "x"];
    // Ended by SIGTERM before removing its registration, a mark for it,
    // and a mark whose writer ended mid-write.
    let gone = ["30-5.running", "30-5", ".30-5.tmp-31-0"];
    for name in kept.iter().chain(&gone) {
        std::fs::write(dir.join(name), "").unwrap();
    }
    let out = w.run_in(&EJECT, &RealFs, &sys, &|_| ());
    assert_eq!(field(result(&out), "code"), Some("no_volume"));
    for name in kept {
        assert!(dir.join(name).exists(), "{name}");
    }
    for name in gone {
        assert!(!dir.join(name).exists(), "{name}");
    }
}

#[test]
fn a_token_is_good_once_for_its_command_until_it_expires() {
    use super::token::{LIFE, Shown, issue, take};
    use crate::force::{Holding, Mode};
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let ctx = Ctx {
        paths: paths.clone(),
        fs: &RealFs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    let holder = Holding {
        proc: crate::sys::Proc {
            pid: 7,
            name: "go".to_owned(),
        },
        started_at: 3,
        mode: Mode::Cwd,
        path: None,
        stoppable: false,
        folder: None,
        started_by: None,
        started: Vec::new(),
    };
    let shown = Shown {
        pid: 7,
        started_at: 3,
        stoppable: false,
    };
    let (token, expires_at) = issue(&ctx, "eject-force", std::slice::from_ref(&holder)).unwrap();
    assert_eq!(token.len(), 32);
    assert_eq!(expires_at, crate::events::secs(sys.now()) + LIFE);
    let claimed = take(&ctx, &token, "eject-force").unwrap();
    assert_eq!(
        (claimed.expires_at, claimed.holders),
        (expires_at, vec![shown])
    );
    // Once.
    assert_eq!(take(&ctx, &token, "eject-force"), None);
    // For its command only, and used up by trying another.
    let (token, _) = issue(&ctx, "eject-force", &[]).unwrap();
    assert_eq!(take(&ctx, &token, "prune"), None);
    assert_eq!(take(&ctx, &token, "eject-force"), None);
    // Until it expires; an expired one is removed when the next is made.
    let life = std::time::Duration::from_secs(u64::try_from(LIFE).unwrap());
    let (late, _) = issue(&ctx, "eject-force", &[]).unwrap();
    sys.sleep(life);
    assert_eq!(take(&ctx, &late, "eject-force"), None);
    let (old, _) = issue(&ctx, "eject-force", &[]).unwrap();
    sys.sleep(life);
    let (fresh, _) = issue(&ctx, "eject-force", &[]).unwrap();
    assert!(!paths.state_dir().join("confirm").join(&old).exists());
    assert!(
        take(&ctx, &fresh, "eject-force")
            .unwrap()
            .holders
            .is_empty()
    );
    // Nothing but a token names a file.
    std::fs::write(paths.state_dir().join("x"), "{}").unwrap();
    for bad in ["../x", "", &"g".repeat(32), &"a".repeat(33)] {
        assert_eq!(take(&ctx, bad, "eject-force"), None, "{bad}");
    }
    assert!(paths.state_dir().join("x").exists(), "left alone");
}

#[test]
fn a_confirmation_covers_whom_it_showed_in_their_role_and_what_they_started() {
    use super::token::Shown;
    use crate::force::{Holding, Mode};
    let (w, paths) = set_up();
    let sys = FakeSys::new(&w.home(), Steps::none());
    // go (7) started compile (8), which started link (9); 30 runs apart.
    sys.run_proc(7, 1, "/usr/local/go/bin/go");
    sys.run_proc(8, 7, "/x/compile");
    sys.run_proc(9, 8, "/x/link");
    sys.run_proc(30, 1, "/bin/zsh");
    let ctx = Ctx {
        paths,
        fs: &RealFs,
        sys: &sys,
        exe: PathBuf::from("/a/dev-cache"),
    };
    let holding = |pid: u32, stoppable: bool| Holding {
        proc: crate::sys::Proc {
            pid,
            name: "p".to_owned(),
        },
        started_at: 1_000_000 + i64::from(pid),
        mode: Mode::Write,
        path: None,
        stoppable,
        folder: None,
        started_by: None,
        started: Vec::new(),
    };
    let shown = |pid: u32, stoppable: bool| Shown {
        pid,
        started_at: 1_000_000 + i64::from(pid),
        stoppable,
    };
    let uncovered = |shown: &[Shown], holders: &[Holding]| -> Vec<u32> {
        run::uncovered(&ctx, shown, holders)
            .unwrap()
            .iter()
            .map(|h| h.proc.pid)
            .collect()
    };
    let go = [shown(7, true)];
    // Shown, and what it started since, at any depth.
    assert!(uncovered(&go, &[holding(7, true), holding(8, true), holding(9, true)]).is_empty());
    // Someone else is not.
    assert_eq!(uncovered(&go, &[holding(30, true)]), [30]);
    assert_eq!(uncovered(&go, &[holding(30, false)]), [30]);
    // Shown to be left running, it is not stopped without asking again;
    // the other way is fine.
    let left = [shown(7, false)];
    assert_eq!(
        uncovered(&left, &[holding(7, true), holding(9, true)]),
        [7, 9]
    );
    assert!(uncovered(&left, &[holding(7, false), holding(9, false)]).is_empty());
    // Another process with the pid is not the one shown.
    let mut later = holding(7, true);
    later.started_at += 5;
    assert_eq!(uncovered(&go, &[later]), [7]);
    // The nearest one shown above it decides.
    assert_eq!(
        uncovered(&[shown(7, true), shown(8, false)], &[holding(9, true)]),
        [9]
    );
}

#[test]
fn a_cancelled_grant_access_removes_its_job_and_leaves_the_state_file_unchanged() {
    let (w, paths) = set_up();
    let file = paths.adapter_state_file();
    std::fs::write(&file, PREVIOUS_STATE).unwrap();
    let mark = paths.cancel_mark(10, 1_000_010);
    let cancel = || {
        std::fs::create_dir_all(paths.cancel_dir()).unwrap();
        std::fs::write(&mark, "").unwrap();
    };
    // While it waits for an answer: the job goes, as after the wait.
    cancel();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let before = sys.now.get();
    let out = w.run_in(&GRANT, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 130, "{:?}", out.lines);
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    assert!(
        field(result(&out), "text")
            .unwrap()
            .contains("macOS dialog")
    );
    assert_eq!(sys.now.get(), before, "it did not wait");
    assert_eq!(sys.jobs_stopped.borrow().len(), 1);
    assert!(!paths.access_file().exists());
    assert!(!mark.exists());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), PREVIOUS_STATE);
    // While it waits for the lock to record an answer: none is recorded.
    cancel();
    let _lock = flock(&paths);
    let sys = FakeSys::new(&w.home(), Steps::none());
    *sys.job_answer.borrow_mut() = Some(("granted".to_owned(), "ok".to_owned()));
    let before = sys.now.get();
    let out = w.run_in(&GRANT, &RealFs, &sys, &|_| ());
    assert_eq!(out.exit_code, 130, "{:?}", out.lines);
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    // Not after its 5 minutes: at once.
    assert!(sys.now.get().duration_since(before).unwrap().as_secs() < 2);
    assert!(!paths.access_file().exists());
    assert_eq!(std::fs::read_to_string(file).unwrap(), PREVIOUS_STATE);
}

#[test]
fn a_cancelled_grant_access_before_setup_leaves_the_state_file_absent() {
    let w = World::new();
    let paths = Paths::from_env(|k| w.env.get(k).cloned()).unwrap();
    let file = w.dir.path().join("answers.json");
    std::fs::write(&file, "{}").unwrap();
    std::fs::create_dir_all(paths.cancel_dir()).unwrap();
    std::fs::write(paths.cancel_mark(10, 1_000_010), "").unwrap();
    let sys = FakeSys::new(&w.home(), Steps::none());
    let out = w.run_in(
        &[
            "grant-access",
            "--answers",
            file.to_str().unwrap(),
            "--json",
            "--contract",
            "1",
        ],
        &RealFs,
        &sys,
        &|_| (),
    );
    assert_eq!(out.exit_code, 130);
    assert_eq!(field(result(&out), "outcome"), Some("cancelled"));
    assert!(!paths.adapter_state_file().exists());
    assert!(!paths.state_file().exists());
    assert!(!paths.access_file().exists());
}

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
