//! Prepare both sides before taking the old job down. The directory named by
//! "previous" always contains a complete pair. Only publish a new pointer
//! after the new service has proved it works.
use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use super::{Work, disks, io, label, ready, version};
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::output::Report;
use crate::{agent, lock, sys};

const WAIT: Duration = Duration::from_secs(120);

pub struct Plan {
    executable: (u64, u64),
    stopped: bool,
    disks: Vec<(PathBuf, SystemTime)>,
}

fn file_id(path: &Path) -> Result<(u64, u64)> {
    let m = fs::symlink_metadata(path).map_err(io("cannot inspect installed program"))?;
    Ok((m.dev(), m.ino()))
}

fn check_signature(ctx: &Ctx<'_>, file: &Path) -> Result<()> {
    let name = file
        .to_str()
        .ok_or_else(|| Error::new("program path is not UTF-8"))?;
    let result = sys::run_within(
        Path::new("/usr/bin/codesign"),
        &["--verify", "--strict", name],
        Duration::from_secs(10),
    )?;
    let old = ctx.sys.designated(&ctx.exe)?.requirement;
    if !result.status.success() || old.is_none() || ctx.sys.designated(file)?.requirement != old {
        return Err(Error::new(
            "signature does not match; use the original signing certificate",
        ));
    }
    Ok(())
}

fn answer(program: &Path) -> Result<Json> {
    let result = sys::run_within(program, &["--version", "--json"], Duration::from_secs(10))?;
    if result.status.success()
        && let Ok(json) = Json::parse(&String::from_utf8_lossy(&result.stdout))
    {
        return Ok(json);
    }
    Err(Error::new(
        "program did not answer --version; check the build",
    ))
}

fn previous(ctx: &Ctx<'_>) -> Result<PathBuf> {
    let dir = ctx.paths.state_dir();
    let name = fs::read_to_string(dir.join("previous"))
        .map_err(io("no previous version; check the backup"))?;
    if !name.starts_with("update-") || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'-')
    {
        return Err(Error::new(
            "invalid previous version pointer; check the backup",
        ));
    }
    let folder = dir.join(name);
    if !fs::symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
        return Err(Error::new(
            "expected a backup folder; check the previous version",
        ));
    }
    Ok(folder)
}

fn read_state(path: &Path) -> Result<Vec<u8>> {
    let bytes = fs::read(path).map_err(io("cannot read settings; check state.json"))?;
    if Json::parse(&String::from_utf8_lossy(&bytes)).is_err() {
        return Err(Error::new("cannot parse settings; check state.json"));
    }
    Ok(bytes)
}

fn has_uv_links(bytes: &[u8]) -> bool {
    Json::parse(&String::from_utf8_lossy(bytes)).is_ok_and(|j| {
        j.get("tools")
            .and_then(|t| t.get(crate::tools::UV_ISOLATED))
            .is_some()
    })
}

impl Plan {
    pub fn capture(ctx: &Ctx<'_>, disks: Vec<(PathBuf, SystemTime)>) -> Result<Self> {
        Ok(Self {
            executable: file_id(&ctx.exe)?,
            stopped: agent::stopped(ctx),
            disks,
        })
    }

    pub fn rollback(&self, ctx: &Ctx<'_>) -> Result<Report> {
        let dir = previous(ctx)?;
        let file = dir.join("dev-cache.previous");
        let saved = read_state(&dir.join("state.json"))?;
        let expected = fs::read_to_string(dir.join("build.json"))
            .ok()
            .and_then(|s| Json::parse(&s).ok())
            .ok_or_else(|| Error::new("missing backup identity; check the previous version"))?;
        self.install(ctx, &file, &expected, Some(&saved))
    }

    fn unchanged(&self, ctx: &Ctx<'_>) -> Result<()> {
        if self.executable != file_id(&ctx.exe)?
            || self.stopped != agent::stopped(ctx)
            || self.disks != disks(ctx)?
        {
            return Err(Error::new(
                "service, program or disk changed during update; check status and retry",
            ));
        }
        Ok(())
    }

    pub fn install(
        &self,
        ctx: &Ctx<'_>,
        staged: &Path,
        expected: &Json,
        settings: Option<&[u8]>,
    ) -> Result<Report> {
        let dir = ctx.paths.state_dir();
        let work = Work::new(
            ctx.exe
                .parent()
                .ok_or_else(|| Error::new("no program folder"))?,
        )?;
        let replacement = work.0.join("new");
        fs::copy(staged, &replacement)
            .map_err(io("cannot stage replacement; check available space"))?;
        check_signature(ctx, &replacement)?;
        if answer(&replacement)? != *expected || answer(&ctx.exe)? != version().json {
            return Err(Error::new(
                "unexpected build identity; check the installed program and source",
            ));
        }

        let guard = ready(ctx)?;
        self.unchanged(ctx)?;
        let state = read_state(&ctx.paths.state_file())?;
        // Restoring settings alone would leave uv and uvx launching an older dev-cache.
        if let Some(snapshot) = settings {
            let enabled = has_uv_links(&state);
            if enabled != has_uv_links(snapshot) {
                let action = if enabled { "disable" } else { "enable" };
                return Err(Error::new(format!(
                    "run `dev-cache {action} uv-isolated` before rollback"
                )));
            }
        }
        let plist = if self.stopped {
            None
        } else {
            Some(fs::read(ctx.paths.agent_plist()).map_err(io("cannot back up service settings"))?)
        };
        let old = previous(ctx).ok();
        let mut backup = Work::new(&dir)?;
        let saved = backup.0.join("dev-cache.previous");
        fs::copy(&ctx.exe, &saved).map_err(io("cannot back up installed program"))?;
        let put = |path: &Path, bytes: &[u8]| {
            ctx.fs
                .write_atomic(path, bytes)
                .map_err(io("cannot save update files"))
        };
        put(&backup.0.join("state.json"), &state)?;
        put(
            &backup.0.join("build.json"),
            version().json.to_pretty().as_bytes(),
        )?;
        let name = backup.0.file_name().unwrap_or_default().as_encoded_bytes();
        let token = format!("{}\n{}", String::from_utf8_lossy(name), expected.to_line());
        let restore = work.0.join("restore");
        fs::hard_link(&ctx.exe, &restore).map_err(io("cannot prepare automatic rollback"))?;
        let receipt = dir.join("update-receipt");
        let request = dir.join("update-request");
        self.unchanged(ctx)?;
        super::safe(ctx)?;
        // While the new job proves itself we have to lend it the command
        // lock. Keep other writers out until commit or undo, even for a
        // stopped service. A crashed parent leaves no lock behind.
        put(&request, token.as_bytes())?;
        let lease = fs::File::open(&request).map_err(io("cannot open update request"))?;
        lease.lock().map_err(io("cannot lock update request"))?;
        let change = || -> Result<()> {
            ctx.sys.agent_unload()?;
            self.unchanged(ctx)?;
            super::safe(ctx)?;
            if let Some(bytes) = settings {
                put(&ctx.paths.state_file(), bytes)?;
            }
            fs::rename(&replacement, &ctx.exe).map_err(io("cannot replace installed program"))
        };
        let changed = change();
        drop(guard);
        let outcome = changed
            .and_then(|()| self.verify(ctx, expected, &receipt, &token))
            .and_then(|()| put(&dir.join("previous"), name));
        let result = if let Err(failure) = outcome {
            let undo = || -> Result<()> {
                let _guard = stop_for_undo(ctx, WAIT)?;
                put(&ctx.paths.state_file(), &state)?;
                fs::rename(&restore, &ctx.exe).map_err(io("cannot restore old program"))?;
                restore_service(ctx, plist.as_deref())
            };
            Err(match undo() {
                Ok(()) => failure.with_note(&format!(
                    "restored the previous program and settings: {}",
                    label(&version().json)
                )),
                Err(e) => {
                    backup.0.clear();
                    failure.with_note(&format!(
                        "automatic rollback incomplete: {e}; backup: {}",
                        saved.display()
                    ))
                }
            })
        } else {
            // The new backup now belongs to the persistent pointer.
            backup.0.clear();
            Ok(report(ctx, old, expected, &state, settings.is_some()))
        };
        let _ = fs::remove_file(request);
        let _ = fs::remove_file(receipt);
        result
    }

    fn verify(&self, ctx: &Ctx<'_>, expected: &Json, receipt: &Path, token: &str) -> Result<()> {
        if answer(&ctx.exe)? != *expected {
            return Err(Error::new("installed program reported the wrong version"));
        }
        let repaired = sys::run_within(
            &ctx.exe,
            &["adapter", "repair", "--json", "--contract", "1"],
            WAIT,
        )?;
        if !repaired.status.success() {
            return Err(Error::new(
                "new program could not repair the setup; run dev-cache doctor",
            ));
        }
        if self.stopped {
            if agent::stopped(ctx) && !ctx.sys.agent_loaded()? {
                return Ok(());
            }
            return Err(Error::new("the stopped service did not stay stopped"));
        }
        let start = Instant::now();
        while start.elapsed() < WAIT {
            if fs::read_to_string(receipt).is_ok_and(|s| s == token) && ctx.sys.agent_loaded()? {
                return Ok(());
            }
            std::thread::sleep(Duration::from_millis(250));
        }
        Err(Error::new(
            "no successful run of the new service within two minutes",
        ))
    }
}

fn report(
    ctx: &Ctx<'_>,
    old: Option<PathBuf>,
    expected: &Json,
    state: &[u8],
    rollback: bool,
) -> Report {
    if let Some(old) = old {
        // Remove only the three files created by a previous update.
        for file in ["dev-cache.previous", "state.json", "build.json"] {
            let _ = fs::remove_file(old.join(file));
        }
        let _ = fs::remove_dir(old);
    }
    let settings = settings_change(state, &ctx.paths.state_file(), rollback);
    let old = version().json;
    Report::ok(
        vec![format!(
            "{} -> {}; {settings}",
            label(&old),
            label(expected)
        )],
        Json::obj([
            ("old", old),
            ("new", expected.clone()),
            ("settings", Json::str(settings)),
        ]),
    )
}

fn settings_change(before: &[u8], file: &Path, rollback: bool) -> String {
    let read = |b: &[u8]| Json::parse(&String::from_utf8_lossy(b)).ok();
    let (Some(old), Some(now)) = (read(before), fs::read(file).ok().and_then(|b| read(&b))) else {
        return "settings could not be compared".to_owned();
    };
    if old == now {
        return "settings unchanged".to_owned();
    }
    let mut keys = std::collections::BTreeSet::new();
    for obj in [&old, &now] {
        if let Json::Obj(fields) = obj {
            for (key, _) in fields {
                if old.get(key) != now.get(key) {
                    keys.insert(key.as_str());
                }
            }
        }
    }
    let action = if rollback {
        "previous settings restored"
    } else {
        "settings updated"
    };
    format!(
        "{action}: {}",
        keys.into_iter().collect::<Vec<_>>().join(", ")
    )
}

fn stop_for_undo(ctx: &Ctx<'_>, wait: Duration) -> Result<lock::Lock> {
    // A hung agent may own the lock. The request lease still excludes
    // other writers. Do not interrupt a known disk recovery to get it.
    if crate::recovering::now(ctx).is_some() {
        let guard = lock::acquire(&ctx.paths, ctx.sys, wait)?;
        ctx.sys.agent_unload()?;
        return Ok(guard);
    }
    ctx.sys.agent_unload()?;
    lock::acquire(&ctx.paths, ctx.sys, wait)
}

fn restore_service(ctx: &Ctx<'_>, plist: Option<&[u8]>) -> Result<()> {
    if let Some(bytes) = plist {
        ctx.fs
            .write_atomic(&ctx.paths.agent_plist(), bytes)
            .map_err(io("cannot restore service settings"))?;
        agent::forget_stop(ctx)?;
        ctx.sys.agent_load(&ctx.paths.agent_plist())?;
    } else {
        agent::stop(ctx)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::{TempDir, test_paths};

    #[test]
    fn unload_a_hung_job_before_waiting_for_its_lock() {
        let home = TempDir::new();
        let paths = test_paths(&home);
        let ctx = Ctx {
            exe: paths.home().join("dev-cache"),
            paths,
            sys: &sys::RealSys::new(Some(home.path().join("sandbox"))),
            fs: &crate::fs::RealFs,
        };
        ctx.sys.agent_load(&ctx.paths.agent_plist()).unwrap();
        let _held = lock::acquire(&ctx.paths, ctx.sys, Duration::ZERO).unwrap();
        assert!(stop_for_undo(&ctx, Duration::ZERO).is_err());
        assert!(!ctx.sys.agent_loaded().unwrap());
    }

    #[test]
    fn undo_a_repair_that_enabled_a_stopped_job() {
        let home = TempDir::new();
        let paths = test_paths(&home);
        let ctx = Ctx {
            exe: paths.home().join("dev-cache"),
            paths,
            sys: &sys::RealSys::new(Some(home.path().join("sandbox"))),
            fs: &crate::fs::RealFs,
        };
        fs::create_dir_all(ctx.paths.agent_plist().parent().unwrap()).unwrap();
        fs::write(ctx.paths.agent_plist(), "broken").unwrap();
        restore_service(&ctx, None).unwrap();
        assert!(agent::stopped(&ctx));
        assert_eq!(agent::program(&ctx), Some(ctx.exe.clone()));
    }
}
