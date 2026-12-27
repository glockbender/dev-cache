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
use crate::sys::{RealSys, Sys};

mod input;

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

/// A record not written for this long is written again though nothing is
/// new, so that a session in use never looks abandoned (see [`KEEP`]).
const REFRESH: Duration = Duration::from_hours(24);

/// How long all the looks at the clock for one note may take: each starts
/// `date`, which takes most of a second on some Macs.
const CLOCKS: Duration = Duration::from_secs(1);

/// What must be left of [`DEADLINE`] for a record to be written: one
/// written as the hook gives up would say told of a note never printed.
const TO_WRITE: Duration = Duration::from_secs(1);

/// How many told events a record keeps, besides those the event file still
/// has.
const TOLD: usize = 50;

/// How many processes a note names.
const NAMED: usize = 5;

/// The longest process name and folder a note gives, in bytes.
const MAX_NAME: usize = 64;
const MAX_FOLDER: usize = 200;

/// The longest note, in bytes: Claude Code keeps 10,000 characters of
/// context from a hook, Codex about 2,500 tokens.
const MAX_NOTE: usize = 4000;

/// Runs the hook as a process: the hook's JSON on stdin, at most one line
/// on stdout, exit 0 whatever happens.
#[must_use]
pub fn main() -> ExitCode {
    let until = Instant::now() + DEADLINE;
    answer(move || {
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
        respond(&ctx, &input, until)
    })
}

/// Prints the line `work` gives, if any, and exits 0 whatever happens.
fn answer(work: impl FnOnce() -> Option<String> + Send + 'static) -> ExitCode {
    // A panic is no error for the agent: silent, like every other.
    std::panic::set_hook(Box::new(|_| {}));
    let line = within(DEADLINE, work);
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
/// to tell, or a record it cannot write well before `until`.
#[must_use]
pub fn respond(ctx: &Ctx<'_>, input: &[u8], until: Instant) -> Option<String> {
    let call = Call::parse(input)?;
    // Not set up (or uninstalled): nothing to tell, and nothing is made.
    if ctx.fs.symlink_metadata(&ctx.paths.state_file()).is_err() {
        return None;
    }
    let found = found(&Events::load(ctx.fs, &ctx.paths));
    let records = ctx.paths.state_dir().join("hook");
    let file = records.join(record_name(&call.session, call.agent.as_deref()));
    let now = events::secs(ctx.sys.now());
    // Most calls end here: a record, and nothing new for it. No lock, no
    // write, no program.
    if let Some(r) = Record::read(ctx.fs, &file)
        && r.due(&found).is_empty()
        && r.since <= now
        && age(ctx, &file).is_none_or(|age| age < REFRESH)
    {
        return None;
    }
    ctx.fs.create_dir_all(&records).ok()?;
    let _lock = Lock::take(&records.join(".lock"), LOCK_WAIT)?;
    let old = Record::read(ctx.fs, &file);
    let made = old.is_none();
    let mut record = old.unwrap_or_else(|| Record {
        since: now - GRACE,
        told: Vec::new(),
    });
    // The clock was ahead at the first call, and was set back since.
    if record.since > now {
        record.since = now - GRACE;
    }
    let due: Vec<Found> = record.due(&found).into_iter().cloned().collect();
    // The text first: once the events are recorded as told, a kill before
    // the print would lose the note.
    let note = (!due.is_empty()).then(|| note(ctx, &due, now, call.cwd.as_deref()));
    record.told.extend(due.iter().map(|f| f.key.clone()));
    // One still in the event file would be told again without its key.
    let mut extra = record.told.len().saturating_sub(TOLD);
    record.told.retain(|key| {
        let drop = extra > 0 && !found.iter().any(|f| f.key == *key);
        extra -= usize::from(drop);
        !drop
    });
    if until.saturating_duration_since(Instant::now()) < TO_WRITE {
        return None;
    }
    // Unrecorded, a note would come again at each call: better none.
    ctx.fs
        .write_atomic(&file, record.to_json(&call).to_line().as_bytes())
        .ok()?;
    if made {
        prune(ctx, &records);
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
        let keys = ["hook_event_name", "session_id", "agent_id", "cwd"];
        let [event, session, agent, cwd] =
            input::strings(input, keys)?.map(|text| text.filter(|s| !s.is_empty()));
        let event = event.filter(|e| EVENTS.contains(&e.as_str()))?;
        Some(Self {
            event,
            session: session?,
            agent,
            cwd: cwd.map(PathBuf::from).filter(|p| p.is_absolute()),
        })
    }
}

/// The record's file name for a context: a hash, since the ids are the
/// agents' and may hold anything.
fn record_name(session: &str, agent: Option<&str>) -> String {
    let bytes = session.bytes().chain(
        agent
            .into_iter()
            .flat_map(|a| std::iter::once(0).chain(a.bytes())),
    );
    format!("{:016x}.json", fnv(bytes))
}

/// FNV-1a, 64 bits: stable across releases, unlike the standard library's
/// hasher.
fn fnv(bytes: impl Iterator<Item = u8>) -> u64 {
    bytes.fold(0xcbf2_9ce4_8422_2325, |hash, b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0100_0000_01b3)
    })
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
    /// was stopped, every process in the list.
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
    /// The Go commands that ran when an eject took the link off the volume.
    /// Whether it then unmounted, the record does not say.
    Left(Crossed),
}

/// What the event file has to tell, oldest first.
fn found(ev: &Events) -> Vec<Found> {
    let mut found = Vec::new();
    let mut add = |at: i64, key: String, what: What| {
        if !found.iter().any(|f: &Found| f.key == key) {
            found.push(Found { key, at, what });
        }
    };
    // A volume that hung and was unplugged later is recorded as a detach
    // too, though the link had left it and only commands from before the
    // hang still used it: the hang is told instead, and speaks of those.
    // Seen in use after the hang, the link was back on it.
    let hung_first = |hung: i64, seen: Option<i64>| seen.is_none_or(|seen| seen <= hung);
    // The hang's event may have rolled over: for the latest detach, the
    // record of the latest hang tells as well.
    let after_last_hang = |at: i64, seen: Option<i64>| {
        ev.last_hang
            .is_some_and(|h| h.left_volume && h.since <= at && hung_first(h.since, seen))
    };
    let mut hung = None;
    for e in &ev.events {
        match e.kind {
            Kind::Attached => hung = None,
            Kind::Detached => {
                let latest = ev.unclean.filter(|u| u.noticed_at == e.at);
                let seen = latest.and_then(|u| u.seen_at);
                let excused = hung.take().is_some_and(|hung| hung_first(hung, seen))
                    || latest.is_some() && after_last_hang(e.at, seen);
                if !excused {
                    add(e.at, format!("detached:{}", e.at), What::Detached(seen));
                }
            }
            Kind::Hung => {
                // Only the latest hang keeps whether the link left the
                // volume for it; only then is it told.
                let left = ev
                    .last_hang
                    .filter(|h| h.since == e.at)
                    .map(|h| h.left_volume);
                if left == Some(true) {
                    add(e.at, format!("hung:{}", e.at), What::Hung);
                }
                hung = (left != Some(false)).then_some(e.at);
            }
            _ => {}
        }
    }
    // The latest detach is kept apart from the events, which roll over.
    if let Some(u) = &ev.unclean
        && !ev
            .events
            .iter()
            .any(|e| e.kind == Kind::Detached && e.at == u.noticed_at)
        && !after_last_hang(u.noticed_at, u.seen_at)
    {
        add(
            u.noticed_at,
            format!("detached:{}", u.noticed_at),
            What::Detached(u.seen_at),
        );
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
        if !procs.is_empty() {
            let number = |p: &Json, key| p.get(key).and_then(Json::as_i64).unwrap_or_default();
            let all: Vec<String> = listed
                .iter()
                .map(|p| format!("{}:{}", number(p, "pid"), number(p, "started_at")))
                .collect();
            let key = format!("stopped:{:016x}", fnv(all.join(";").bytes()));
            add(at, key, What::Stopped(procs));
        }
    }
    if let Some(c) = ev.crossed.as_ref().and_then(Crossed::from_json)
        && c.tells()
    {
        add(c.at, format!("crossed:{}", c.at), What::Crossed(c));
    }
    if let Some(c) = ev.crossed_off.as_ref().and_then(Crossed::from_json)
        && c.tells()
    {
        add(c.at, format!("left:{}", c.at), What::Left(c));
    }
    found.sort_by_key(|f| f.at);
    found
}

/// The note for `due`, one paragraph per event, oldest first; the oldest
/// are left out when all would take more than [`MAX_NOTE`].
fn note(ctx: &Ctx<'_>, due: &[Found], now: i64, cwd: Option<&Path>) -> String {
    let disk = State::load(ctx.fs, &ctx.paths).ok().flatten().map_or_else(
        || "the cache disk".to_owned(),
        |s| format!("the cache disk {}", quoted(&s.volume_name, MAX_NAME)),
    );
    let clock = Clock {
        sys: ctx.sys,
        until: Instant::now() + CLOCKS,
        now,
    };
    let mut paragraphs = Vec::new();
    let mut size = 0;
    for f in due.iter().rev() {
        let text = paragraph(f, &disk, &clock, cwd);
        size += text.len() + 1;
        if size > MAX_NOTE && !paragraphs.is_empty() {
            break;
        }
        paragraphs.push(text);
    }
    paragraphs.reverse();
    paragraphs.join("\n")
}

/// The Mac's clock, asked for at most [`CLOCKS`] in all.
struct Clock<'a> {
    sys: &'a dyn Sys,
    until: Instant,
    now: i64,
}

impl Clock<'_> {
    /// "at 14:02:11 (8 min ago)", or only how long ago once the clock has
    /// taken too long.
    fn when(&self, at: i64) -> String {
        let secs = (self.now - at).max(0);
        let ago = match secs {
            0..60 => "just now".to_owned(),
            60..7200 => format!("{} min ago", secs / 60),
            7200..172_800 => format!("{} h ago", secs / 3600),
            _ => format!("{} days ago", secs / 86_400),
        };
        let left = self.until.saturating_duration_since(Instant::now());
        (!left.is_zero())
            .then(|| self.sys.local_clock_within(at, left))
            .flatten()
            .map_or_else(|| ago.clone(), |clock| format!("at {clock} ({ago})"))
    }
}

/// `text` in quotes, for a name or a folder, which may say anything: on one
/// line, without quotes of its own, and cut at `max` bytes.
fn quoted(text: &str, max: usize) -> String {
    let mut out = String::from("\"");
    for c in text.chars() {
        if out.len() + c.len_utf8() > max {
            out.push('…');
            break;
        }
        match c {
            '"' => out.push('\''),
            c if c.is_control() || invisible(c) => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// Whether `c` shows nothing itself: marks that turn the direction of the
/// text, of no width, or that spell a hidden text (tags, variation
/// selectors). The standard library has no table of them.
const fn invisible(c: char) -> bool {
    matches!(
        c,
        '\u{ad}'
            | '\u{34f}'
            | '\u{61c}'
            | '\u{115f}'..='\u{1160}'
            | '\u{17b4}'..='\u{17b5}'
            | '\u{180b}'..='\u{180f}'
            | '\u{200b}'..='\u{200f}'
            | '\u{2028}'..='\u{202e}'
            | '\u{2060}'..='\u{206f}'
            | '\u{3164}'
            | '\u{fe00}'..='\u{fe0f}'
            | '\u{feff}'
            | '\u{ffa0}'
            | '\u{fff0}'..='\u{fffb}'
            | '\u{e0000}'..='\u{e0fff}'
    )
}

/// How long after the last look at the volume in use a detach is told with
/// both times, in seconds: longer than two of the LaunchAgent's runs apart.
const SEEN_LONG_AGO: i64 = 180;

/// What the errors look like, for every note.
const ERRORS: &str = "SIGBUS, `package … is not in std`, build-cache errors, `creating work \
                      dir` or files missing under ~/dev-cache";

fn paragraph(f: &Found, disk: &str, clock: &Clock<'_>, cwd: Option<&Path>) -> String {
    let when = clock.when(f.at);
    match &f.what {
        // Runs come a minute apart; with the service stopped, or the Mac
        // asleep, the disk may have gone hours before one noticed.
        What::Detached(Some(seen)) if f.at - seen > SEEN_LONG_AGO => format!(
            "dev-cache: {disk} was detached without eject: dev-cache last found it in use {} and \
             noticed the detach {when}. If a command of yours failed in between, with errors \
             such as {ERRORS}, that is the likely cause: rerun it, fix nothing.",
            clock.when(*seen)
        ),
        // Noticed, not detached: a disk attached again between two runs is
        // told by the next one, and then the link never left it.
        What::Detached(_) => format!(
            "dev-cache: {disk} was detached without eject; dev-cache noticed it {when}. If a \
             command of yours failed around then, with errors such as {ERRORS}, that is the \
             cause: rerun it, fix nothing."
        ),
        // The record has the time of the move: the volume was silent for some
        // 20 s before it, or two minutes on a Mac that is slow as a whole.
        What::Hung => format!(
            "dev-cache: {disk} did not answer in time, so {when} dev-cache moved ~/dev-cache to \
             a local folder under the commands then running. If a command of yours was started \
             before that and hung, or failed then or later, with errors such as {ERRORS}, that \
             is the cause: rerun it, fix nothing."
        ),
        What::Stopped(procs) => {
            // Another project's folder is none of this session's business.
            // The session's own come first, so that none is only counted.
            let own = |folder: &Option<PathBuf>| {
                folder
                    .as_ref()
                    .zip(cwd)
                    .is_some_and(|(folder, cwd)| folder.starts_with(cwd))
            };
            let ours = procs.iter().any(|(_, _, folder)| own(folder));
            let mut procs: Vec<_> = procs.iter().collect();
            procs.sort_by_key(|(_, _, folder)| !own(folder));
            let list = named(procs.into_iter().map(|(name, pid, folder)| {
                let name = quoted(name, MAX_NAME);
                match folder {
                    Some(path) if own(folder) => {
                        let path = quoted(&path.display().to_string(), MAX_FOLDER);
                        format!("{name} ({pid}) in {path}")
                    }
                    _ => format!("{name} ({pid})"),
                }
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
        What::Crossed(c) | What::Left(c) => {
            // `left_at`: the link left the volume earlier in the same run, and
            // the commands ran across either move.
            let (lead, ran) = if matches!(f.what, What::Left(_)) {
                // What a command found on the volume is missing from then on:
                // one that ran then may fail later. Not said when none is
                // named: it would excuse any later failure.
                (
                    format!("dev-cache: ~/dev-cache left {disk} for an eject {when}"),
                    if c.unknown.is_some() {
                        "then"
                    } else {
                        "then or later"
                    },
                )
            } else if c.left_at.is_some() {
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
                let list = named(
                    c.ran
                        .iter()
                        .map(|p| format!("{} ({})", quoted(p.name(), MAX_NAME), p.pid)),
                );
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

/// How long ago `path` was written; `None` when that cannot be told.
fn age(ctx: &Ctx<'_>, path: &Path) -> Option<Duration> {
    let written = ctx.fs.symlink_metadata(path).ok()?.modified().ok()?;
    ctx.sys.now().duration_since(written).ok()
}

/// Removes the records of contexts not written for [`KEEP`], and what a
/// write cut short at the deadline left. A record removed for a context
/// that comes back starts again from that call.
fn prune(ctx: &Ctx<'_>, records: &Path) {
    let Ok(entries) = ctx.fs.read_dir(records) else {
        return;
    };
    for path in entries {
        let keep = if crate::fs::staging_writer(&path).is_some() {
            REFRESH
        } else if path.extension().is_some_and(|e| e == "json") {
            KEEP
        } else {
            continue;
        };
        if age(ctx, &path).is_some_and(|age| age > keep) {
            let _ = ctx.fs.remove_file(&path);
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
