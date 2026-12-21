//! `adapter cancel --pid <pid>`: asks a dev-cache command Agent Watch
//! started to stop. It leaves a mark named by the command's pid and start
//! time, which the command looks for between its steps and in each of its
//! waits. Cancellation takes no lock and uses one process snapshot.

use std::path::{Path, PathBuf};

use super::{End, Env, Ran, env_paths};
use crate::fs::Fs;
use crate::paths::Paths;

/// Leaves the mark for a live command registered to receive it.
pub(super) fn cancel(env: &Env<'_>, pid: u32) -> Ran {
    let paths = match env_paths(env.get) {
        Ok(p) => p,
        Err((end, text)) => return (end, text, Vec::new()),
    };
    // Taking the snapshot first could make a newly published mark look stale.
    let candidates = env.fs.read_dir(&paths.cancel_dir()).unwrap_or_default();
    let table = match env.sys.process_table() {
        Ok(table) => table,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    let me = env.sys.own_pid();
    let user = table.iter().find(|p| p.pid == me).map(|p| p.uid);
    let program = env
        .exe
        .file_name()
        .map_or_else(|| "dev-cache".into(), |n| n.to_string_lossy());
    for file in candidates {
        if named(&file)
            .is_some_and(|(pid, at)| !table.iter().any(|p| p.pid == pid && p.started_at == at))
        {
            let _ = env.fs.remove_file(&file);
        }
    }
    let mark = table
        .iter()
        .find(|p| p.pid == pid && pid != me && Some(p.uid) == user && p.name() == program)
        .map(|p| paths.cancel_mark(pid, p.started_at))
        .filter(|mark| {
            env.fs
                .symlink_metadata(&registration(mark))
                .is_ok_and(|m| m.is_file())
        });
    let Some(mark) = mark else {
        return (
            End::Refused("not_running"),
            format!("No dev-cache command runs with pid {pid}"),
            Vec::new(),
        );
    };
    if let Err(e) = env.fs.write_atomic(&mark, b"") {
        return (
            End::Failed,
            format!("cannot write {}: {e}", mark.display()),
            Vec::new(),
        );
    }
    (
        End::Done,
        format!("Asked dev-cache (pid {pid}) to stop"),
        Vec::new(),
    )
}

fn registration(mark: &Path) -> PathBuf {
    mark.with_extension("running")
}

/// Only published marks and registrations can belong to ended commands.
fn named(file: &Path) -> Option<(u32, i64)> {
    let name = file.file_name()?.to_str()?;
    let name = name.strip_suffix(".running").unwrap_or(name);
    let (pid, at) = name.split_once('-')?;
    let (pid, at) = (pid.parse().ok()?, at.parse().ok()?);
    (name == format!("{pid}-{at}")).then_some((pid, at))
}

/// Makes this command discoverable by `cancel` once it is watching its mark.
/// A command without a usable registration can still be stopped by signal.
pub(super) fn watch<'a>(env: &Env<'a>, paths: &Paths) -> Option<Watching<'a>> {
    let me = env.sys.own_pid();
    let mark = paths.cancel_mark(me, env.sys.started_at(me)?);
    let running = registration(&mark);
    env.sys.cancel_on(mark.clone());
    env.fs.create_dir_all(&paths.cancel_dir()).ok()?;
    env.fs.write_atomic(&running, b"").ok()?;
    Some(Watching {
        fs: env.fs,
        mark,
        running,
    })
}

pub(super) struct Watching<'a> {
    fs: &'a dyn Fs,
    mark: PathBuf,
    running: PathBuf,
}

impl Drop for Watching<'_> {
    fn drop(&mut self) {
        let _ = self.fs.remove_file(&self.running);
        let _ = self.fs.remove_file(&self.mark);
    }
}
