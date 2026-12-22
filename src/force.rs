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
use crate::sys::{Hold, Holders, Proc, ProcInfo, Signal};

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
    /// When it started, in seconds since 1970: with the pid, what a later
    /// confirmation can name it by.
    pub started_at: i64,
    /// Its working folder (the project it works for), when known.
    pub folder: Option<PathBuf>,
    /// Whether it wrote to the volume, or runs a build that may have: the
    /// volume then keeps its dirty flag.
    pub wrote: bool,
    /// The holders it was chosen for, other than itself, with their start:
    /// each is signalled itself if it outlives the target.
    holders: Vec<(Proc, i64)>,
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
            ("started_at", Json::Int(self.started_at)),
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

/// How a process holds the volume, in the words of Agent Watch's adapter
/// contract.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A file open for writing.
    Write,
    /// A file open for reading.
    Read,
    /// A file mapped into memory, the program among them.
    Mapped,
    /// Only its working folder.
    Cwd,
    /// A build that holds eject by running (see [`crate::switch::wait_for_builds`]).
    Running,
}

impl Mode {
    /// The contract's name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Read => "read",
            Self::Mapped => "mapped",
            Self::Cwd => "cwd",
            Self::Running => "running",
        }
    }

    const fn words(self) -> &'static str {
        match self {
            Self::Write => "writing",
            Self::Read => "reading",
            Self::Mapped => "with a file mapped",
            Self::Cwd => "working in it",
            Self::Running => "building",
        }
    }

    pub(crate) const fn of(hold: Hold) -> Self {
        match hold {
            Hold::Write => Self::Write,
            Hold::Mapped => Self::Mapped,
            Hold::Read => Self::Read,
            Hold::Cwd => Self::Cwd,
        }
    }
}

/// A process that holds the volume, with the fields of a holder in Agent
/// Watch's adapter contract, and its working folder for people.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holding {
    /// The process.
    pub proc: Proc,
    /// When it started, in whole seconds since 1970.
    pub started_at: i64,
    /// How it holds the volume.
    pub mode: Mode,
    /// What it holds; none for a running build.
    pub path: Option<PathBuf>,
    /// Whether `eject --force` stops it once the list is confirmed. A
    /// process only working in the volume is left running, and the volume
    /// unmounted under it, unless it runs a build that holds files there
    /// or runs under a process that is stopped, which the stop follows.
    pub stoppable: bool,
    /// Its working folder (the project it works for), when known.
    pub folder: Option<PathBuf>,
    /// What it is stopped through, when not itself: the nearest `cargo`
    /// or `go` above it, or a process above it that is stopped.
    pub started_by: Option<Proc>,
    /// For a build driver listed only because it is stopped for others:
    /// those it started.
    pub started: Vec<Proc>,
}

impl Holding {
    /// The contract's form: `pid`, `started_at`, `name`, `mode`, `path`,
    /// `stoppable`; with dev-cache's `started_by` (`pid` and `name`, or
    /// null) and `started` (a list of those).
    #[must_use]
    pub fn to_json(&self) -> Json {
        let proc = |p: &Proc| {
            Json::obj([
                ("pid", Json::Int(i64::from(p.pid))),
                ("name", Json::str(p.name.clone())),
            ])
        };
        Json::obj([
            ("pid", Json::Int(i64::from(self.proc.pid))),
            ("started_at", Json::Int(self.started_at)),
            ("name", Json::str(self.proc.name.clone())),
            ("mode", Json::str(self.mode.as_str())),
            (
                "path",
                Json::opt_str(self.path.as_ref().map(|p| p.display().to_string())),
            ),
            ("stoppable", Json::Bool(self.stoppable)),
            (
                "started_by",
                self.started_by.as_ref().map_or(Json::Null, proc),
            ),
            (
                "started",
                Json::Arr(self.started.iter().map(proc).collect()),
            ),
        ])
    }

    /// One line for a person: name, pid, how it holds the volume (or whom
    /// it started), who started it, folder. A driver stopped for what it
    /// started does not read as holding the volume itself.
    #[must_use]
    pub fn line(&self) -> String {
        let name = |p: &Proc| format!("{} ({})", p.name, p.pid);
        let mut line = if self.started.is_empty() {
            format!("{} {}", name(&self.proc), self.mode.words())
        } else {
            let started: Vec<String> = self.started.iter().map(name).collect();
            format!("{}, which started {}", name(&self.proc), started.join(", "))
        };
        if let Some(by) = &self.started_by {
            let _ = write!(line, ", started by {}", name(by));
        }
        if let Some(folder) = &self.folder {
            let _ = write!(line, ", in {}", folder.display());
        }
        line
    }
}

/// Holdings as JSON.
#[must_use]
pub fn holdings_json(holdings: &[Holding]) -> Json {
    Json::Arr(holdings.iter().map(Holding::to_json).collect())
}

/// Who holds the volume, and what `eject --force` would stop.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Survey {
    /// Every holder, the build drivers to stop among them.
    pub holders: Vec<Holding>,
    /// What a stop signals.
    targets: Vec<Target>,
}

impl Survey {
    /// The holders `eject --force` does not stop that keep the volume
    /// busy: they keep it from stopping any.
    #[must_use]
    pub fn protected(&self) -> Vec<Proc> {
        self.holders
            .iter()
            .filter(|h| !h.stoppable && h.mode != Mode::Cwd)
            .map(|h| h.proc.clone())
            .collect()
    }

    /// What a stop signals.
    #[must_use]
    pub fn targets(&self) -> &[Target] {
        &self.targets
    }
}

/// Who must never be signalled: this process and what started it, another
/// user's processes, the system's (a program under `/System`,
/// `/usr/libexec`, `/usr/sbin`, `/sbin` or `/Library/Apple`, or pid 1), and
/// any other dev-cache. Run as root, it lets nothing through.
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
            // Under root (`sudo`), every process would be its own user's:
            // nothing is signalled then.
            uid: by_pid.get(&me).map(|p| p.uid).filter(|&uid| uid != 0),
        }
    }

    /// Whether `p` may be signalled. When the own user cannot be told, or
    /// is root, nothing may.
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

/// Lists who holds the volume: `running`, the builds eject waits for,
/// then what `holders` found, one entry per process.
///
/// `table` is from a `ps` run before the `lsof` run that found `holders`:
/// a process not in it (one that started after it, or ended before it) is
/// left out, and a pid reused in between keeps the start of the process
/// `ps` saw, so the newcomer is never signalled.
///
/// What a stop would signal: a holder run by a build through the build's
/// driver (`cargo`, `go`), the nearest such program above it short of the
/// processes [`stop`] never signals; such a driver that holds nothing
/// itself is listed as a running build. A holder that is never signalled,
/// or one that only works in the volume, is not stoppable, unless it is
/// such a driver or runs under a process that is stopped.
#[must_use]
pub fn survey(ctx: &Ctx<'_>, table: &[ProcInfo], holders: &Holders, running: &[Proc]) -> Survey {
    let by_pid = table_by_pid(table);
    let guard = Guard::new(ctx, &by_pid);
    let found = running.iter().map(|p| (p, Mode::Running, None)).chain(
        holders
            .list
            .iter()
            .map(|h| (&h.proc, Mode::of(h.hold), Some(h.path.clone()))),
    );
    let mut survey = Survey::default();
    for (proc, mode, path) in found {
        let Some(info) = by_pid.get(&proc.pid) else {
            continue;
        };
        if survey.holders.iter().any(|h| h.proc.pid == proc.pid) {
            continue;
        }
        let stoppable = mode != Mode::Cwd && guard.allows(info);
        survey.holders.push(Holding {
            proc: proc.clone(),
            started_at: info.started_at,
            mode,
            path,
            stoppable,
            folder: holders.cwd.get(&proc.pid).cloned(),
            started_by: None,
            started: Vec::new(),
        });
        if !stoppable {
            continue;
        }
        let main = driver(info, &by_pid, &guard);
        if main.pid != proc.pid
            && let Some(h) = survey.holders.last_mut()
        {
            h.started_by = Some(Proc {
                pid: main.pid,
                name: main.name().to_owned(),
            });
        }
        let wrote = matches!(mode, Mode::Write | Mode::Running) || DRIVERS.contains(&main.name());
        let holder = (proc.pid != main.pid).then(|| (proc.clone(), info.started_at));
        match survey.targets.iter_mut().find(|t| t.proc.pid == main.pid) {
            Some(t) => {
                t.wrote |= wrote;
                t.holders.extend(holder);
            }
            None => survey.targets.push(Target {
                proc: Proc {
                    pid: main.pid,
                    name: main.name().to_owned(),
                },
                started_at: main.started_at,
                folder: holders.cwd.get(&main.pid).cloned(),
                wrote,
                holders: holder.into_iter().collect(),
            }),
        }
    }
    // Every process a stop signals by name is on the list confirmed, as
    // one it stops: a driver working in the volume included.
    for t in &survey.targets {
        if let Some(h) = survey.holders.iter_mut().find(|h| h.proc.pid == t.proc.pid) {
            h.stoppable = true;
        } else {
            survey.holders.push(Holding {
                proc: t.proc.clone(),
                started_at: t.started_at,
                mode: Mode::Running,
                path: None,
                stoppable: true,
                folder: t.folder.clone(),
                started_by: None,
                started: t.holders.iter().map(|(p, _)| p.clone()).collect(),
            });
        }
    }
    list_followed(&mut survey, &by_pid, &guard);
    survey
}

/// A stop follows what the processes it signals started, at any depth the
/// guard allows (see `Tracked::grow`): a holder among those that only
/// works in the volume is stopped too, and is listed so, through them.
fn list_followed(survey: &mut Survey, by_pid: &BTreeMap<u32, &ProcInfo>, guard: &Guard) {
    let through: BTreeMap<u32, Proc> = survey
        .targets
        .iter()
        .flat_map(|t| {
            std::iter::once(t.proc.pid)
                .chain(t.holders.iter().map(|(p, _)| p.pid))
                .map(move |pid| (pid, t.proc.clone()))
        })
        .collect();
    for h in survey.holders.iter_mut().filter(|h| !h.stoppable) {
        let Some(info) = by_pid.get(&h.proc.pid).filter(|i| guard.allows(i)) else {
            continue;
        };
        let mut at = info.ppid;
        for _ in 0..64 {
            if let Some(by) = through.get(&at) {
                h.stoppable = true;
                h.started_by.get_or_insert_with(|| by.clone());
                break;
            }
            match by_pid.get(&at) {
                Some(p) if guard.allows(p) => at = p.ppid,
                _ => break,
            }
        }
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
struct Tracked(Vec<(Proc, i64)>);

impl Tracked {
    /// Adds every process the tracked ones that run started, at any depth,
    /// that the guard allows: a build's compilers and scripts, which a
    /// signal to the build alone does not reach (`cargo` ends at SIGINT and
    /// leaves its build script running; Ctrl-C reaches it only because the
    /// terminal signals the whole process group).
    fn grow(&mut self, table: &[ProcInfo], guard: &Guard) {
        loop {
            let alive: Vec<u32> = self.alive(table).iter().map(|p| p.pid).collect();
            let new: Vec<(Proc, i64)> = table
                .iter()
                .filter(|p| alive.contains(&p.ppid) && guard.allows(p))
                .filter(|p| {
                    !self
                        .0
                        .iter()
                        .any(|(t, s)| t.pid == p.pid && *s == p.started_at)
                })
                .map(|p| {
                    let proc = Proc {
                        pid: p.pid,
                        name: p.name().to_owned(),
                    };
                    (proc, p.started_at)
                })
                .collect();
            if new.is_empty() {
                return;
            }
            self.0.extend(new);
        }
    }

    /// [`Tracked::alive`], each with its start.
    fn alive_since(&self, table: &[ProcInfo]) -> Vec<(Proc, i64)> {
        self.0
            .iter()
            .filter(|(p, start)| {
                table
                    .iter()
                    .any(|t| t.pid == p.pid && t.started_at == *start)
            })
            .cloned()
            .collect()
    }

    /// The tracked processes still running: same pid, same start.
    fn alive(&self, table: &[ProcInfo]) -> Vec<Proc> {
        self.0
            .iter()
            .filter(|(p, start)| {
                table
                    .iter()
                    .any(|t| t.pid == p.pid && t.started_at == *start)
            })
            .map(|(p, _)| p.clone())
            .collect()
    }
}

/// What [`stop`] did.
#[derive(Debug)]
pub struct Stopped {
    /// Every process it followed: the targets, their holders, and what
    /// they started.
    pub followed: Vec<Proc>,
    /// Whether a signal went out.
    pub signalled: bool,
    /// Why it ended early (`ps` failing); what it did before stays above.
    pub error: Option<crate::error::Error>,
}

/// Stops `targets` as a Ctrl-C stops a build.
///
/// Each target goes with the processes it started and the holders it was
/// chosen for: SIGINT first, then SIGTERM, then SIGKILL, each with
/// [`GRACE`] to work, while any of them runs. Only these processes are
/// signalled, and only while they are the same ones (pid and start time).
/// When `ps` fails, it ends there, and says what it signalled before.
/// `by`, the command that stops them, names it in the log. `signalled` is
/// called once, as soon as the first round's signals went out, before the
/// [`GRACE`] that follows: what is stopped can be recorded then, not after
/// a ladder up to three graces long that a kill may cut short.
#[must_use]
pub fn stop(ctx: &Ctx<'_>, targets: &[Target], by: &str, signalled: &dyn Fn()) -> Stopped {
    let mut tracked = Tracked(
        targets
            .iter()
            .flat_map(|t| std::iter::once((t.proc.clone(), t.started_at)).chain(t.holders.clone()))
            .collect(),
    );
    let mut sent = false;
    let error = ladder(ctx, &mut tracked, &mut sent, by, signalled).err();
    Stopped {
        followed: tracked.0.into_iter().map(|(p, _)| p).collect(),
        signalled: sent,
        error,
    }
}

fn ladder(
    ctx: &Ctx<'_>,
    tracked: &mut Tracked,
    signalled: &mut bool,
    by: &str,
    first: &dyn Fn(),
) -> Result<()> {
    for signal in [Signal::Int, Signal::Term, Signal::Kill] {
        let table = ctx.sys.process_table()?;
        let guard = Guard::new(ctx, &table_by_pid(&table));
        tracked.grow(&table, &guard);
        let sent = tracked.alive_since(&table);
        if sent.is_empty() {
            break;
        }
        // The confirmation and process survey can both take time.
        if ctx.sys.cancelled() {
            ctx.log(&format!("{by} was cancelled; it signals no further"));
            break;
        }
        let mut told = Vec::new();
        let mut failed = None;
        let before = *signalled;
        for (p, start) in sent {
            // The snapshot is older than this signal by the survey and the
            // signals before it: a pid freed and taken since is another
            // process. Asked again right before, the window is one `ps`
            // long; macOS has no call that signals a process by identity.
            // A `ps` that fails ends the stop, as a failed table does.
            let now = match ctx.sys.start_of(p.pid) {
                Ok(now) => now,
                Err(e) => {
                    failed = Some(e);
                    break;
                }
            };
            if now != Some(start) {
                ctx.log(&format!(
                    "{} ({}) ended before SIG{}; not signalled",
                    p.name,
                    p.pid,
                    signal.as_str()
                ));
                continue;
            }
            *signalled = true;
            match ctx.sys.signal(p.pid, signal) {
                Ok(()) => told.push(p),
                Err(e) => ctx.log(&format!(
                    "could not send SIG{} to {} ({}): {e}",
                    signal.as_str(),
                    p.name,
                    p.pid
                )),
            }
        }
        if !told.is_empty() {
            ctx.log(&format!(
                "{by} sent SIG{} to {}",
                signal.as_str(),
                describe_procs(&told)
            ));
        }
        if !before && *signalled {
            first();
        }
        if let Some(e) = failed {
            return Err(e);
        }
        let deadline = ctx.sys.now() + GRACE;
        loop {
            let table = ctx.sys.process_table()?;
            // A process started just before its parent ended is caught
            // here, while the parent can still be told.
            tracked.grow(&table, &guard);
            if tracked.alive(&table).is_empty() || ctx.sys.now() >= deadline || ctx.sys.cancelled()
            {
                break;
            }
            ctx.sys.sleep(POLL);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
