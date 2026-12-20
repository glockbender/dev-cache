//! The LaunchAgent that runs `dev-cache agent` when `/Volumes` changes, at
//! login and every minute (to finish a deferred switch).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::Events;
use crate::fs::RealFs;
use crate::paths::{AGENT_LABEL, Paths, VOLUMES_DIR_ENV};
use crate::state::{State, Status};
use crate::switch;
use crate::sys::RealSys;
use crate::tools::{self, Mechanism};
use crate::volume::{self, Volume};

/// Seconds between periodic runs.
pub const INTERVAL_SECS: u32 = 60;

/// How often a running agent checks that the volume still answers.
pub const WATCH_EVERY: Duration = Duration::from_secs(5);

/// How long `init` waits for the LaunchAgent's first access to the volume.
pub const FIRST_ACCESS_WAIT: Duration = Duration::from_secs(120);

/// Whether the run holds the lock, so that the watcher may act for it.
static ARMED: AtomicBool = AtomicBool::new(false);

/// Lets the watcher act: the run holds the lock now.
pub fn arm() {
    ARMED.store(true, Ordering::SeqCst);
}

/// Watches an agent run from another thread.
///
/// Every few seconds while the run lasts it checks, in a child, that the
/// volume still answers. When it
/// does not, an access in the run may be blocked for as long as macOS waits
/// for an answer to a disk access prompt, and launchd starts no new run
/// meanwhile. So the watcher takes the run over, points the link to the
/// local folder, records and shows that, and ends the process.
pub fn watch(paths: Paths, sys: RealSys, exe: PathBuf) {
    thread::spawn(move || {
        loop {
            thread::sleep(WATCH_EVERY);
            if !ARMED.load(Ordering::SeqCst) {
                continue;
            }
            let ctx = Ctx {
                paths: paths.clone(),
                fs: &RealFs,
                sys: &sys,
                exe: exe.clone(),
            };
            if let Some(hung) = volume::hung(ctx.fs, ctx.sys, &ctx.paths)
                && switch::take_over()
            {
                hand_over(&ctx, hung);
                std::process::exit(0);
            }
        }
    });
}

/// What the watcher does once it has taken a run over: the switch a new
/// run would make for the volume that does not answer.
pub fn hand_over(ctx: &Ctx<'_>, hung: Volume) {
    ctx.log("the volume stopped answering during this run; leaving it");
    let state = match State::load(ctx.fs, &ctx.paths) {
        Ok(Some(state)) => state,
        Ok(None) => return,
        Err(e) => {
            ctx.log(&format!("could not leave the volume: {e}"));
            return;
        }
    };
    match switch::apply(ctx, &state, hung, Duration::ZERO) {
        Ok(s) => {
            ctx.log(&format!("agent: {}", s.lines().join("; ")));
            switch::note(ctx, &s);
        }
        Err(e) => ctx.log(&format!("could not leave the volume: {e}")),
    }
}

/// Starts the LaunchAgent and waits until it has reached the volume at
/// `mount`, which `init` asked for.
///
/// macOS asks once per program whether it
/// may access a removable volume, and an unanswered question holds up every
/// program's access, so it should be asked now, while someone is at the
/// Mac: `init` itself runs under the terminal's permission. `say` tells
/// what to do meanwhile. Returns what came of it.
pub fn first_access(ctx: &Ctx<'_>, mount: &Path, say: &dyn Fn(&str)) -> String {
    let asked = Events::load(ctx.fs, &ctx.paths).access_asked;
    let reached = || {
        let ev = Events::load(ctx.fs, &ctx.paths);
        asked.is_some_and(|a| ev.access_answered.is_some_and(|b| b >= a))
    };
    // A run may be under way already, started by loading the agent.
    let running = |ctx: &Ctx<'_>| {
        ctx.sys.agent_kickstart().unwrap_or(false) || ctx.sys.agent_run().ok().flatten().is_some()
    };
    if !reached() && !running(ctx) {
        return format!(
            "the LaunchAgent did not start; it reaches {} on its next run",
            mount.display()
        );
    }
    say(&format!(
        "waiting for the LaunchAgent to reach {}: if macOS asks whether dev-cache may access \
         files on a removable volume, click Allow",
        mount.display()
    ));
    let start = ctx.sys.now();
    let deadline = start + FIRST_ACCESS_WAIT;
    let mut next_start = start + Duration::from_secs(15);
    loop {
        if reached() {
            return format!("the LaunchAgent reached {}", mount.display());
        }
        let now = ctx.sys.now();
        if now >= deadline {
            return format!(
                "the LaunchAgent has not reached {} within {} s: if macOS shows a dialog \
                 about access to a removable volume, answer it; `dev-cache doctor` shows the state",
                mount.display(),
                FIRST_ACCESS_WAIT.as_secs()
            );
        }
        // After a question is answered the next run reaches it; launchd's
        // own next run may be a minute away.
        if now >= next_start {
            running(ctx);
            next_start = now + Duration::from_secs(15);
        }
        ctx.sys.sleep(Duration::from_millis(500));
    }
}

fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// The property list for `exe`.
#[must_use]
pub fn plist_text(exe: &Path, paths: &Paths) -> String {
    let exe = xml(&exe.display().to_string());
    let volumes = xml(&paths.volumes_dir().display().to_string());
    let log = xml(&paths
        .home()
        .join("Library/Logs/dev-cache.agent.log")
        .display()
        .to_string());
    let env = if paths.volumes_dir() == Path::new("/Volumes") {
        String::new()
    } else {
        format!(
            "    <key>EnvironmentVariables</key>\n    <dict>\n        <key>{VOLUMES_DIR_ENV}</key>\n        <string>{volumes}</string>\n    </dict>\n"
        )
    };
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{AGENT_LABEL}</string>
    <key>ProgramArguments</key>
    <array>
        <string>{exe}</string>
        <string>agent</string>
    </array>
{env}    <key>WatchPaths</key>
    <array>
        <string>{volumes}</string>
    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>StartInterval</key>
    <integer>{INTERVAL_SECS}</integer>
    <key>ProcessType</key>
    <string>Background</string>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#
    )
}

/// Writes the property list if it changed and (re)loads the agent.
/// Returns whether anything changed.
///
/// # Errors
/// When writing or `launchctl` fails.
pub fn install(ctx: &Ctx<'_>) -> Result<bool> {
    let plist = ctx.paths.agent_plist();
    let text = plist_text(&ctx.exe, &ctx.paths);
    let current = ctx.fs.read_to_string(&plist).ok();
    let rewritten = current.as_deref() != Some(text.as_str());
    if rewritten {
        ctx.mkdir(&ctx.paths.launch_agents_dir())?;
        ctx.fs
            .write_atomic(&plist, text.as_bytes())
            .map_err(|e| Error::io("write", &plist, &e))?;
        ctx.log(&format!("wrote {}", plist.display()));
        if ctx.sys.agent_loaded()? {
            ctx.sys.agent_unload()?;
        }
    }
    let loaded = ctx.sys.agent_loaded()?;
    if !loaded {
        ctx.sys.agent_load(&plist)?;
        ctx.log("loaded the LaunchAgent");
    }
    Ok(rewritten || !loaded)
}

/// Whether the installed property list is the one `install` would write.
#[must_use]
pub fn plist_current(ctx: &Ctx<'_>) -> bool {
    ctx.fs.read_to_string(&ctx.paths.agent_plist()).ok() == Some(plist_text(&ctx.exe, &ctx.paths))
}

/// Unloads the agent and removes its property list.
///
/// # Errors
/// When `launchctl` fails or the file cannot be removed.
pub fn remove(ctx: &Ctx<'_>) -> Result<()> {
    ctx.sys.agent_unload()?;
    let plist = ctx.paths.agent_plist();
    match ctx.fs.remove_file(&plist) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &plist, &e)),
        _ => Ok(()),
    }
}

/// Re-applies `launchctl setenv` for enabled environment-variable tools (the
/// session environment is lost at logout). Returns the variables set.
///
/// # Errors
/// When `launchctl` fails.
pub fn reapply_env(ctx: &Ctx<'_>, state: &State) -> Result<Vec<String>> {
    let mut set = Vec::new();
    for (id, record) in &state.tools {
        // An interrupted disable is heading back to the previous value.
        if record.status == Status::Restoring {
            continue;
        }
        let Some(tool) = tools::find(id) else {
            continue;
        };
        let Mechanism::EnvVar(var) = tool.mechanism else {
            continue;
        };
        let value = ctx.paths.tool_value(tool);
        if ctx.sys.launchctl_getenv(var)?.as_deref() != Some(value.as_str()) {
            ctx.sys.launchctl_setenv(var, &value)?;
            set.push(var.to_owned());
        }
    }
    Ok(set)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::state::{Previous, ToolRecord};
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
    use std::path::PathBuf;

    fn setup(dir: &TempDir) -> (Paths, FakeSys) {
        let paths = test_paths(dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        (paths, sys)
    }

    fn ctx<'a>(paths: &Paths, sys: &'a FakeSys) -> Ctx<'a> {
        Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys,
            exe: PathBuf::from("/a/dev-cache"),
        }
    }

    fn ask(ctx: &Ctx<'_>) {
        let ev = Events {
            access_asked: Some(crate::events::secs(ctx.sys.now())),
            ..Events::default()
        };
        ev.save(ctx.fs, &ctx.paths).unwrap();
    }

    #[test]
    fn the_first_access_is_waited_for_while_the_agent_runs() {
        let dir = TempDir::new();
        let (paths, sys) = setup(&dir);
        let ctx = ctx(&paths, &sys);
        let mount = Path::new("/V/devcache");
        let said = std::cell::RefCell::new(Vec::new());
        let say = |t: &str| said.borrow_mut().push(t.to_owned());
        ask(&ctx);
        // No run started: nothing to wait for.
        let r = first_access(&ctx, mount, &say);
        assert!(r.contains("did not start"), "{r}");
        assert!(said.borrow().is_empty());
        // Started, but never got through: says what to do.
        sys.kickstart.set(true);
        let r = first_access(&ctx, mount, &say);
        assert!(r.contains("has not reached"), "{r}");
        assert!(said.borrow()[0].contains("click Allow"));
        assert!(sys.kickstarts.get() > 2, "started again while waiting");
        // Got through.
        crate::events::access_reached(&ctx);
        let answered = Events::load(&RealFs, &paths).access_answered;
        assert!(answered.is_some());
        crate::events::access_reached(&ctx);
        assert_eq!(Events::load(&RealFs, &paths).access_answered, answered);
        sys.kickstart.set(false);
        let r = first_access(&ctx, mount, &say);
        assert_eq!(r, "the LaunchAgent reached /V/devcache");
    }

    #[test]
    fn a_run_cut_short_by_a_volume_that_stops_answering_leaves_it() {
        let dir = TempDir::new();
        let (paths, sys) = setup(&dir);
        let ctx = ctx(&paths, &sys);
        let mount = paths.volumes_dir().join("devcache");
        let hung = Volume::Hung {
            mount: mount.clone(),
            probe: 4242,
        };
        // Not set up: nothing to do.
        hand_over(&ctx, hung.clone());
        assert!(!paths.link().exists());
        State::new("devcache".into()).save(&RealFs, &paths).unwrap();
        std::fs::create_dir_all(Paths::external_target(&mount)).unwrap();
        std::os::unix::fs::symlink(Paths::external_target(&mount), paths.link()).unwrap();
        hand_over(&ctx, hung);
        assert_eq!(
            std::fs::read_link(paths.link()).unwrap(),
            paths.local_target()
        );
        let ev = Events::load(&RealFs, &paths);
        assert!(ev.hang.unwrap().left_volume);
        assert_eq!(sys.notifications.borrow().len(), 1);
        let log = std::fs::read_to_string(paths.log_file()).unwrap();
        assert!(log.contains("stopped answering during this run"), "{log}");
    }

    #[test]
    fn plist_names_the_binary_and_watches_volumes() {
        let paths = Paths::new("/Users/a".into(), "/Volumes".into(), "devcache".into());
        let text = plist_text(Path::new("/opt/bin/dev-cache & co"), &paths);
        assert!(text.contains("<string>/opt/bin/dev-cache &amp; co</string>"));
        assert!(text.contains("<string>/Volumes</string>"));
        assert!(text.contains("<string>io.github.glockbender.dev-cache</string>"));
        assert!(!text.contains("EnvironmentVariables"));
        let moved = Paths::new("/Users/a".into(), "/tmp/v".into(), "devcache".into());
        assert!(plist_text(Path::new("/b"), &moved).contains("<key>DEV_CACHE_VOLUMES_DIR</key>"));
        assert_eq!(xml("<'\">"), "&lt;&apos;&quot;&gt;");
    }

    #[test]
    fn install_is_idempotent_and_reloads_on_change() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        assert!(!plist_current(&ctx));
        assert!(install(&ctx).unwrap());
        assert!(sys.loaded.get());
        assert!(plist_current(&ctx));
        assert!(!install(&ctx).unwrap());
        // Unloaded behind our back: load again.
        sys.loaded.set(false);
        assert!(install(&ctx).unwrap());
        // A new binary path rewrites and reloads.
        let moved = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/b/dev-cache"),
        };
        assert!(install(&moved).unwrap());
        assert!(
            std::fs::read_to_string(paths.agent_plist())
                .unwrap()
                .contains("/b/dev-cache")
        );
        remove(&moved).unwrap();
        remove(&moved).unwrap();
        assert!(!sys.loaded.get());
        assert!(!paths.agent_plist().exists());
    }

    #[test]
    fn reapplies_only_missing_session_variables() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let mut state = State::new("devcache".into());
        for (id, var, status) in [
            ("tart", "TART_HOME", Status::Enabled),
            ("uv", "UV_CACHE_DIR", Status::Enabled),
            ("cargo-build", "CARGO_BUILD_BUILD_DIR", Status::Applying),
            ("huggingface", "HF_HUB_CACHE", Status::Restoring),
            ("go-build", "GOCACHE", Status::Enabled),
            ("gone", "X", Status::Enabled),
        ] {
            state.tools.insert(
                id.into(),
                ToolRecord {
                    status,
                    var: var.into(),
                    previous: Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
        }
        sys.launchctl.borrow_mut().insert(
            "UV_CACHE_DIR".into(),
            paths.tool_path("uv").display().to_string(),
        );
        assert_eq!(
            reapply_env(&ctx, &state).unwrap(),
            vec!["CARGO_BUILD_BUILD_DIR".to_owned(), "TART_HOME".to_owned()]
        );
        // The template reaches apps literally, so Cargo can expand it.
        assert_eq!(
            sys.launchctl.borrow().get("CARGO_BUILD_BUILD_DIR"),
            Some(&format!(
                "{}/{{workspace-path-hash}}",
                paths.tool_path("cargo-build").display()
            ))
        );
        assert!(!sys.launchctl.borrow().contains_key("HF_HUB_CACHE"));
        assert!(reapply_env(&ctx, &state).unwrap().is_empty());
    }
}
