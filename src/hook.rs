//! `dev-cache hook`: the agent hook Agent Watch installs for dev-cache (its
//! ADR 0060).
//!
//! Claude Code runs it after a failed `Bash` call (`PostToolUseFailure`) and
//! when a person sends a message (`UserPromptSubmit`); Codex after every
//! `Bash` call (`PostToolUse`) and on `UserPromptSubmit`. It reads the hook's
//! JSON on stdin and dev-cache's event file, and once per event in each agent
//! context it adds a note to the agent's context: the errors of commands
//! that ran then come from the cache disk, so rerun them and fix nothing.
//! Otherwise it prints nothing.
//!
//! It never fails the agent: whatever happens it exits 0, and it gives up,
//! silent, after [`DEADLINE`]. It reads nothing on the volume or behind
//! `~/dev-cache`, takes no dev-cache lock and starts no program but `date`,
//! and that only when it speaks.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write as _};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::app::Ctx;
use crate::events::{self, Events, Kind};
use crate::fs::{Fs, RealFs};
use crate::json::Json;
use crate::paths::Paths;
use crate::state::State;
use crate::switch::Crossed;
use crate::sys::RealSys;

/// The command's word.
pub const ARG: &str = "hook";

/// How long the hook works before it gives up, silent: Agent Watch declares
/// 5 s, and the process must also start and end within them.
pub const DEADLINE: Duration = Duration::from_secs(4);

/// The longest input read. Codex's `PostToolUse` carries the command's
/// whole output; a larger input is not read, and the hook stays silent.
const MAX_INPUT: u64 = 64 << 20;

/// The events whose JSON answer may carry `additionalContext`.
const EVENTS: [&str; 3] = ["UserPromptSubmit", "PostToolUse", "PostToolUseFailure"];

/// How long before a context's first call an event still counts for it,
/// in seconds: an hour covers a command that failed before the hook first
/// ran in that context, and keeps a new session from hearing of an old
/// detach.
const GRACE: i64 = 3600;

/// How long a context's record lives without a write.
const KEEP: Duration = Duration::from_hours(14 * 24);

/// How long a call waits for another call of the hook to finish its
/// record.
const LOCK_WAIT: Duration = Duration::from_secs(1);

/// The record's format.
const VERSION: i64 = 1;

/// How many told events a record keeps.
const TOLD: usize = 50;

/// How many processes a note names.
const NAMED: usize = 5;

/// The longest note, in bytes: Claude Code keeps 10,000 characters of
/// context from a hook, Codex about 2,500 tokens.
const MAX_NOTE: usize = 4000;

/// Runs the hook as a process: the hook's JSON on stdin, at most one line
/// on stdout, exit 0 whatever happens.
#[must_use]
pub fn main() -> ExitCode {
    // A panic is no error for the agent: silent, like every other.
    std::panic::set_hook(Box::new(|_| {}));
    let line = within(DEADLINE, || {
        let input = read_input(&mut std::io::stdin().lock())?;
        // The agent's environment: only HOME matters, and no volume is
        // looked for.
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        if !home.is_absolute() {
            return None;
        }
        let sys = RealSys::default();
        let ctx = Ctx {
            paths: Paths::new(home, PathBuf::from("/Volumes"), String::new()),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::new(),
        };
        respond(&ctx, &input)
    });
    if let Some(line) = line {
        let mut out = std::io::stdout().lock();
        // A closed output is the agent's business.
        let _ = out
            .write_all(line.as_bytes())
            .and_then(|()| out.write_all(b"\n"))
            .and_then(|()| out.flush());
    }
    ExitCode::SUCCESS
}

/// Runs `work` on a thread of its own and waits for it at most `deadline`.
///
/// A read of stdin that never ends, or a file that does not answer, leaves
/// the hook silent rather than late. A panic counts as nothing to say.
pub fn within<F>(deadline: Duration, work: F) -> Option<String>
where
    F: FnOnce() -> Option<String> + Send + 'static,
{
    let (tx, rx) = mpsc::sync_channel(1);
    thread::Builder::new()
        .name("hook".to_owned())
        .spawn(move || {
            let said = std::panic::catch_unwind(std::panic::AssertUnwindSafe(work))
                .ok()
                .flatten();
            let _ = tx.send(said);
        })
        .ok()?;
    rx.recv_timeout(deadline).ok().flatten()
}

/// The whole input, or `None` when it cannot be read or is larger than
/// 64 MiB.
pub fn read_input(input: &mut dyn Read) -> Option<Vec<u8>> {
    let mut data = Vec::new();
    input.take(MAX_INPUT + 1).read_to_end(&mut data).ok()?;
    (u64::try_from(data.len()).ok()? <= MAX_INPUT).then_some(data)
}

/// The line the hook prints for `input`, the hook's JSON, or `None` for
/// silence: for a malformed input, an event it does not answer, nothing new
/// to tell, or a record it cannot write.
#[must_use]
pub fn respond(ctx: &Ctx<'_>, input: &[u8]) -> Option<String> {
    let call = Call::parse(input)?;
    // Not set up (or removed): nothing to tell, and nothing is made.
    let dir = ctx.paths.state_dir();
    if !ctx.fs.symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
        return None;
    }
    let found = found(&Events::load(ctx.fs, &ctx.paths));
    let records = dir.join("hook");
    let file = records.join(record_name(&call.session, call.agent.as_deref()));
    // Most calls end here: a record, and nothing new for it. No lock, no
    // write, no program.
    if let Some(r) = Record::read(ctx.fs, &file)
        && r.due(&found).is_empty()
    {
        return None;
    }
    ctx.fs.create_dir_all(&records).ok()?;
    let _lock = Lock::take(&records.join(".lock"), LOCK_WAIT)?;
    let now = events::secs(ctx.sys.now());
    let old = Record::read(ctx.fs, &file);
    let made = old.is_none();
    let mut record = old.unwrap_or_else(|| Record {
        since: now - GRACE,
        told: Vec::new(),
    });
    let due: Vec<Found> = record.due(&found).into_iter().cloned().collect();
    // The text first: once the events are recorded as told, a kill before
    // the print would lose the note.
    let note = (!due.is_empty()).then(|| note(ctx, &due, now, call.cwd.as_deref()));
    record.told.extend(due.iter().map(|f| f.key.clone()));
    let extra = record.told.len().saturating_sub(TOLD);
    record.told.drain(..extra);
    // Unrecorded, a note would come again at each call: better none.
    ctx.fs
        .write_atomic(&file, record.to_json(&call).to_line().as_bytes())
        .ok()?;
    if made {
        prune(ctx.fs, &records, ctx.sys.now());
    }
    let note = note?;
    Some(
        Json::obj([(
            "hookSpecificOutput",
            Json::obj([
                ("hookEventName", Json::str(call.event)),
                ("additionalContext", Json::str(note)),
            ]),
        )])
        .to_line(),
    )
}

/// What the hook's input says that the hook needs.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Call {
    /// `hook_event_name`, one of [`EVENTS`].
    event: String,
    /// `session_id`.
    session: String,
    /// `agent_id`: Claude Code sets it for a call made in a subagent,
    /// which keeps its own context, under its parent's session.
    agent: Option<String>,
    /// `cwd`, the session's folder.
    cwd: Option<PathBuf>,
}

impl Call {
    fn parse(input: &[u8]) -> Option<Self> {
        let json = Json::parse(std::str::from_utf8(input).ok()?).ok()?;
        let text = |key: &str| {
            json.get(key)
                .and_then(Json::as_str)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let event = text("hook_event_name").filter(|e| EVENTS.contains(&e.as_str()))?;
        Some(Self {
            event,
            session: text("session_id")?,
            agent: text("agent_id"),
            cwd: text("cwd").map(PathBuf::from).filter(|p| p.is_absolute()),
        })
    }
}

/// The record's file name for a context: a hash, since the ids are the
/// agents' and may hold anything.
fn record_name(session: &str, agent: Option<&str>) -> String {
    // FNV-1a, 64 bits: stable across releases, unlike the standard
    // library's hasher.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let bytes = session.bytes().chain(
        agent
            .into_iter()
            .flat_map(|a| std::iter::once(0).chain(a.bytes())),
    );
    for b in bytes {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}.json")
}

/// What one agent context has been told.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Record {
    /// Events from this time on count, in seconds since 1970.
    since: i64,
    /// The keys of the events told, oldest first.
    told: Vec<String>,
}

impl Record {
    /// The record at `file`; `None` when there is none or it cannot be
    /// read, which starts it again.
    fn read(fs: &dyn Fs, file: &Path) -> Option<Self> {
        let json = Json::parse(&fs.read_to_string(file).ok()?).ok()?;
        if json.get("version")?.as_i64()? != VERSION {
            return None;
        }
        Some(Self {
            since: json.get("since")?.as_i64()?,
            told: json
                .get("told")?
                .as_array()?
                .iter()
                .map(|k| k.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
        })
    }

    fn to_json(&self, call: &Call) -> Json {
        Json::obj([
            ("version", Json::Int(VERSION)),
            ("session_id", Json::str(call.session.clone())),
            ("agent_id", Json::opt_str(call.agent.clone())),
            ("since", Json::Int(self.since)),
            (
                "told",
                Json::Arr(self.told.iter().map(|k| Json::str(k.clone())).collect()),
            ),
        ])
    }

    /// The events of `found` that this context is owed, oldest first.
    fn due<'a>(&self, found: &'a [Found]) -> Vec<&'a Found> {
        found
            .iter()
            .filter(|f| f.at >= self.since && !self.told.contains(&f.key))
            .collect()
    }
}

/// An event the hook tells of.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Found {
    /// What tells it apart from every other: its kind and time; for what
    /// was stopped, its first process and how many there are.
    key: String,
    /// When, in seconds since 1970.
    at: i64,
    /// What happened.
    what: What,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum What {
    /// The volume went away without eject while `~/dev-cache` pointed to
    /// it, and maybe came back before a run noticed; when a run last found
    /// it in use, if the record says.
    Detached(Option<i64>),
    /// The volume did not answer in time, and the link left it.
    Hung,
    /// A forced eject or a forced switch, the record does not say which,
    /// signalled these processes to stop: name, pid and folder.
    Stopped(Vec<(String, i64, Option<PathBuf>)>),
    /// The Go commands a flip onto the volume crossed.
    Crossed(Crossed),
}

/// What the event file has to tell, oldest first.
fn found(ev: &Events) -> Vec<Found> {
    let mut found = Vec::new();
    let mut add = |at: i64, key: String, what: What| {
        if !found.iter().any(|f: &Found| f.key == key) {
            found.push(Found { key, at, what });
        }
    };
    // Every detach recorded is one the link was on the volume for. The
    // latest is kept apart from the events, which roll over.
    if let Some(u) = &ev.unclean {
        add(
            u.noticed_at,
            format!("detached:{}", u.noticed_at),
            What::Detached(u.seen_at),
        );
    }
    for e in &ev.events {
        match e.kind {
            Kind::Detached => add(e.at, format!("detached:{}", e.at), What::Detached(None)),
            // A hang tells only when the link left the volume for it, which
            // only the latest hang keeps.
            Kind::Hung
                if ev
                    .last_hang
                    .is_some_and(|h| h.since == e.at && h.left_volume) =>
            {
                add(e.at, format!("hung:{}", e.at), What::Hung);
            }
            _ => {}
        }
    }
    if let Some(s) = &ev.stopped
        && let Some(at) = s.get("at").and_then(Json::as_i64)
    {
        let listed = s
            .get("processes")
            .and_then(Json::as_array)
            .unwrap_or_default();
        let procs: Vec<_> = listed
            .iter()
            .filter_map(|p| {
                Some((
                    p.get("name")?.as_str()?.to_owned(),
                    p.get("pid")?.as_i64()?,
                    p.get("folder").and_then(Json::as_str).map(PathBuf::from),
                ))
            })
            .collect();
        // The same stop is recorded once its first signals went out and
        // again at the end, with another time, and its list only grows: it
        // is told again only when it names more.
        if let Some((_, pid, _)) = procs.first() {
            let started = listed
                .first()
                .and_then(|p| p.get("started_at"))
                .and_then(Json::as_i64)
                .unwrap_or(at);
            let key = format!("stopped:{pid}:{started}:{}", procs.len());
            add(at, key, What::Stopped(procs));
        }
    }
    if let Some(c) = ev.crossed.as_ref().and_then(Crossed::from_json)
        && c.tells()
    {
        add(c.at, format!("crossed:{}", c.at), What::Crossed(c));
    }
    found.sort_by_key(|f| f.at);
    found
}

/// The note for `due`, one paragraph per event, cut at [`MAX_NOTE`].
fn note(ctx: &Ctx<'_>, due: &[Found], now: i64, cwd: Option<&Path>) -> String {
    let disk = State::load(ctx.fs, &ctx.paths).ok().flatten().map_or_else(
        || "the cache disk".to_owned(),
        |s| format!("the cache disk {}", s.volume_name),
    );
    let home = ctx.paths.home();
    let mut text = due
        .iter()
        .map(|f| {
            let when = when(ctx, f.at, now);
            // Runs come a minute apart; with the service stopped, or the
            // Mac asleep, the disk may have gone hours before one noticed.
            if let What::Detached(Some(seen)) = f.what
                && f.at - seen > SEEN_LONG_AGO
            {
                let seen = self::when(ctx, seen, now);
                return format!(
                    "dev-cache: {disk} was detached without eject: dev-cache last found it in use \
                     {seen} and noticed the detach {when}. If a command of yours failed in between, \
                     with errors such as {ERRORS}, that is the likely cause: rerun it, fix \
                     nothing."
                );
            }
            paragraph(&f.what, &disk, &when, home, cwd)
        })
        .collect::<Vec<_>>()
        .join("\n");
    if text.len() > MAX_NOTE {
        let mut cut = MAX_NOTE;
        while !text.is_char_boundary(cut) {
            cut -= 1;
        }
        text.truncate(cut);
        text.push('…');
    }
    text
}

/// "at 14:02:11 (8 min ago)", or only how long ago without a clock.
fn when(ctx: &Ctx<'_>, at: i64, now: i64) -> String {
    let secs = (now - at).max(0);
    let ago = match secs {
        0..60 => "just now".to_owned(),
        60..7200 => format!("{} min ago", secs / 60),
        7200..172_800 => format!("{} h ago", secs / 3600),
        _ => format!("{} days ago", secs / 86_400),
    };
    ctx.sys
        .local_clock(at)
        .map_or_else(|| ago.clone(), |clock| format!("at {clock} ({ago})"))
}

/// How long after the last look at the volume in use a detach is told with
/// both times, in seconds: longer than two of the LaunchAgent's runs apart.
const SEEN_LONG_AGO: i64 = 180;

/// What the errors look like, for every note.
const ERRORS: &str = "SIGBUS, `package … is not in std`, build-cache errors or files missing \
                      under ~/dev-cache";

fn paragraph(what: &What, disk: &str, when: &str, home: &Path, cwd: Option<&Path>) -> String {
    match what {
        // Noticed, not detached: a disk attached again between two runs is
        // told by the next one, and then the link never left it.
        What::Detached(_) => format!(
            "dev-cache: {disk} was detached without eject; dev-cache noticed it {when}. If a \
             command of yours failed around then, with errors such as {ERRORS}, that is the \
             cause: rerun it, fix nothing."
        ),
        What::Hung => format!(
            "dev-cache: {disk} did not answer in time {when}, so dev-cache moved ~/dev-cache to \
             a local folder under the commands then running. If one of yours hung or failed \
             then, with errors such as {ERRORS}, that is the cause: rerun it, fix nothing."
        ),
        What::Stopped(procs) => {
            let ours = cwd.is_some_and(|cwd| {
                procs
                    .iter()
                    .any(|(_, _, f)| f.as_deref().is_some_and(|f| f.starts_with(cwd)))
            });
            let list = named(procs.iter().map(|(name, pid, folder)| {
                folder.as_deref().map_or_else(
                    || format!("{name} ({pid})"),
                    |f| format!("{name} ({pid}) in {}", tilde(f, home)),
                )
            }));
            let yours = if ours {
                "One ran in this session's folder: if it was yours, that is why it ended; rerun \
                 it, fix nothing."
            } else {
                "If a command of yours was among them, that is why it ended: rerun it, fix \
                 nothing."
            };
            format!(
                "dev-cache: a forced eject of {disk} or a forced switch onto it, recorded {when}, \
                 signalled these processes to stop: {list}. {yours}"
            )
        }
        What::Crossed(c) => {
            // `left_at`: the link left the volume earlier in the same run, and
            // the commands ran across either move.
            let (lead, ran) = if c.left_at.is_some() {
                (
                    format!("dev-cache: ~/dev-cache left {disk} and moved back onto it {when}"),
                    "while the link moved",
                )
            } else {
                (
                    format!("dev-cache: ~/dev-cache moved onto {disk} {when}"),
                    "then",
                )
            };
            if c.unknown.is_some() {
                format!(
                    "{lead}; dev-cache could not list the Go commands running then. If a Go \
                     command of yours failed {ran}, with errors such as {ERRORS}, rerun it, fix \
                     nothing."
                )
            } else {
                let list = named(c.ran.iter().map(|p| format!("{} ({})", p.name(), p.pid)));
                format!(
                    "{lead} while these Go commands ran: {list}. If one of yours failed {ran}, \
                     with errors such as {ERRORS}, rerun it, fix nothing."
                )
            }
        }
    }
}

/// At most [`NAMED`] of `items`, the rest counted.
fn named(items: impl ExactSizeIterator<Item = String>) -> String {
    let count = items.len();
    let mut list: Vec<String> = items.take(NAMED).collect();
    if count > NAMED {
        list.push(format!("and {} more", count - NAMED));
    }
    list.join(", ")
}

/// `path` with the home folder written `~`.
fn tilde(path: &Path, home: &Path) -> String {
    path.strip_prefix(home).map_or_else(
        |_| path.display().to_string(),
        |rest| {
            if rest.as_os_str().is_empty() {
                "~".to_owned()
            } else {
                format!("~/{}", rest.display())
            }
        },
    )
}

/// Removes the records of contexts not written for [`KEEP`]. A record
/// removed for a context that comes back starts again from that call.
fn prune(fs: &dyn Fs, records: &Path, now: std::time::SystemTime) {
    let Ok(entries) = fs.read_dir(records) else {
        return;
    };
    for path in entries {
        if path.extension().is_none_or(|e| e != "json") {
            continue;
        }
        let old = fs
            .symlink_metadata(&path)
            .and_then(|m| m.modified())
            .is_ok_and(|t| now.duration_since(t).is_ok_and(|age| age > KEEP));
        if old {
            let _ = fs.remove_file(&path);
        }
    }
}

/// The hook's own lock over its records: concurrent calls of one context
/// (Claude Code runs the hooks of parallel failed calls at once) must not
/// both tell an event. It is never dev-cache's command lock, which an
/// eject holds for minutes.
struct Lock(File);

impl Lock {
    /// Takes the lock at `file`, waiting at most `wait`.
    fn take(file: &Path, wait: Duration) -> Option<Self> {
        let f = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(file)
            .ok()?;
        let start = Instant::now();
        loop {
            match f.try_lock() {
                Ok(()) => return Some(Self(f)),
                Err(std::fs::TryLockError::WouldBlock) if start.elapsed() < wait => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for Lock {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}

#[cfg(test)]
mod tests;
