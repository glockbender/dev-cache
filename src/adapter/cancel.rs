//! `adapter cancel --pid <pid>`: asks a dev-cache command Agent Watch
//! started to stop. It leaves a mark named by the command's pid and start
//! time, which the command looks for between its steps and in each of its
//! waits. Cancellation takes no lock and uses one process snapshot.

use std::path::{Path, PathBuf};

use super::{End, Env, Ran, env_paths};
use crate::fs::{Fs, staging_writer};
use crate::paths::Paths;
use crate::sys::ProcInfo;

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
    sweep(env.fs, &candidates, &table);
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

/// Removes what ended commands left among `files`, listed before `table`
/// was taken: marks and registrations of a command not in it, and staging
/// files whose writer is not. A pid reused since only keeps a file longer.
fn sweep(fs: &dyn Fs, files: &[PathBuf], table: &[ProcInfo]) {
    for file in files {
        let gone = match named(file) {
            Some((pid, at)) => !table.iter().any(|p| p.pid == pid && p.started_at == at),
            None => staging_writer(file).is_some_and(|pid| !table.iter().any(|p| p.pid == pid)),
        };
        if gone {
            let _ = fs.remove_file(file);
        }
    }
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
    // A command ended by SIGTERM or taken over leaves its registration:
    // the next one clears it, once its own is there for `cancel` to find,
    // with a `ps` only when something else is there.
    let mut left = env.fs.read_dir(&paths.cancel_dir()).unwrap_or_default();
    left.retain(|f| f != &running);
    if !left.is_empty()
        && let Ok(table) = env.sys.process_table()
    {
        sweep(env.fs, &left, &table);
    }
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
