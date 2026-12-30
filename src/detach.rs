//! A check can be stuck while it owns the command lock. Serialize just
//! the link rename and the handoff to the next command with the listener.

use std::fs::{self, File, TryLockError};
use std::io::ErrorKind;
use std::os::unix::fs::OpenOptionsExt as _;
use std::path::PathBuf;

use crate::error::{Error, Result};
use crate::events::{self, Events, Kind};
use crate::fs::{Fs as _, O_NOFOLLOW, RealFs};
use crate::paths::Paths;
use crate::state::State;
use crate::{lock, switch, volume};

fn gate(paths: &Paths) -> Result<File> {
    let path = paths.home().join(".dev-cache.link-lock");
    File::options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .custom_flags(O_NOFOLLOW)
        .open(&path)
        .map_err(|e| Error::io("open", &path, &e))
}

pub fn serialize(paths: &Paths) -> Result<File> {
    let file = gate(paths)?;
    file.lock()
        .map_err(|e| Error::new(format!("cannot lock the cache link: {e}")))?;
    Ok(file)
}

fn pending(paths: &Paths) -> PathBuf {
    paths.state_dir().join("pending-detach")
}

pub fn check(paths: &Paths) -> Result<()> {
    let file = pending(paths);
    match file.try_exists() {
        Ok(false) => Ok(()),
        Ok(true) => Err(Error::new(
            "disk detached during the check; a fresh check will run",
        )),
        Err(e) => Err(Error::io("inspect", &file, &e)),
    }
}

// Called after taking the command lock, before publishing its holder.
// A resumed check cannot clear its own fence, even after a rapid reattach.
pub fn begin(paths: &Paths) -> Result<()> {
    let _guard = serialize(paths)?;
    let file = pending(paths);
    let name = match fs::read_to_string(&file) {
        Ok(name) => name,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read", &file, &e)),
    };
    let mut ev = Events::load(&RealFs, paths);
    let at = fs::metadata(&file)
        .and_then(|m| m.modified())
        .map_err(|e| Error::io("inspect", &file, &e))?;
    if !ev.from_newer_version() && fs::read_link(paths.link()).ok() == Some(paths.local_target()) {
        ev.hang = None;
        ev.situation = Some("absent".to_owned());
        ev.record(events::secs(at), Kind::Detached, switch::gone_text(&name));
        if let Err(e) = ev.save(&RealFs, paths) {
            crate::listener::log(paths, &format!("could not record the detach: {e}"));
        }
    }
    fs::remove_file(&file).map_err(|e| Error::io("remove", &file, &e))
}

pub fn fallback(paths: &Paths, child: u32, launched: i64) -> Result<bool> {
    let link = paths.link();
    let Ok(target) = fs::read_link(&link) else {
        return Ok(false);
    };
    let Some(mount) = paths.mount_of(&target) else {
        return Ok(false);
    };
    if volume::listed(&RealFs, paths, &mount) {
        return Ok(false);
    }
    let file = gate(paths)?;
    if file.try_lock().is_err() {
        return Ok(false);
    }
    // Never preempt a cleanup, uninstall or eject. Only our own active
    // child can lend us its lock; the next owner must pass begin first.
    let command =
        File::open(paths.lock_file()).map_err(|e| Error::io("open", &paths.lock_file(), &e))?;
    match command.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock)
            if lock::recorded(paths)
                .is_some_and(|h| h.is_service() && h.pid == child && h.since >= launched) => {}
        Err(_) => return Ok(false),
    }
    let Some(state) = State::load(&RealFs, paths)? else {
        return Ok(false);
    };
    let configured = paths.clone().with_volume_name(&state.volume_name);
    if !mount
        .file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| configured.is_candidate_mount_name(n))
        || fs::read_link(&link).ok().as_ref() != Some(&target)
        || volume::listed(&RealFs, paths, &mount)
    {
        return Ok(false);
    }
    let local = paths.local_target();
    if !local.symlink_metadata().is_ok_and(|m| m.is_dir()) {
        return Ok(false);
    }
    let marker = pending(paths);
    RealFs
        .write_atomic(&marker, state.volume_name.as_bytes())
        .map_err(|e| Error::io("write", &marker, &e))?;
    RealFs.replace_symlink(&local, &link).map_err(|e| {
        let _ = fs::remove_file(marker);
        Error::io("update", &link, &e)
    })?;
    Ok(true)
}
