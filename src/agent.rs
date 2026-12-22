//! The LaunchAgent that runs `dev-cache agent` when `/Volumes` changes, at
//! login and every minute (to finish a deferred switch).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::Events;
use crate::json::Json;
use crate::paths::{AGENT_LABEL, Paths, VOLUMES_DIR_ENV};
use crate::state::{State, Status};
use crate::tools::{self, Mechanism};

/// Seconds between periodic runs.
pub const INTERVAL_SECS: u32 = 60;

/// How long `init` waits for the LaunchAgent's first access to the volume.
pub const FIRST_ACCESS_WAIT: Duration = Duration::from_secs(120);

/// Starts the LaunchAgent and waits until it has reached the volume at
/// `mount`, which `init` asked for.
///
/// macOS asks once per program whether it
/// may access a removable volume, and an unanswered question holds up every
/// program's access, so it should be asked now, while someone is at the
/// Mac: `init` itself runs under the terminal's permission. `say` tells
/// what to do meanwhile. Returns what came of it.
pub fn first_access(ctx: &Ctx<'_>, mount: &Path, say: &dyn Fn(&str)) -> String {
    // The switch keeps every run off the volume then.
    if let crate::access::Gate::Closed(why) | crate::access::Gate::Unknown(why) =
        crate::access::gate(ctx)
    {
        return format!(
            "the LaunchAgent does not reach {}: {why}; run `dev-cache adapter grant-access \
             --json --contract 1`",
            mount.display()
        );
    }
    let asked = Events::load(ctx.fs, &ctx.paths).access_asked;
    // `init` could not record the question (an event file from a newer
    // dev-cache): no answer could be told either.
    if asked.is_none() {
        return format!(
            "cannot tell when the LaunchAgent reaches {}: the event file could not be written; \
             `dev-cache doctor` shows the state",
            mount.display()
        );
    }
    let reached = || {
        let ev = Events::load(ctx.fs, &ctx.paths);
        asked.is_some_and(|a| ev.access_answered.is_some_and(|b| b >= a))
    };
    // A run may be under way already, started by loading the agent.
    let running = |ctx: &Ctx<'_>| {
        ctx.sys.agent_kickstart().unwrap_or(false) || ctx.sys.agent_run().ok().flatten().is_some()
    };
    // A probe still waiting for an answer keeps the question up; a new run
    // would only find it waiting.
    let asking = |ctx: &Ctx<'_>| {
        Events::load(ctx.fs, &ctx.paths)
            .hang
            .is_some_and(|h| ctx.sys.probe_waiting(h.probe))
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
            if !asking(ctx) {
                running(ctx);
            }
            next_start = now + Duration::from_secs(15);
        }
        ctx.sys.sleep(Duration::from_millis(500));
    }
}

/// `text` escaped for a property list.
#[must_use]
pub fn xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `text` read back from a property list: [`xml`] undone.
fn unxml(text: &str) -> String {
    text.replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&quot;", "\"")
        .replace("&apos;", "'")
        .replace("&amp;", "&")
}

/// The program the installed LaunchAgent runs, when its property list can
/// be read and names one; while it is [`stopped`], the program its stop
/// recorded.
#[must_use]
pub fn program(ctx: &Ctx<'_>) -> Option<PathBuf> {
    let Ok(text) = ctx.fs.read_to_string(&ctx.paths.agent_plist()) else {
        return stopped(ctx).then(|| stopped_program(ctx)).flatten();
    };
    let (_, rest) = text.split_once("<key>ProgramArguments</key>")?;
    let (_, rest) = rest.split_once("<string>")?;
    let (exe, _) = rest.split_once("</string>")?;
    Some(PathBuf::from(unxml(exe)))
}

/// Whether `adapter stop` stopped the LaunchAgent.
///
/// Its record is there and no property list is, so launchd loads nothing
/// at login. A property list
/// beside the record (a stop ended before it removed it, or an older
/// dev-cache that put it back) makes the record stale.
#[must_use]
pub fn stopped(ctx: &Ctx<'_>) -> bool {
    is_stopped(ctx.fs, &ctx.paths)
}

/// [`stopped`], from the files alone, as `describe` may read them.
#[must_use]
pub fn is_stopped(fs: &dyn crate::fs::Fs, paths: &Paths) -> bool {
    fs.symlink_metadata(&paths.service_stopped()).is_ok()
        && fs.symlink_metadata(&paths.agent_plist()).is_err()
}

/// The program the stop record names; none when it cannot be read.
fn stopped_program(ctx: &Ctx<'_>) -> Option<PathBuf> {
    let text = ctx.fs.read_to_string(&ctx.paths.service_stopped()).ok()?;
    Json::parse(&text)
        .ok()?
        .get("program")
        .and_then(Json::as_str)
        .map(PathBuf::from)
}

/// Records that the service of this copy is stopped.
fn record_stop(ctx: &Ctx<'_>) -> Result<()> {
    let file = ctx.paths.service_stopped();
    let text = Json::obj([
        ("version", Json::Int(1)),
        ("program", Json::str(ctx.exe.display().to_string())),
    ])
    .to_pretty();
    ctx.mkdir(&ctx.paths.state_dir())?;
    ctx.fs
        .write_atomic(&file, text.as_bytes())
        .map_err(|e| Error::io("write", &file, &e))
}

/// Removes the stop record, if there is one, and returns whether there was.
///
/// A person's `init` and `doctor --fix` call it before [`install`]: they
/// load a stopped LaunchAgent, as they load one that is not loaded, where
/// Agent Watch's `setup` and `repair` keep it stopped.
///
/// # Errors
/// When the record cannot be removed.
pub fn forget_stop(ctx: &Ctx<'_>) -> Result<bool> {
    let file = ctx.paths.service_stopped();
    match ctx.fs.remove_file(&file) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &file, &e)),
        Ok(()) => {
            ctx.log(&format!("removed {}", file.display()));
            Ok(true)
        }
        Err(_) => Ok(false),
    }
}

/// Stops the LaunchAgent until [`start`].
///
/// It records the stop, removes the property list, then unloads the job.
/// In that order, so that a stop cut
/// short never comes back at login: once the property list is gone, a job
/// still loaded lasts only until logout, and stopping again finishes.
/// Returns whether anything changed.
///
/// # Errors
/// When a file cannot be written or removed, or `launchctl` fails.
pub fn stop(ctx: &Ctx<'_>) -> Result<bool> {
    let loaded = ctx.sys.agent_loaded()?;
    if !loaded && stopped(ctx) && stopped_program(ctx).as_deref() == Some(ctx.exe.as_path()) {
        return Ok(false);
    }
    record_stop(ctx)?;
    let plist = ctx.paths.agent_plist();
    match ctx.fs.remove_file(&plist) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(Error::io("remove", &plist, &e));
        }
        _ => {}
    }
    ctx.sys.agent_unload()?;
    ctx.log("stopped the LaunchAgent");
    Ok(true)
}

/// Starts the LaunchAgent.
///
/// It forgets a stop and installs the agent, so that its property list is
/// current; a job already loaded with it gets a run now
/// (`launchctl kickstart`). Returns whether it was written or loaded now.
///
/// # Errors
/// As [`install`].
pub fn start(ctx: &Ctx<'_>) -> Result<bool> {
    forget_stop(ctx)?;
    let changed = install(ctx)?;
    if !changed {
        ctx.sys.agent_kickstart()?;
    }
    Ok(changed)
}

/// Another copy of dev-cache than this one, which the LaunchAgent runs:
/// this one then changes nothing the service relies on.
///
/// Told by the canonical path, as [`crate::cli::own_exe`] gives this
/// one's: a link to this program is no other copy.
#[must_use]
pub fn other_copy(ctx: &Ctx<'_>) -> Option<PathBuf> {
    let installed = program(ctx)?;
    let different = |p: &PathBuf| std::fs::canonicalize(p).as_ref().unwrap_or(p) != &ctx.exe;
    // A failed reload can leave the old copy loaded after the plist changed.
    Some(installed)
        .filter(different)
        .or_else(|| ctx.sys.agent_program().filter(different))
}

/// The property list for `exe`, watching the volumes folder and `watch`.
#[must_use]
pub fn plist_text(exe: &Path, paths: &Paths, watch: &[PathBuf]) -> String {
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
    let mut extra = String::new();
    for p in watch {
        extra.push_str("        <string>");
        extra.push_str(&xml(&p.display().to_string()));
        extra.push_str("</string>\n");
    }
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
{extra}    </array>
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
///
/// Returns whether anything changed. A [`stopped`] agent stays stopped:
/// only its record moves to this copy, as a running one's property list
/// would.
///
/// # Errors
/// When writing or `launchctl` fails.
pub fn install(ctx: &Ctx<'_>) -> Result<bool> {
    if stopped(ctx) {
        if stopped_program(ctx).as_deref() == Some(ctx.exe.as_path()) {
            return Ok(false);
        }
        record_stop(ctx)?;
        ctx.log("the stopped LaunchAgent is now this copy's");
        return Ok(true);
    }
    // A stop record beside a property list is stale.
    forget_stop(ctx)?;
    let plist = ctx.paths.agent_plist();
    let text = plist_text(&ctx.exe, &ctx.paths, &watched(ctx));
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

/// What the agent watches besides the volumes folder: see
/// [`crate::swiftpm::watched`].
fn watched(ctx: &Ctx<'_>) -> Vec<PathBuf> {
    crate::swiftpm::watched(ctx.fs, &ctx.paths)
}

/// Whether the installed property list is the one `install` would write.
#[must_use]
pub fn plist_current(ctx: &Ctx<'_>) -> bool {
    ctx.fs.read_to_string(&ctx.paths.agent_plist()).ok()
        == Some(plist_text(&ctx.exe, &ctx.paths, &watched(ctx)))
}

/// Unloads the agent and removes its property list and a stop record.
///
/// # Errors
/// When `launchctl` fails or a file cannot be removed.
pub fn remove(ctx: &Ctx<'_>) -> Result<()> {
    ctx.sys.agent_unload()?;
    let plist = ctx.paths.agent_plist();
    match ctx.fs.remove_file(&plist) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &plist, &e)),
        _ => forget_stop(ctx).map(drop),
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
    fn without_access_the_first_access_is_not_waited_for() {
        let dir = TempDir::new();
        let (paths, sys) = setup(&dir);
        let ctx = ctx(&paths, &sys);
        ask(&ctx);
        sys.kickstart.set(true);
        std::fs::write(
            paths.access_file(),
            r#"{"version": 1, "state": "denied", "requirement": null, "certificate_sha1": null, "changed_at": 1}"#,
        )
        .unwrap();
        let r = first_access(&ctx, Path::new("/V/devcache"), &|t| panic!("said {t}"));
        assert!(r.contains("denied") && r.contains("grant-access"), "{r}");
        assert_eq!(sys.kickstarts.get(), 0);
    }

    #[test]
    fn the_first_access_is_waited_for_while_the_agent_runs() {
        let dir = TempDir::new();
        let (paths, sys) = setup(&dir);
        let ctx = ctx(&paths, &sys);
        let mount = Path::new("/V/devcache");
        let said = std::cell::RefCell::new(Vec::new());
        let say = |t: &str| said.borrow_mut().push(t.to_owned());
        // The question could not be recorded: no answer could be told, so
        // nothing is waited for.
        sys.kickstart.set(true);
        let r = first_access(&ctx, mount, &say);
        assert!(r.contains("cannot tell"), "{r}");
        assert!(said.borrow().is_empty());
        assert_eq!(sys.kickstarts.get(), 0);
        sys.kickstart.set(false);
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
        // A probe still waits for an answer: no new run would get further,
        // and none is started after the first.
        let mut ev = Events::load(&RealFs, &paths);
        ev.hang = Some(crate::events::Hang {
            since: 1,
            mount: mount.to_path_buf(),
            probe: sys.hung_probe(),
            left_volume: false,
        });
        ev.save(&RealFs, &paths).unwrap();
        sys.probe_still_waiting.set(true);
        let before = sys.kickstarts.get();
        let r = first_access(&ctx, mount, &say);
        assert!(r.contains("has not reached"), "{r}");
        assert_eq!(sys.kickstarts.get(), before + 1);
        sys.probe_still_waiting.set(false);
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
    fn another_copy_is_the_program_the_installed_plist_names() {
        let dir = TempDir::new();
        let (paths, sys) = setup(&dir);
        let mut ctx = ctx(&paths, &sys);
        // None installed: no copy is the service's.
        assert_eq!(other_copy(&ctx), None);
        let theirs = PathBuf::from("/opt/b <&> 'c' \"d\"/dev-cache");
        std::fs::create_dir_all(paths.launch_agents_dir()).unwrap();
        std::fs::write(paths.agent_plist(), plist_text(&theirs, &paths, &[])).unwrap();
        assert_eq!(program(&ctx), Some(theirs.clone()));
        assert_eq!(other_copy(&ctx), Some(theirs.clone()));
        ctx.exe = theirs;
        assert_eq!(other_copy(&ctx), None);
        std::fs::write(paths.agent_plist(), "<plist/>").unwrap();
        assert_eq!(other_copy(&ctx), None);
        // A link to this program is this copy.
        let real = dir.path().join("real-dev-cache");
        std::fs::write(&real, "").unwrap();
        let link = dir.path().join("dev-cache-link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        std::fs::write(paths.agent_plist(), plist_text(&link, &paths, &[])).unwrap();
        ctx.exe = std::fs::canonicalize(&real).unwrap();
        assert_eq!(other_copy(&ctx), None);
    }

    #[test]
    fn plist_names_the_binary_and_watches_volumes() {
        let paths = Paths::new("/Users/a".into(), "/Volumes".into(), "devcache".into());
        let text = plist_text(Path::new("/opt/bin/dev-cache & co"), &paths, &[]);
        assert!(text.contains("<string>/opt/bin/dev-cache &amp; co</string>"));
        assert!(text.contains("<string>/Volumes</string>"));
        assert!(text.contains("<string>io.github.glockbender.dev-cache</string>"));
        assert!(!text.contains("EnvironmentVariables"));
        let moved = Paths::new("/Users/a".into(), "/tmp/v".into(), "devcache".into());
        assert!(
            plist_text(Path::new("/b"), &moved, &[]).contains("<key>DEV_CACHE_VOLUMES_DIR</key>")
        );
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
    fn a_stopped_agent_stays_stopped_until_started() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let steps = Steps::none();
        let sys = FakeSys::new(paths.home(), steps.clone());
        let ctx = ctx(&paths, &sys);
        install(&ctx).unwrap();
        assert!(!stopped(&ctx));
        // Stopped: no property list for launchd to load at login, and the
        // job unloaded.
        assert!(stop(&ctx).unwrap());
        assert!(stopped(&ctx));
        assert!(!sys.loaded.get());
        assert!(!paths.agent_plist().exists());
        assert_eq!(program(&ctx), Some(PathBuf::from("/a/dev-cache")));
        assert!(!stop(&ctx).unwrap(), "stopping again changes nothing");
        // Every install keeps it stopped: the same copy changes nothing,
        // another copy only takes the record over.
        assert!(!install(&ctx).unwrap());
        let other = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/b/dev-cache"),
        };
        assert_eq!(other_copy(&other), Some(PathBuf::from("/a/dev-cache")));
        assert!(install(&other).unwrap());
        assert!(stopped(&ctx) && !sys.loaded.get());
        assert!(!paths.agent_plist().exists());
        assert_eq!(other_copy(&other), None);
        assert_eq!(other_copy(&ctx), Some(PathBuf::from("/b/dev-cache")));
        // Started: the property list written for this copy, loaded.
        assert!(start(&ctx).unwrap());
        assert!(!stopped(&ctx) && sys.loaded.get());
        assert!(plist_current(&ctx));
        assert!(!paths.service_stopped().exists());
        // Already running: a run now, the page's Retry.
        assert!(!start(&ctx).unwrap());
        assert_eq!(sys.kickstarts.get(), 1);
        // A stop cut short after its record: the record beside a property
        // list is stale, and the next install drops it.
        record_stop(&ctx).unwrap();
        assert!(!stopped(&ctx));
        assert!(!install(&ctx).unwrap());
        assert!(!paths.service_stopped().exists());
        // A stop whose bootout failed: stopped, its job loaded until
        // logout; stopping again finishes it.
        steps.reset(Some(0));
        let e = stop(&ctx).unwrap_err();
        assert!(e.message().contains("agent unload"), "{e}");
        assert!(stopped(&ctx) && sys.loaded.get());
        steps.reset(None);
        assert!(stop(&ctx).unwrap());
        assert!(!sys.loaded.get());
        // An unreadable record still stops it; it names no copy.
        std::fs::write(paths.service_stopped(), "not json").unwrap();
        assert!(stopped(&ctx));
        assert_eq!(program(&ctx), None);
        // Removed with the service.
        remove(&ctx).unwrap();
        assert!(!paths.service_stopped().exists() && !stopped(&ctx));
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
