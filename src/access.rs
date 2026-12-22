//! Access to removable volumes: the grant `adapter grant-access` asks for,
//! and the gate that keeps every switch off the volume without it.
//!
//! macOS asks once per program whether it may access files on removable
//! volumes, and keeps the answer for the program's designated requirement:
//! for a dev-cache signed by `make install` or by Agent Watch's publisher,
//! its identifier and its certificate; for one signed ad hoc, its hash.
//! While nobody answers, every program's access to the volume waits (see
//! `DESIGN.md`, "A volume that does not answer"), so the question should
//! come once, while someone is at the Mac.
//!
//! `grant-access` asks it through a launchd job that runs this program, as
//! the LaunchAgent does: a launchd job answers for itself, so macOS asks in
//! dev-cache's name and keeps the answer for it. The job reads the volume
//! and writes what came of it to a file on the internal disk. The command
//! itself never touches the volume, and holds no lock while it waits.
//!
//! The answer is kept in `access.json` beside the state file, with the
//! requirement it was given for. Without that file dev-cache works as it
//! did before grants: a switch may reach the volume, and macOS may ask
//! then. With it, a switch reaches the volume only while it says `granted`
//! for the requirement dev-cache has now. Otherwise the LaunchAgent's
//! switch touches nothing of the volume and moves the link to the local
//! folder, so macOS does not ask while nobody may be there; a switch from a
//! terminal refuses. When that cannot be told, nothing changes.

use std::fs::{File, OpenOptions, TryLockError};
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use crate::adapter::state as adapter;
use crate::agent;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::{self, Events};
use crate::fs::{Fs, RealFs};
use crate::json::Json;
use crate::lock;
use crate::paths::{AGENT_LABEL, Paths};
use crate::status;
use crate::sys::Designated;
use crate::volume;
use crate::zshenv;

/// The hidden subcommand the probe job runs as.
pub const PROBE_ARG: &str = "__access-probe";

/// How long `grant-access` waits for an answer.
pub const WAIT: Duration = Duration::from_secs(300);

/// How often it looks for one.
const POLL: Duration = Duration::from_millis(250);

/// How many looks for the answer go to one look at the job: one a second.
const LOOKS_PER_CHECK: u32 = 4;

/// How long the job may take before `grant-access` tells that macOS likely
/// asks: once access is granted, it answers at once.
const QUIET: Duration = Duration::from_secs(1);

/// How long launchd may take to start the job.
const START: Duration = Duration::from_secs(5);

/// The file format's version.
const VERSION: i64 = 1;

/// `EPERM`, what macOS gives a program it denied access to a volume.
/// (`EACCES` is a file's own permissions.)
const EPERM: i32 = 1;

/// The probe job's label.
#[must_use]
pub fn probe_label() -> String {
    format!("{AGENT_LABEL}.access-probe")
}

/// What macOS answered, as the contract's `access.state` gives it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Not granted yet; also what Agent Watch is shown for a file that
    /// cannot be read.
    Needed,
    /// The probe job reached the volume.
    Granted,
    /// macOS denied access.
    Denied,
}

impl State {
    /// The name in the files.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Needed => "needed",
            Self::Granted => "granted",
            Self::Denied => "denied",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [Self::Needed, Self::Granted, Self::Denied]
            .into_iter()
            .find(|s| s.as_str() == name)
    }
}

/// The access dev-cache was granted, from `access.json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// What macOS answered.
    pub state: State,
    /// The designated requirement dev-cache had then, which the gate
    /// compares; `None` for a program not signed at all.
    pub requirement: Option<String>,
    /// The SHA-1 of the certificate that requirement names, for Agent
    /// Watch to show; `None` when it names none.
    pub certificate: Option<String>,
    /// When `state` last changed, in seconds since 1970; `None` when the
    /// file cannot be read.
    pub changed_at: Option<i64>,
}

impl Record {
    /// The record; `None` without a file.
    ///
    /// # Errors
    /// Why, when the file cannot be read, does not parse, is from a newer
    /// dev-cache or names no requirement: whether access was granted for
    /// the program running cannot be told then.
    pub fn load(fs: &dyn Fs, paths: &Paths) -> std::result::Result<Option<Self>, String> {
        let file = paths.access_file();
        let text = match fs.read_to_string(&file) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read", &file, &e).message().to_owned()),
        };
        let json = Json::parse(&text).ok();
        // `null` is a program not signed at all; no key, a record written
        // before the requirement was compared.
        if json
            .as_ref()
            .is_some_and(|j| j.get("requirement").is_none())
        {
            return Err(format!(
                "{} names no designated requirement; `grant-access` writes it anew",
                file.display()
            ));
        }
        json.and_then(|json| Self::from_json(&json))
            .map(Some)
            .ok_or_else(|| format!("{} is not a record this dev-cache reads", file.display()))
    }

    /// The record as Agent Watch is shown it: one that cannot be read as
    /// `needed`, so that a new `grant-access` writes it again.
    #[must_use]
    pub fn shown(fs: &dyn Fs, paths: &Paths) -> Option<Self> {
        Self::load(fs, paths).unwrap_or(Some(Self {
            state: State::Needed,
            requirement: None,
            certificate: None,
            changed_at: None,
        }))
    }

    fn from_json(json: &Json) -> Option<Self> {
        if json.get("version")?.as_i64()? != VERSION {
            return None;
        }
        let text = |key| json.get(key).and_then(Json::as_str).map(str::to_owned);
        Some(Self {
            state: State::parse(json.get("state")?.as_str()?)?,
            requirement: text("requirement"),
            certificate: text("certificate_sha1"),
            changed_at: json.get("changed_at").and_then(Json::as_i64),
        })
    }

    fn save(&self, fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let file = paths.access_file();
        let json = Json::obj([
            ("version", Json::Int(VERSION)),
            ("state", Json::str(self.state.as_str())),
            ("requirement", Json::opt_str(self.requirement.clone())),
            ("certificate_sha1", Json::opt_str(self.certificate.clone())),
            ("changed_at", self.changed_at.map_or(Json::Null, Json::Int)),
        ]);
        fs.create_dir_all(&paths.state_dir())
            .and_then(|()| fs.write_atomic(&file, json.to_pretty().as_bytes()))
            .map_err(|e| Error::io("write", &file, &e))
    }

    /// The contract's `access`, with since when the volume does not answer.
    /// Agent Watch compares `requirement` with the one it verified the
    /// program by, as the gate compares it with the one running.
    #[must_use]
    pub fn to_json(&self, not_answering_since: Option<i64>) -> Json {
        Json::obj([
            ("state", Json::str(self.state.as_str())),
            ("requirement", Json::opt_str(self.requirement.clone())),
            ("certificate_sha1", Json::opt_str(self.certificate.clone())),
            ("changed_at", self.changed_at.map_or(Json::Null, Json::Int)),
            (
                "not_answering_since",
                not_answering_since.map_or(Json::Null, Json::Int),
            ),
        ])
    }
}

/// Whether the record says access was granted.
///
/// macOS then asks the LaunchAgent nothing more, so a volume that does not
/// answer one of its runs waits for the disk, the system, or another
/// program's question.
#[must_use]
pub fn granted(fs: &dyn Fs, paths: &Paths) -> bool {
    matches!(Record::load(fs, paths), Ok(Some(r)) if r.state == State::Granted)
}

/// Whether a switch may reach the volume now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Gate {
    /// It may: there is no record, as before grants, or one that says
    /// `granted` for the designated requirement dev-cache has now.
    Open,
    /// It may not, and why: access is needed or was denied, or was granted
    /// to a program signed otherwise.
    Closed(String),
    /// Whether it may cannot be told now, and why: the record cannot be
    /// read, or `codesign` failed or did not end. Nothing changes then, and
    /// the next run looks again.
    Unknown(String),
}

/// Whether a switch may reach the volume now. Runs `codesign` only with a
/// record that says `granted`.
#[must_use]
pub fn gate(ctx: &Ctx<'_>) -> Gate {
    gate_of(ctx, &ctx.exe)
}

/// What `status` and `doctor` say of the LaunchAgent's access.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Missing {
    /// What is wrong and what to do about it.
    pub text: String,
    /// Whether that keeps the link off the volume, rather than this one
    /// look at the program's signature having failed.
    pub keeps_off: bool,
    /// Whether the service is stopped: a grant alone moves no link then.
    pub stopped: bool,
    /// Whether the program the LaunchAgent runs is gone: neither access nor
    /// a start of the service moves the link then.
    pub gone: bool,
}

impl Missing {
    /// `waits`, of the link kept off the volume, with what else that takes;
    /// for a program that is gone, where that is said.
    pub(crate) fn of_link(&self, waits: &str) -> String {
        if self.gone {
            "see `disk access`".to_owned()
        } else if self.stopped {
            format!("{waits}; Repair or Start then moves it")
        } else {
            waits.to_owned()
        }
    }
}

/// Why the LaunchAgent keeps off the volume, or why that cannot be told,
/// for `status` and `doctor`; `None` with access, and without a record.
///
/// It goes by the program the LaunchAgent runs, not this one, which may be
/// another build. Nothing of the volume is read.
#[must_use]
pub fn missing(ctx: &Ctx<'_>) -> Option<Missing> {
    let program = agent::program(ctx).unwrap_or_else(|| ctx.exe.clone());
    let gate = gate_of(ctx, &program);
    let unreadable = Record::load(ctx.fs, &ctx.paths).is_err();
    let (why, keeps_off) = match gate {
        Gate::Open => return None,
        Gate::Closed(why) => (
            format!("{why}, so the LaunchAgent does not use the disk"),
            true,
        ),
        Gate::Unknown(why) if unreadable => (format!("{why}, so no switch changes anything"), true),
        Gate::Unknown(why) => (why, false),
    };
    let stopped = agent::stopped(ctx);
    let other = agent::is_other(ctx, &program);
    let gone = other && is_gone(ctx.fs, &program);
    // Since when switches could not tell either.
    let failing_since = Events::load(ctx.fs, &ctx.paths)
        .access_unknown
        .and_then(|u| u.get("since").and_then(Json::as_i64));
    let next = if stopped {
        "the next switch"
    } else {
        "the LaunchAgent's next run"
    };
    let text = if gone {
        // Neither it nor `grant-access` can run, and `doctor --fix`, which
        // would put this copy in its place, may be refused for the access.
        format!(
            "{why}. The program the LaunchAgent runs, {}, is gone: install dev-cache there again",
            program.display()
        )
    } else if keeps_off {
        // Refused once, macOS likely asks no more: only its settings allow
        // it then.
        let allow = if denied(ctx) {
            "allow it in System Settings > Privacy & Security > Files & Folders > dev-cache > \
             Removable Volumes, then, "
        } else {
            ""
        };
        // Any other copy would be refused `other_copy`, and its repair would
        // put itself in the place of the one granted.
        let name = if other {
            zshenv::word(&program.display().to_string())
        } else {
            "dev-cache".to_owned()
        };
        let then = if stopped {
            format!(
                ". The service is stopped: Repair (`{name} doctor --fix`) or Start then moves the \
                 link"
            )
        } else {
            String::new()
        };
        format!(
            "{why}: {allow}with the disk attached and you at the Mac, run `{name} adapter \
             grant-access --json --contract 1`{then}"
        )
    } else if let Some(since) = failing_since {
        format!(
            "{why}. Switches could not tell either, the first of them {}, and change nothing \
             until one can; {next} looks again",
            status::ago(events::secs(ctx.sys.now()), since)
        )
    } else {
        format!("{why}; only this look failed, and {next} looks again")
    };
    Some(Missing {
        text,
        keeps_off: keeps_off || gone || failing_since.is_some(),
        stopped,
        gone,
    })
}

/// Whether nothing is at `program` any more.
fn is_gone(fs: &dyn Fs, program: &Path) -> bool {
    matches!(fs.metadata(program), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

fn denied(ctx: &Ctx<'_>) -> bool {
    matches!(Record::load(ctx.fs, &ctx.paths), Ok(Some(r)) if r.state == State::Denied)
}

/// [`gate`] for `program`.
fn gate_of(ctx: &Ctx<'_>, program: &Path) -> Gate {
    let unknown = |why: &str| {
        Gate::Unknown(format!(
            "cannot tell whether dev-cache may access removable volumes: {why}"
        ))
    };
    let record = match Record::load(ctx.fs, &ctx.paths) {
        Ok(Some(record)) => record,
        Ok(None) => return Gate::Open,
        Err(why) => return unknown(&why),
    };
    match record.state {
        State::Needed => {
            return Gate::Closed(
                "dev-cache has not been granted access to removable volumes".to_owned(),
            );
        }
        State::Denied => {
            return Gate::Closed("macOS denied dev-cache access to removable volumes".to_owned());
        }
        State::Granted => {}
    }
    match ctx.sys.designated(program) {
        Ok(now) if now.requirement == record.requirement => Gate::Open,
        Ok(_) => Gate::Closed(format!(
            "{} is signed otherwise than the dev-cache that was granted access to removable \
             volumes",
            program.display()
        )),
        Err(e) => unknown(e.message()),
    }
}

/// What `grant-access` came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The job reached the volume; recorded as `granted`.
    Granted,
    /// macOS denied access; recorded as `denied`.
    Denied,
    /// No volume of the name is attached; nothing recorded.
    NoVolume,
    /// Nobody answered within [`WAIT`]; nothing recorded.
    Unanswered,
    /// Another `grant-access` runs, or the job an earlier one started still
    /// waits for an answer; nothing done.
    Busy,
    /// macOS answered, but another dev-cache run held the lock for
    /// [`WAIT`], and the answer is not recorded.
    Unrecorded,
    /// Another copy became the service while this command was waiting.
    OtherCopy(PathBuf),
    /// `adapter cancel` asked while it waited: the job is removed, and
    /// nothing recorded.
    Cancelled,
}

/// Asks macOS for access through the probe job and records the answer.
///
/// `waiting` is called once the job takes longer than a moment: macOS then
/// likely shows its question. In a sandbox (`sandboxed`) the volumes are
/// folders and macOS never asks: access is recorded as granted at once,
/// with no job.
///
/// A recorded answer, or none, starts a LaunchAgent run: it reaches the
/// volume now that it may, or leaves it now that it may not, or finds it
/// not answering while the question waits on screen.
///
/// # Errors
/// When `codesign` or `launchctl` fails, the job ends without an answer or
/// finds an error, or a file cannot be written.
pub fn grant(ctx: &Ctx<'_>, sandboxed: bool, waiting: &dyn Fn()) -> Result<Outcome> {
    let signed = ctx.sys.designated(&ctx.exe)?;
    if sandboxed {
        return record(ctx, State::Granted, signed);
    }
    // Held to the end: a second grant-access finds it taken, and touches
    // neither this one's job nor its files.
    let Some(_claim) = claim_within(ctx)? else {
        return Ok(Outcome::Busy);
    };
    if !leftover(ctx)? {
        return Ok(Outcome::Busy);
    }
    let outcome = match ask(ctx, waiting)? {
        None if ctx.sys.cancelled() => Outcome::Cancelled,
        None => Outcome::Unanswered,
        Some((found, text)) => match found.as_str() {
            "granted" => record(ctx, State::Granted, signed)?,
            "denied" => record(ctx, State::Denied, signed)?,
            "no_volume" => return Ok(Outcome::NoVolume),
            _ => return Err(Error::new(text)),
        },
    };
    // A cancel starts a run, as no answer does, unless another copy now
    // runs the service: its runs are not this copy's to start.
    let start = match &outcome {
        Outcome::Unrecorded | Outcome::OtherCopy(_) => false,
        Outcome::Cancelled => agent::other_copy(ctx).is_none(),
        _ => true,
    };
    if !start {
        return Ok(outcome);
    }
    if let Err(e) = ctx.sys.agent_kickstart() {
        ctx.log(&format!("grant-access: {e}"));
    }
    Ok(outcome)
}

/// Starts the job, waits up to [`WAIT`] for what it found, `(outcome,
/// text)`, and removes it: only a job this call started. `None` when
/// nothing came.
fn ask(ctx: &Ctx<'_>, waiting: &dyn Fn()) -> Result<Option<(String, String)>> {
    let [plist, result] = ctx.paths.access_probe_files();
    // What this call's job writes carries it: an earlier job still blocked
    // by a question cannot answer for this one.
    let token = format!(
        "{}-{}",
        ctx.sys.own_pid(),
        ctx.sys
            .now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    );
    remove(ctx.fs, &result)?;
    write(
        ctx.fs,
        &ctx.paths,
        &plist,
        &plist_text(ctx, &result, &token),
    )?;
    if let Err(e) = ctx.sys.job_start(&plist) {
        // A `launchctl` given up on may have loaded it all the same: the
        // property list stays with a job, so that a LaunchAgent run looks
        // and removes both once its process ended.
        if matches!(ctx.sys.job_info(&probe_label()), Ok(None)) {
            remove(ctx.fs, &plist)?;
        }
        return Err(e);
    }
    ctx.log(&format!("grant-access: started {}", probe_label()));
    let found = wait_for(ctx, &result, &token, waiting);
    // A job launchd keeps, maybe blocked by the question, takes nothing
    // from the answer: the next grant-access or LaunchAgent run removes it
    // once its process ended.
    if let Err(e) = stop(ctx) {
        ctx.log(&format!("grant-access: {e}"));
    }
    found
}

/// Looks for what the job found every [`POLL`], and at the job itself
/// every second: one that ended, or never started, cannot answer.
fn wait_for(
    ctx: &Ctx<'_>,
    result: &Path,
    token: &str,
    waiting: &dyn Fn(),
) -> Result<Option<(String, String)>> {
    let start = ctx.sys.now();
    let mut told = false;
    let mut looks: u32 = 0;
    loop {
        if let Some(found) = read_result(ctx.fs, result, token) {
            return Ok(Some(found));
        }
        let waited = ctx.sys.now().duration_since(start).unwrap_or_default();
        // Cancelled, it waits no longer: the job is removed as after
        // the wait.
        if waited >= WAIT || ctx.sys.cancelled() {
            return Ok(None);
        }
        if looks.is_multiple_of(LOOKS_PER_CHECK) {
            check(ctx, result, token, waited)?;
        }
        looks = looks.wrapping_add(1);
        if waited >= QUIET && !told {
            waiting();
            told = true;
        }
        ctx.sys.sleep(POLL);
    }
}

/// Fails when the job cannot answer any more, `waited` after it was
/// started.
fn check(ctx: &Ctx<'_>, result: &Path, token: &str, waited: Duration) -> Result<()> {
    match ctx.sys.job_info(&probe_label())? {
        None => Err(Error::new(format!(
            "launchd no longer has {}, and it gave no answer",
            probe_label()
        ))),
        Some(job) if job.running => Ok(()),
        // It may have answered just before it ended: the next look finds
        // that, and this one fails only once it did not. Only an exit code
        // or a signal tells that it ended: launchd shows a job it is
        // starting neither running nor ended.
        Some(job) if job.ended() => {
            if read_result(ctx.fs, result, token).is_some() {
                return Ok(());
            }
            let how = if job.last_exit.starts_with("signal ") {
                job.last_exit
            } else {
                format!("exit code {}", job.last_exit)
            };
            Err(Error::new(format!(
                "{} ended without an answer ({how}); {} tells why",
                probe_label(),
                ctx.paths
                    .home()
                    .join("Library/Logs/dev-cache.agent.log")
                    .display()
            )))
        }
        Some(_) if waited >= START => Err(Error::new(format!(
            "launchd did not start {} within {START:?}",
            probe_label()
        ))),
        Some(_) => Ok(()),
    }
}

/// Removes the job and then its files.
fn stop(ctx: &Ctx<'_>) -> Result<()> {
    if let Err(e) = ctx.sys.job_stop(&probe_label()) {
        // Written anew, the property list makes a job that has not ended
        // wait another [`WAIT`] before the next try: a process macOS blocks
        // with a question may outlive its kill, and each try may cost a
        // LaunchAgent run 15 s under the lock.
        let [plist, _] = ctx.paths.access_probe_files();
        if let Ok(text) = ctx.fs.read_to_string(&plist)
            && let Err(e) = write(ctx.fs, &ctx.paths, &plist, &text)
        {
            ctx.log(&format!("grant-access: {e}"));
        }
        return Err(e);
    }
    remove_files(ctx)
}

fn remove_files(ctx: &Ctx<'_>) -> Result<()> {
    for file in ctx.paths.access_probe_files() {
        remove(ctx.fs, &file)?;
    }
    Ok(())
}

/// How long `grant-access` waits for [`claim`] before it ends `busy`: a
/// LaunchAgent run that removes a leftover job holds it for a
/// `launchctl print`; another `grant-access` holds it for minutes.
const CLAIM_WAIT: Duration = Duration::from_secs(2);

/// [`claim`], waiting up to [`CLAIM_WAIT`].
fn claim_within(ctx: &Ctx<'_>) -> Result<Option<File>> {
    let start = ctx.sys.now();
    loop {
        if let Some(file) = claim(ctx)? {
            return Ok(Some(file));
        }
        if ctx.sys.now().duration_since(start).unwrap_or_default() >= CLAIM_WAIT {
            return Ok(None);
        }
        ctx.sys.sleep(Duration::from_millis(100));
    }
}

/// Takes the lock a `grant-access` holds while it runs; `None` while
/// another holds it. Released when the file is dropped, or the process
/// ends however it ends.
fn claim(ctx: &Ctx<'_>) -> Result<Option<File>> {
    let dir = ctx.paths.state_dir();
    ctx.fs
        .create_dir_all(&dir)
        .map_err(|e| Error::io("create", &dir, &e))?;
    let path = ctx.paths.access_probe_lock();
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&path)
        .map_err(|e| Error::io("open", &path, &e))?;
    match file.try_lock() {
        Ok(()) => Ok(Some(file)),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(Error::io("lock", &path, &e)),
    }
}

/// Removes a probe job that no `grant-access` waits for, and its files,
/// once its process ended. Returns `false`, and leaves it, while the
/// process runs or launchd starts it, for up to [`WAIT`] after it was
/// started: macOS may still be asking, and launchd would wait for it. Call
/// it holding [`claim`].
fn leftover(ctx: &Ctx<'_>) -> Result<bool> {
    match ctx.sys.job_info(&probe_label())? {
        Some(job) if !job.ended() && !past_wait(ctx) => Ok(false),
        Some(job) => {
            let why = if job.ended() {
                ""
            } else {
                // One that never ends would keep every later grant-access
                // `busy` until logout.
                ", which has not ended"
            };
            ctx.log(&format!(
                "removing {}{why}, left by a grant-access that was stopped",
                probe_label()
            ));
            stop(ctx)?;
            Ok(true)
        }
        None => {
            remove_files(ctx)?;
            Ok(true)
        }
    }
}

/// Whether the job left behind was started [`WAIT`] ago or longer, as the
/// time its property list was written tells: no `grant-access` waits for
/// its answer any more. Without the list, when it was started is unknown,
/// and nothing waits for it either.
fn past_wait(ctx: &Ctx<'_>) -> bool {
    let [plist, _] = ctx.paths.access_probe_files();
    ctx.fs
        .metadata(&plist)
        .and_then(|m| m.modified())
        .map_or(true, |at| {
            ctx.sys.now().duration_since(at).unwrap_or_default() >= WAIT
        })
}

/// What each LaunchAgent run does: removes a probe job left behind.
///
/// A job a stopped `grant-access` left goes once its process ended.
/// Without the job's property list, which `grant-access` writes before it
/// starts the job and removes only after it, there is none, and nothing
/// runs: no lock file, no `launchctl`.
///
/// # Errors
/// When `launchctl` fails or a file cannot be removed.
pub fn clean(ctx: &Ctx<'_>) -> Result<()> {
    let [plist, _] = ctx.paths.access_probe_files();
    match ctx.fs.symlink_metadata(&plist) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        _ => {}
    }
    claim(ctx)?.map_or(Ok(()), |_claim| leftover(ctx).map(drop))
}

/// The job's property list: this program, run by launchd as the
/// LaunchAgent is, with no program between them, once.
fn plist_text(ctx: &Ctx<'_>, result: &Path, token: &str) -> String {
    let string = |s: &str| format!("        <string>{}</string>\n", agent::xml(s));
    let arguments: String = [
        ctx.exe.display().to_string(),
        PROBE_ARG.to_owned(),
        ctx.paths.volumes_dir().display().to_string(),
        ctx.paths.volume_name().to_owned(),
        result.display().to_string(),
        token.to_owned(),
    ]
    .iter()
    .map(|a| string(a))
    .collect();
    let log = agent::xml(
        &ctx.paths
            .home()
            .join("Library/Logs/dev-cache.agent.log")
            .display()
            .to_string(),
    );
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
    <key>Label</key>
    <string>{label}</string>
    <key>ProgramArguments</key>
    <array>
{arguments}    </array>
    <key>RunAtLoad</key>
    <true/>
    <key>ExitTimeOut</key>
    <integer>5</integer>
    <key>StandardOutPath</key>
    <string>{log}</string>
    <key>StandardErrorPath</key>
    <string>{log}</string>
</dict>
</plist>
"#,
        label = probe_label(),
    )
}

/// What the job started with `token` wrote, once it wrote it whole.
fn read_result(fs: &dyn Fs, file: &Path, token: &str) -> Option<(String, String)> {
    let json = Json::parse(&fs.read_to_string(file).ok()?).ok()?;
    if json.get("token")?.as_str()? != token {
        return None;
    }
    Some((
        json.get("outcome")?.as_str()?.to_owned(),
        json.get("text")?.as_str().unwrap_or_default().to_owned(),
    ))
}

/// Records `needed` where no record exists, never over one.
///
/// Returns whether it did: `adapter setup` does so, so that the service
/// waits for the access step. Call it with the lock held, as `grant-access` records
/// its answer under it.
///
/// # Errors
/// When the file cannot be written.
pub fn record_needed(ctx: &Ctx<'_>) -> Result<bool> {
    if ctx.fs.symlink_metadata(&ctx.paths.access_file()).is_ok() {
        return Ok(false);
    }
    Record {
        state: State::Needed,
        requirement: None,
        certificate: None,
        changed_at: Some(events::secs(ctx.sys.now())),
    }
    .save(ctx.fs, &ctx.paths)?;
    ctx.log("access to removable volumes: needed, until the access step");
    Ok(true)
}

/// Records `state` for the requirement in `signed`, and rewrites Agent
/// Watch's state file with it. Under the lock, which it waits for up to
/// [`WAIT`], not the usual limit: a LaunchAgent run that waits for the same
/// answer holds it until then.
fn record(ctx: &Ctx<'_>, state: State, signed: Designated) -> Result<Outcome> {
    let Ok(_lock) = lock::acquire_while(&ctx.paths, ctx.sys, &mut |waited, _| {
        (waited >= WAIT || ctx.sys.cancelled()).then_some(())
    })?
    else {
        return Ok(if ctx.sys.cancelled() {
            Outcome::Cancelled
        } else {
            Outcome::Unrecorded
        });
    };
    if ctx.sys.cancelled() {
        return Ok(Outcome::Cancelled);
    }
    if let Some(theirs) = agent::other_copy(ctx) {
        return Ok(Outcome::OtherCopy(theirs));
    }
    let now = events::secs(ctx.sys.now());
    let changed_at = match Record::load(ctx.fs, &ctx.paths) {
        Ok(Some(last)) if last.state == state => last.changed_at.or(Some(now)),
        _ => Some(now),
    };
    Record {
        state,
        requirement: signed.requirement,
        certificate: signed.certificate,
        changed_at,
    }
    .save(ctx.fs, &ctx.paths)?;
    ctx.log(&format!("access to removable volumes: {}", state.as_str()));
    adapter::write(ctx, &adapter::Update::default());
    Ok(if state == State::Granted {
        Outcome::Granted
    } else {
        Outcome::Denied
    })
}

fn write(fs: &dyn Fs, paths: &Paths, file: &Path, text: &str) -> Result<()> {
    fs.create_dir_all(&paths.state_dir())
        .and_then(|()| fs.write_atomic(file, text.as_bytes()))
        .map_err(|e| Error::io("write", file, &e))
}

fn remove(fs: &dyn Fs, file: &Path) -> Result<()> {
    match fs.remove_file(file) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(Error::io("remove", file, &e)),
        _ => Ok(()),
    }
}

/// What the probe job does: reads the volume, and writes what came of it.
///
/// It reads the first mount point named `name` under `volumes`, and writes
/// the outcome, with `token`, to `result`. macOS asks, if it asks, in the
/// name of this process, which launchd started.
///
/// # Errors
/// When `result` cannot be written: the job then ends with a failure,
/// which `grant-access` sees at once.
pub fn answer(volumes: &Path, name: &str, result: &Path, token: &str) -> Result<()> {
    let paths = Paths::new(PathBuf::from("/"), volumes.to_path_buf(), name.to_owned());
    let (outcome, text) = found(&RealFs, &paths);
    let json = Json::obj([
        ("token", Json::str(token)),
        ("outcome", Json::str(outcome)),
        ("text", Json::str(text)),
    ]);
    RealFs
        .write_atomic(result, json.to_pretty().as_bytes())
        .map_err(|e| Error::io("write", result, &e))
}

/// What reading the first mount point with the volume's name came to, as
/// [`verdict`] tells it; `no_volume` without one.
fn found(fs: &dyn Fs, paths: &Paths) -> (&'static str, String) {
    for mount in volume::candidates(fs, paths) {
        match volume::mount_point(fs, &mount, paths.volumes_dir()) {
            Ok(true) => return verdict(&mount, std::fs::read_dir(&mount).map(drop)),
            Ok(false) => {}
            // Gone since the folder was listed: detached.
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            // Looking at the mount point is touching the volume too.
            Err(e) => return verdict(&mount, Err(e)),
        }
    }
    (
        "no_volume",
        format!("no volume named {} is attached", paths.volume_name()),
    )
}

/// `granted` when `mount` could be read, `denied` when macOS refused it,
/// else `failed`; and a text.
fn verdict(mount: &Path, read: std::io::Result<()>) -> (&'static str, String) {
    match read {
        Ok(()) => ("granted", format!("{} answered", mount.display())),
        Err(e) if e.raw_os_error() == Some(EPERM) => (
            "denied",
            format!("macOS denied reading {}: {e}", mount.display()),
        ),
        Err(e) => ("failed", format!("cannot read {}: {e}", mount.display())),
    }
}

#[cfg(test)]
mod tests;
