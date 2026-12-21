//! `adapter cancel --pid <pid>`: asks a dev-cache command Agent Watch
//! started to stop. It leaves a mark named by the command's pid and start
//! time, which the command looks for between its steps and in each of its
//! waits; it takes no lock, and is done in a few `ps` runs.

use std::path::Path;

use super::{End, Env, Ran, env_paths};
use crate::paths::Paths;
use crate::sys::{ProcInfo, Sys};

/// Leaves the mark for `pid`, when it is a dev-cache process of this user
/// other than this one.
pub(super) fn cancel(env: &Env<'_>, pid: u32) -> Ran {
    let paths = match env_paths(env.get) {
        Ok(p) => p,
        Err((end, text)) => return (end, text, Vec::new()),
    };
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
    let runs = table
        .iter()
        .any(|p| p.pid == pid && pid != me && Some(p.uid) == user && p.name() == program);
    // Named as the command names it: by the same `ps` run for one process.
    let started_at = runs.then(|| env.sys.started_at(pid)).flatten();
    let Some(started_at) = started_at else {
        return (
            End::Refused("not_running"),
            format!("No dev-cache command runs with pid {pid}"),
            Vec::new(),
        );
    };
    let dir = paths.cancel_dir();
    let mark = paths.cancel_mark(pid, started_at);
    if let Err(e) = env
        .fs
        .create_dir_all(&dir)
        .and_then(|()| env.fs.write_atomic(&mark, b""))
    {
        return (
            End::Failed,
            format!("cannot write {}: {e}", mark.display()),
            Vec::new(),
        );
    }
    forget_ended(env.fs, &paths, &table);
    (
        End::Done,
        format!("Asked dev-cache (pid {pid}) to stop"),
        Vec::new(),
    )
}

/// Removes the marks of processes that ended, which a process killed
/// before it removed its own leaves.
fn forget_ended(fs: &dyn crate::fs::Fs, paths: &Paths, table: &[ProcInfo]) {
    let Ok(marks) = fs.read_dir(&paths.cancel_dir()) else {
        return;
    };
    for mark in marks {
        let runs = named(&mark)
            .is_some_and(|(pid, at)| table.iter().any(|p| p.pid == pid && p.started_at == at));
        if !runs {
            let _ = fs.remove_file(&mark);
        }
    }
}

/// The pid and start a mark is named by.
fn named(mark: &Path) -> Option<(u32, i64)> {
    let (pid, at) = mark.file_name()?.to_str()?.split_once('-')?;
    Some((pid.parse().ok()?, at.parse().ok()?))
}

/// Makes `sys` look for the mark `adapter cancel` would leave for this
/// process; returns it, for [`forget`] at the end. None when `ps` cannot
/// tell when this process started: then only a signal stops it.
pub(super) fn watch(sys: &dyn Sys, paths: &Paths) -> Option<std::path::PathBuf> {
    let me = sys.own_pid();
    let mark = paths.cancel_mark(me, sys.started_at(me)?);
    sys.cancel_on(mark.clone());
    Some(mark)
}

/// Removes this process's mark, once it ended as asked.
pub(super) fn forget(fs: &dyn crate::fs::Fs, mark: Option<&Path>) {
    if let Some(mark) = mark {
        let _ = fs.remove_file(mark);
    }
}
