//! What `eject --force` stops, and how: the processes that still hold the
//! volume once the normal wait is over, signalled from the gentlest signal to
//! the end.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use crate::app::Ctx;
use crate::error::Result;
use crate::json::Json;
use crate::switch::describe_procs;
use crate::sys::{Proc, ProcInfo, Signal};

/// How long each signal gets to work before the next, stronger one.
pub const GRACE: Duration = Duration::from_secs(10);

const POLL: Duration = Duration::from_secs(1);

/// Programs that run a build as their children: they are signalled rather
/// than a single compiler they started, so that the build stops as a whole.
const DRIVERS: [&str; 2] = ["cargo", "go"];

/// Folders of the system's programs: their processes are never signalled.
const SYSTEM: [&str; 5] = [
    "/System/",
    "/usr/libexec/",
    "/usr/sbin/",
    "/sbin/",
    "/Library/Apple/",
];

/// A process to stop.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// The process.
    pub proc: Proc,
    /// Its working folder (the project it works for), when known.
    pub folder: Option<PathBuf>,
    /// Whether it wrote to the volume, or runs a build that may have: the
    /// volume then keeps its dirty flag.
    pub wrote: bool,
    /// When it started (see [`ProcInfo::start`]).
    start: String,
    /// The holders it was chosen for, other than itself, with their start:
    /// each is signalled itself if it outlives the target.
    holders: Vec<(Proc, String)>,
}

impl Target {
    /// One line for a person: name, pid, folder, and whether it writes.
    #[must_use]
    pub fn line(&self) -> String {
        let mut line = format!("{} ({})", self.proc.name, self.proc.pid);
        if let Some(folder) = &self.folder {
            let _ = write!(line, " in {}", folder.display());
        }
        if self.wrote {
            line.push_str(", writing");
        }
        line
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("pid", Json::Int(i64::from(self.proc.pid))),
            ("name", Json::str(self.proc.name.clone())),
            (
                "folder",
                Json::opt_str(self.folder.as_ref().map(|f| f.display().to_string())),
            ),
            ("wrote", Json::Bool(self.wrote)),
        ])
    }
}

/// Targets as JSON.
#[must_use]
pub fn targets_json(targets: &[Target]) -> Json {
    Json::Arr(targets.iter().map(Target::to_json).collect())
}

/// What to do about the processes that hold the volume.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Plan {
    /// Stop these.
    Stop(Vec<Target>),
    /// These are never stopped: dev-cache itself or what started it, another
    /// user's processes, or the system's.
    Protected(Vec<Proc>),
}

/// Who must never be signalled: this process and what started it, another
/// user's processes, the system's (a program under `/System`,
/// `/usr/libexec`, `/usr/sbin`, `/sbin` or `/Library/Apple`, or pid 1), and
/// any other dev-cache.
struct Guard {
    callers: BTreeSet<u32>,
    uid: Option<u32>,
}

impl Guard {
    fn new(ctx: &Ctx<'_>, by_pid: &BTreeMap<u32, &ProcInfo>) -> Self {
        let me = ctx.sys.own_pid();
        let mut callers = BTreeSet::new();
        let mut pid = me;
        while pid > 1 && callers.insert(pid) {
            match by_pid.get(&pid) {
                Some(p) => pid = p.ppid,
                None => break,
            }
        }
        Self {
            callers,
            uid: by_pid.get(&me).map(|p| p.uid),
        }
    }

    /// Whether `p` may be signalled. When the own user cannot be told,
    /// nothing may.
    fn allows(&self, p: &ProcInfo) -> bool {
        p.pid > 1
            && Some(p.uid) == self.uid
            && !self.callers.contains(&p.pid)
            && p.name() != "dev-cache"
            && !SYSTEM.iter().any(|s| p.path.starts_with(s))
    }
}

fn table_by_pid(table: &[ProcInfo]) -> BTreeMap<u32, &ProcInfo> {
    table.iter().map(|p| (p.pid, p)).collect()
}

/// Chooses what to stop for `seeds`, the processes that hold the volume,
/// each with whether it writes there; `cwd` gives working folders.
///
/// A seed run by a build is stopped through the build's driver (`cargo`,
/// `go`): the nearest such program above it, short of the processes
/// [`stop`] never signals. A seed that is such a process itself makes the
/// plan [`Plan::Protected`].
///
/// # Errors
/// When `ps` fails.
pub fn plan(ctx: &Ctx<'_>, seeds: &[(Proc, bool)], cwd: &BTreeMap<u32, PathBuf>) -> Result<Plan> {
    let table = ctx.sys.process_table()?;
    let by_pid = table_by_pid(&table);
    let guard = Guard::new(ctx, &by_pid);
    let mut protected = Vec::new();
    let mut targets: Vec<Target> = Vec::new();
    for (seed, wrote) in seeds {
        // Ended meanwhile.
        let Some(info) = by_pid.get(&seed.pid) else {
            continue;
        };
        if !guard.allows(info) {
            protected.push(seed.clone());
            continue;
        }
        let main = driver(info, &by_pid, &guard);
        let wrote = *wrote || DRIVERS.contains(&main.name());
        let holder = (seed.pid != main.pid).then(|| (seed.clone(), info.start.clone()));
        match targets.iter_mut().find(|t| t.proc.pid == main.pid) {
            Some(t) => {
                t.wrote |= wrote;
                t.holders.extend(holder);
            }
            None => targets.push(Target {
                proc: Proc {
                    pid: main.pid,
                    name: main.name().to_owned(),
                },
                folder: cwd.get(&main.pid).cloned(),
                wrote,
                start: main.start.clone(),
                holders: holder.into_iter().collect(),
            }),
        }
    }
    if protected.is_empty() {
        Ok(Plan::Stop(targets))
    } else {
        protected.sort();
        protected.dedup();
        Ok(Plan::Protected(protected))
    }
}

/// The build driver that runs `start`, or `start` itself.
fn driver<'a>(
    start: &'a ProcInfo,
    by_pid: &BTreeMap<u32, &'a ProcInfo>,
    guard: &Guard,
) -> &'a ProcInfo {
    let mut p = start;
    for _ in 0..64 {
        if DRIVERS.contains(&p.name()) {
            return p;
        }
        match by_pid.get(&p.ppid) {
            Some(parent) if guard.allows(parent) => p = parent,
            _ => break,
        }
    }
    start
}

/// The processes a stop follows: each with its start time.
#[derive(Debug, Default)]
struct Tracked(Vec<(Proc, String)>);

impl Tracked {
    /// Adds every process the tracked ones that run started, at any depth,
    /// that the guard allows: a build's compilers and scripts, which a
    /// signal to the build alone does not reach (`cargo` ends at SIGINT and
    /// leaves its build script running; Ctrl-C reaches it only because the
    /// terminal signals the whole process group).
    fn grow(&mut self, table: &[ProcInfo], guard: &Guard) {
        loop {
            let alive: Vec<u32> = self.alive(table).iter().map(|p| p.pid).collect();
            let new: Vec<(Proc, String)> = table
                .iter()
                .filter(|p| alive.contains(&p.ppid) && guard.allows(p))
                .filter(|p| !self.0.iter().any(|(t, s)| t.pid == p.pid && *s == p.start))
                .map(|p| {
                    let proc = Proc {
                        pid: p.pid,
                        name: p.name().to_owned(),
                    };
                    (proc, p.start.clone())
                })
                .collect();
            if new.is_empty() {
                return;
            }
            self.0.extend(new);
        }
    }

    /// The tracked processes still running: same pid, same start.
    fn alive(&self, table: &[ProcInfo]) -> Vec<Proc> {
        self.0
            .iter()
            .filter(|(p, start)| table.iter().any(|t| t.pid == p.pid && t.start == *start))
            .map(|(p, _)| p.clone())
            .collect()
    }
}

/// Stops `targets` as a Ctrl-C stops a build, and returns every process it
/// followed.
///
/// Each target goes with the processes it started and the holders it was
/// chosen for: SIGINT first, then SIGTERM, then SIGKILL, each with
/// [`GRACE`] to work, while any of them runs. Only these processes are
/// signalled, and only while they are the same ones (pid and start time).
///
/// # Errors
/// When `ps` fails.
pub fn stop(ctx: &Ctx<'_>, targets: &[Target]) -> Result<Vec<Proc>> {
    let mut tracked = Tracked(
        targets
            .iter()
            .flat_map(|t| {
                std::iter::once((t.proc.clone(), t.start.clone())).chain(t.holders.clone())
            })
            .collect(),
    );
    for signal in [Signal::Int, Signal::Term, Signal::Kill] {
        let table = ctx.sys.process_table()?;
        let guard = Guard::new(ctx, &table_by_pid(&table));
        tracked.grow(&table, &guard);
        let sent = tracked.alive(&table);
        if sent.is_empty() {
            break;
        }
        for p in &sent {
            if let Err(e) = ctx.sys.signal(p.pid, signal) {
                ctx.log(&format!(
                    "could not send SIG{} to {} ({}): {e}",
                    signal.as_str(),
                    p.name,
                    p.pid
                ));
            }
        }
        ctx.log(&format!(
            "eject --force sent SIG{} to {}",
            signal.as_str(),
            describe_procs(&sent)
        ));
        let deadline = ctx.sys.now() + GRACE;
        loop {
            let table = ctx.sys.process_table()?;
            // A process started just before its parent ended is caught
            // here, while the parent can still be told.
            tracked.grow(&table, &guard);
            if tracked.alive(&table).is_empty() || ctx.sys.now() >= deadline {
                break;
            }
            ctx.sys.sleep(POLL);
        }
    }
    Ok(tracked.0.into_iter().map(|(p, _)| p).collect())
}

#[cfg(test)]
mod tests;
