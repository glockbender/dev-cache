use super::*;
use crate::fs::RealFs;
use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;

fn args(text: &str) -> Vec<String> {
    text.split_whitespace().map(str::to_owned).collect()
}

fn parsed(text: &str) -> Command {
    parse(&args(text)).unwrap().command
}

fn tool(id: &str) -> &'static Tool {
    tools::find(id).unwrap()
}

/// Answers from a script; records the questions.
struct Script {
    interactive: bool,
    answers: RefCell<VecDeque<&'static str>>,
    asked: RefCell<Vec<String>>,
    said: RefCell<Vec<String>>,
}

impl Script {
    fn new(interactive: bool, answers: &[&'static str]) -> Self {
        Self {
            interactive,
            answers: RefCell::new(answers.iter().copied().collect()),
            asked: RefCell::default(),
            said: RefCell::default(),
        }
    }
}

impl Prompt for Script {
    fn interactive(&self) -> bool {
        self.interactive
    }
    fn ask(&self, text: &str) -> io::Result<String> {
        self.asked.borrow_mut().push(text.to_owned());
        self.answers
            .borrow_mut()
            .pop_front()
            .map(str::to_owned)
            .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "script ended"))
    }
    fn say(&self, text: &str) {
        self.said.borrow_mut().push(text.to_owned());
    }
}

#[test]
fn parses_every_command() {
    assert_eq!(parse(&[]).unwrap().command, Command::Help);
    assert_eq!(
        parsed("init --enable go-build,go-mod --disable=tart --volume ext --yes"),
        Command::Init {
            enable: vec![tool("go-build"), tool("go-mod")],
            disable: vec![tool("tart")],
            volume: Some("ext".into()),
            yes: true
        }
    );
    assert_eq!(
        parsed("enable go-build uv"),
        Command::Enable(vec![tool("go-build"), tool("uv")])
    );
    assert_eq!(parsed("disable tart"), Command::Disable(vec![tool("tart")]));
    assert_eq!(
        parsed("swiftpm add /r"),
        Command::Swiftpm(crate::swiftpm::Command::Add, PathBuf::from("/r"))
    );
    assert_eq!(
        parsed("swiftpm unlink ."),
        Command::Swiftpm(crate::swiftpm::Command::Unlink, PathBuf::from("."))
    );
    for bad in [
        "swiftpm",
        "swiftpm add",
        "swiftpm move /r",
        "swiftpm add /r /s",
        "swiftpm add /r --yes",
    ] {
        assert_eq!(parse(&args(bad)).unwrap_err().exit_code(), 2, "{bad}");
    }
    assert_eq!(parsed("switch"), Command::Switch(Duration::ZERO));
    assert_eq!(
        parsed("switch --wait 9"),
        Command::Switch(Duration::from_secs(9))
    );
    let eject = |secs, force, yes| Command::Eject {
        timeout: Duration::from_secs(secs),
        force,
        yes,
    };
    assert_eq!(parsed("eject"), eject(30, false, false));
    assert_eq!(parsed("eject --timeout=2"), eject(2, false, false));
    assert_eq!(parsed("eject --force"), eject(30, true, false));
    assert_eq!(parsed("eject --force --yes"), eject(30, true, true));
    assert_eq!(
        parse(&args("--json eject --force --yes")).unwrap().command,
        eject(30, true, true)
    );
    for bad in ["eject --yes", "--json eject --force"] {
        assert_eq!(parse(&args(bad)).unwrap_err().exit_code(), 2, "{bad}");
    }
    // A wait too long for the clock is cut to a year.
    let year = Duration::from_hours(365 * 24);
    assert_eq!(
        parsed("eject --timeout 18446744073709551615"),
        Command::Eject {
            timeout: year,
            force: false,
            yes: false
        }
    );
    assert_eq!(
        parsed("switch --wait 18446744073709551615"),
        Command::Switch(year)
    );
    assert_eq!(parsed("status"), Command::Status);
    assert_eq!(parsed("doctor --fix"), Command::Doctor(true));
    assert_eq!(parsed("uninstall"), Command::Uninstall(false));
    assert_eq!(
        parsed("prune"),
        Command::Prune {
            only: None,
            older_than_days: None,
            dry_run: false
        }
    );
    assert_eq!(
        parsed("prune --external --older-than 7 --dry-run"),
        Command::Prune {
            only: Some(Disk::External),
            older_than_days: Some(7),
            dry_run: true
        }
    );
    assert_eq!(parsed("tools"), Command::Tools);
    assert_eq!(parsed("agent"), Command::Agent);
    assert_eq!(parsed("--version"), Command::Version);
    assert_eq!(parsed("-h"), Command::Help);
    let cli = parse(&args("--json status")).unwrap();
    assert!(cli.json);
    assert!(parse(&args("status --json")).unwrap().json);
}

#[test]
fn rejects_bad_arguments() {
    for bad in [
        "frobnicate",
        "init --enable cargo",
        "init --enable go-build --disable go-build",
        "init --enable",
        "init extra",
        "enable",
        "status --fix",
        "switch --wait soon",
        "doctor --fix=1",
        "eject now",
        "prune --older-than week",
        "prune --dry-run=yes",
    ] {
        let err = parse(&args(bad)).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{bad}");
    }
}

#[test]
fn checklist_toggles_and_accepts() {
    let mut s = [true, false, false];
    assert_eq!(toggle(&mut s, "2 3"), Ok(false));
    assert_eq!(s, [true, true, true]);
    assert_eq!(toggle(&mut s, "1,3"), Ok(false));
    assert_eq!(s, [false, true, false]);
    assert!(toggle(&mut s, "4").is_err());
    assert!(toggle(&mut s, "0").is_err());
    assert!(toggle(&mut s, "x").is_err());
    assert_eq!(s, [false, true, false]);
    assert_eq!(toggle(&mut s, "  "), Ok(true));
}

struct World {
    _dir: TempDir,
    paths: crate::paths::Paths,
    sys: FakeSys,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        Self {
            _dir: dir,
            paths,
            sys,
        }
    }
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            paths: self.paths.clone(),
            fs: &RealFs,
            sys: &self.sys,
            exe: PathBuf::from("/opt/dev-cache"),
        }
    }
    fn run(&self, text: &str, prompt: &dyn Prompt) -> Result<Report> {
        execute(&self.ctx(), &parsed(text), prompt)
    }
}

#[test]
fn spotlight_accepts_only_explicit_actions() {
    for (action, set) in [("off", Some(false)), ("on", Some(true)), ("status", None)] {
        let cli = parse(&args(&format!("--json spotlight {action}"))).unwrap();
        assert_eq!(cli.command, Command::Spotlight(set));
        assert!(cli.json);
    }
    for bad in [
        "spotlight",
        "spotlight --yes off",
        "spotlight /",
        "spotlight off /",
        "spotlight on off",
    ] {
        assert_eq!(parse(&args(bad)).unwrap_err().exit_code(), 2, "{bad}");
    }
}

#[test]
fn spotlight_needs_a_recorded_volume_and_never_uses_the_fallback() {
    let w = World::new();
    let p = Script::new(true, &[]);
    assert!(w.run("spotlight off", &p).is_err());
    let mut state = State::new("devcache".into());
    w.ctx().save(&state).unwrap();
    assert!(
        w.run("spotlight off", &p)
            .unwrap_err()
            .message()
            .contains("UUID")
    );
    state.volume_uuid = Some("U".into());
    w.ctx().save(&state).unwrap();
    assert!(
        w.run("spotlight off", &p)
            .unwrap_err()
            .message()
            .contains("not attached")
    );
    assert!(w.sys.spotlight_changes.borrow().is_empty());
}

#[test]
fn spotlight_uses_the_recorded_volume_and_only_authorizes_changes() {
    use crate::testutil::{Mounted, OnSleep};
    let w = World::new();
    let mount = w.paths.volumes_dir().join("Build Cache");
    std::fs::create_dir(&mount).unwrap();
    let fs = Mounted(mount.clone());
    let ctx = Ctx { fs: &fs, ..w.ctx() };
    let mut state = State::new("Build Cache".into());
    state.volume_uuid = Some("U".into());
    ctx.save(&state).unwrap();
    let p = Script::new(true, &[]);
    let run = |arg| execute(&ctx, &parsed(arg), &p);
    w.sys.uuids.borrow_mut().insert(mount.clone(), "U".into());
    assert!(run("spotlight off").is_err());
    let marker = mount.join(crate::paths::MARKER_NAME);
    std::fs::write(&marker, volume::marker_text("U")).unwrap();
    let status = run("spotlight status").unwrap();
    assert_eq!(status.json.get("enabled"), Some(&Json::Bool(true)));
    assert!(p.said.borrow().is_empty());
    assert!(w.sys.spotlight_changes.borrow().is_empty());
    let off = run("spotlight off").unwrap();
    assert_eq!(off.json.get("enabled"), Some(&Json::Bool(false)));
    assert_eq!(off.json.get("changed"), Some(&Json::Bool(true)));
    assert_eq!(
        run("spotlight off").unwrap().json.get("changed"),
        Some(&Json::Bool(false))
    );
    assert_eq!(p.said.borrow().len(), 1);
    w.sys.on_authorize.replace(Some(OnSleep(Box::new(|_| {
        panic!("unexpected sudo prompt")
    }))));
    let on = execute(&ctx, &parsed("spotlight on"), &Script::new(false, &[])).unwrap();
    let cli = parse(&args("--json spotlight on")).unwrap();
    w.sys.indexing.set(false);
    assert!(!cli.prompt(&p).interactive());
    execute(&ctx, &cli.command, cli.prompt(&p)).unwrap();
    assert!(w.sys.on_authorize.borrow_mut().take().is_some());
    assert_eq!(on.json.get("enabled"), Some(&Json::Bool(true)));
    assert_eq!(
        *w.sys.spotlight_changes.borrow(),
        [
            (mount.clone(), false),
            (mount.clone(), true),
            (mount.clone(), true)
        ]
    );

    // Another caller finished while we were waiting for authorization.
    w.sys
        .on_authorize
        .replace(Some(OnSleep(Box::new(|sys| sys.indexing.set(false)))));
    assert_eq!(
        run("spotlight off").unwrap().json.get("changed"),
        Some(&Json::Bool(false))
    );
    assert_eq!(w.sys.spotlight_changes.borrow().len(), 3);
    w.sys.indexing.set(true);

    // A replacement may carry a valid marker of its own.
    w.sys
        .on_authorize
        .replace(Some(OnSleep(Box::new(move |sys| {
            std::fs::write(marker, volume::marker_text("V")).unwrap();
            sys.uuids.borrow_mut().insert(mount, "V".into());
        }))));
    assert!(run("spotlight off").is_err());
    assert_eq!(w.sys.spotlight_changes.borrow().len(), 3);
}

#[test]
fn non_interactive_init_needs_yes() {
    let w = World::new();
    let err = w
        .run("init --enable go-build", &Script::new(false, &[]))
        .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    let r = w
        .run("init --enable go-build --yes", &Script::new(false, &[]))
        .unwrap();
    assert_eq!(
        r.json
            .get("tools")
            .unwrap()
            .get("go-build")
            .unwrap()
            .as_str(),
        Some("enabled")
    );
}

#[test]
fn uv_isolated_conflicts_stop_the_whole_request() {
    let w = World::new();
    let run = |arg| w.run(arg, &Script::new(false, &[]));
    assert!(
        run("init --enable uv,uv-isolated --yes")
            .unwrap_err()
            .message()
            .contains("uv-isolated")
    );
    assert!(!w.paths.state_file().exists());
    run("init --enable uv --yes").unwrap();
    let before = w.ctx().require_state().unwrap();
    assert!(run("enable go-build uv-isolated").is_err());
    assert_eq!(w.ctx().require_state().unwrap(), before);
    run("disable uv").unwrap();
    run("enable uv-isolated").unwrap();
    assert!(run("enable uv").is_err());
}

#[test]
fn uv_isolated_installs_and_removes_only_its_own_commands() {
    let w = World::new();
    let run = |arg| w.run(arg, &Script::new(false, &[]));
    let bin = w.paths.home().join(".local/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let uvx = bin.join("uvx");
    std::os::unix::fs::symlink(&w.ctx().exe, &uvx).unwrap();
    assert!(run("init --enable uv-isolated --yes").is_err());
    assert!(!w.paths.state_file().exists());
    assert!(!bin.join("uv").is_symlink());
    std::fs::remove_file(&uvx).unwrap();
    run("init --enable uv-isolated --yes").unwrap();
    run("enable uv-isolated").unwrap();
    for name in ["uv", "uvx"] {
        assert_eq!(std::fs::read_link(bin.join(name)).unwrap(), w.ctx().exe);
    }
    std::fs::remove_file(&uvx).unwrap();
    assert_ne!(run("doctor").unwrap().exit_code, 0);
    let fixed = run("doctor --fix").unwrap();
    assert!(
        fixed
            .lines
            .iter()
            .any(|l| l.contains("~/.local/bin") && l.contains("PATH")),
        "{:?}",
        fixed.lines
    );
    assert_eq!(std::fs::read_link(&uvx).unwrap(), w.ctx().exe);
    std::fs::remove_file(&uvx).unwrap();
    std::fs::write(&uvx, "mine").unwrap();
    run("disable uv-isolated").unwrap();
    assert_eq!(std::fs::read_to_string(&uvx).unwrap(), "mine");
    assert!(!bin.join("uv").is_symlink());
    assert!(run("enable uv-isolated").is_err());
    assert!(
        !w.ctx()
            .require_state()
            .unwrap()
            .tools
            .contains_key("uv-isolated")
    );
}

#[test]
fn interactive_init_uses_the_checklist() {
    let w = World::new();
    // Defaults: go-build and go-mod. Toggle go-mod off and uv on, a bad
    // answer in between, accept, confirm.
    let script = Script::new(true, &["2 7", "10", "", "", "y"]);
    let r = w.run("init", &script).unwrap();
    let tools_json = r.json.get("tools").unwrap();
    assert_eq!(
        tools_json.get("go-build").unwrap().as_str(),
        Some("enabled")
    );
    assert_eq!(tools_json.get("uv").unwrap().as_str(), Some("enabled"));
    assert!(tools_json.get("go-mod").is_none());
    let asked = script.asked.borrow();
    assert!(asked[0].contains("1. [x] go-build"));
    assert!(asked[2].contains("there is no item 10"));
    assert!(
        asked
            .last()
            .unwrap()
            .contains("Enable: go-build, uv. Disable: none.")
    );

    // Second run: current tools are preselected; declining changes nothing.
    let script = Script::new(true, &["1", "", "n"]);
    let r = w.run("init", &script).unwrap();
    assert_eq!(r.lines, vec!["nothing changed".to_owned()]);
    assert!(
        script
            .asked
            .borrow()
            .last()
            .unwrap()
            .contains("Disable: go-build")
    );
}

#[test]
fn uninstall_confirms_unless_yes() {
    let w = World::new();
    w.run("init --enable go-build --yes", &Script::new(false, &[]))
        .unwrap();
    assert_eq!(
        w.run("uninstall", &Script::new(false, &[]))
            .unwrap_err()
            .exit_code(),
        2
    );
    let r = w.run("uninstall", &Script::new(true, &["no"])).unwrap();
    assert_eq!(r.json.get("applied").unwrap().as_bool(), Some(false));
    let r = w.run("uninstall", &Script::new(true, &["yes"])).unwrap();
    assert!(r.lines.last().unwrap().contains("data stays"));
    assert!(!w.paths.link().exists());
}

#[test]
fn commands_report_lines_and_json() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    assert!(w.run("help", &quiet).unwrap().lines[0].starts_with("dev-cache"));
    assert!(
        w.run("--version", &quiet)
            .unwrap()
            .json
            .get("version")
            .is_some()
    );
    assert_eq!(w.run("tools", &quiet).unwrap().lines.len(), 9);
    assert_eq!(
        w.run("agent", &quiet)
            .unwrap()
            .json
            .get("set_up")
            .unwrap()
            .as_bool(),
        Some(false)
    );
    assert!(w.run("enable go-build", &quiet).is_err());

    w.run("init --yes", &quiet).unwrap();
    let r = w.run("enable tart go-build", &quiet).unwrap();
    assert_eq!(r.json.get("tart").unwrap().as_str(), Some("enabled"));
    assert!(w.run("status", &quiet).unwrap().lines[0].contains("~/dev-cache ->"));
    assert_eq!(
        w.run("switch", &quiet)
            .unwrap()
            .json
            .get("outcome")
            .unwrap()
            .as_str(),
        Some("unchanged")
    );
    assert_eq!(w.run("doctor", &quiet).unwrap().exit_code, 0);
    assert_eq!(
        w.run("eject", &quiet).unwrap_err().message(),
        "nothing to eject: volume is not attached"
    );

    w.sys.launchctl.borrow_mut().clear();
    let r = w.run("agent", &quiet).unwrap();
    assert!(r.lines[0].contains("re-applied for apps: TART_HOME"));
    // What a killed Go command left goes with the run after the switch.
    w.run("enable go-tmp", &quiet).unwrap();
    let left = w.paths.local_target().join("go-tmp/go-build1");
    std::fs::create_dir(&left).unwrap();
    let clock = w.sys.now.get();
    w.sys
        .now
        .set(std::time::SystemTime::now() + Duration::from_hours(1));
    let r = w.run("agent", &quiet).unwrap();
    assert!(r.lines.iter().any(|l| l.starts_with("go-tmp: removed 1 ")));
    let cleared = r.json.get("go_tmp").unwrap();
    assert_eq!(cleared.get("removed").unwrap().as_i64(), Some(1));
    assert!(!left.exists());
    // What fails is logged once, not every minute.
    let folder = left.parent().unwrap();
    let elsewhere = w.paths.home().join("elsewhere");
    std::fs::rename(folder, &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, folder).unwrap();
    let said = |w: &World| {
        let r = w.run("agent", &quiet).unwrap();
        let failed = r.json.get("go_tmp").unwrap().get("failed").unwrap();
        assert_eq!(failed.as_array().unwrap().len(), 1);
        r.lines.iter().filter(|l| l.starts_with("go-tmp")).count()
    };
    assert_eq!((said(&w), said(&w)), (1, 0));
    w.sys.now.set(clock);
    w.sys.loaded.set(false);
    assert_eq!(w.run("doctor", &quiet).unwrap().exit_code, 1);
    let r = w.run("disable tart", &quiet).unwrap();
    assert_eq!(r.json.get("tart").unwrap().as_str(), Some("disabled"));
}

#[test]
fn volume_name_comes_from_init_or_state() {
    let state = State::new("ext".into());
    assert_eq!(
        volume_name(&parsed("init --volume x --yes"), Some(&state)),
        Some("x".into())
    );
    assert_eq!(
        volume_name(&parsed("status"), Some(&state)),
        Some("ext".into())
    );
    assert_eq!(volume_name(&parsed("status"), None), None);
    assert!(own_exe().is_absolute());
}

#[test]
fn eject_force_needs_a_terminal_or_yes() {
    let w = World::new();
    let err = w
        .run("eject --force", &Script::new(false, &[]))
        .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.message().contains("--yes"), "{err}");
    for (text, interactive) in [("eject --force --yes", false), ("eject --force", true)] {
        let err = w.run(text, &Script::new(interactive, &[])).unwrap_err();
        assert!(err.message().contains("not set up"), "{text}: {err}");
    }
}

#[test]
fn switch_takes_force_and_yes() {
    assert_eq!(parsed("switch --force"), Command::SwitchForce(false));
    assert_eq!(parsed("switch --force --yes"), Command::SwitchForce(true));
    assert_eq!(
        parse(&args("--json switch --force --yes")).unwrap().command,
        Command::SwitchForce(true)
    );
    for bad in [
        "switch --yes",
        "switch --force --wait 3",
        "--json switch --force",
    ] {
        let err = parse(&args(bad)).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{bad}");
    }
}

#[test]
fn prune_takes_where_and_how_much_separately() {
    let stale = |only| Command::Prune {
        only,
        older_than_days: None,
        dry_run: false,
    };
    let all = |only, dry_run, yes| Command::PruneAll { only, dry_run, yes };
    for (words, only) in [
        ("", None),
        (" --local", Some(Disk::Local)),
        (" --external", Some(Disk::External)),
    ] {
        assert_eq!(parsed(&format!("prune{words}")), stale(only));
        let text = format!("prune{words} --all");
        assert_eq!(parsed(&text), all(only, false, false));
        assert_eq!(parsed(&format!("{text} --yes")), all(only, false, true));
        assert_eq!(parsed(&format!("{text} --dry-run")), all(only, true, false));
        for ok in ["--yes", "--dry-run"] {
            assert!(parse(&args(&format!("--json {text} {ok}"))).is_ok());
        }
        assert!(parse(&args(&format!("--json {text}"))).is_err());
    }
    for bad in [
        "prune --yes",
        "prune --local --external",
        "prune --all --older-than 3",
    ] {
        let err = parse(&args(bad)).unwrap_err();
        assert_eq!(err.exit_code(), 2, "{bad}");
    }
    // It emptied the local folder once.
    let err = parse(&args("prune --local --yes")).unwrap_err();
    assert!(err.message().contains("prune --local --all --yes"), "{err}");
}

#[test]
fn prune_auto_takes_on_or_off_alone() {
    let of = |words: &[&str]| {
        parse(&words.iter().map(|w| (*w).to_owned()).collect::<Vec<_>>()).map(|p| p.command)
    };
    assert_eq!(
        of(&["prune", "--auto", "on"]).unwrap(),
        Command::PruneAuto(true)
    );
    assert_eq!(
        of(&["prune", "--auto=off"]).unwrap(),
        Command::PruneAuto(false)
    );
    for bad in [
        &["prune", "--auto", "maybe"][..],
        &["prune", "--auto"],
        &["prune", "--auto", "on", "--all"],
        &["prune", "--auto", "on", "--local"],
    ] {
        assert!(of(bad).is_err(), "{bad:?}");
    }
    assert_eq!(of(&["__clean"]).unwrap(), Command::Clean);
}

#[test]
fn prune_all_needs_a_terminal_yes_or_a_dry_run() {
    let w = World::new();
    let err = w
        .run("prune --local --all", &Script::new(false, &[]))
        .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    for (text, interactive) in [
        ("prune --local --all --yes", false),
        ("prune --local --all --dry-run", false),
        ("prune --local --all", true),
    ] {
        let err = w.run(text, &Script::new(interactive, &[])).unwrap_err();
        assert!(err.message().contains("not set up"), "{text}: {err}");
    }
}

#[test]
fn prune_all_lists_the_sizes_on_each_disk_and_asks() {
    let mut local = prune::local::Cleared::new("/Users/me/.dev-cache-local".into(), false);
    local.sizes = vec![prune::local::Size {
        tool: "go-build",
        bytes: 3 << 30,
        freed: None,
    }];
    let mut busy = prune::local::Cleared::new("/Volumes/devcache/dev-cache".into(), false);
    busy.used_by = vec![crate::sys::Proc {
        pid: 4,
        name: "go".into(),
    }];
    let disks = [local, busy];
    for (answer, go) in [("y", true), ("", false)] {
        let script = Script::new(true, &[answer]);
        assert_eq!(confirm_prune_all(&script, &disks).unwrap(), go);
        let said = script.said.borrow();
        assert!(said[0].contains("/Users/me/.dev-cache-local"), "{said:?}");
        assert_eq!(said[1], "  go-build: 3.0 GiB");
        assert_eq!(said[2], "/Volumes/devcache/dev-cache stays as it is:");
        assert!(said[3].contains("go (4) run and use"), "{said:?}");
        assert!(script.asked.borrow()[0].contains("Trash is not used"));
    }
    assert!(confirm_prune_all(&Script::new(true, &[]), &disks).is_err());
}

#[test]
fn switch_force_needs_a_terminal_or_yes() {
    let w = World::new();
    let err = w
        .run("switch --force", &Script::new(false, &[]))
        .unwrap_err();
    assert_eq!(err.exit_code(), 2);
    assert!(err.message().contains("--yes"), "{err}");
    for (text, interactive) in [("switch --force --yes", false), ("switch --force", true)] {
        let err = w.run(text, &Script::new(interactive, &[])).unwrap_err();
        assert!(err.message().contains("not set up"), "{text}: {err}");
    }
}

#[test]
fn switch_force_lists_what_it_stops_and_asks() {
    let w = World::new();
    w.sys.run_proc(7, 1, "/Users/me/.cargo/bin/cargo");
    let running = [crate::sys::Proc {
        pid: 7,
        name: "cargo".into(),
    }];
    let table = w.sys.table.borrow().clone();
    let found = crate::force::survey(&w.ctx(), &table, &crate::sys::Holders::default(), &running);
    for (answer, go) in [("y", true), ("", false)] {
        let script = Script::new(true, &[answer]);
        assert_eq!(confirm_switch(&script, &found.holders).unwrap(), go);
        let said = script.said.borrow();
        assert!(said[0].contains("switch --force stops each"), "{said:?}");
        assert_eq!(said[1], "  cargo (7) building");
        assert!(script.asked.borrow()[0].contains("SIGINT"));
    }
    assert!(confirm_switch(&Script::new(true, &[]), &found.holders).is_err());
}

#[test]
fn eject_force_lists_what_it_stops_and_asks() {
    use crate::sys::{Hold, Holder, Holders, Proc};
    let w = World::new();
    w.sys.run_proc(3, 1, "/usr/bin/vim");
    w.sys.run_proc(4, 1, "/bin/zsh");
    let holder = |pid, name: &str, hold| Holder {
        proc: Proc {
            pid,
            name: name.into(),
        },
        hold,
        path: PathBuf::from("/v/x"),
    };
    let holders = Holders {
        list: vec![holder(3, "vim", Hold::Read), holder(4, "zsh", Hold::Cwd)],
        cwd: [(3, PathBuf::from("/Users/me/notes"))].into(),
    };
    let table = w.sys.table.borrow().clone();
    let found = crate::force::survey(&w.ctx(), &table, &holders, &[]);
    for (answer, go) in [("y", true), ("", false)] {
        let script = Script::new(true, &[answer]);
        assert_eq!(confirm_stop(&script, &found.holders).unwrap(), go);
        let said = script.said.borrow();
        assert_eq!(said[1], "  vim (3) reading, in /Users/me/notes");
        assert_eq!(said[3], "  zsh (4) working in it");
        assert!(script.asked.borrow()[0].contains("SIGINT"));
    }
    assert!(confirm_stop(&Script::new(true, &[]), &found.holders).is_err());
}

#[test]
fn eject_force_asks_whether_to_unmount_under_working_processes_alone() {
    use crate::sys::{Hold, Holder, Holders, Proc};
    let w = World::new();
    w.sys.run_proc(4, 1, "/bin/zsh");
    let holders = Holders {
        list: vec![Holder {
            proc: Proc {
                pid: 4,
                name: "zsh".into(),
            },
            hold: Hold::Cwd,
            path: PathBuf::from("/v/a"),
        }],
        cwd: std::collections::BTreeMap::new(),
    };
    let table = w.sys.table.borrow().clone();
    let found = crate::force::survey(&w.ctx(), &table, &holders, &[]);
    for (answer, go) in [("", false), ("y", true)] {
        let script = Script::new(true, &[answer]);
        assert_eq!(confirm_stop(&script, &found.holders).unwrap(), go);
        let said = script.said.borrow();
        assert!(said[0].starts_with("Left running"), "{said:?}");
        assert_eq!(said[1], "  zsh (4) working in it");
        let asked = script.asked.borrow();
        assert!(
            asked[0].starts_with("Unmount the volume under them?"),
            "{asked:?}"
        );
        assert!(!asked[0].contains("SIGINT"));
    }
}

#[test]
fn eject_force_asks_through_the_prompt_unless_yes() {
    use crate::eject::{Detail, Eject};
    use crate::sys::{Hold, Holder, Holders, Proc};
    let w = World::new();
    w.sys.run_proc(3, 1, "/usr/bin/vim");
    let holders = Holders {
        list: vec![Holder {
            proc: Proc {
                pid: 3,
                name: "vim".into(),
            },
            hold: Hold::Read,
            path: PathBuf::from("/v/x"),
        }],
        cwd: std::collections::BTreeMap::new(),
    };
    let table = w.sys.table.borrow().clone();
    let found = crate::force::survey(&w.ctx(), &table, &holders, &[]);
    // An eject that asks once, and reports what the answer was.
    let answered = std::cell::Cell::new(None);
    let eject = |confirm: Option<eject::Confirm<'_>>| {
        answered.set(confirm.map(|c| c(&found.holders).unwrap()));
        Ok(Eject::Ejected(PathBuf::from("/v"), Detail::default()))
    };
    let cases = [
        // (force, --yes, interactive, answer, what the eject was told)
        (true, false, true, "n", Some(false)),
        (true, false, true, "y", Some(true)),
        (true, true, false, "", Some(true)),
        (false, false, false, "", None),
    ];
    for (force, yes, interactive, answer, told) in cases {
        let script = Script::new(interactive, &[answer]);
        let r = eject_asking(force, yes, &script, eject).unwrap();
        assert_eq!(r.exit_code, 0);
        assert_eq!(answered.get(), told, "{force} {yes} {answer}");
        assert_eq!(
            script.asked.borrow().len(),
            usize::from(force && !yes),
            "asked only without --yes"
        );
    }
}

#[test]
fn an_agent_run_without_access_records_starts_nothing_for_them() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --yes", &quiet).unwrap();
    let looks = w.sys.access_looks.get();
    w.run("agent", &quiet).unwrap();
    // No access.json and no probe job: no codesign, no launchctl, and no
    // lock file of grant-access's.
    assert_eq!(w.sys.access_looks.get(), looks);
    assert!(!w.paths.access_probe_lock().exists());
}

#[test]
fn an_agent_run_removes_a_probe_job_left_behind_once_it_ended() {
    use crate::sys::JobInfo;
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --yes", &quiet).unwrap();
    let [plist, _] = w.paths.access_probe_files();
    std::fs::write(&plist, "plist").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&plist)
        .unwrap()
        .set_modified(w.sys.now.get())
        .unwrap();
    let job = |running: bool| {
        Some(JobInfo {
            running,
            runs: 1,
            last_exit: "0".to_owned(),
        })
    };
    // Its process still waits for an answer: left, at the cost of a look,
    // since launchd would wait for it to end.
    *w.sys.job.borrow_mut() = job(true);
    w.run("agent", &quiet).unwrap();
    assert!(w.sys.jobs_stopped.borrow().is_empty());
    assert!(plist.exists());
    *w.sys.job.borrow_mut() = job(false);
    w.run("agent", &quiet).unwrap();
    assert_eq!(*w.sys.jobs_stopped.borrow(), [crate::access::probe_label()]);
    assert!(!plist.exists());
    // One that cannot be removed is logged, and the run goes on.
    std::fs::write(&plist, "plist").unwrap();
    *w.sys.job.borrow_mut() = job(false);
    *w.sys.job_stop_error.borrow_mut() = Some("launchd still has it".to_owned());
    w.run("agent", &quiet).unwrap();
    let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
    assert!(log.contains("agent: launchd still has it"), "{log}");
    // Its property list stays with it, for the next run.
    assert!(plist.exists());
}

#[test]
fn swiftpm_commands_need_the_tool_and_the_agent_sweeps() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --enable go-build --yes", &quiet).unwrap();
    let pkg = w.paths.home().join("pkg");
    std::fs::create_dir_all(&pkg).unwrap();
    let link = format!("swiftpm link {}", pkg.display());
    let err = w.run(&link, &quiet).unwrap_err();
    assert!(
        err.message().contains("enable swiftpm"),
        "{}",
        err.message()
    );
    w.run("enable swiftpm", &quiet).unwrap();
    let r = w.run(&link, &quiet).unwrap();
    assert_eq!(r.json.get("outcome").and_then(Json::as_str), Some("linked"));
    assert!(
        std::fs::symlink_metadata(pkg.join(".build"))
            .unwrap()
            .is_symlink()
    );
    // A repository needs a Package.swift.
    let add = format!("swiftpm add {}", pkg.display());
    assert_eq!(w.run(&add, &quiet).unwrap_err().exit_code(), 2);
    // The agent puts back a link `swift package reset` removed, in a
    // package: a folder without Package.swift may be one git is deleting.
    std::fs::remove_file(pkg.join(".build")).unwrap();
    let r = w.run("agent", &quiet).unwrap();
    let left = r.json.get("swiftpm").unwrap().get("left").unwrap();
    assert_eq!(left.as_array().unwrap().len(), 1);
    std::fs::write(pkg.join("Package.swift"), "// swift-tools-version:5.9\n").unwrap();
    let r = w.run("agent", &quiet).unwrap();
    let linked = r.json.get("swiftpm").unwrap().get("linked").unwrap();
    assert_eq!(linked.as_array().unwrap().len(), 1);
    let unlink = format!("swiftpm unlink {}", pkg.display());
    let r = w.run(&unlink, &quiet).unwrap();
    assert_eq!(r.json.get("removed"), Some(&Json::Bool(true)));
    assert!(std::fs::symlink_metadata(pkg.join(".build")).is_err());
    // Forgotten: the agent leaves it alone now.
    let r = w.run("agent", &quiet).unwrap();
    let linked = r.json.get("swiftpm").unwrap().get("linked").unwrap();
    assert!(linked.as_array().unwrap().is_empty());
}

#[test]
fn enable_and_disable_swiftpm_keep_the_agents_program_and_load_nothing() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --enable go-build --yes", &quiet).unwrap();
    w.run("enable swiftpm", &quiet).unwrap();
    let add_repo = || {
        crate::swiftpm::Registry {
            repos: vec![PathBuf::from("/r")],
            ..Default::default()
        }
        .save(&RealFs, &w.paths)
        .unwrap();
    };
    add_repo();
    let test_build = Ctx {
        exe: PathBuf::from("/src/target/debug/dev-cache"),
        ..w.ctx()
    };
    let plist = || std::fs::read_to_string(w.paths.agent_plist()).unwrap();
    let r = execute(&test_build, &parsed("enable swiftpm"), &quiet).unwrap();
    assert!(r.lines.iter().any(|l| l.contains("now watches")), "{r:?}");
    assert!(plist().contains("<string>/r/.git/worktrees</string>"));
    assert!(plist().contains("<string>/opt/dev-cache</string>"));
    // Unloaded since: `disable` rewrites the list and loads nothing.
    w.sys.loaded.set(false);
    let r = execute(&test_build, &parsed("disable swiftpm"), &quiet).unwrap();
    assert!(r.lines.iter().any(|l| l.contains("not loaded")), "{r:?}");
    assert!(!w.sys.loaded.get());
    assert!(!plist().contains(".git/worktrees"));
    assert!(plist().contains("<string>/opt/dev-cache</string>"));
    // A list it cannot write is told, and the tool stays disabled.
    add_repo();
    w.run("enable swiftpm", &quiet).unwrap();
    assert!(plist().contains("<string>/r/.git/worktrees</string>"));
    let agents = w.paths.agent_plist().parent().unwrap().to_path_buf();
    let mode =
        |m| std::fs::set_permissions(&agents, std::os::unix::fs::PermissionsExt::from_mode(m));
    mode(0o500).unwrap();
    let r = w.run("disable swiftpm", &quiet);
    mode(0o755).unwrap();
    let r = r.unwrap();
    assert!(r.lines.iter().any(|l| l.contains("not updated")), "{r:?}");
    let state = State::load(&RealFs, &w.paths).unwrap().unwrap();
    assert!(!state.tools.contains_key(crate::swiftpm::TOOL));
    assert!(!w.paths.swiftpm_file().exists());
}

#[test]
fn the_agent_logs_and_prints_a_sweep_failure_once() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --enable go-build --yes", &quiet).unwrap();
    w.run("enable swiftpm", &quiet).unwrap();
    crate::swiftpm::Registry {
        repos: vec![w.paths.home().join("gone")],
        packages: Vec::new(),
        ..Default::default()
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    let failing = |r: &Report| r.lines.iter().any(|l| l.contains("failed for"));
    let first = w.run("agent", &quiet).unwrap();
    let second = w.run("agent", &quiet).unwrap();
    assert!(failing(&first) && !failing(&second), "{second:?}");
    let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
    assert_eq!(
        log.matches("agent: swiftpm: failed for").count(),
        1,
        "{log}"
    );
    // The JSON form keeps the whole sweep.
    let failed = second.json.get("swiftpm").unwrap().get("failed").unwrap();
    assert_eq!(failed.as_array().unwrap().len(), 1);
}

#[test]
fn the_agent_logs_and_prints_what_changed_only() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --enable go-build --yes", &quiet).unwrap();
    let log = || std::fs::read_to_string(w.paths.log_file()).unwrap();
    let same = |r: &Report| r.lines.iter().any(|l| l.contains("already points to"));
    assert!(same(&w.run("agent", &quiet).unwrap()));
    let before = log();
    let r = w.run("agent", &quiet).unwrap();
    assert_eq!(r.lines, Vec::<String>::new());
    assert!(r.json.get("switch").is_some());
    assert_eq!(log(), before);

    // A failure: once too, with the exit code each time.
    let link = w.paths.link();
    std::fs::remove_file(&link).unwrap();
    std::fs::create_dir(&link).unwrap();
    let e = w.run("agent", &quiet).unwrap_err();
    let r = w.run("agent", &quiet).unwrap();
    assert_eq!((r.exit_code, r.lines.len()), (e.exit_code(), 0));
    assert_eq!(r.json.get("error").unwrap().as_str(), Some(e.message()));

    // Its end is news, though the link is as before it.
    std::fs::remove_dir(&link).unwrap();
    std::os::unix::fs::symlink(w.paths.local_target(), &link).unwrap();
    assert!(same(&w.run("agent", &quiet).unwrap()));
    assert!(!same(&w.run("agent", &quiet).unwrap()));
}

#[test]
fn a_slow_run_of_the_agent_is_logged_with_its_wait_for_the_lock() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --enable go-build --yes", &quiet).unwrap();
    w.run("agent", &quiet).unwrap();
    let log = || std::fs::read_to_string(w.paths.log_file()).unwrap();
    assert!(!log().contains("the run took"));
    let held = std::fs::File::create(w.paths.lock_file()).unwrap();
    held.lock().unwrap();
    *w.sys.on_sleep.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(move |sys| {
        held.unlock().unwrap();
        sys.now.set(sys.now.get() + Duration::from_secs(12));
    })));
    w.run("agent", &quiet).unwrap();
    let told = "agent: the run took 12 s, 12 s of them waiting for the lock";
    assert!(log().contains(told), "{}", log());
}

#[test]
fn the_agent_sets_large_logs_aside() {
    let w = World::new();
    let quiet = Script::new(false, &[]);
    w.run("init --enable go-build --yes", &quiet).unwrap();
    for file in [w.paths.log_file(), w.paths.agent_log_file()] {
        std::fs::write(&file, "a line\n".repeat(400_000)).unwrap();
    }
    w.run("agent", &quiet).unwrap();
    let len = |file: &std::path::Path| std::fs::metadata(file).map_or(0, |m| m.len());
    for file in [w.paths.log_file(), w.paths.agent_log_file()] {
        let aside = PathBuf::from(format!("{}.1", file.display()));
        assert!(len(&file) < 1_000, "{}", file.display());
        assert!((1_000_000..=1 << 20).contains(&len(&aside)));
    }
}

#[test]
fn init_yes_takes_no_disk_in_place_of_the_one_recorded() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let uuid = || State::load(&RealFs, &w.paths).unwrap().unwrap().volume_uuid;
    let marker = mount.join(crate::paths::MARKER_NAME);
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    assert_eq!(uuid().as_deref(), Some("U"));
    // The disk recorded is away; an unrelated one of the name, unmarked,
    // is attached. `--yes` leaves it alone.
    std::fs::remove_file(&marker).unwrap();
    w.sys.uuids.borrow_mut().insert(mount, "V".to_owned());
    let r = execute(&ctx, &parsed("init --yes --json"), &Script::new(false, &[])).unwrap();
    assert!(!marker.exists());
    assert_eq!(uuid().as_deref(), Some("U"));
    // Nothing says to run `init` to adopt it, which `--yes` just did not.
    assert!(
        !format!("{:?}{:?}", r.lines, r.json).contains("to adopt it"),
        "{:?}\n{:?}",
        r.lines,
        r.json
    );
    let volume = r.json.get("volume").unwrap();
    assert_eq!(volume.get("state").unwrap().as_str(), Some("unmarked"));
    assert!(
        volume
            .get("detail")
            .unwrap()
            .as_str()
            .unwrap()
            .contains("was left unmarked: a disk was set up under this name before (UUID U)"),
        "{volume:?}"
    );
    assert!(
        r.lines
            .iter()
            .any(|l| l
                .contains("was left unmarked: a disk was set up under this name before (UUID U)")),
        "{:?}",
        r.lines
    );
    // A person answering the question that names both takes it.
    let script = Script::new(true, &["", "y", "y"]);
    execute(&ctx, &parsed("init"), &script).unwrap();
    assert!(
        script.asked.borrow().iter().any(|q| q.contains(
            "(UUID V) as the dev-cache volume in place of the disk set up before (UUID U),"
        )),
        "{:?}",
        script.asked.borrow()
    );
    assert!(marker.exists());
    assert_eq!(uuid().as_deref(), Some("V"));
}

#[test]
fn init_marks_the_disk_recorded_again_when_its_marker_is_lost() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let marker = mount.join(crate::paths::MARKER_NAME);
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    // The same disk loses its marker: a person is asked without "in place
    // of", and `--yes` marks it again unasked.
    std::fs::remove_file(&marker).unwrap();
    let script = Script::new(true, &["", "y", "y"]);
    execute(&ctx, &parsed("init"), &script).unwrap();
    let asked = script.asked.borrow();
    assert!(
        asked
            .iter()
            .any(|q| q.contains("(UUID U) as the dev-cache volume and mark it?")),
        "{asked:?}"
    );
    assert!(marker.exists());
    std::fs::remove_file(&marker).unwrap();
    let r = execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    assert!(marker.exists(), "{:?}", r.lines);
    assert!(
        !r.lines.iter().any(|l| l.contains("left unmarked")),
        "{:?}",
        r.lines
    );
    assert_eq!(
        State::load(&RealFs, &w.paths)
            .unwrap()
            .unwrap()
            .volume_uuid
            .as_deref(),
        Some("U")
    );
}

#[test]
fn init_yes_decides_under_the_lock_about_a_disk_changed_while_it_waits() {
    use crate::testutil::{Mounted, OnSleep};
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let uuid = || State::load(&RealFs, &w.paths).unwrap().unwrap().volume_uuid;
    let marker = mount.join(crate::paths::MARKER_NAME);
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    // The disk recorded loses its marker, which `--yes` would put back; but
    // while `init` waits for the lock another holds, an unrelated disk of
    // the name takes its place.
    std::fs::remove_file(&marker).unwrap();
    let held = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    let swapped = mount.clone();
    *w.sys.on_sleep.borrow_mut() = Some(OnSleep(Box::new(move |sys| {
        sys.uuids.borrow_mut().insert(swapped, "V".to_owned());
        drop(held);
    })));
    let r = execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    assert!(w.sys.on_sleep.borrow().is_none(), "it waited");
    assert!(!marker.exists(), "{:?}", r.lines);
    assert_eq!(uuid().as_deref(), Some("U"));
    assert!(
        r.lines
            .iter()
            .any(|l| l.contains("a disk was set up under this name before (UUID U)")),
        "{:?}",
        r.lines
    );
    // The disk stays, and another UUID is recorded while it waits: the note
    // names that one.
    w.sys.uuids.borrow_mut().insert(mount, "U".to_owned());
    let held = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    let paths = w.paths.clone();
    *w.sys.on_sleep.borrow_mut() = Some(OnSleep(Box::new(move |_| {
        let mut state = State::load(&RealFs, &paths).unwrap().unwrap();
        state.volume_uuid = Some("W".to_owned());
        state.save(&RealFs, &paths).unwrap();
        drop(held);
    })));
    let r = execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    assert!(w.sys.on_sleep.borrow().is_none(), "it waited");
    assert!(!marker.exists(), "{:?}", r.lines);
    assert_eq!(uuid().as_deref(), Some("W"));
    assert!(
        r.lines.iter().any(|l| l.contains("(UUID W)")),
        "{:?}",
        r.lines
    );
}

#[test]
fn init_yes_says_a_disk_whose_uuid_cannot_be_read_cannot_be_used() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let marker = mount.join(crate::paths::MARKER_NAME);
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    std::fs::remove_file(&marker).unwrap();
    w.sys.uuids.borrow_mut().remove(&mount);
    let r = execute(&ctx, &parsed("init --yes --json"), &Script::new(false, &[])).unwrap();
    assert!(!marker.exists());
    assert_eq!(
        State::load(&RealFs, &w.paths)
            .unwrap()
            .unwrap()
            .volume_uuid
            .as_deref(),
        Some("U")
    );
    let said = format!("{:?}{:?}", r.lines, r.json);
    assert!(
        said.contains("was left unmarked: its UUID cannot be read (no uuid)")
            && !said.contains("without --yes")
            && !said.contains("to adopt it"),
        "{said}"
    );
    let detail = r.json.get("volume").unwrap().get("detail").unwrap();
    assert!(
        detail
            .as_str()
            .unwrap()
            .contains("until `diskutil info` shows its Volume UUID"),
        "{detail:?}"
    );
}

#[test]
fn a_first_init_refuses_a_disk_whose_uuid_cannot_be_read_unasked() {
    use crate::testutil::Mounted;
    for (command, interactive) in [("init --yes", false), ("init", true)] {
        let w = World::new();
        let mount = w.paths.volumes_dir().join("devcache");
        std::fs::create_dir_all(&mount).unwrap();
        let on = Mounted(mount.clone());
        let ctx = Ctx { fs: &on, ..w.ctx() };
        let script = Script::new(interactive, &["", "y", "y"]);
        let err = execute(&ctx, &parsed(command), &script).unwrap_err();
        assert!(
            script.asked.borrow().is_empty(),
            "{command}: {:?}",
            script.asked.borrow()
        );
        assert!(
            err.message().contains("(no uuid)")
                && err
                    .message()
                    .contains(&format!("`diskutil info \"{}\"`", mount.display()))
                && err.message().contains("detach the disk")
                && err.message().contains("--volume"),
            "{command}: {err}"
        );
        // Nothing half set up.
        assert!(!w.paths.state_file().exists(), "{command}");
        assert!(!w.paths.local_target().exists(), "{command}");
        assert!(!mount.join(crate::paths::MARKER_NAME).exists(), "{command}");
    }
}

#[test]
fn init_asks_nothing_about_a_disk_whose_uuid_cannot_be_read_when_one_is_recorded() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let marker = mount.join(crate::paths::MARKER_NAME);
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    std::fs::remove_file(&marker).unwrap();
    w.sys.uuids.borrow_mut().remove(&mount);
    // The checklist and the plan alone.
    let script = Script::new(true, &["", "y"]);
    let r = execute(&ctx, &parsed("init"), &script).unwrap();
    let asked = script.asked.borrow();
    assert!(
        asked.len() == 2 && !asked.iter().any(|q| q.contains("UUID")),
        "{asked:?}"
    );
    assert!(!marker.exists());
    assert!(
        r.lines
            .iter()
            .any(|l| l.contains("was left unmarked: its UUID cannot be read (no uuid)")),
        "{:?}",
        r.lines
    );
}

#[test]
fn a_yes_to_init_s_question_marks_only_the_disk_it_named() {
    use crate::testutil::{Mounted, OnSleep};
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "V".to_owned());
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    // Asked about V; while init waits for the lock, W takes its place.
    let held = lock::acquire(&w.paths, &w.sys, Duration::ZERO).unwrap();
    let swapped = mount.clone();
    *w.sys.on_sleep.borrow_mut() = Some(OnSleep(Box::new(move |sys| {
        sys.uuids.borrow_mut().insert(swapped, "W".to_owned());
        drop(held);
    })));
    let script = Script::new(true, &["", "y", "y"]);
    let r = execute(&ctx, &parsed("init"), &script).unwrap();
    assert!(
        script.asked.borrow().iter().any(|q| q.contains("(UUID V)")),
        "{:?}",
        script.asked.borrow()
    );
    assert!(!mount.join(crate::paths::MARKER_NAME).exists());
    assert!(
        r.lines
            .iter()
            .any(|l| l.contains("was left unmarked: its UUID is now W, not V as asked about")),
        "{:?}",
        r.lines
    );
}

/// Runs a hook at each question, numbered from 0, then answers from the
/// script.
struct Hooked<'a>(Script, &'a dyn Fn(usize));

impl Prompt for Hooked<'_> {
    fn interactive(&self) -> bool {
        true
    }
    fn ask(&self, text: &str) -> io::Result<String> {
        (self.1)(self.0.asked.borrow().len());
        self.0.ask(text)
    }
    fn say(&self, text: &str) {
        self.0.say(text);
    }
}

#[test]
fn init_marks_no_disk_it_could_not_ask_about() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let uuid = |readable: bool| {
        let mut uuids = w.sys.uuids.borrow_mut();
        if readable {
            uuids.insert(mount.clone(), "U".to_owned());
        } else {
            uuids.remove(&mount);
        }
    };
    // Read before the checklist, not at the question about the disk, and
    // again once `init` holds the lock.
    uuid(true);
    let hook = |n| uuid(n != 0);
    let prompt = Hooked(Script::new(true, &["", "y", "y"]), &hook);
    let err = execute(&ctx, &parsed("init"), &prompt).unwrap_err();
    assert!(err.message().contains("(no uuid)"), "{err}");
    assert!(!mount.join(crate::paths::MARKER_NAME).exists());
    assert!(!w.paths.state_file().exists());
}

#[test]
fn an_interactive_init_is_not_told_to_drop_a_yes_it_did_not_pass() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let uuid = |now: Option<&str>| {
        let mut uuids = w.sys.uuids.borrow_mut();
        uuids.remove(&mount);
        uuids.extend(now.map(|u| (mount.clone(), u.to_owned())));
    };
    let marker = mount.join(crate::paths::MARKER_NAME);
    uuid(Some("U"));
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    std::fs::remove_file(&marker).unwrap();
    // Another disk of the name, its UUID read only once `init` has the lock.
    let hook = |n| uuid((n == 1).then_some("V"));
    let prompt = Hooked(Script::new(true, &["", "y"]), &hook);
    let r = execute(&ctx, &parsed("init"), &prompt).unwrap();
    assert!(!marker.exists());
    let said = r.lines.join("\n");
    assert!(
        said.contains("run `dev-cache init` again, which asks") && !said.contains("--yes"),
        "{said}"
    );
}

#[test]
fn a_plain_switch_with_the_service_stopped_says_to_eject_before_unplugging() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount);
    let ctx = Ctx { fs: &on, ..w.ctx() };
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    let says = || {
        let r = execute(&ctx, &parsed("switch"), &Script::new(false, &[])).unwrap();
        r.lines.iter().any(|l| l.contains("run `dev-cache eject`"))
    };
    assert!(!says());
    agent::stop(&ctx).unwrap();
    assert!(says());
}

#[test]
fn init_marks_no_disk_once_the_recorded_one_is_forgotten() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    std::fs::create_dir_all(&mount).unwrap();
    let on = Mounted(mount.clone());
    let ctx = Ctx { fs: &on, ..w.ctx() };
    let readable = |uuid: &str| {
        w.sys
            .uuids
            .borrow_mut()
            .insert(mount.clone(), uuid.to_owned());
    };
    let marker = mount.join(crate::paths::MARKER_NAME);
    readable("U");
    execute(&ctx, &parsed("init --yes"), &Script::new(false, &[])).unwrap();
    std::fs::remove_file(&marker).unwrap();
    // The UUID cannot be read at the question about the disk; while the plan
    // waits for an answer it can, and the settings forget the disk.
    let hook = |n| {
        if n == 0 {
            w.sys.uuids.borrow_mut().remove(&mount);
        } else {
            readable("V");
            let mut state = State::load(&RealFs, &w.paths).unwrap().unwrap();
            state.volume_uuid = None;
            state.save(&RealFs, &w.paths).unwrap();
        }
    };
    let prompt = Hooked(Script::new(true, &["", "y"]), &hook);
    let err = execute(&ctx, &parsed("init"), &prompt).unwrap_err();
    assert!(err.message().contains("Nothing was changed"), "{err}");
    assert!(!marker.exists());
}
