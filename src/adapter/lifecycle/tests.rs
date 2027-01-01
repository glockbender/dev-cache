use std::cell::RefCell;
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use crate::adapter::{Env, Output, run};
use crate::fs::{Fs, RealFs};
use crate::json::Json;
use crate::paths::{self, Paths};
use crate::state::{State, Status};
use crate::sys::Sys;
use crate::testutil::{FailFs, FakeSys, Mounted, REQUIREMENT, Steps, TempDir};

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
        std::fs::create_dir_all(dir.path().join("volumes")).unwrap();
        let mut env = BTreeMap::new();
        env.insert("HOME".to_owned(), home.display().to_string());
        env.insert(
            "DEV_CACHE_VOLUMES_DIR".to_owned(),
            dir.path().join("volumes").display().to_string(),
        );
        env.insert("PATH".to_owned(), "/nonexistent".to_owned());
        Self { dir, env }
    }

    fn paths(&self) -> Paths {
        Paths::from_env(|k| self.env.get(k).cloned()).unwrap()
    }

    fn sys(&self) -> FakeSys {
        FakeSys::new(self.paths().home(), Steps::none())
    }

    /// `adapter <command> --json --contract 1 <rest>`.
    fn run(&self, command: &[&str], fs: &dyn Fs, sys: &dyn Sys) -> Output {
        self.run_told(command, fs, sys, &|_| ())
    }

    fn run_told(
        &self,
        command: &[&str],
        fs: &dyn Fs,
        sys: &dyn Sys,
        progress: &dyn Fn(&Json),
    ) -> Output {
        let mut args: Vec<String> = command.iter().map(|&a| a.to_owned()).collect();
        args.extend(["--json", "--contract", "1"].map(str::to_owned));
        let env = Env {
            get: &|k| self.env.get(k).cloned(),
            fs,
            sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        run(&args, &env, progress)
    }

    /// An answers file with `tools`, and `volume` when given.
    fn answers(&self, tools: &[&str], volume: Option<&str>) -> String {
        let mut pairs = vec![(
            "tools".to_owned(),
            Json::Arr(tools.iter().map(|&t| Json::str(t)).collect()),
        )];
        if let Some(v) = volume {
            pairs.push(("volume".to_owned(), Json::str(v)));
        }
        self.answers_text(&Json::Obj(pairs).to_line())
    }

    fn answers_text(&self, text: &str) -> String {
        let file = self.dir.path().join("answers.json");
        std::fs::write(&file, text).unwrap();
        file.display().to_string()
    }

    /// `setup` with `tools` on the volume `devcache`.
    fn setup(&self, tools: &[&str], fs: &dyn Fs, sys: &dyn Sys) -> Output {
        let file = self.answers(tools, None);
        self.run(&["setup", "--answers", &file], fs, sys)
    }

    /// The volume `devcache` attached, marked or not, and the file system
    /// that sees it as a mount point.
    fn mount(&self, sys: &FakeSys, marked: bool) -> Mounted {
        let mount = self.paths().volumes_dir().join("devcache");
        std::fs::create_dir_all(&mount).unwrap();
        if marked {
            std::fs::write(
                mount.join(paths::MARKER_NAME),
                crate::volume::marker_text("U"),
            )
            .unwrap();
        }
        sys.uuids.borrow_mut().insert(mount.clone(), "U".to_owned());
        Mounted(mount)
    }

    /// The access record, in `state`.
    fn access(&self, state: &str) {
        let paths = self.paths();
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        let record = Json::obj([
            ("version", Json::Int(1)),
            ("state", Json::str(state)),
            ("requirement", Json::str(REQUIREMENT)),
            ("certificate_sha1", Json::Null),
            ("changed_at", Json::Int(1)),
        ]);
        std::fs::write(paths.access_file(), record.to_line()).unwrap();
    }

    fn access_state(&self) -> Option<String> {
        let text = std::fs::read_to_string(self.paths().access_file()).ok()?;
        Json::parse(&text)
            .unwrap()
            .get("state")
            .and_then(Json::as_str)
            .map(str::to_owned)
    }

    /// Agent Watch's state file.
    fn doc(&self) -> Json {
        Json::parse(&std::fs::read_to_string(self.paths().adapter_state_file()).unwrap()).unwrap()
    }

    fn state(&self) -> Option<State> {
        State::load(&RealFs, &self.paths()).unwrap()
    }

    /// The LaunchAgent of another copy.
    fn other_copy(&self) {
        let paths = self.paths();
        std::fs::create_dir_all(paths.launch_agents_dir()).unwrap();
        std::fs::write(
            paths.agent_plist(),
            crate::agent::plist_text(Path::new("/other/dev-cache"), &paths, &[]),
        )
        .unwrap();
    }
}

fn result(out: &Output) -> &Json {
    let last = out.lines.last().unwrap();
    assert_eq!(last.get("type").unwrap().as_str(), Some("result"));
    last
}

fn field<'a>(json: &'a Json, key: &str) -> Option<&'a str> {
    json.get(key).and_then(Json::as_str)
}

fn text(out: &Output) -> &str {
    field(result(out), "text").unwrap()
}

/// The exit code, the outcome and the code.
fn ended(out: &Output) -> (u8, &str, Option<&str>) {
    let r = result(out);
    (
        out.exit_code,
        field(r, "outcome").unwrap(),
        field(r, "code"),
    )
}

fn at<'a>(json: &'a Json, keys: &[&str]) -> &'a Json {
    keys.iter().fold(json, |j, k| j.get(k).unwrap())
}

const DONE: (u8, &str, Option<&str>) = (0, "done", None);

#[test]
fn setup_without_the_disk_sets_up_and_leaves_access_needed() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    let out = w.setup(&["go-build", "uv"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(
        text(&out).contains("go-build, uv on the devcache disk")
            && text(&out).contains("kept on this Mac"),
        "{}",
        text(&out)
    );
    // The steps, each a log line.
    assert!(out.lines.len() > 2);
    assert!(
        out.lines[..out.lines.len() - 1]
            .iter()
            .all(|l| field(l, "type") == Some("log"))
    );
    let state = w.state().unwrap();
    assert_eq!(state.volume_name, "devcache");
    assert!(
        ["go-build", "uv"]
            .iter()
            .all(|id| state.tools[*id].status == Status::Enabled)
    );
    assert_eq!(
        std::fs::read_link(paths.link()).unwrap(),
        paths.local_target()
    );
    assert_eq!(w.access_state().as_deref(), Some("needed"));
    assert!(sys.loaded.get() && paths.agent_plist().exists());
    let doc = w.doc();
    assert_eq!(field(at(&doc, &["last_action"]), "id"), Some("setup"));
    assert_eq!(field(at(&doc, &["last_action"]), "outcome"), Some("done"));
    assert_eq!(field(&doc, "setup"), Some("done"));

    // Other answers: the caches not chosen go back, and the record stays.
    w.access("denied");
    let out = w.setup(&["go-build"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    let state = w.state().unwrap();
    assert!(!state.tools.contains_key("uv"));
    assert_eq!(state.tools["go-build"].status, Status::Enabled);
    assert_eq!(
        w.access_state().as_deref(),
        Some("denied"),
        "never over one"
    );
}

#[test]
fn a_wrong_answer_is_refused_naming_the_question_and_changes_nothing() {
    let w = World::new();
    let sys = w.sys();
    for (answers, says) in [
        ("{}", "Caches to move: no answer"),
        (r#"{"tools":["uv","uv-isolated"]}"#, "uv-isolated"),
        (
            r#"{"tools": "go-build"}"#,
            "Caches to move: the answer is not a list",
        ),
        (r#"{"tools": [1]}"#, "Caches to move: an answer is not text"),
        (
            r#"{"tools": ["go-build", "nope"]}"#,
            "Caches to move: no `nope`",
        ),
        (r#"{"tools": [], "volume": "a/b"}"#, "Volume name"),
        (r#"{"tools": [], "volume": 7}"#, "Volume name"),
        ("[]", "is not a JSON object"),
    ] {
        let file = w.answers_text(answers);
        let out = w.run(&["setup", "--answers", &file], &RealFs, &sys);
        assert_eq!(ended(&out), (1, "refused", Some("answers")), "{answers}");
        assert!(text(&out).contains(says), "{answers}: {}", text(&out));
    }
    let missing = w.dir.path().join("none.json").display().to_string();
    let out = w.run(&["setup", "--answers", &missing], &RealFs, &sys);
    assert_eq!(ended(&out), (1, "refused", Some("answers")));
    // Without an answers file, setup is not even started.
    let out = w.run(&["setup"], &RealFs, &sys);
    assert_eq!(ended(&out), (2, "refused", Some("arguments")));
    assert!(text(&out).contains("--answers"));
    assert!(w.state().is_none() && w.access_state().is_none());
}

#[test]
fn uv_isolated_in_a_test_copy_cannot_install_or_remove_commands_outside_home() {
    use std::fs;
    use std::os::unix::fs::symlink;
    let mut w = World::new();
    w.env.insert(
        "DEV_CACHE_SANDBOX".into(),
        w.dir.path().display().to_string(),
    );
    let sys = w.sys();
    let local = w.paths().home().join(".local");
    let other = w.dir.path().join("outside");
    fs::create_dir(&other).unwrap();
    symlink(&other, &local).unwrap();
    let setup = || w.setup(&["uv-isolated"], &RealFs, &sys);
    assert_ne!(ended(&setup()), DONE);
    assert!(!other.join("bin").exists());
    fs::remove_file(&local).unwrap();
    assert_eq!(ended(&setup()), DONE);
    let bin = local.join("bin");
    let moved = other.join("bin");
    fs::rename(&bin, &moved).unwrap();
    symlink(&moved, &bin).unwrap();
    assert_ne!(ended(&w.setup(&[], &RealFs, &sys)), DONE);
    assert!(moved.join("uv").is_symlink());
}

#[test]
fn setup_without_access_is_refused_while_the_disk_is_attached() {
    let w = World::new();
    let sys = w.sys();
    let fs = w.mount(&sys, true);
    // No record: setup would write `needed`, and macOS would ask.
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(
        ended(&out),
        (1, "refused", Some("no_access")),
        "{:?}",
        out.lines
    );
    assert!(text(&out).contains("allow access first"));
    assert!(w.state().is_none(), "nothing written");
    assert!(
        w.access_state().is_none(),
        "a refused setup writes no record"
    );
    assert_eq!(sys.probes.get(), 0, "nothing of the volume read");
    w.access("denied");
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(ended(&out), (1, "refused", Some("no_access")));
    assert!(text(&out).contains("denied"));
    // Access that cannot be told: nothing changes either.
    std::fs::write(w.paths().access_file(), "not a record").unwrap();
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(ended(&out), (1, "failed", None));
    assert!(w.state().is_none());
    // Granted: set up on the disk.
    w.access("granted");
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(!text(&out).contains("kept on this Mac"));
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        Paths::external_target(&fs.0)
    );
    assert_eq!(w.state().unwrap().volume_uuid.as_deref(), Some("U"));
}

#[test]
fn setup_asks_before_it_takes_an_unmarked_volume() {
    let w = World::new();
    let sys = w.sys();
    let fs = w.mount(&sys, false);
    w.access("granted");
    let marker = fs.0.join(paths::MARKER_NAME);
    let ask = |tools: &[&str], token: Option<&str>| {
        let file = w.answers(tools, None);
        let mut args = vec!["setup", "--answers", &file];
        if let Some(t) = token {
            args.extend(["--confirm", t]);
        }
        w.run(&args, &fs, &sys)
    };
    let out = ask(&["go-build"], None);
    assert_eq!(
        ended(&out),
        (0, "needs_confirmation", None),
        "{:?}",
        out.lines
    );
    let r = result(&out);
    assert!(text(&out).contains("take the volume at"), "{}", text(&out));
    assert_eq!(r.get("holders"), Some(&Json::Arr(Vec::new())));
    assert!(r.get("expires_at").and_then(Json::as_i64).is_some());
    let token = field(r, "token").unwrap().to_owned();
    assert!(
        w.state().is_none() && !marker.exists(),
        "nothing changed yet"
    );
    assert_eq!(w.access_state().as_deref(), Some("granted"));
    // A token for other answers is not one for these: asked again.
    let out = ask(&["go-build", "uv"], Some(&token));
    assert_eq!(ended(&out).1, "needs_confirmation");
    // Used once: the token handed out before is gone.
    let again = field(result(&out), "token").unwrap().to_owned();
    let out = ask(&["go-build"], Some(&token));
    assert_eq!(ended(&out).1, "needs_confirmation");
    assert!(!marker.exists());
    // The answers it was handed out for: set up, the volume marked.
    let token = field(result(&out), "token").unwrap().to_owned();
    assert_ne!(token, again);
    let out = ask(&["go-build"], Some(&token));
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(std::fs::read_to_string(&marker).unwrap().contains('U'));
    assert_eq!(w.state().unwrap().volume_uuid.as_deref(), Some("U"));
    // Nothing left to ask about.
    let out = ask(&["go-build"], None);
    assert_eq!(ended(&out), DONE);
}

#[test]
fn setup_moves_the_service_of_another_copy_only_after_asking() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    w.other_copy();
    let out = w.setup(&["go-build"], &RealFs, &sys);
    assert_eq!(ended(&out).1, "needs_confirmation");
    assert!(
        text(&out).contains("move the service from /other/dev-cache to this copy, /a/dev-cache"),
        "{}",
        text(&out)
    );
    assert_eq!(
        crate::agent::program(&ctx(&paths, &sys)),
        Some(PathBuf::from("/other/dev-cache"))
    );
    let token = field(result(&out), "token").unwrap().to_owned();
    let file = w.answers(&["go-build"], None);
    let out = w.run(
        &["setup", "--answers", &file, "--confirm", &token],
        &RealFs,
        &sys,
    );
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(
        crate::agent::program(&ctx(&paths, &sys)),
        Some(PathBuf::from("/a/dev-cache"))
    );
    assert!(sys.loaded.get());
}

#[test]
fn a_confirmed_setup_moves_the_service_before_it_refuses_for_access() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    let fs = w.mount(&sys, true);
    w.other_copy();
    let file = w.answers(&["go-build"], None);
    let out = w.run(&["setup", "--answers", &file], &fs, &sys);
    let token = field(result(&out), "token").unwrap().to_owned();
    let out = w.run(
        &["setup", "--answers", &file, "--confirm", &token],
        &fs,
        &sys,
    );
    assert_eq!(
        ended(&out),
        (1, "refused", Some("no_access")),
        "{:?}",
        out.lines
    );
    assert!(text(&out).contains("now runs this copy"), "{}", text(&out));
    // `grant-access` from this copy is no longer refused for the service.
    assert_eq!(crate::agent::other_copy(&ctx(&paths, &sys)), None);
    // Its first run finds the gate closed until `grant-access`.
    assert_eq!(w.access_state().as_deref(), Some("needed"));
    assert_eq!(sys.probes.get(), 0);
}

#[test]
fn a_moved_service_is_loaded_only_after_access_is_recorded_needed() {
    for at in 0..64 {
        let w = World::new();
        let steps = Steps::none();
        let sys = FakeSys::new(w.paths().home(), steps.clone());
        let fs = w.mount(&sys, true);
        w.other_copy();
        let file = w.answers(&["go-build"], None);
        let out = w.run(&["setup", "--answers", &file], &fs, &sys);
        let token = field(result(&out), "token").unwrap().to_owned();
        steps.reset(Some(at));
        let out = w.run(
            &["setup", "--answers", &file, "--confirm", &token],
            &fs,
            &sys,
        );
        // The load fails: by then the record is there.
        if text(&out).contains("agent load") {
            assert_eq!(ended(&out), (1, "failed", None), "{:?}", out.lines);
            assert_eq!(w.access_state().as_deref(), Some("needed"));
            return;
        }
    }
    panic!("the service was never loaded");
}

fn ctx<'a>(paths: &Paths, sys: &'a FakeSys) -> crate::app::Ctx<'a> {
    crate::app::Ctx {
        paths: paths.clone(),
        fs: &RealFs,
        sys,
        exe: PathBuf::from("/a/dev-cache"),
    }
}

#[test]
fn every_lifecycle_command_but_setup_refuses_another_copy() {
    let w = World::new();
    let sys = w.sys();
    assert_eq!(ended(&w.setup(&["go-build"], &RealFs, &sys)), DONE);
    w.other_copy();
    let before = std::fs::read_to_string(w.paths().agent_plist()).unwrap();
    for command in ["repair", "uninstall", "start", "stop"] {
        let out = w.run(&[command], &RealFs, &sys);
        assert_eq!(ended(&out), (1, "refused", Some("other_copy")), "{command}");
        assert!(text(&out).contains("/other/dev-cache"));
    }
    assert_eq!(
        std::fs::read_to_string(w.paths().agent_plist()).unwrap(),
        before
    );
    // A stopped service of another copy is still that copy's.
    let paths = w.paths();
    let other = crate::app::Ctx {
        exe: PathBuf::from("/other/dev-cache"),
        ..ctx(&paths, &sys)
    };
    crate::agent::stop(&other).unwrap();
    let out = w.run(&["start"], &RealFs, &sys);
    assert_eq!(ended(&out), (1, "refused", Some("other_copy")));
    assert!(crate::agent::stopped(&other));
}

/// Fails on any look under the volumes folder or behind the link. The
/// folder itself, on the internal disk, may be listed.
struct NoVolume {
    volumes: PathBuf,
    link: PathBuf,
}

impl NoVolume {
    fn check(&self, path: &Path) {
        assert!(
            !path.starts_with(&self.volumes)
                && (!path.starts_with(&self.link) || path == self.link),
            "touched {}",
            path.display()
        );
    }
}

impl Fs for NoVolume {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.check(path);
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.check(path);
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, _: &Path, link: &Path) -> io::Result<()> {
        panic!("symlink {}", link.display())
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.check(path);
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
        if path != self.volumes {
            self.check(path);
        }
        RealFs.read_dir(path)
    }
}

#[test]
fn a_stopped_service_stays_stopped_across_doctor_repair_and_setup_until_start() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    let fs = w.mount(&sys, true);
    w.access("granted");
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(ended(&out), DONE);
    // A running service follows the disk: nothing to say.
    assert!(!text(&out).contains("eject"), "{}", text(&out));
    let guard = NoVolume {
        volumes: paths.volumes_dir().to_path_buf(),
        link: paths.link(),
    };
    let probes = sys.probes.get();
    let out = w.run(&["stop"], &guard, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    // The link stays on the disk, with nothing to move it off.
    assert!(text(&out).contains("dev-cache eject"), "{}", text(&out));
    assert!(!sys.loaded.get() && !paths.agent_plist().exists());
    let doc = w.doc();
    assert_eq!(field(at(&doc, &["service"]), "state"), Some("stopped"));
    assert_eq!(doc.get("advice"), Some(&Json::Null));
    assert_eq!(doc.get("repair_reason"), Some(&Json::Null));
    assert_eq!(field(at(&doc, &["last_action"]), "id"), Some("stop"));
    let out = w.run(&["stop"], &guard, &sys);
    assert!(text(&out).starts_with("The service was stopped already"));
    // `run doctor` passes, warning.
    let out = w.run(&["run", "doctor"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    // Repair and setup keep it stopped, and the link where they put it:
    // they say so as `stop` did, the link on the disk.
    let out = w.run(&["repair"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(crate::agent::stopped(&ctx(&paths, &sys)) && !sys.loaded.get());
    assert!(text(&out).contains("dev-cache eject"), "{}", text(&out));
    let out = w.setup(&["go-build", "uv"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(text(&out).contains("stays stopped"), "{}", text(&out));
    assert!(text(&out).contains("dev-cache eject"), "{}", text(&out));
    assert!(crate::agent::stopped(&ctx(&paths, &sys)) && !sys.loaded.get());
    // A stop says which variables apps lose at the next login.
    let out = w.run(&["stop"], &fs, &sys);
    assert!(
        text(&out).contains("do not get UV_CACHE_DIR"),
        "{}",
        text(&out)
    );
    let out = w.run(&["describe"], &RealFs, &sys);
    let setup = out.lines[0].get("setup").unwrap();
    assert_eq!(setup.get("starts_service"), Some(&Json::Bool(false)));
    // Started: loaded with a current property list.
    let probes_now = sys.probes.get();
    let out = w.run(&["start"], &guard, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(text(&out), "The service is running");
    assert!(sys.loaded.get() && crate::agent::plist_current(&ctx(&paths, &sys)));
    assert!(!paths.service_stopped().exists());
    // Already running: a run now, the page's Retry.
    let out = w.run(&["start"], &guard, &sys);
    assert_eq!(text(&out), "The service was running; a run starts now");
    assert_eq!(sys.kickstarts.get(), 1);
    assert_eq!(field(at(&w.doc(), &["last_action"]), "id"), Some("start"));
    assert_eq!(
        sys.probes.get(),
        probes_now,
        "start reads nothing of the volume"
    );
    assert!(probes > 0);
}

#[test]
fn the_lifecycle_commands_wait_10_s_for_the_lock_then_end_busy() {
    let w = World::new();
    let sys = w.sys();
    assert_eq!(ended(&w.setup(&["go-build"], &RealFs, &sys)), DONE);
    let paths = w.paths();
    let before = std::fs::read_to_string(paths.adapter_state_file()).unwrap();
    let file = std::fs::File::create(paths.lock_file()).unwrap();
    file.lock().unwrap();
    let answers = w.answers(&["go-build"], None);
    for command in [
        &["setup", "--answers", answers.as_str()][..],
        &["repair"],
        &["uninstall"],
        &["start"],
        &["stop"],
    ] {
        let sys = w.sys();
        let start = sys.now.get();
        let told = RefCell::new(Vec::new());
        let out = w.run_told(command, &RealFs, &sys, &|l| {
            told.borrow_mut().push(l.clone());
        });
        assert_eq!(ended(&out), (75, "refused", Some("busy")), "{command:?}");
        assert!(
            text(&out).contains("holds dev-cache's lock"),
            "{}",
            text(&out)
        );
        let waited = sys.now.get().duration_since(start).unwrap();
        assert!(
            waited.as_secs() >= 10 && waited.as_secs() <= 12,
            "{waited:?}"
        );
        assert_eq!(told.borrow().len(), 1, "told once whom it waits for");
    }
    assert_eq!(
        std::fs::read_to_string(paths.adapter_state_file()).unwrap(),
        before
    );
    // A cancel while waiting: nothing changed.
    let sys = w.sys();
    sys.cancel_from.set(Some(1));
    let out = w.run(&["stop"], &RealFs, &sys);
    assert_eq!(ended(&out), (130, "cancelled", None));
    assert!(paths.agent_plist().exists());
    drop(file);
}

#[test]
fn a_setup_cancelled_between_its_steps_leaves_what_repair_finishes() {
    let mut cancelled = 0;
    for from in 1..12 {
        let w = World::new();
        let sys = w.sys();
        sys.cancel_from.set(Some(from));
        let out = w.setup(&["go-build", "uv", "go-mod"], &RealFs, &sys);
        let (exit, outcome, _) = ended(&out);
        if outcome == "done" {
            continue;
        }
        cancelled += 1;
        assert_eq!(
            (exit, outcome),
            (130, "cancelled"),
            "{from}: {:?}",
            out.lines
        );
        if let Some(state) = w.state() {
            // Every cache recorded before any is changed, never none: the
            // page offers Repair, which sets up all three.
            assert_eq!(state.tools.len(), 3, "{from}");
            assert!(text(&out).contains("Repair"), "{from}: {}", text(&out));
            assert_eq!(field(&w.doc(), "setup"), Some("partial"), "{from}");
            assert_eq!(
                field(at(&w.doc(), &["last_action"]), "outcome"),
                Some("cancelled")
            );
            let sys = w.sys();
            let out = w.run(&["repair"], &RealFs, &sys);
            assert_eq!(ended(&out), DONE, "{from}: {:?}", out.lines);
            let state = w.state().unwrap();
            assert_eq!(state.tools.len(), 3, "{from}");
            assert!(
                state.tools.values().all(|r| r.status == Status::Enabled),
                "{from}"
            );
            assert_eq!(field(&w.doc(), "setup"), Some("done"), "{from}");
        }
    }
    assert!(cancelled >= 5, "{cancelled}");
}

/// [`FailFs`] that sees the volume at its path as a mount point.
struct FailMounted(std::rc::Rc<Steps>, PathBuf);

impl Fs for FailMounted {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        FailFs(self.0.clone()).create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        FailFs(self.0.clone()).write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        FailFs(self.0.clone()).replace_symlink(target, link)
    }
    fn create_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        FailFs(self.0.clone()).create_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        FailFs(self.0.clone()).remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        FailFs(self.0.clone()).remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        Mounted(self.1.clone()).symlink_metadata(path)
    }
}

/// `setup` with the answers in `file`, confirming what it asks.
fn setup_confirmed(w: &World, file: &str, fs: &dyn Fs, sys: &dyn Sys) -> Output {
    let out = w.run(&["setup", "--answers", file], fs, sys);
    if ended(&out).1 != "needs_confirmation" {
        return out;
    }
    let token = field(result(&out), "token").unwrap().to_owned();
    w.run(&["setup", "--answers", file, "--confirm", &token], fs, sys)
}

#[test]
fn a_setup_cancelled_as_a_step_before_its_save_fails_says_to_set_up_again() {
    let mut seen = 0;
    for looks in 1..6 {
        for at in 0..12 {
            let w = World::new();
            let steps = Steps::failing_at(at);
            let sys = FakeSys::new(w.paths().home(), steps.clone());
            sys.cancel_from.set(Some(looks));
            let out = w.setup(&["go-build"], &FailFs(steps), &sys);
            if ended(&out).1 != "cancelled" || !text(&out).contains("injected failure") {
                continue;
            }
            if w.state().is_none() {
                seen += 1;
                assert!(text(&out).ends_with("set up again"), "{}", text(&out));
            } else {
                assert!(text(&out).ends_with("Repair finishes it"), "{}", text(&out));
            }
        }
    }
    assert!(seen >= 1);
}

#[test]
fn a_cache_asked_for_again_while_restoring_is_set_up_by_repair() {
    let mut cancelled = 0;
    for looks in 1..5 {
        let w = World::new();
        let sys = w.sys();
        assert_eq!(ended(&w.setup(&["go-build", "uv"], &RealFs, &sys)), DONE);
        // A disable of uv cut off before it restored anything.
        let mut state = w.state().unwrap();
        state.tools.get_mut("uv").unwrap().status = Status::Restoring;
        state.save(&RealFs, &w.paths()).unwrap();
        let sys = w.sys();
        sys.cancel_from.set(Some(looks));
        let out = w.setup(&["go-build", "uv"], &RealFs, &sys);
        if ended(&out).1 != "cancelled" || !text(&out).contains("Repair") {
            continue;
        }
        cancelled += 1;
        let out = w.run(&["repair"], &RealFs, &w.sys());
        assert_eq!(ended(&out), DONE, "{looks}: {:?}", out.lines);
        let state = w.state().unwrap();
        assert_eq!(
            state.tools.keys().map(String::as_str).collect::<Vec<_>>(),
            ["go-build", "uv"],
            "{looks}"
        );
        assert!(
            state.tools.values().all(|r| r.status == Status::Enabled),
            "{looks}"
        );
    }
    assert!(cancelled >= 1);
}

#[test]
fn setup_on_a_disk_it_rejects_says_the_caches_stay_on_this_mac() {
    let w = World::new();
    let sys = w.sys();
    let fs = w.mount(&sys, false);
    // Marked by dev-cache for another disk, as a clone of one would be.
    std::fs::write(
        fs.0.join(paths::MARKER_NAME),
        crate::volume::marker_text("X"),
    )
    .unwrap();
    w.access("granted");
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(
        text(&out).starts_with("Set up: go-build, kept on this Mac: ")
            && text(&out).contains("is ignored: the marker names UUID X"),
        "{}",
        text(&out)
    );
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        w.paths().local_target()
    );
    // Agent Watch's status line says the same.
    let line = field(at(&w.doc(), &["status"]), "line").unwrap().to_owned();
    assert!(line.starts_with("Caches: local"), "{line}");
}

#[test]
fn setup_whose_switch_waits_says_the_caches_stay_on_this_mac_for_now() {
    let w = World::new();
    let sys = w.sys();
    w.access("granted");
    // Set up while the disk is away, then a build runs when it comes.
    assert_eq!(ended(&w.setup(&["cargo-build"], &RealFs, &sys)), DONE);
    let fs = w.mount(&sys, true);
    sys.procs.borrow_mut().push(crate::sys::Proc {
        pid: 7,
        name: "cargo".to_owned(),
    });
    sys.procs_for_calls.set(100);
    let out = w.setup(&["cargo-build"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        w.paths().local_target()
    );
    assert!(
        text(&out).contains("kept on this Mac while the switch to it waits; the service moves it"),
        "{}",
        text(&out)
    );
}

#[test]
fn a_setup_is_not_held_up_by_an_unanswered_question_to_eject() {
    let w = World::new();
    let sys = w.sys();
    w.access("granted");
    assert_eq!(ended(&w.setup(&["go-build"], &RealFs, &sys)), DONE);
    let fs = w.mount(&sys, true);
    let mount = w.paths().volumes_dir().join("devcache");
    std::fs::write(crate::switch::dirty_flag(&mount), "dirty\n").unwrap();
    let dir = w.paths().eject_wanted_dir();
    std::fs::create_dir_all(&dir).unwrap();
    let until = crate::events::secs(sys.now.get()) + 60;
    std::fs::write(dir.join(format!("until-{until}")), "").unwrap();
    let out = w.setup(&["go-build"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        Paths::external_target(&mount)
    );
}

#[test]
fn setup_and_repair_say_to_eject_when_cut_off_with_a_stopped_service_on_the_disk() {
    let mut said = 0;
    for at in 0..60 {
        let w = World::new();
        let steps = Steps::none();
        let sys = FakeSys::new(w.paths().home(), steps.clone());
        let mount = set_up_before(&w, &sys, &["go-build"]);
        let fs = FailMounted(steps.clone(), mount);
        assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
        steps.reset(Some(at));
        let out = w.setup(&["go-build", "uv"], &fs, &sys);
        steps.reset(None);
        let (_, outcome, _) = ended(&out);
        if outcome == "failed" && std::fs::read_link(w.paths().link()).is_ok() {
            said += 1;
            assert!(
                text(&out).contains("dev-cache eject"),
                "{at}: {}",
                text(&out)
            );
        }
    }
    for looks in 1..8 {
        let w = World::new();
        let sys = w.sys();
        let mount = set_up_before(&w, &sys, &["go-build", "uv"]);
        assert_eq!(
            ended(&w.run(&["stop"], &Mounted(mount.clone()), &sys)),
            DONE
        );
        sys.cancel_from.set(Some(looks));
        let out = w.run(&["repair"], &Mounted(mount), &sys);
        // Not before it begins: then it moved nothing.
        if ended(&out).1 == "cancelled" && !text(&out).contains("nothing was changed") {
            said += 1;
            assert!(
                text(&out).contains("dev-cache eject"),
                "{looks}: {}",
                text(&out)
            );
        }
    }
    assert!(said >= 3, "{said}");
}

#[test]
fn setup_asks_to_use_a_disk_marked_for_itself_in_place_of_the_one_recorded() {
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &["go-build"]);
    // Replaced by a disk that dev-cache marked elsewhere.
    std::fs::write(
        mount.join(paths::MARKER_NAME),
        crate::volume::marker_text("V"),
    )
    .unwrap();
    sys.uuids.borrow_mut().insert(mount.clone(), "V".to_owned());
    let fs = Mounted(mount.clone());
    let file = w.answers(&["go-build"], None);
    let out = w.run(&["setup", "--answers", &file], &fs, &sys);
    assert_eq!(ended(&out).1, "needs_confirmation", "{:?}", out.lines);
    assert!(
        text(&out).contains("in place of the disk set up before (UUID U)")
            && text(&out).contains("(UUID V)"),
        "{}",
        text(&out)
    );
    let token = field(result(&out), "token").unwrap().to_owned();
    let out = w.run(
        &["setup", "--answers", &file, "--confirm", &token],
        &fs,
        &sys,
    );
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(w.state().unwrap().volume_uuid.as_deref(), Some("V"));
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        Paths::external_target(&mount)
    );
}

#[test]
fn a_setup_token_is_refused_once_the_disk_recorded_changes() {
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &["go-build"]);
    std::fs::write(
        mount.join(paths::MARKER_NAME),
        crate::volume::marker_text("V"),
    )
    .unwrap();
    sys.uuids.borrow_mut().insert(mount.clone(), "V".to_owned());
    let fs = Mounted(mount);
    let file = w.answers(&["go-build"], None);
    let out = w.run(&["setup", "--answers", &file], &fs, &sys);
    assert_eq!(ended(&out).1, "needs_confirmation", "{:?}", out.lines);
    let token = field(result(&out), "token").unwrap().to_owned();
    // Another disk is recorded before the answer comes.
    let mut state = w.state().unwrap();
    state.volume_uuid = Some("W".to_owned());
    state.save(&RealFs, &w.paths()).unwrap();
    let out = w.run(
        &["setup", "--answers", &file, "--confirm", &token],
        &fs,
        &sys,
    );
    assert_eq!(ended(&out).1, "needs_confirmation", "{:?}", out.lines);
    assert!(
        text(&out).contains("in place of the disk set up before (UUID W)"),
        "{}",
        text(&out)
    );
    assert_ne!(field(result(&out), "token"), Some(token.as_str()));
    assert_eq!(w.state().unwrap().volume_uuid.as_deref(), Some("W"));
}

#[test]
fn setup_asks_to_mark_the_disk_recorded_again_without_naming_it_twice() {
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &["go-build"]);
    // The same disk, its marker gone.
    std::fs::remove_file(mount.join(paths::MARKER_NAME)).unwrap();
    let fs = Mounted(mount.clone());
    let file = w.answers(&["go-build"], None);
    let out = w.run(&["setup", "--answers", &file], &fs, &sys);
    assert_eq!(ended(&out).1, "needs_confirmation", "{:?}", out.lines);
    assert!(
        text(&out).contains("take the volume at") && !text(&out).contains("in place of"),
        "{}",
        text(&out)
    );
    let token = field(result(&out), "token").unwrap().to_owned();
    let out = w.run(
        &["setup", "--answers", &file, "--confirm", &token],
        &fs,
        &sys,
    );
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(mount.join(paths::MARKER_NAME).exists());
    assert_eq!(w.state().unwrap().volume_uuid.as_deref(), Some("U"));
}

#[test]
fn setup_with_a_stopped_service_and_no_disk_says_repair_or_start_moves_the_link() {
    let w = World::new();
    let sys = w.sys();
    assert_eq!(ended(&w.setup(&["go-build"], &RealFs, &sys)), DONE);
    assert_eq!(ended(&w.run(&["stop"], &RealFs, &sys)), DONE);
    let out = w.setup(&["go-build", "uv"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(
        text(&out).contains("until access to the disk is allowed; Repair or Start then moves it"),
        "{}",
        text(&out)
    );
    w.access("granted");
    let out = w.setup(&["go-build", "uv"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(
        text(&out).contains("kept on this Mac until it is attached; Repair or Start then moves it"),
        "{}",
        text(&out)
    );
}

/// A setup to interrupt: what it starts from and what it ends with.
struct Sweep {
    /// Sets up what comes before, and gives the volume the setup takes
    /// and its answers.
    before: fn(&World, &FakeSys) -> (PathBuf, String),
    /// The caches it ends with.
    tools: &'static [&'static str],
    /// The volume's name and UUID it ends with.
    volume: (&'static str, &'static str),
}

/// Fails each changing step of the setup in turn, finishes it with
/// `repair`, or with `setup` where it says to set up again, and checks
/// that it ends as a setup that ran through; then again after `setup`.
fn sweep(case: &Sweep) {
    let (mut repaired, mut again) = (0, 0);
    for at in 0..400 {
        let w = World::new();
        let steps = Steps::none();
        let sys = FakeSys::new(w.paths().home(), steps.clone());
        let (mount, file) = (case.before)(&w, &sys);
        let fs = FailMounted(steps.clone(), mount.clone());
        // Each takes an unmarked disk: confirmed first, without failing.
        let asked = w.run(&["setup", "--answers", &file], &fs, &sys);
        assert_eq!(ended(&asked).1, "needs_confirmation", "{:?}", asked.lines);
        let token = field(result(&asked), "token").unwrap().to_owned();
        steps.reset(Some(at));
        let out = w.run(
            &["setup", "--answers", &file, "--confirm", &token],
            &fs,
            &sys,
        );
        if steps.count() <= at {
            assert_eq!(ended(&out), DONE, "{at}: {:?}", out.lines);
            assert!(repaired >= 10 && again >= 1, "{repaired}, {again}");
            return;
        }
        steps.reset(None);
        if ended(&out) == DONE {
            continue;
        }
        assert_eq!(ended(&out), (1, "failed", None), "{at}: {:?}", out.lines);
        if w.paths().adapter_state_file().exists() {
            assert_ne!(field(&at_doc(&w), "outcome"), Some("done"), "{at}");
        }
        let out = if text(&out).ends_with("set up again") {
            again += 1;
            setup_confirmed(&w, &file, &fs, &sys)
        } else {
            repaired += 1;
            w.run(&["repair"], &fs, &sys)
        };
        assert_eq!(ended(&out), DONE, "{at}: {:?}", out.lines);
        ends_set_up(&w, &sys, &mount, case, at);
        let out = setup_confirmed(&w, &file, &fs, &sys);
        assert_eq!(ended(&out), DONE, "{at}: {:?}", out.lines);
        ends_set_up(&w, &sys, &mount, case, at);
    }
    panic!("setup took more than 400 steps");
}

/// As a setup that ran through leaves it.
fn ends_set_up(w: &World, sys: &FakeSys, mount: &Path, case: &Sweep, at: usize) {
    let state = w.state().unwrap();
    let (name, uuid) = case.volume;
    assert_eq!(
        (state.volume_name.as_str(), state.volume_uuid.as_deref()),
        (name, Some(uuid)),
        "{at}"
    );
    let marker = std::fs::read_to_string(mount.join(paths::MARKER_NAME)).unwrap();
    assert_eq!(crate::volume::parse_marker(&marker), Some(uuid), "{at}");
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        Paths::external_target(mount),
        "{at}"
    );
    assert_eq!(
        state.tools.keys().map(String::as_str).collect::<Vec<_>>(),
        case.tools,
        "{at}"
    );
    assert!(
        state.tools.values().all(|r| r.status == Status::Enabled),
        "{at}"
    );
    assert!(w.paths().agent_plist().exists() && sys.loaded.get(), "{at}");
    assert_eq!(field(&w.doc(), "setup"), Some("done"), "{at}");
}

/// A finished setup of `tools` on the marked volume `devcache` (UUID `U`).
fn set_up_before(w: &World, sys: &FakeSys, tools: &[&str]) -> PathBuf {
    let mount = w.mount(sys, true).0;
    w.access("granted");
    let out = w.setup(tools, &Mounted(mount.clone()), sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    mount
}

#[test]
fn a_first_setup_that_fails_at_any_step_is_finished() {
    sweep(&Sweep {
        before: |w, sys| {
            let mount = w.mount(sys, false).0;
            w.access("granted");
            (mount, w.answers(&["go-build", "go-mod", "uv"], None))
        },
        tools: &["go-build", "go-mod", "uv"],
        volume: ("devcache", "U"),
    });
}

#[test]
fn a_setup_onto_a_reformatted_disk_that_fails_at_any_step_is_finished() {
    sweep(&Sweep {
        before: |w, sys| {
            let mount = set_up_before(w, sys, &["go-build", "uv"]);
            std::fs::remove_file(mount.join(paths::MARKER_NAME)).unwrap();
            sys.uuids.borrow_mut().insert(mount.clone(), "V".to_owned());
            (mount, w.answers(&["go-build", "go-mod"], None))
        },
        tools: &["go-build", "go-mod"],
        volume: ("devcache", "V"),
    });
}

#[test]
fn a_setup_onto_another_volume_that_fails_at_any_step_is_finished() {
    sweep(&Sweep {
        before: |w, sys| {
            set_up_before(w, sys, &["go-build", "uv"]);
            let other = w.paths().volumes_dir().join("other");
            std::fs::create_dir_all(&other).unwrap();
            sys.uuids.borrow_mut().insert(other.clone(), "W".to_owned());
            (other, w.answers(&["go-build", "uv"], Some("other")))
        },
        tools: &["go-build", "uv"],
        volume: ("other", "W"),
    });
}

#[test]
fn setup_records_the_uuid_of_the_disk_it_marks_and_forgets_another_volume_s() {
    let w = World::new();
    let sys = w.sys();
    let fs = w.mount(&sys, true);
    w.access("granted");
    let uuid = || w.state().unwrap().volume_uuid;
    assert_eq!(ended(&w.setup(&["go-build"], &fs, &sys)), DONE);
    assert_eq!(uuid().as_deref(), Some("U"));
    // Reformatted under the same name: no marker, another UUID. The disk
    // marked now is the volume; the old UUID would make it foreign.
    std::fs::remove_file(fs.0.join(paths::MARKER_NAME)).unwrap();
    sys.uuids.borrow_mut().insert(fs.0.clone(), "V".to_owned());
    let file = w.answers(&["go-build"], None);
    // It may as well be another disk while the one recorded is away.
    let out = w.run(&["setup", "--answers", &file], &fs, &sys);
    assert!(
        text(&out).contains("(UUID V) for dev-cache in place of the disk set up before (UUID U)"),
        "{}",
        text(&out)
    );
    let out = setup_confirmed(&w, &file, &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(uuid().as_deref(), Some("V"));
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        Paths::external_target(&fs.0)
    );
    // Another volume answered: the UUID recorded was the old one's.
    let other = w.paths().volumes_dir().join("other");
    std::fs::create_dir_all(&other).unwrap();
    std::fs::write(
        other.join(paths::MARKER_NAME),
        crate::volume::marker_text("W"),
    )
    .unwrap();
    sys.uuids.borrow_mut().insert(other.clone(), "W".to_owned());
    let file = w.answers(&["go-build"], Some("other"));
    let out = setup_confirmed(&w, &file, &Mounted(other.clone()), &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    let state = w.state().unwrap();
    assert_eq!(
        (state.volume_name.as_str(), state.volume_uuid.as_deref()),
        ("other", Some("W"))
    );
    assert_eq!(
        std::fs::read_link(w.paths().link()).unwrap(),
        Paths::external_target(&other)
    );
}

fn at_doc(w: &World) -> Json {
    at(&w.doc(), &["last_action"]).clone()
}

#[test]
fn a_repair_cancelled_between_its_steps_says_so_and_finishes_next_time() {
    let w = World::new();
    let sys = w.sys();
    assert_eq!(ended(&w.setup(&["go-build", "uv"], &RealFs, &sys)), DONE);
    sys.go_file.borrow_mut().clear();
    let sys = w.sys();
    sys.cancel_from.set(Some(3));
    let out = w.run(&["repair"], &RealFs, &sys);
    assert_eq!(ended(&out), (130, "cancelled", None), "{:?}", out.lines);
    assert!(text(&out).contains("repair again"));
    assert_eq!(field(at(&w.doc(), &["last_action"]), "id"), Some("repair"));
    assert_eq!(
        field(at(&w.doc(), &["last_action"]), "outcome"),
        Some("cancelled")
    );
    let out = w.run(&["repair"], &RealFs, &w.sys());
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
}

#[test]
fn repair_start_and_stop_need_the_setup_and_access() {
    let w = World::new();
    let sys = w.sys();
    for command in ["repair", "start", "stop"] {
        let out = w.run(&[command], &RealFs, &sys);
        assert_eq!(ended(&out), (1, "refused", Some("not_set_up")), "{command}");
    }
    assert_eq!(ended(&w.setup(&["go-build"], &RealFs, &sys)), DONE);
    let out = w.run(&["repair"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE);
    assert_eq!(text(&out), "Repaired: go-build: settings re-applied");
    // The disk attached without access: repair would reach it.
    let fs = w.mount(&sys, true);
    let out = w.run(&["repair"], &fs, &sys);
    assert_eq!(ended(&out), (1, "refused", Some("no_access")));
    std::fs::write(w.paths().access_file(), "not a record").unwrap();
    let out = w.run(&["repair"], &fs, &sys);
    assert_eq!(ended(&out), (1, "failed", None));
    // A token is taken and left alone: repair never asks.
    w.access("granted");
    let out = w.run(&["repair", "--confirm", "0123"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(text(&out).starts_with("Repaired: ~/dev-cache now points to"));
    // Start and stop take none.
    let out = w.run(&["stop", "--confirm", "0123"], &fs, &sys);
    assert_eq!(ended(&out), (2, "refused", Some("arguments")));
}

#[test]
fn uninstall_restores_everything_and_removes_a_stopped_service() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    // Before setup: nothing to remove.
    let out = w.run(&["uninstall"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert_eq!(ended(&w.setup(&["go-build", "uv"], &RealFs, &sys)), DONE);
    assert_eq!(ended(&w.run(&["stop"], &RealFs, &sys)), DONE);
    let out = w.run(&["uninstall", "--confirm", "0123"], &RealFs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(text(&out).contains("dev-cache is removed"));
    assert!(sys.go_file.borrow().get("GOCACHE").is_none());
    assert!(!paths.agent_plist().exists() && !paths.service_stopped().exists());
    assert!(!paths.link().exists() && w.state().is_none());
    assert!(!paths.adapter_state_file().exists());
    assert_eq!(
        w.access_state().as_deref(),
        Some("needed"),
        "the access record stays"
    );
}

#[test]
fn an_uninstall_cancelled_between_tools_is_finished_by_the_next() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    assert_eq!(ended(&w.setup(&["go-build", "uv"], &RealFs, &sys)), DONE);
    let sys = w.sys();
    // Past the check before it starts and the one before the first tool.
    sys.cancel_from.set(Some(3));
    let out = w.run(&["uninstall"], &RealFs, &sys);
    assert_eq!(ended(&out), (130, "cancelled", None), "{:?}", out.lines);
    assert!(
        text(&out).contains("1 of the caches restored"),
        "{}",
        text(&out)
    );
    assert_eq!(w.state().unwrap().tools.len(), 1);
    assert!(paths.agent_plist().exists());
    let doc = w.doc();
    assert_eq!(field(at(&doc, &["last_action"]), "id"), Some("uninstall"));
    assert_eq!(
        field(at(&doc, &["last_action"]), "outcome"),
        Some("cancelled")
    );
    let out = w.run(&["uninstall"], &RealFs, &w.sys());
    assert_eq!(ended(&out), DONE);
    assert!(w.state().is_none());
}

#[test]
fn uninstall_without_access_leaves_the_saved_flag_and_the_volume_alone() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    let fs = w.mount(&sys, true);
    w.access("granted");
    assert_eq!(ended(&w.setup(&["go-build"], &fs, &sys)), DONE);
    std::fs::write(paths.cleared_flag(), "U").unwrap();
    w.access("denied");
    let probes = sys.probes.get();
    let out = w.run(&["uninstall"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(paths.cleared_flag().exists(), "kept for the volume");
    assert_eq!(sys.probes.get(), probes);
}

#[test]
fn describe_asks_setup_s_questions_from_the_settings_alone() {
    let w = World::new();
    let sys = w.sys();
    let paths = w.paths();
    let guard = NoVolume {
        volumes: paths.volumes_dir().to_path_buf(),
        link: paths.link(),
    };
    let setup = |fs: &dyn Fs| {
        let out = w.run(&["describe"], fs, &sys);
        out.lines[0].get("setup").unwrap().clone()
    };
    let d = setup(&guard);
    assert_eq!(d.get("touches_removable_volume"), Some(&Json::Bool(true)));
    assert_eq!(d.get("starts_service"), Some(&Json::Bool(true)));
    let questions = d.get("questions").unwrap().as_array().unwrap();
    assert_eq!(field(&questions[0], "id"), Some("tools"));
    assert_eq!(field(&questions[0], "kind"), Some("choose_many"));
    let on = |d: &Json| -> Vec<String> {
        at(d, &["questions"]).as_array().unwrap()[0]
            .get("options")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .filter(|o| field(o, "state") == Some("on"))
            .map(|o| field(o, "id").unwrap().to_owned())
            .collect()
    };
    assert_eq!(
        on(&d),
        ["go-build", "go-mod"],
        "init's checklist offers these"
    );
    let options = questions[0].get("options").unwrap().as_array().unwrap();
    assert_eq!(options.len(), crate::tools::TOOLS.len());
    assert!(
        options
            .iter()
            .all(|o| !field(o, "title").unwrap().is_empty())
    );
    assert_eq!(field(&questions[1], "id"), Some("volume"));
    assert_eq!(field(&questions[1], "kind"), Some("text"));
    assert_eq!(field(&questions[1], "default"), Some("devcache"));
    assert_eq!(questions[1].get("max_length"), Some(&Json::Int(255)));
    // Set up: what the settings have, on their volume.
    let file = w.answers(&["uv"], Some("cache"));
    assert_eq!(
        ended(&w.run(&["setup", "--answers", &file], &RealFs, &sys)),
        DONE
    );
    let d = setup(&guard);
    assert_eq!(on(&d), ["uv"]);
    assert_eq!(
        field(&at(&d, &["questions"]).as_array().unwrap()[1], "default"),
        Some("cache")
    );
}

#[test]
fn the_hang_watcher_looks_for_the_volume_of_the_commands_that_reach_it() {
    let w = World::new();
    let paths = w.paths();
    let args = |a: &[&str]| -> Vec<String> { a.iter().map(|&s| s.to_owned()).collect() };
    let watched = |a: &[&str]| {
        crate::adapter::watched(&args(a), &RealFs, paths.clone())
            .map(|p| p.volume_name().to_owned())
    };
    // Before setup, only setup has a volume to watch: its answers', else
    // `init`'s.
    assert_eq!(watched(&["run", "eject"]), None);
    assert_eq!(watched(&["setup"]).as_deref(), Some("devcache"));
    let file = w.answers(&[], Some("cache"));
    assert_eq!(
        watched(&["setup", "--answers", &file]).as_deref(),
        Some("cache")
    );
    State::new("disk".to_owned()).save(&RealFs, &paths).unwrap();
    for command in ["run", "repair", "uninstall"] {
        assert_eq!(watched(&[command]).as_deref(), Some("disk"), "{command}");
    }
    assert_eq!(
        watched(&["setup", "--answers", &file]).as_deref(),
        Some("cache")
    );
    for command in [
        "start",
        "stop",
        "describe",
        "status",
        "cancel",
        "grant-access",
    ] {
        assert_eq!(watched(&[command]), None, "{command}");
    }
    assert_eq!(watched(&[]), None);
}

#[test]
fn repair_after_a_setup_that_saved_no_caches_says_so() {
    let missing = "no caches are set up: set up again to choose them";
    let mut seen = 0;
    for at in 0..12 {
        // An `init` that stopped after its first save left settings with no
        // caches; then the setup fails before its own.
        let w = World::new();
        let steps = Steps::none();
        let sys = FakeSys::new(w.paths().home(), steps.clone());
        let mount = w.mount(&sys, false).0;
        w.access("granted");
        State::new("devcache".to_owned())
            .save(&RealFs, &w.paths())
            .unwrap();
        let fs = FailMounted(steps.clone(), mount);
        let file = w.answers(&["go-build"], None);
        let asked = w.run(&["setup", "--answers", &file], &fs, &sys);
        let token = field(result(&asked), "token").unwrap().to_owned();
        steps.reset(Some(at));
        let args = ["setup", "--answers", &file, "--confirm", &token];
        let out = w.run(&args, &fs, &sys);
        steps.reset(None);
        if !text(&out).ends_with("set up again") {
            continue;
        }
        seen += 1;
        assert_eq!(field(&w.doc(), "setup"), Some("partial"), "{at}");
        let out = w.run(&["repair"], &fs, &sys);
        assert_eq!(ended(&out), DONE, "{at}");
        assert!(text(&out).contains(missing), "{at}: {}", text(&out));
        // As it says: then nothing is missing.
        assert_eq!(ended(&setup_confirmed(&w, &file, &fs, &sys)), DONE, "{at}");
        let out = w.run(&["repair"], &fs, &sys);
        assert!(!text(&out).contains(missing), "{at}: {}", text(&out));
    }
    assert!(seen >= 2, "{seen}");
}

#[test]
fn the_eject_advice_survives_the_cut_in_the_state_file() {
    let advice = "~/dev-cache stays on the devcache disk: run `dev-cache eject` before \
                  unplugging it";
    let all: Vec<&str> = crate::tools::TOOLS
        .iter()
        .map(|t| t.id)
        .filter(|id| *id != crate::tools::UV_ISOLATED)
        .collect();
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &all);
    let fs = Mounted(mount);
    assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
    let recorded = || {
        let doc = w.doc();
        field(at(&doc, &["last_action"]), "text")
            .unwrap()
            .to_owned()
    };
    let out = w.setup(&all, &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(text(&out).starts_with(advice), "{}", text(&out));
    assert!(recorded().starts_with(advice), "{}", recorded());
    let out = w.run(&["repair"], &fs, &sys);
    assert_eq!(ended(&out), DONE, "{:?}", out.lines);
    assert!(recorded().starts_with(advice), "{}", recorded());
}

#[test]
fn the_eject_advice_names_the_disk_the_link_is_on() {
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &["go-build"]);
    let fs = Mounted(mount);
    assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
    // `setup` for another disk, cut off before the link moved.
    let paths = w.paths().with_volume_name("new");
    let note = crate::agent::eject_note(&ctx(&paths, &sys)).unwrap();
    assert!(note.contains("on the devcache disk"), "{note}");
}

/// The advice of a stopped service with the link on the disk `devcache`.
const EJECT: &str = "~/dev-cache stays on the devcache disk: run `dev-cache eject` before \
                     unplugging it";

#[test]
fn a_long_error_and_the_eject_advice_both_fit_in_the_text() {
    let mut said = 0;
    for at in 0..60 {
        let w = World::new();
        let steps = Steps::none();
        let sys = FakeSys::new(w.paths().home(), steps.clone());
        let mount = set_up_before(&w, &sys, &["go-build"]);
        let fs = FailMounted(steps.clone(), mount);
        assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
        // Longer than its room, however short the temporary paths are.
        *steps.before.borrow_mut() = "a long reason, ".repeat(10);
        steps.reset(Some(at));
        let out = w.setup(&["go-build", "uv"], &fs, &sys);
        steps.reset(None);
        if ended(&out).1 != "failed" || !text(&out).contains(EJECT) {
            continue;
        }
        said += 1;
        // The error comes first and keeps its end; a log line has it all.
        assert!(text(&out).chars().count() <= 200, "{}", text(&out));
        let error = text(&out).strip_suffix(&format!("; {EJECT}")).unwrap();
        let end = error.strip_prefix('…').unwrap();
        assert!(!end.is_empty());
        assert!(
            out.lines.iter().any(|l| field(l, "type") == Some("log")
                && field(l, "text").is_some_and(|t| t.ends_with(end) && t.len() > end.len())),
            "{at}: {:?}",
            out.lines
        );
        let doc = w.doc();
        if field(at_action(&doc), "outcome") == Some("failed") {
            assert_eq!(field(at_action(&doc), "text"), Some(text(&out)), "{at}");
        }
    }
    assert!(said >= 3, "{said}");
}

#[test]
fn an_error_is_shortened_only_past_the_room_the_advice_leaves() {
    use crate::adapter::state::with_note;
    let room = 200 - 2 - EJECT.chars().count();
    let fits = "é".repeat(room);
    assert_eq!(with_note(&fits, EJECT), format!("{fits}; {EJECT}"));
    let long = format!("a{fits}");
    let kept = "é".repeat(room - 1);
    assert_eq!(with_note(&long, EJECT), format!("…{kept}; {EJECT}"));
}

fn at_action(doc: &Json) -> &Json {
    at(doc, &["last_action"])
}

#[test]
fn a_cancelled_setup_says_both_to_repair_and_to_eject() {
    let mut said = 0;
    for looks in 1..12 {
        for fail in [None, Some(6), Some(8), Some(10), Some(12), Some(14)] {
            let w = World::new();
            let steps = Steps::none();
            let sys = FakeSys::new(w.paths().home(), steps.clone());
            let mount = set_up_before(&w, &sys, &["go-build"]);
            let fs = FailMounted(steps.clone(), mount);
            assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
            sys.cancel_from.set(Some(looks));
            steps.reset(fail);
            let out = w.setup(&["go-build", "uv"], &fs, &sys);
            steps.reset(None);
            let text = text(&out);
            if ended(&out).1 != "cancelled" || text.contains("nothing was changed") {
                continue;
            }
            said += 1;
            assert!(text.chars().count() <= 200, "{text}");
            assert!(text.contains(EJECT), "{text}");
            assert!(
                text.contains("Repair finishes it") || text.contains("set up again"),
                "{text}"
            );
        }
    }
    assert!(said >= 3, "{said}");
}

#[test]
fn a_disk_that_is_gone_needs_no_eject() {
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &["go-build"]);
    let fs = Mounted(mount.clone());
    assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
    let paths = w.paths();
    assert_eq!(
        crate::agent::eject_note(&ctx(&paths, &sys)).as_deref(),
        Some(EJECT)
    );
    std::fs::remove_dir_all(&mount).unwrap();
    assert_eq!(crate::agent::eject_note(&ctx(&paths, &sys)), None);
}

#[test]
fn a_disk_the_settings_no_longer_name_is_left_with_repair() {
    let w = World::new();
    let sys = w.sys();
    let mount = set_up_before(&w, &sys, &["go-build"]);
    let fs = Mounted(mount.clone());
    assert_eq!(ended(&w.run(&["stop"], &fs, &sys)), DONE);
    // `setup` for another disk saved its name and failed before the switch.
    let mut state = w.state().unwrap();
    state.volume_name = "new".to_owned();
    state.volume_uuid = None;
    state.save(&RealFs, &w.paths()).unwrap();
    let note = crate::agent::eject_note(&ctx(&w.paths(), &sys)).unwrap();
    assert!(
        note.contains("on the devcache disk: run Repair (`dev-cache doctor --fix`) before"),
        "{note}"
    );
    // As it says: then the link is off that disk.
    assert_eq!(ended(&w.run(&["repair"], &fs, &sys)), DONE);
    let link = std::fs::read_link(w.paths().link()).unwrap();
    assert!(!link.starts_with(&mount), "{}", link.display());
}

#[test]
fn setup_names_the_ways_on_from_a_disk_whose_uuid_cannot_be_read() {
    let w = World::new();
    let sys = w.sys();
    let mount = w.mount(&sys, false);
    w.access("granted");
    sys.uuids.borrow_mut().clear();
    let out = w.setup(&["go-build"], &mount, &sys);
    assert_eq!(ended(&out), (1, "failed", None));
    for way in [
        "`diskutil info`",
        "detach it",
        "another volume",
        "(no uuid)",
    ] {
        assert!(text(&out).contains(way), "{way}: {}", text(&out));
    }
    assert!(w.state().is_none());
}
