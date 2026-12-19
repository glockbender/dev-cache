//! `doctor`: checks the link, LaunchAgent, volume and every enabled tool.
//!
//! Each enabled tool must really resolve to `~/dev-cache/<tool>`. With
//! `--fix`, it repairs what it can by re-running the idempotent steps.

use std::time::Duration;

use crate::agent;
use crate::app::Ctx;
use crate::error::Result;
use crate::json::Json;
use crate::lock;
use crate::ops;
use crate::state::{State, Status};
use crate::switch;
use crate::sys;
use crate::tools::{self, Mechanism, Needs};
use crate::volume::{self, Volume};
use crate::zshenv;

/// Severity of a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Fine.
    Ok,
    /// Worth knowing; nothing is broken.
    Warn,
    /// Broken.
    Fail,
}

impl Level {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// What was checked.
    pub name: String,
    /// How it went.
    pub level: Level,
    /// Details for people.
    pub detail: String,
}

fn check(name: &str, level: Level, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_owned(),
        level,
        detail: detail.into(),
    }
}

/// The doctor's findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doctor {
    /// Findings after any repair.
    pub checks: Vec<Check>,
    /// Repairs made.
    pub fixed: Vec<String>,
    /// Whether repairs were attempted (`--fix`).
    pub repaired: bool,
}

impl Doctor {
    /// No finding failed.
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.checks.iter().all(|c| c.level != Level::Fail)
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("healthy", Json::Bool(self.healthy())),
            (
                "checks",
                Json::Arr(
                    self.checks
                        .iter()
                        .map(|c| {
                            Json::obj([
                                ("name", Json::str(c.name.clone())),
                                ("level", Json::str(c.level.as_str())),
                                ("detail", Json::str(c.detail.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "fixed",
                Json::Arr(self.fixed.iter().cloned().map(Json::Str).collect()),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.fixed.iter().map(|f| format!("fixed: {f}")).collect();
        lines.extend(
            self.checks
                .iter()
                .map(|c| format!("[{}] {}: {}", c.level.as_str(), c.name, c.detail)),
        );
        if !self.healthy() {
            lines.push(
                if self.repaired {
                    "`--fix` cannot repair what still fails; see each line"
                } else {
                    "run `dev-cache doctor --fix` to repair what can be repaired"
                }
                .to_owned(),
            );
        }
        lines
    }
}

/// Runs the checks, repairing first when `fix` is set.
///
/// # Errors
/// Only when a repair step fails.
pub fn run(ctx: &Ctx<'_>, fix: bool) -> Result<Doctor> {
    let fixed = if fix { repair(ctx)? } else { Vec::new() };
    Ok(Doctor {
        checks: checks(ctx),
        fixed,
        repaired: fix,
    })
}

fn repair(ctx: &Ctx<'_>) -> Result<Vec<String>> {
    let mut fixed = Vec::new();
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    // The link first: re-applying a tool needs it.
    let s = switch::run_locked(ctx, &ctx.require_state()?, Duration::ZERO)?;
    if s.outcome == switch::Outcome::Flipped {
        fixed.push(format!("~/dev-cache now points to {}", s.to.display()));
    }
    let mut state = ctx.require_state()?;
    let records: Vec<(String, Status)> = state
        .tools
        .iter()
        .map(|(id, r)| (id.clone(), r.status))
        .collect();
    for (id, status) in records {
        if status == Status::Restoring {
            ops::disable(ctx, &mut state, &id)?;
            fixed.push(format!("{id}: finished restoring the previous setting"));
        } else if let Some(tool) = tools::find(&id) {
            ops::enable(ctx, &mut state, tool)?;
            fixed.push(format!("{id}: settings re-applied"));
        }
    }
    if agent::install(ctx)? {
        fixed.push("LaunchAgent rewritten and loaded".to_owned());
    }
    Ok(fixed)
}

fn checks(ctx: &Ctx<'_>) -> Vec<Check> {
    let state = match State::load(ctx.fs, &ctx.paths) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return vec![check(
                "setup",
                Level::Fail,
                "not set up; run `dev-cache init`",
            )];
        }
        Err(e) => return vec![check("state file", Level::Fail, e.message())],
    };
    let mut out = vec![check(
        "state file",
        Level::Ok,
        ctx.paths.state_file().display().to_string(),
    )];

    let volume = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    let local = ctx.paths.local_target();
    let desired = switch::desired_target(&ctx.paths, &volume);
    out.push(match switch::current_link(ctx) {
        Err(e) => check("link", Level::Fail, e.message()),
        Ok(None) => check("link", Level::Fail, "~/dev-cache is missing"),
        Ok(Some(p)) if p == desired => {
            check("link", Level::Ok, format!("~/dev-cache -> {}", p.display()))
        }
        Ok(Some(p)) if p == local => check(
            "link",
            Level::Warn,
            format!(
                "the volume is attached but ~/dev-cache still points to the local folder; \
                 the switch waits for {}files open under it to close \
                 (the LaunchAgent retries every minute)",
                match switch::writers(&state).join(", ") {
                    w if w.is_empty() => String::new(),
                    w => format!("{w} to finish and for "),
                }
            ),
        ),
        Ok(Some(p)) => check(
            "link",
            Level::Fail,
            format!(
                "~/dev-cache -> {}, expected {}",
                p.display(),
                desired.display()
            ),
        ),
    });
    out.push(if local.is_dir() {
        check("local folder", Level::Ok, local.display().to_string())
    } else {
        check(
            "local folder",
            Level::Fail,
            format!("{} is missing", local.display()),
        )
    });
    out.push(match &volume {
        Volume::Ready { .. } => check("volume", Level::Ok, volume.describe()),
        Volume::Absent => check("volume", Level::Ok, "not attached; using the local folder"),
        _ => check("volume", Level::Warn, volume.describe()),
    });
    out.push(if agent::plist_current(ctx) {
        check(
            "LaunchAgent file",
            Level::Ok,
            ctx.paths.agent_plist().display().to_string(),
        )
    } else {
        check(
            "LaunchAgent file",
            Level::Fail,
            format!(
                "{} is missing or does not run {}",
                ctx.paths.agent_plist().display(),
                ctx.exe.display()
            ),
        )
    });
    out.push(match ctx.sys.agent_loaded() {
        Ok(true) => check("LaunchAgent", Level::Ok, "loaded"),
        Ok(false) => check("LaunchAgent", Level::Fail, "not loaded"),
        Err(e) => check("LaunchAgent", Level::Warn, e.message()),
    });
    for (id, record) in &state.tools {
        out.extend(tool_checks(ctx, id, record.status));
    }
    out
}

fn tool_checks(ctx: &Ctx<'_>, id: &str, status: Status) -> Vec<Check> {
    let Some(tool) = tools::find(id) else {
        return vec![check(id, Level::Warn, "unknown tool in the state file")];
    };
    if status != Status::Enabled {
        return vec![check(
            id,
            Level::Fail,
            format!("interrupted while {}", status.as_str()),
        )];
    }
    let var = tool.mechanism.var();
    let expected = ctx.paths.tool_value(tool);
    let mut out = match tool.mechanism {
        Mechanism::GoEnv(_) => vec![go_check(ctx, id, var, &expected)],
        Mechanism::EnvVar(_) => env_checks(ctx, id, var, &expected),
    };
    if let Some(needs) = tool.needs {
        out.push(version_check(ctx, id, needs));
        if needs.per_toolchain {
            out.extend(toolchain_check(ctx, id, needs));
        }
    }
    out
}

/// Whether the installed program is new enough to read the setting. Run in
/// the home folder: that is the toolchain a workspace without its own
/// toolchain file gets.
fn version_check(ctx: &Ctx<'_>, id: &str, needs: Needs) -> Check {
    let program = needs.program;
    let (major, minor) = needs.min;
    match ctx.sys.program_version(program, ctx.paths.home()) {
        Ok(line) => match sys::parse_version(&line) {
            Some(v) if v.meets(needs.min) => {
                check(id, Level::Ok, format!("{line} ({})", needs.scope))
            }
            Some(_) => check(
                id,
                Level::Fail,
                format!(
                    "{line}: {} (needs {program} {major}.{minor} or newer; {}); {}",
                    needs.otherwise, needs.scope, needs.remedy
                ),
            ),
            None => check(
                id,
                Level::Warn,
                format!("cannot read the version {program} printed: {line}"),
            ),
        },
        Err(e) => check(
            id,
            Level::Warn,
            format!(
                "{}; it needs {program} {major}.{minor} or newer",
                e.message()
            ),
        ),
    }
}

/// Whether every toolchain rustup has installed, besides the default, has a
/// new enough program. doctor cannot know which workspace pins which, so an
/// old one is only a warning; one that is pinned but not installed yet is
/// not seen. Without rustup a toolchain file means nothing, so nothing is
/// said.
fn toolchain_check(ctx: &Ctx<'_>, id: &str, needs: Needs) -> Option<Check> {
    let program = needs.program;
    let (major, minor) = needs.min;
    let toolchains = match ctx.sys.rustup_toolchains() {
        Ok(Some(list)) => list,
        Ok(None) => return None,
        Err(e) => {
            return Some(check(
                id,
                Level::Warn,
                format!("cannot list the rustup toolchains: {}", e.message()),
            ));
        }
    };
    let mut old = Vec::new();
    let mut unread = Vec::new();
    for t in toolchains.iter().filter(|t| !t.default) {
        // A toolchain without the program (a linked one, say) borrows it
        // from another.
        let path = t.dir.join("bin").join(program);
        if ctx.fs.metadata(&path).is_err() {
            continue;
        }
        match ctx
            .sys
            .program_version(&path.to_string_lossy(), ctx.paths.home())
        {
            Ok(line) => match sys::parse_version(&line) {
                Some(v) if v.meets(needs.min) => {}
                Some(_) => old.push(format!("{} ({line})", t.name)),
                None => unread.push(format!("{}: {line}", t.name)),
            },
            Err(e) => unread.push(format!("{}: {}", t.name, e.message())),
        }
    }
    if !old.is_empty() {
        return Some(check(
            id,
            Level::Warn,
            format!(
                "rustup toolchains older than {program} {major}.{minor}: {}; in a workspace whose \
                 rust-toolchain.toml pins one, {}; move the pin to a newer release, or remove a \
                 toolchain nothing uses with `rustup toolchain uninstall <name>`",
                old.join(", "),
                needs.otherwise
            ),
        ));
    }
    if !unread.is_empty() {
        return Some(check(
            id,
            Level::Warn,
            format!(
                "cannot read the {program} version of rustup toolchains: {}",
                unread.join("; ")
            ),
        ));
    }
    None
}

fn go_check(ctx: &Ctx<'_>, id: &str, var: &str, expected: &str) -> Check {
    match ctx.sys.go_env(var) {
        Ok(v) if v == expected => check(id, Level::Ok, format!("go env {var} = {v}")),
        Ok(v) if ctx.sys.go_env_file_value(var).ok().flatten().as_deref() == Some(expected) => {
            check(
                id,
                Level::Fail,
                format!(
                    "go env {var} = {v}: an environment variable {var} overrides Go's env file here"
                ),
            )
        }
        Ok(v) => check(
            id,
            Level::Fail,
            format!("go env {var} = {v}, expected {expected}"),
        ),
        Err(e) => check(id, Level::Warn, format!("cannot run go: {e}")),
    }
}

fn env_checks(ctx: &Ctx<'_>, id: &str, var: &str, expected: &str) -> Vec<Check> {
    let mut out = Vec::new();
    let text = ctx
        .fs
        .read_to_string(&ctx.paths.zshenv())
        .unwrap_or_default();
    let line = zshenv::export_line(var, expected);
    out.push(match zshenv::block_line(&text, var) {
        Ok(Some(l)) if l == line => check(id, Level::Ok, format!("~/.zshenv sets {var}")),
        Ok(_) => check(
            id,
            Level::Fail,
            format!("~/.zshenv does not set {var} in the dev-cache block"),
        ),
        Err(e) => check(id, Level::Fail, e),
    });
    if let Ok(over) = zshenv::overriding_lines(&text, var)
        && !over.is_empty()
    {
        out.push(check(
            id,
            Level::Warn,
            format!("later ~/.zshenv lines override it: {}", over.join("; ")),
        ));
    }
    out.push(match ctx.sys.launchctl_getenv(var) {
        Ok(Some(v)) if v == expected => check(id, Level::Ok, format!("apps get {var} = {v}")),
        Ok(v) => check(
            id,
            Level::Fail,
            format!(
                "apps get {var} = {}, expected {expected}",
                v.as_deref().unwrap_or("(unset)")
            ),
        ),
        Err(e) => check(id, Level::Warn, e.message()),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::ops::{InitOptions, init};
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
    use std::fs;
    use std::path::PathBuf;

    fn setup() -> (TempDir, crate::paths::Paths, FakeSys) {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        (dir, paths, sys)
    }

    #[test]
    fn not_set_up() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let d = run(&ctx, false).unwrap();
        assert!(!d.healthy());
        assert!(d.lines().iter().any(|l| l.contains("not set up")));
        assert!(run(&ctx, true).is_err());
    }

    #[test]
    fn healthy_after_init_and_repairs_drift() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-build").unwrap(), tools::find("uv").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        assert_eq!(d.to_json().get("healthy").unwrap().as_bool(), Some(true));

        // Drift: Go setting reset, session variable lost, agent unloaded, link gone.
        sys.go_file.borrow_mut().remove("GOCACHE");
        sys.launchctl.borrow_mut().clear();
        sys.loaded.set(false);
        fs::remove_file(paths.link()).unwrap();
        let d = run(&ctx, false).unwrap();
        let failed: Vec<&str> = d
            .checks
            .iter()
            .filter(|c| c.level == Level::Fail)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(failed, ["link", "LaunchAgent", "go-build", "uv"]);
        assert!(d.lines().last().unwrap().contains("--fix"));

        let d = run(&ctx, true).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        assert!(d.fixed.iter().any(|f| f.contains("now points to")));
        assert!(d.lines().iter().any(|l| l.starts_with("fixed:")));
    }

    #[test]
    fn reports_overrides_and_interrupted_records() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-mod").unwrap(), tools::find("tart").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let mut text = fs::read_to_string(paths.zshenv()).unwrap();
        text.push_str("export TART_HOME=/elsewhere\n");
        fs::write(paths.zshenv(), text).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(
            d.checks
                .iter()
                .any(|c| c.level == Level::Warn && c.detail.contains("override"))
        );

        let mut state = State::load(&RealFs, &paths).unwrap().unwrap();
        state.tools.get_mut("go-mod").unwrap().status = Status::Restoring;
        state.save(&RealFs, &paths).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(
            d.checks
                .iter()
                .any(|c| c.name == "go-mod" && c.detail.contains("interrupted"))
        );
        let d = run(&ctx, true).unwrap();
        assert!(
            d.fixed
                .iter()
                .any(|f| f.contains("go-mod: finished restoring"))
        );
        assert!(
            !State::load(&RealFs, &paths)
                .unwrap()
                .unwrap()
                .tools
                .contains_key("go-mod")
        );
    }

    #[test]
    fn warns_about_installed_toolchains_older_than_cargo_1_91() {
        use crate::sys::Toolchain;
        let (d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("cargo-build").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        // A toolchain folder; `version` is what its cargo prints, `None`
        // for a toolchain without cargo (a linked one).
        let toolchain = |name: &str, default: bool, version: Option<&str>| {
            let dir = d.path().join("rustup").join(name);
            fs::create_dir_all(dir.join("bin")).unwrap();
            if let Some(v) = version {
                let cargo = dir.join("bin/cargo");
                fs::write(&cargo, "").unwrap();
                sys.versions
                    .borrow_mut()
                    .insert(cargo.display().to_string(), v.to_owned());
            }
            Toolchain {
                name: name.to_owned(),
                dir,
                default,
            }
        };
        let old = "cargo 1.90.0 (840b83a10 2025-07-30)";
        sys.versions
            .borrow_mut()
            .insert("cargo".to_owned(), "cargo 1.98.1 (x 2026-08-05)".to_owned());
        let lines = |d: &Doctor| -> Vec<(Level, String)> {
            d.checks
                .iter()
                .filter(|c| c.name == "cargo-build" && c.detail.contains("toolchains"))
                .map(|c| (c.level, c.detail.clone()))
                .collect()
        };

        *sys.toolchains.borrow_mut() = Some(vec![
            // The default is checked on its own; an old one fails there.
            toolchain("stable", true, Some(old)),
            toolchain("1.90.0", false, Some(old)),
            toolchain(
                "nightly-2025-08-01",
                false,
                Some("cargo 1.91.0-nightly (a 2025-08-01)"),
            ),
            toolchain("1.98.1", false, Some("cargo 1.98.1 (x 2026-08-05)")),
            toolchain("linked", false, None),
        ]);
        let d = run(&ctx, false).unwrap();
        let found = lines(&d);
        assert_eq!(found.len(), 1, "{found:?}");
        let (level, detail) = &found[0];
        assert_eq!(*level, Level::Warn);
        assert!(detail.starts_with(
            "rustup toolchains older than cargo 1.91: 1.90.0 (cargo 1.90.0 (840b83a10 2025-07-30)), \
             nightly-2025-08-01 (cargo 1.91.0-nightly (a 2025-08-01)); in a workspace whose \
             rust-toolchain.toml pins one, older Cargo ignores CARGO_BUILD_BUILD_DIR"
        ), "{detail}");
        assert!(d.healthy(), "{:#?}", d.checks);

        // All new enough: nothing to say.
        *sys.toolchains.borrow_mut() =
            Some(vec![toolchain("1.98.1", false, Some("cargo 1.98.1 (x)"))]);
        assert!(lines(&run(&ctx, false).unwrap()).is_empty());

        // A cargo that cannot be read, and rustup failing, are warnings.
        let broken = toolchain("broken", false, Some("cargo ?"));
        *sys.toolchains.borrow_mut() = Some(vec![broken]);
        let found = lines(&run(&ctx, false).unwrap());
        assert!(
            found[0]
                .1
                .starts_with("cannot read the cargo version of rustup toolchains: broken: cargo ?"),
            "{found:?}"
        );
        sys.versions
            .borrow_mut()
            .retain(|k, _| !k.ends_with("broken/bin/cargo"));
        let found = lines(&run(&ctx, false).unwrap());
        assert!(found[0].1.contains("broken: cannot run"), "{found:?}");
        *sys.toolchains_error.borrow_mut() = Some("rustup: broken".into());
        let found = lines(&run(&ctx, false).unwrap());
        assert_eq!(
            found[0],
            (
                Level::Warn,
                "cannot list the rustup toolchains: rustup: broken".to_owned()
            )
        );
    }

    #[test]
    fn checks_the_cargo_version_only_for_cargo_build() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![
                tools::find("go-build").unwrap(),
                tools::find("cargo-build").unwrap(),
            ],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let cargo = |d: &Doctor| -> Vec<(Level, String)> {
            d.checks
                .iter()
                .filter(|c| c.name == "cargo-build")
                .map(|c| (c.level, c.detail.clone()))
                .collect()
        };
        let set = |v: &str| {
            sys.versions
                .borrow_mut()
                .insert("cargo".to_owned(), v.to_owned());
        };

        let d = run(&ctx, false).unwrap();
        let last = cargo(&d).pop().unwrap();
        assert_eq!(last.0, Level::Warn);
        assert!(last.1.contains("cannot run cargo") && last.1.contains("1.91 or newer"));
        assert!(d.healthy());

        set("cargo 1.91.0 (ea2d97820 2025-10-10)");
        let d = run(&ctx, false).unwrap();
        let last = cargo(&d).pop().unwrap();
        assert_eq!(last.0, Level::Ok);
        assert!(
            last.1
                .starts_with("cargo 1.91.0 (ea2d97820 2025-10-10) (default toolchain)")
        );
        assert!(d.healthy(), "{:#?}", d.checks);

        set("cargo 1.90.0 (840b83a10 2025-07-30)");
        let d = run(&ctx, false).unwrap();
        let last = cargo(&d).pop().unwrap();
        assert_eq!(last.0, Level::Fail);
        assert!(last.1.contains("builds into target/") && last.1.contains("rustup default"));
        assert!(!d.healthy());
        assert!(
            d.lines()
                .last()
                .unwrap()
                .contains("run `dev-cache doctor --fix`")
        );
        // --fix cannot change the toolchain, and says so.
        let d = run(&ctx, true).unwrap();
        assert!(!d.healthy());
        assert!(d.lines().last().unwrap().contains("cannot repair"));

        // A nightly from before build.build-dir was stable.
        set("cargo 1.91.0-nightly (abc 2025-08-01)");
        assert_eq!(
            cargo(&run(&ctx, false).unwrap()).pop().unwrap().0,
            Level::Fail
        );

        set("cargo unknown");
        assert_eq!(
            cargo(&run(&ctx, false).unwrap()).pop().unwrap().0,
            Level::Warn
        );

        // Without rustup there is no toolchain line.
        assert!(
            cargo(&run(&ctx, false).unwrap())
                .iter()
                .all(|(_, d)| !d.contains("toolchains"))
        );

        // Only cargo-build asks: Go tools get no version line.
        assert!(
            run(&ctx, false)
                .unwrap()
                .checks
                .iter()
                .filter(|c| c.name == "go-build")
                .all(|c| !c.detail.contains("--version"))
        );
    }
}
