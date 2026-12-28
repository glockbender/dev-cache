use super::*;
use crate::fs::{Fs, RealFs};
use crate::ops::{self, InitOptions};
use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
use crate::{doctor, tools};
use proptest::prelude::*;
use std::fs;
use std::os::unix::fs::{PermissionsExt, symlink};
use std::rc::Rc;

/// The table as a person writes it.
const THEIRS: &str = "[shell_environment_policy.set]\n";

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
    assert_eq!(w.text().unwrap(), format!("{own}\n{HEADER}\n{LINE}\n"));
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
    assert_eq!(w.text().unwrap(), format!("{HEADER}\n{LINE}\n"));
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
        "shell_environment_policy.set.GOTMPDIR = \"/tmp\"\n",
        "[shell_environment_policy]\nset.A = \"1\"\nset.GOTMPDIR = \"/tmp\"\n",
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
        format!("a = 1\n\n{HEADER}\nMINE = \"1\"\n")
    );

    // A second table makes it no TOML: nothing is touched.
    let w = World::new(None);
    w.init();
    let twice = w.text().unwrap() + THEIRS;
    fs::write(w.config(), &twice).unwrap();
    assert!(w.disable()[0].contains("twice"));
    assert_eq!(w.text().unwrap(), twice);
    assert!(w.state().codex.is_some());

    // A comment of theirs at the header stays, and the header with it.
    let w = World::new(None);
    w.init();
    let kept = format!("{HEADER}, keep\n");
    fs::write(w.config(), format!("{kept}{LINE}\n")).unwrap();
    w.disable();
    assert_eq!(w.text().unwrap(), kept);

    // So does one further down, which may be about the table.
    let w = World::new(None);
    w.init();
    fs::write(w.config(), w.text().unwrap() + "\n# keep this table\n").unwrap();
    w.disable();
    assert_eq!(
        w.text().unwrap(),
        format!("{HEADER}\n\n# keep this table\n")
    );

    // The line itself changed: it is theirs now.
    for theirs in [
        format!("{THEIRS}GOTMPDIR = \"/elsewhere\"\n"),
        format!("{HEADER}\n  {LINE}\n"),
    ] {
        changed_line(&theirs);
    }
}

fn changed_line(theirs: &str) {
    let w = World::new(None);
    w.init();
    fs::write(w.config(), theirs).unwrap();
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
        "[shell_environment_policy.set]\nA = \"1\"\n[shell_environment_policy]\nset.GOTMPDIR = \"/x\"\n",
        "[shell_environment_policy.set]\nGOTMPDIR = \"/a\"\nGOTMPDIR = \"/b\"\n",
        "[[shell_environment_policy]]\n[shell_environment_policy.set]\nGOTMPDIR = \"/tmp\" # dev-cache: its sandbox cannot write to go-tmp\n",
        "[shell_environment_policy.set]\n[a]\n[shell_environment_policy.set]\n",
        "\"shell\\u005Fenvironment_policy\".set.A = 1\n",
    ] {
        let w = World::new(Some(bad));
        let said = w.init();
        assert!(said[0].contains("was left as it is"), "{bad}: {said:?}");
        assert!(
            said[0].contains("fails unless `[shell_environment_policy.set]` there has `GOTMPDIR")
        );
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
    let made = change(&ctx, &w.config(), false, |text, _| {
        calls += 1;
        if calls == 1 {
            fs::write(w.config(), "a = 2\n").unwrap();
        }
        with_line(text).map(Some)
    });
    assert!(made.unwrap());
    assert_eq!(calls, 2);
    assert!(w.text().unwrap().starts_with("a = 2\n"));

    let busy = change(&ctx, &w.config(), false, |text, _| {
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

/// Codex wrote its first settings while the line was taken out.
#[test]
fn a_file_dev_cache_made_stays_once_codex_writes_to_it() {
    let w = World::new(None);
    w.init();
    let mut calls = 0;
    let done = change(&w.ctx(&RealFs), &w.config(), true, |text, _| {
        calls += 1;
        if calls == 1 {
            fs::write(w.config(), format!("model = \"x\"\n{text}")).unwrap();
        }
        without_line(text)
    });
    assert!(done.unwrap());
    assert_eq!(w.text().unwrap(), "model = \"x\"\n");
}

#[test]
fn a_folder_that_cannot_be_read_keeps_the_record() {
    let w = World::new(None);
    w.init();
    let above = w.paths.home().join("closed");
    fs::create_dir(&above).unwrap();
    let mut state = w.state();
    state.codex = Some(Added {
        file: above.join(".codex/config.toml"),
        created: false,
    });
    w.ctx(&RealFs).save(&state).unwrap();
    fs::set_permissions(&above, fs::Permissions::from_mode(0o000)).unwrap();
    let said = w.disable();
    fs::set_permissions(&above, fs::Permissions::from_mode(0o700)).unwrap();
    assert!(said[0].contains("by hand"), "{said:?}");
    assert!(w.state().codex.is_some());
}

#[test]
fn a_pipe_in_place_of_the_settings_is_not_waited_for() {
    let w = World::new(None);
    let made = std::process::Command::new("/usr/bin/mkfifo")
        .arg(w.config())
        .status();
    assert!(made.unwrap().success());
    assert!(w.init()[0].contains("is not a file"));
}

#[test]
fn a_test_copy_reaches_no_file_outside_its_home() {
    let w = World::new(None);
    let outside = w.paths.volumes_dir().join("config.toml");
    fs::write(&outside, "a = 1\n").unwrap();
    symlink(&outside, w.config()).unwrap();
    let home = w.paths.home().to_str().unwrap().to_owned();
    let mut ctx = w.ctx(&RealFs);
    ctx.paths = Paths::from_env(|key| match key {
        "HOME" => Some(home.clone()),
        "DEV_CACHE_SANDBOX" => Some("/s".into()),
        _ => None,
    })
    .unwrap();
    let Setting::Unclear(_, why) = setting(&ctx, None) else {
        panic!("it was read");
    };
    assert!(why.contains("test copy"));
    fs::create_dir(w.paths.home().join(".claude")).unwrap();
    symlink(&outside, claude_settings(&ctx)).unwrap();
    let e = claude_gap(&ctx).unwrap_err();
    assert!(e.message().contains("test copy"), "{}", e.message());
    fs::remove_file(w.config()).unwrap();
    assert_eq!(setting(&ctx, None), Setting::Missing(w.config()));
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
    let with = with_line(text).unwrap();
    assert!(!with.contains(HEADER));
    assert_eq!(
        with,
        text.replace("# here\r\n", &format!("# here\r\n{LINE}\r\n"))
    );
    assert_eq!(without_line(&with).unwrap().unwrap(), text);
}

/// Each text with the line, read by a real TOML parser: only the one key
/// differs. Python has one from 3.11 on; an older one cannot judge.
#[test]
fn a_toml_parser_sees_only_the_one_key_added() {
    const JUDGE: &str = r#"
import sys
try:
    import tomllib
except ImportError:
    sys.exit(3)
for i in range(int(sys.argv[2])):
    before, after = (
        tomllib.loads(open(f"{sys.argv[1]}/{i}.{when}", newline="").read())
        for when in ("before", "after")
    )
    policy = after["shell_environment_policy"]
    assert policy["set"].pop("GOTMPDIR") == "/tmp", i
    # Tables that only hold it came with it.
    was = before.setdefault("shell_environment_policy", {})
    was.setdefault("set", {})
    assert before == after, i
"#;
    let dir = TempDir::new();
    let texts = [
        "",
        "a = 1",
        "# only a comment",
        "a = 1\r\n[b]\r\nc = \"\"\"\r\n[shell_environment_policy.set]\r\n\"\"\"\r\n",
        "a = '''\n[shell_environment_policy.set]\nGOTMPDIR = \"no\"\n'''",
        "[shell_environment_policy.set] # why\nA = \"1\"\n\n[z]\nGOTMPDIR = \"no\"\n",
        "[shell_environment_policy.set]# close by",
        "[shell_environment_policy]\r\ninherit = \"core\"\r\nexclude = [\r\n \"[x]\", # ]\r\n]\r\n",
        "[ 'shell_environment_policy' . set ]\n\n# theirs\nB = 'x'\n",
        "[shell_environment_policy.set]\n[shell_environment_policy]\ninherit = \"all\"\n",
        "[projects.\"/a.b\"]\nt = { a = [1, 2], b = \"}\\\"\" }\nd = 1979-05-27T07:32:00Z\n",
        "[[u]]\n[[u]]\nq = \"\"\"\"two\"\"\"\"\"\n",
    ];
    for (i, text) in texts.iter().enumerate() {
        let with = with_line(text).unwrap_or_else(|e| panic!("{text}: {e}"));
        fs::write(dir.path().join(format!("{i}.before")), text).unwrap();
        fs::write(dir.path().join(format!("{i}.after")), with).unwrap();
    }
    let judged = std::process::Command::new("python3")
        .args(["-c", JUDGE])
        .arg(dir.path())
        .arg(texts.len().to_string())
        .output();
    match judged {
        Ok(out) if out.status.code() == Some(3) => {
            eprintln!("not judged: this python3 has no tomllib");
        }
        Ok(out) => assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        ),
        Err(e) => eprintln!("not judged: no python3: {e}"),
    }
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
        open in any::<bool>(),
    ) {
        let mut pieces = pieces;
        if let Some(at) = ours {
            pieces.insert(at.min(pieces.len()), THEIRS);
        }
        let mut text = pieces.concat();
        if open && text.ends_with('\n') {
            text.pop();
        }
        let with = with_line(&text).unwrap();
        prop_assert_eq!(with.contains(HEADER), ours.is_none());
        prop_assert_eq!(without_line(&with).unwrap(), Some(text));
    }
}
