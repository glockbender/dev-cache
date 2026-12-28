use super::*;
use crate::fs::{Fs, RealFs};
use crate::ops::{self, InitOptions};
use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
use crate::{doctor, tools};
use proptest::prelude::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::rc::Rc;

const HEADER: &str = "[shell_environment_policy.set]\n";

struct World {
    _dir: TempDir,
    paths: Paths,
    sys: FakeSys,
}

impl World {
    /// A home with Codex, its settings as given.
    fn new(config: Option<&str>) -> Self {
        Self::with_steps(config, Steps::none())
    }

    fn with_steps(config: Option<&str>, steps: Rc<Steps>) -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        fs::create_dir(paths.codex_dir()).unwrap();
        if let Some(text) = config {
            fs::write(paths.codex_dir().join("config.toml"), text).unwrap();
        }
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

    fn config(&self) -> PathBuf {
        self.paths.codex_dir().join("config.toml")
    }

    fn text(&self) -> Option<String> {
        fs::read_to_string(self.config()).ok()
    }

    fn init(&self) -> Vec<String> {
        let options = InitOptions {
            enable: vec![tools::find(GO_TMP).unwrap()],
            ..InitOptions::default()
        };
        ops::init(&self.ctx(&RealFs), &options).unwrap().sandbox
    }

    fn state(&self) -> State {
        State::load(&RealFs, &self.paths).unwrap().unwrap()
    }

    fn disable(&self) -> Vec<String> {
        let ctx = self.ctx(&RealFs);
        let mut state = self.state();
        ops::disable(&ctx, &mut state, GO_TMP).unwrap();
        follow(&ctx, &mut state).unwrap()
    }

    /// Doctor's lines about sandboxes.
    fn doctor(&self, fix: bool) -> Vec<String> {
        let report = doctor::run(&self.ctx(&RealFs), fix).unwrap();
        report
            .checks
            .iter()
            .filter(|c| c.name == "sandbox")
            .map(|c| format!("{:?}: {}", c.level, c.detail))
            .collect()
    }
}

#[test]
fn the_line_goes_into_the_settings_and_out_again() {
    let own = "# mine\nmodel = \"x\"\n\n[shell_environment_policy]\ninherit = \"all\" # why\n\n[projects.\"/a.b\"]\ntrust_level = \"trusted\"\n";
    let w = World::new(Some(own));
    fs::set_permissions(w.config(), fs::Permissions::from_mode(0o600)).unwrap();
    let said = w.init();
    assert_eq!(said.len(), 1);
    assert!(said[0].contains("restart open Codex sessions"), "{said:?}");
    assert_eq!(w.text().unwrap(), format!("{own}\n{HEADER}{LINE}\n"));
    let mode = fs::metadata(w.config()).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert_eq!(setting(&w.ctx(&RealFs), None), Setting::Ours(w.config()));
    // Again: nothing to do, nothing to say.
    assert!(w.init().is_empty());
    let shown = ops::tool_views(&w.ctx(&RealFs), Some(&w.state()));
    let shown = shown.iter().find(|v| v.tool.id == GO_TMP).unwrap();
    assert!(shown.current.contains("Codex: GOTMPDIR=/tmp"), "{shown:?}");
    assert!(w.doctor(false)[0].starts_with("Ok: Codex"));

    assert!(w.disable()[0].starts_with("Codex: removed GOTMPDIR"));
    assert_eq!(w.text().unwrap(), own);
    assert_eq!(w.state().codex, None);
    assert!(w.disable().is_empty());
}

#[test]
fn a_file_dev_cache_made_goes_away_with_its_line() {
    let w = World::new(None);
    w.init();
    assert_eq!(w.text().unwrap(), format!("{HEADER}{LINE}\n"));
    let done = ops::uninstall(&w.ctx(&RealFs)).unwrap();
    assert_eq!(done.sandbox.len(), 1);
    assert_eq!(w.text(), None);
}

#[test]
fn without_codex_nothing_is_made_until_doctor_finds_it() {
    let w = World::new(None);
    fs::remove_dir(w.paths.codex_dir()).unwrap();
    assert!(w.init().is_empty());
    assert!(!w.paths.codex_dir().exists());
    assert!(w.doctor(false).is_empty());

    fs::create_dir(w.paths.codex_dir()).unwrap();
    let said = w.doctor(false);
    assert!(said[0].starts_with("Warn: Codex: GOTMPDIR is not set"));
    assert!(said[0].contains("doctor --fix"));
    assert!(w.doctor(true)[0].starts_with("Ok: Codex"));
}

#[test]
fn a_persons_value_stays() {
    for own in [
        "[shell_environment_policy.set]\nA = \"1\"\nGOTMPDIR = \"/tmp\" # by hand\n",
        "[shell_environment_policy . \"set\"]\n\"GOTMPDIR\" = '/x'\n",
    ] {
        let w = World::new(Some(own));
        assert!(w.init()[0].contains("left as it is"));
        assert_eq!(w.state().codex, None);
        assert!(w.doctor(false)[0].starts_with("Ok: Codex"));
        assert!(w.disable().is_empty());
        assert_eq!(w.text().unwrap(), own);
    }
}

#[test]
fn what_a_person_changed_since_stays() {
    // Their own setting under the header added here: only the line goes.
    let w = World::new(Some("a = 1\n"));
    w.init();
    fs::write(w.config(), w.text().unwrap() + "MINE = \"1\"\n").unwrap();
    w.disable();
    assert_eq!(
        w.text().unwrap(),
        format!("a = 1\n\n{HEADER}MINE = \"1\"\n")
    );

    // The line itself changed: it is theirs now.
    let w = World::new(None);
    w.init();
    let theirs = format!("{HEADER}GOTMPDIR = \"/elsewhere\"\n");
    fs::write(w.config(), &theirs).unwrap();
    assert!(w.disable()[0].contains("no longer has the line"));
    assert_eq!(w.text().unwrap(), theirs);
    assert_eq!(w.state().codex, None);
}

#[test]
fn a_linked_file_is_changed_behind_its_link() {
    let w = World::new(None);
    let real = w.paths.home().join("dotfiles.toml");
    fs::write(&real, "a = 1\n").unwrap();
    symlink(&real, w.config()).unwrap();
    w.init();
    assert!(fs::symlink_metadata(w.config()).unwrap().is_symlink());
    assert!(fs::read_to_string(&real).unwrap().contains(LINE));
    w.disable();
    assert_eq!(fs::read_to_string(&real).unwrap(), "a = 1\n");
}

#[test]
fn a_file_it_cannot_place_the_line_in_stays_as_it_is() {
    for bad in [
        "a = \"open\n",
        "a = [1,\n",
        "a = \"\"\"never\nended",
        "a = 1]\n",
        "a =\n",
        "just words\n",
        "[a\n",
        "[a] b\n",
        "= 1\n",
        "shell_environment_policy = { inherit = \"all\" }\n",
        "shell_environment_policy.set.A = \"1\"\n",
        "[shell_environment_policy]\nset = { A = \"1\" }\n",
        "[shell_environment_policy]\nset.A = \"1\"\n",
        "[shell_environment_policy.set.deeper]\n",
        "[[shell_environment_policy]]\n",
        "[shell_environment_policy.set]\n[a]\n[shell_environment_policy.set]\n",
        "\"shell\\u005Fenvironment_policy\".set.A = 1\n",
    ] {
        let w = World::new(Some(bad));
        let said = w.init();
        assert!(said[0].contains("was left as it is"), "{bad}: {said:?}");
        assert!(said[0].contains("needs `GOTMPDIR = \"/tmp\"`"));
        assert_eq!(w.text().unwrap(), bad);
        assert_eq!(w.state().codex, None, "{bad}");
        assert!(w.doctor(false)[0].starts_with("Warn: Codex"));
        assert!(w.state().tools.contains_key(GO_TMP));
    }
}

#[test]
fn a_file_that_broke_since_keeps_the_record() {
    let w = World::new(None);
    w.init();
    let good = w.text().unwrap();
    fs::write(w.config(), format!("a = [\n{good}")).unwrap();
    assert!(w.disable()[0].contains("by hand"));
    assert!(w.doctor(false)[0].contains("still has the line"));
    fs::write(w.config(), good).unwrap();
    assert!(w.doctor(true).is_empty());
    assert_eq!(w.text(), None);
}

/// The settings as another program changes them between two reads.
#[test]
fn a_change_by_codex_meanwhile_is_kept() {
    let w = World::new(Some("a = 1\n"));
    let ctx = w.ctx(&RealFs);
    let mut calls = 0;
    let made = change(&ctx, &w.config(), |text, _| {
        calls += 1;
        if calls == 1 {
            fs::write(w.config(), "a = 2\n").unwrap();
        }
        with_line(text).map(|(t, _)| Some(t))
    });
    assert!(made.unwrap().is_some());
    assert_eq!(calls, 2);
    assert!(w.text().unwrap().starts_with("a = 2\n"));

    let busy = change(&ctx, &w.config(), |text, _| {
        fs::write(w.config(), format!("{text}#\n")).unwrap();
        Ok(Some(String::new()))
    });
    assert!(busy.unwrap_err().contains("keeps changing"));
}

/// Cut off at any step and repeated, both ways end as without the cut.
#[test]
fn an_interruption_at_any_step_can_be_repeated() {
    let own = "a = 1\n";
    let options = InitOptions {
        enable: vec![tools::find(GO_TMP).unwrap()],
        ..InitOptions::default()
    };
    for n in 1.. {
        let steps = Steps::failing_at(n);
        let w = World::with_steps(Some(own), steps.clone());
        let failing = FailFs(steps.clone());
        let ctx = w.ctx(&failing);
        let _ = ops::init(&ctx, &options);
        let _ = ops::uninstall(&ctx);
        let hit = steps.count() >= n;
        steps.reset(None);
        ops::init(&ctx, &options).unwrap();
        assert!(w.text().unwrap().contains(LINE), "step {n}");
        ops::uninstall(&ctx).unwrap();
        assert_eq!(w.text().unwrap(), own, "step {n}");
        if !hit {
            assert!(n > 10, "only {n} steps");
            return;
        }
    }
}

#[test]
fn claude_code_is_told_about_only_with_its_sandbox_on() {
    let w = World::new(None);
    fs::remove_dir(w.paths.codex_dir()).unwrap();
    w.init();
    fs::create_dir(w.paths.home().join(".claude")).unwrap();
    let file = claude_settings(&w.ctx(&RealFs));
    for off in ["{}", r#"{"sandbox": {"enabled": false}}"#] {
        fs::write(&file, off).unwrap();
        assert!(w.doctor(false).is_empty());
    }
    fs::write(&file, r#"{"sandbox": {"enabled": true}}"#).unwrap();
    let said = w.doctor(false);
    assert!(said[0].starts_with("Warn: Claude Code"));
    assert!(said[0].contains("volumes/devcache/dev-cache/go-tmp\" and \""));
    assert!(said[0].contains(".dev-cache-local/go-tmp\""));

    let volume = w.paths.volumes_dir().join("devcache/dev-cache");
    fs::write(
        &file,
        format!(
            r#"{{"sandbox": {{"enabled": true, "filesystem": {{"allowWrite": ["{}", "~/.dev-cache-local/go-tmp/"]}}}}}}"#,
            volume.display()
        ),
    )
    .unwrap();
    assert!(w.doctor(false).is_empty());
    fs::write(&file, "{").unwrap();
    assert!(w.doctor(false)[0].contains("cannot tell"));
}

#[test]
fn codex_home_is_used_except_in_a_test_copy() {
    let paths = |vars: &'static [(&str, &str)]| {
        Paths::from_env(|key| {
            vars.iter()
                .find(|(k, _)| *k == key)
                .map(|(_, v)| (*v).to_owned())
        })
        .unwrap()
        .codex_dir()
    };
    assert_eq!(paths(&[("HOME", "/h")]), Path::new("/h/.codex"));
    assert_eq!(
        paths(&[("HOME", "/h"), ("CODEX_HOME", "/c")]),
        Path::new("/c")
    );
    for odd in ["", "rel"] {
        let vars: &'static [(&str, &str)] =
            Box::leak(Box::new([("HOME", "/h"), ("CODEX_HOME", odd)]));
        assert_eq!(paths(vars), Path::new("/h/.codex"));
    }
    assert_eq!(
        paths(&[
            ("HOME", "/h"),
            ("CODEX_HOME", "/c"),
            ("DEV_CACHE_SANDBOX", "/s")
        ]),
        Path::new("/h/.codex")
    );
}

#[test]
fn strings_brackets_and_comments_hide_no_table() {
    let text = "a = \"\"\"\n[shell_environment_policy.set]\n\\\"\"\"\"\"\nb = '''\n[x\n'''\nc = [ # ]\n  \"]\", { d = '#' },\n]\ne = \"\\\"[\" # [shell_environment_policy.set]\r\n  [shell_environment_policy.set] # here\r\nA = 1\r\n";
    let (with, table) = with_line(text).unwrap();
    assert!(!table);
    assert_eq!(
        with,
        text.replace("# here\r\n", &format!("# here\r\n{LINE}\r\n"))
    );
    assert_eq!(without_line(&with, false).unwrap().unwrap(), text);
}

proptest! {
    /// Any mix of these pieces takes the line and gives it back unchanged.
    #[test]
    fn adding_and_removing_restores_the_text(
        pieces in prop::collection::vec(prop::sample::select(vec![
            "\n", "# c\n", "k = 1\n", "s = \"# [x]\"\n", "m = '''\n[a]\n'''\n", "l = [\n 1, # ]\n]\n",
            "[t]\n", "[[u]]\n", "[shell_environment_policy]\n", "  i = { a = \"}\" }\n", "[\"q.r\".s]\n",
        ]), 0..12),
        ours in prop::option::of(0_usize..12),
    ) {
        let mut pieces = pieces;
        if let Some(at) = ours {
            pieces.insert(at.min(pieces.len()), HEADER);
        }
        let text = pieces.concat();
        let (with, table) = with_line(&text).unwrap();
        prop_assert_eq!(table, ours.is_none());
        prop_assert_eq!(without_line(&with, table).unwrap(), Some(text));
    }
}
