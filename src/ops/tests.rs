use super::*;
use crate::fs::{Fs, RealFs};
use crate::paths::Paths;
use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
use crate::tools::find;
use std::collections::BTreeMap;
use std::fs;
use std::rc::Rc;

struct World {
    _dir: TempDir,
    paths: Paths,
    sys: FakeSys,
}

/// Everything rollback must restore exactly.
#[derive(Debug, PartialEq, Eq)]
struct Snapshot {
    go_file: BTreeMap<String, String>,
    launchctl: BTreeMap<String, String>,
    zshenv: Option<String>,
}

impl World {
    fn new() -> Self {
        Self::with_steps(Steps::none())
    }

    fn with_steps(steps: Rc<Steps>) -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), steps);
        Self {
            _dir: dir,
            paths,
            sys,
        }
    }

    fn ctx<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
        Ctx {
            paths: self.paths.clone(),
            fs,
            sys: &self.sys,
            exe: PathBuf::from("/opt/dev-cache"),
        }
    }

    fn init(&self) -> State {
        init(&self.ctx(&RealFs), &InitOptions::default()).unwrap();
        State::load(&RealFs, &self.paths).unwrap().unwrap()
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            go_file: self.sys.go_file.borrow().clone(),
            launchctl: self.sys.launchctl.borrow().clone(),
            zshenv: fs::read_to_string(self.paths.zshenv()).ok(),
        }
    }

    fn tool_path(&self, id: &str) -> String {
        self.paths.tool_path(id).display().to_string()
    }
}

fn tool(id: &str) -> &'static Tool {
    find(id).unwrap()
}

#[test]
fn enable_needs_init() {
    let w = World::new();
    let mut state = State::new("devcache".into());
    let err = enable(&w.ctx(&RealFs), &mut state, tool("go-build")).unwrap_err();
    assert!(err.message().contains("dev-cache init"));
}

#[test]
fn unset_go_setting_is_restored_as_unset() {
    let w = World::new();
    let mut state = w.init();
    let before = w.snapshot();
    let ctx = w.ctx(&RealFs);
    // Part way through a second: the enable time rounds up.
    w.sys.now.set(w.sys.now.get() - Duration::from_millis(400));
    assert_eq!(
        enable(&ctx, &mut state, tool("go-build")).unwrap(),
        Change::Enabled
    );
    assert_eq!(
        w.sys.go_file.borrow().get("GOCACHE"),
        Some(&w.tool_path("go-build"))
    );
    assert_eq!(
        state.tools["go-build"].previous,
        Previous::GoEnv { value: None }
    );
    assert!(w.paths.local_target().join("go-build").is_dir());
    assert_eq!(state.tools["go-build"].enabled_at, Some(1_800_000_007));
    // Re-enabling keeps the recorded previous value and the enable time.
    w.sys.now.set(w.sys.now.get() + Duration::from_hours(5));
    assert_eq!(
        enable(&ctx, &mut state, tool("go-build")).unwrap(),
        Change::AlreadyEnabled
    );
    assert_eq!(
        state.tools["go-build"].previous,
        Previous::GoEnv { value: None }
    );
    assert_eq!(
        State::load(&RealFs, &w.paths).unwrap().unwrap().tools["go-build"].enabled_at,
        Some(1_800_000_007)
    );
    assert_eq!(
        disable(&ctx, &mut state, "go-build").unwrap(),
        Change::Disabled
    );
    assert_eq!(w.snapshot(), before);
    assert_eq!(
        disable(&ctx, &mut state, "go-build").unwrap(),
        Change::NotEnabled
    );
}

#[test]
fn set_go_setting_is_restored_to_its_value() {
    let w = World::new();
    let mut state = w.init();
    w.sys
        .go_file
        .borrow_mut()
        .insert("GOMODCACHE".into(), "/old/mod".into());
    let before = w.snapshot();
    let ctx = w.ctx(&RealFs);
    enable(&ctx, &mut state, tool("go-mod")).unwrap();
    assert_eq!(
        state.tools["go-mod"].previous,
        Previous::GoEnv {
            value: Some("/old/mod".into())
        }
    );
    disable(&ctx, &mut state, "go-mod").unwrap();
    assert_eq!(w.snapshot(), before);
    // The state file agrees with memory.
    assert_eq!(State::load(&RealFs, &w.paths).unwrap().unwrap(), state);
}

#[test]
fn env_var_tool_edits_zshenv_and_session() {
    let w = World::new();
    let mut state = w.init();
    fs::write(w.paths.zshenv(), "export PATH=/bin\n").unwrap();
    w.sys
        .launchctl
        .borrow_mut()
        .insert("HF_HUB_CACHE".into(), "/old/hf".into());
    let before = w.snapshot();
    let ctx = w.ctx(&RealFs);
    enable(&ctx, &mut state, tool("tart")).unwrap();
    enable(&ctx, &mut state, tool("huggingface")).unwrap();
    let text = fs::read_to_string(w.paths.zshenv()).unwrap();
    assert!(text.starts_with("export PATH=/bin\n"));
    assert!(text.contains(&format!("export TART_HOME='{}'", w.tool_path("tart"))));
    // The hub cache sits in hub/ under the tool folder, as under HF_HOME.
    assert_eq!(
        w.sys.launchctl.borrow().get("HF_HUB_CACHE"),
        Some(&format!("{}/hub", w.tool_path("huggingface")))
    );
    assert!(text.contains(&format!(
        "export HF_HUB_CACHE='{}/hub'",
        w.tool_path("huggingface")
    )));
    assert!(w.paths.local_target().join("huggingface").is_dir());
    assert!(!state.zshenv_created);
    disable(&ctx, &mut state, "tart").unwrap();
    disable(&ctx, &mut state, "huggingface").unwrap();
    assert_eq!(w.snapshot(), before);
}

#[test]
fn cargo_build_value_keeps_the_workspace_template() {
    // Cargo expands {workspace-path-hash} itself, so the value must reach
    // ~/.zshenv and launchctl literally, and the folder must not include it.
    let w = World::new();
    let mut state = w.init();
    let before = w.snapshot();
    let ctx = w.ctx(&RealFs);
    enable(&ctx, &mut state, tool("cargo-build")).unwrap();
    let value = format!("{}/{{workspace-path-hash}}", w.tool_path("cargo-build"));
    let text = fs::read_to_string(w.paths.zshenv()).unwrap();
    assert!(text.contains(&format!("export CARGO_BUILD_BUILD_DIR='{value}'")));
    assert_eq!(
        w.sys.launchctl.borrow().get("CARGO_BUILD_BUILD_DIR"),
        Some(&value)
    );
    assert!(w.paths.local_target().join("cargo-build").is_dir());
    assert!(
        !w.paths
            .local_target()
            .join("cargo-build/{workspace-path-hash}")
            .exists()
    );
    disable(&ctx, &mut state, "cargo-build").unwrap();
    assert_eq!(w.snapshot(), before);
}

#[test]
fn zshenv_created_by_us_is_removed_again() {
    let w = World::new();
    let mut state = w.init();
    let ctx = w.ctx(&RealFs);
    enable(&ctx, &mut state, tool("uv")).unwrap();
    enable(&ctx, &mut state, tool("tart")).unwrap();
    assert!(state.zshenv_created);
    disable(&ctx, &mut state, "uv").unwrap();
    assert!(w.paths.zshenv().exists(), "tart still needs it");
    disable(&ctx, &mut state, "tart").unwrap();
    assert!(!w.paths.zshenv().exists());
    assert!(!state.zshenv_created);
}

#[test]
fn symlinked_zshenv_is_edited_in_place() {
    let w = World::new();
    let mut state = w.init();
    let real = w.paths.home().join("dotfiles/zshenv");
    fs::create_dir_all(real.parent().unwrap()).unwrap();
    fs::write(&real, "# mine\n").unwrap();
    std::os::unix::fs::symlink(&real, w.paths.zshenv()).unwrap();
    let ctx = w.ctx(&RealFs);
    enable(&ctx, &mut state, tool("uv")).unwrap();
    assert!(
        fs::symlink_metadata(w.paths.zshenv())
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert!(fs::read_to_string(&real).unwrap().contains("UV_CACHE_DIR"));
    disable(&ctx, &mut state, "uv").unwrap();
    assert_eq!(fs::read_to_string(&real).unwrap(), "# mine\n");
}

#[test]
fn broken_zshenv_block_stops_before_changes() {
    let w = World::new();
    let mut state = w.init();
    fs::write(w.paths.zshenv(), format!("{}\n", zshenv::BEGIN)).unwrap();
    let err = enable(&w.ctx(&RealFs), &mut state, tool("tart")).unwrap_err();
    assert!(err.message().contains("without an end marker"));
    assert!(w.sys.launchctl.borrow().is_empty());
}

/// Fails every step of `init` (with tools) and of `uninstall` in turn; each
/// time a re-run must finish, and the end result must equal the start exactly.
#[test]
fn interrupted_init_and_uninstall_resume_to_exact_rollback() {
    let ids = ["go-build", "go-mod", "tart", "uv"];
    let options = InitOptions {
        enable: ids.iter().map(|i| tool(i)).collect(),
        ..InitOptions::default()
    };
    let mut failures = 0;
    for n in 0.. {
        let steps = Steps::none();
        let w = World::with_steps(steps.clone());
        let failing = FailFs(steps.clone());
        // Real start: one Go setting set, one unset, a user zshenv line.
        w.sys
            .go_file
            .borrow_mut()
            .insert("GOMODCACHE".into(), "/mine".into());
        fs::write(w.paths.zshenv(), "export A=1\n").unwrap();
        let before = w.snapshot();

        steps.reset(Some(n));
        let init_failed = init(&w.ctx(&failing), &options).is_err();
        steps.reset(None);
        if init_failed {
            init(&w.ctx(&RealFs), &options).unwrap();
        }
        let state = State::load(&RealFs, &w.paths).unwrap().unwrap();
        for id in ids {
            assert_eq!(state.tools[id].status, Status::Enabled, "step {n}: {id}");
        }
        assert_eq!(
            state.tools["go-mod"].previous,
            Previous::GoEnv {
                value: Some("/mine".into())
            },
            "step {n}: previous must never be our own value"
        );
        assert_eq!(
            state.tools["go-build"].previous,
            Previous::GoEnv { value: None },
            "step {n}"
        );

        steps.reset(Some(n));
        let uninstall_failed = uninstall(&w.ctx(&failing)).is_err();
        steps.reset(None);
        if uninstall_failed {
            uninstall(&w.ctx(&RealFs)).unwrap();
        }
        assert_eq!(w.snapshot(), before, "step {n}");
        assert!(!w.paths.link().exists(), "step {n}");
        assert!(!w.paths.state_file().exists(), "step {n}");

        if !init_failed && !uninstall_failed {
            break;
        }
        failures += 1;
    }
    assert!(failures > 20, "only {failures} failure points exercised");
}

#[test]
fn init_is_idempotent_and_installs_the_agent() {
    let w = World::new();
    let ctx = w.ctx(&RealFs);
    let options = InitOptions {
        enable: vec![tool("go-build")],
        ..InitOptions::default()
    };
    let report = init(&ctx, &options).unwrap();
    assert_eq!(report.changes, vec![("go-build", Change::Enabled)]);
    assert!(report.agent_changed);
    assert!(!report.marked);
    assert!(w.sys.loaded.get());
    assert_eq!(
        fs::read_link(w.paths.link()).unwrap(),
        w.paths.local_target()
    );
    assert!(
        report
            .lines()
            .iter()
            .any(|l| l.contains("go-build: enabled"))
    );
    assert_eq!(
        report
            .to_json()
            .get("tools")
            .unwrap()
            .get("go-build")
            .unwrap()
            .as_str(),
        Some("enabled")
    );

    let again = init(
        &ctx,
        &InitOptions {
            disable: vec![tool("go-build")],
            ..options
        },
    )
    .unwrap();
    assert_eq!(
        again.changes,
        vec![
            ("go-build", Change::AlreadyEnabled),
            ("go-build", Change::Disabled)
        ]
    );
    assert!(!again.agent_changed);
    assert!(
        again
            .lines()
            .iter()
            .any(|l| l.contains("already installed"))
    );
}

#[test]
fn init_refuses_a_real_dev_cache_folder() {
    let w = World::new();
    fs::create_dir_all(w.paths.link()).unwrap();
    assert!(init(&w.ctx(&RealFs), &InitOptions::default()).is_err());
    assert!(!w.paths.state_file().exists());
}

#[test]
fn uninstall_leaves_data_and_works_without_state() {
    let w = World::new();
    let mut state = w.init();
    let ctx = w.ctx(&RealFs);
    enable(&ctx, &mut state, tool("go-build")).unwrap();
    fs::write(w.paths.local_target().join("go-build/data"), "x").unwrap();
    assert!(w.paths.events_file().exists());
    // What an eject cut off before its unmount saved of a volume not
    // attached stays, for when that volume is used again.
    fs::write(w.paths.cleared_flag(), "U\nin use since 1\n").unwrap();
    let changes = uninstall(&ctx).unwrap();
    assert!(w.paths.cleared_flag().exists());
    assert!(!w.paths.events_file().exists());
    assert_eq!(changes, vec![("go-build", Change::Disabled)]);
    assert!(w.paths.local_target().join("go-build/data").exists());
    assert!(!w.paths.agent_plist().exists());
    assert!(uninstall(&ctx).unwrap().is_empty());
}

#[test]
fn an_agent_watch_file_that_cannot_be_removed_does_not_stop_uninstall() {
    let w = World::new();
    w.init();
    let ctx = w.ctx(&RealFs);
    // A folder where the file goes: removing it as a file fails.
    let file = w.paths.adapter_state_file();
    fs::remove_file(&file).unwrap();
    fs::create_dir_all(file.join("x")).unwrap();
    uninstall(&ctx).unwrap();
    assert!(!w.paths.state_file().exists());
    assert!(!w.paths.events_file().exists());
    let log = fs::read_to_string(w.paths.log_file()).unwrap();
    assert!(log.contains("could not remove"), "{log}");
}

#[test]
fn uninstall_puts_a_cleared_flag_back_on_its_ready_volume() {
    let w = World::new();
    w.init();
    let ctx = w.ctx(&RealFs);
    let mount = w.paths.volumes_dir().join("devcache");
    fs::create_dir_all(&mount).unwrap();
    fs::write(w.paths.cleared_flag(), "U\nin use since 1\n").unwrap();
    let ready = Volume::Ready {
        mount: mount.clone(),
        uuid: "U".into(),
    };
    uninstall_with(&ctx, |_| ready).unwrap();
    let flag = fs::read_to_string(switch::dirty_flag(&mount)).unwrap();
    assert_eq!(flag, "in use since 1\n");
    assert!(!w.paths.cleared_flag().exists());
}

#[test]
fn views_describe_current_settings() {
    let w = World::new();
    let mut state = w.init();
    w.sys
        .go_file
        .borrow_mut()
        .insert("GOMODCACHE".into(), "/m".into());
    enable(&w.ctx(&RealFs), &mut state, tool("tart")).unwrap();
    let views = tool_views(&w.ctx(&RealFs), Some(&state));
    let by_id = |id: &str| views.iter().find(|v| v.tool.id == id).unwrap();
    assert!(by_id("go-build").current.contains("GOCACHE unset"));
    assert!(by_id("go-mod").current.contains("GOMODCACHE=/m"));
    assert!(by_id("tart").current.contains("for apps"));
    assert_eq!(by_id("tart").status, Some(Status::Enabled));
    assert_eq!(by_id("uv").status, None);
    assert_eq!(
        by_id("tart").to_json().get("managed").unwrap().as_bool(),
        Some(true)
    );
    assert_eq!(Change::NotEnabled.as_str(), "not-enabled");
    let lines = change_lines(&[
        ("tart", Change::Enabled),
        ("go-mod", Change::Disabled),
        ("uv", Change::NotEnabled),
    ]);
    assert!(lines[0].contains("existing VMs"));
    assert!(lines[1].contains("every go command"));
    assert_eq!(lines[2], "uv: not-enabled");
}

#[test]
fn swiftpm_records_no_setting_and_uninstall_takes_every_link_away() {
    use crate::swiftpm::{self, Registry};
    let options = InitOptions {
        enable: vec![tool("swiftpm")],
        ..InitOptions::default()
    };
    let mut failures = 0;
    for n in 0.. {
        let steps = Steps::none();
        let w = World::with_steps(steps.clone());
        let failing = FailFs(steps.clone());
        let before = w.snapshot();
        init(&w.ctx(&RealFs), &options).unwrap();
        let state = State::load(&RealFs, &w.paths).unwrap().unwrap();
        assert_eq!(state.tools["swiftpm"].previous, Previous::Links);
        assert_eq!(state.tools["swiftpm"].var, ".build");
        let pkg = w.paths.home().join("pkg");
        fs::create_dir_all(&pkg).unwrap();
        let ctx = w.ctx(&RealFs);
        assert_eq!(
            swiftpm::link_one(&ctx, &pkg).unwrap(),
            swiftpm::Outcome::Linked
        );
        fs::write(pkg.join(".build/build.db"), "x").unwrap();
        Registry {
            repos: Vec::new(),
            packages: vec![pkg.clone()],
            ..Default::default()
        }
        .save(&RealFs, &w.paths)
        .unwrap();
        // Re-applying keeps the folder, as `doctor --fix` does.
        let mut again = state.clone();
        assert_eq!(
            enable(&ctx, &mut again, tool("swiftpm")).unwrap(),
            Change::AlreadyEnabled
        );

        steps.reset(Some(n));
        let failed = uninstall(&w.ctx(&failing)).is_err();
        steps.reset(None);
        if failed {
            // Never a link that leads nowhere: the link to ~/dev-cache goes
            // only after every package's link.
            if fs::symlink_metadata(pkg.join(".build")).is_ok() {
                assert!(w.paths.link().exists(), "step {n}");
            }
            uninstall(&w.ctx(&RealFs)).unwrap();
        }
        assert_eq!(w.snapshot(), before, "step {n}");
        assert!(
            fs::symlink_metadata(pkg.join(".build")).is_err(),
            "step {n}"
        );
        assert!(!w.paths.swiftpm_file().exists(), "step {n}");
        let kept = w
            .paths
            .local_target()
            .join("swiftpm")
            .join(swiftpm::folder_name(&pkg))
            .join("build.db");
        assert!(kept.is_file(), "step {n}: data stays");
        if !failed {
            break;
        }
        failures += 1;
    }
    assert!(failures >= 2, "only {failures} failure points exercised");
}

#[test]
fn init_records_the_uuid_of_the_disk_it_marks_and_forgets_another_volume_s() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    fs::create_dir_all(&mount).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let yes_to = |uuid: &str| InitOptions {
        adopt: Adopt::Asked(uuid.to_owned()),
        ..InitOptions::default()
    };
    let uuid = || State::load(&RealFs, &w.paths).unwrap().unwrap().volume_uuid;
    init(&w.ctx(&on), &yes_to("U")).unwrap();
    assert_eq!(uuid().as_deref(), Some("U"));
    // Reformatted under the same name: no marker, another UUID. The disk
    // marked now is the volume; the old UUID would make it foreign.
    fs::remove_file(mount.join(MARKER_NAME)).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "V".to_owned());
    // A yes to the disk it was before the swap marks nothing.
    let report = init(&w.ctx(&on), &yes_to("U")).unwrap();
    assert!(!report.marked && !mount.join(MARKER_NAME).exists());
    assert_eq!(
        report.left_unmarked,
        Some(LeftUnmarked::Changed {
            asked: "U".to_owned(),
            now: "V".to_owned()
        })
    );
    assert_eq!(uuid().as_deref(), Some("U"));
    let report = init(&w.ctx(&on), &yes_to("V")).unwrap();
    assert!(report.marked && matches!(report.volume, Volume::Ready { .. }));
    assert_eq!(report.left_unmarked, None);
    assert_eq!(uuid().as_deref(), Some("V"));
    assert_eq!(
        fs::read_link(w.paths.link()).unwrap(),
        Paths::external_target(&mount)
    );
    // Another volume: the UUID recorded was the old one's.
    let other = w.paths.volumes_dir().join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join(MARKER_NAME), marker_text("W")).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(other.clone(), "W".to_owned());
    let on = Mounted(other.clone());
    let ctx = Ctx {
        paths: w.paths.clone().with_volume_name("other"),
        ..w.ctx(&on)
    };
    init(&ctx, &InitOptions::default()).unwrap();
    let state = State::load(&RealFs, &w.paths).unwrap().unwrap();
    assert_eq!(
        (state.volume_name.as_str(), state.volume_uuid.as_deref()),
        ("other", Some("W"))
    );
    assert_eq!(
        fs::read_link(w.paths.link()).unwrap(),
        Paths::external_target(&other)
    );
}

#[test]
fn init_and_doctor_fix_stop_at_a_volume_silent_on_a_slow_mac() {
    use crate::testutil::Mounted;
    let w = World::new();
    let mount = w.paths.volumes_dir().join("devcache");
    fs::create_dir_all(&mount).unwrap();
    fs::write(mount.join(MARKER_NAME), marker_text("U")).unwrap();
    w.sys
        .uuids
        .borrow_mut()
        .insert(mount.clone(), "U".to_owned());
    let on = Mounted(mount.clone());
    let ctx = w.ctx(&on);
    let options = InitOptions {
        enable: vec![tool("go-build")],
        ..InitOptions::default()
    };
    init(&ctx, &options).unwrap();
    let link = fs::read_link(w.paths.link()).unwrap();
    assert_eq!(link, Paths::external_target(&mount));
    w.sys.hung.borrow_mut().push(mount);
    *w.sys.waits.internal_slow.borrow_mut() = vec![true];
    w.sys.go_file.borrow_mut().remove("GOCACHE");
    for e in [
        init(&ctx, &options).unwrap_err(),
        crate::doctor::run(&ctx, true).unwrap_err(),
    ] {
        assert!(e.message().contains("Run this again"), "{e}");
        assert_eq!(fs::read_link(w.paths.link()).unwrap(), link);
        assert_eq!(w.sys.go_file.borrow().get("GOCACHE"), None);
    }
}
