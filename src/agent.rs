//! The LaunchAgent that runs `dev-cache agent` when `/Volumes` changes, at
//! login and every minute (to finish a deferred switch).

use std::io::ErrorKind;
use std::path::Path;

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::paths::{AGENT_LABEL, Paths, VOLUMES_DIR_ENV};
use crate::state::{State, Status};
use crate::tools::{self, Mechanism};

/// Seconds between periodic runs.
pub const INTERVAL_SECS: u32 = 60;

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
