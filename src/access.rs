//! Access to removable volumes: the grant `adapter grant-access` asks for,
//! and the gate that keeps every switch off the volume without it.
//!
//! macOS asks once per program whether it may access files on removable
//! volumes, and keeps the answer for the program's designated requirement:
//! for a dev-cache signed by `make install` or by Agent Watch's publisher,
//! its identifier and its certificate. While nobody answers, every
//! program's access to the volume waits (see `DESIGN.md`, "A volume that
//! does not answer"), so the question should come once, while someone is at
//! the Mac.
//!
//! `grant-access` asks it through a launchd job that runs this program, as
//! the LaunchAgent does: a launchd job answers for itself, so macOS asks in
//! dev-cache's name and keeps the answer for it. The job reads the volume
//! and writes what came of it to a file on the internal disk. The command
//! itself never touches the volume, and holds no lock while it waits.
//!
//! The answer is kept in `access.json` beside the state file. Without that
//! file dev-cache works as it did before grants: a switch may reach the
//! volume, and macOS may ask then. With it, a switch reaches the volume
//! only while it says `granted` for the certificate dev-cache is signed
//! with now; otherwise nothing of the volume is touched and the link stays
//! local, so macOS does not ask while nobody may be there.

use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::adapter::state as adapter;
use crate::agent;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events;
use crate::fs::{Fs, RealFs};
use crate::json::Json;
use crate::lock;
use crate::paths::{AGENT_LABEL, Paths};
use crate::volume;

/// The hidden subcommand the probe job runs as.
pub const PROBE_ARG: &str = "__access-probe";

/// How long `grant-access` waits for an answer.
pub const WAIT: Duration = Duration::from_secs(300);

/// How often it looks for one.
const POLL: Duration = Duration::from_millis(250);

/// How long the job may take before `grant-access` tells that macOS likely
/// asks: once access is granted, it answers at once.
const QUIET: Duration = Duration::from_secs(1);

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
    /// Not granted yet; also what a file that cannot be read says.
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
    /// The SHA-1 of the certificate dev-cache was signed with then; `None`
    /// for an ad-hoc signature, which names none.
    pub certificate: Option<String>,
    /// When `state` last changed, in seconds since 1970; `None` when the
    /// file cannot be read.
    pub changed_at: Option<i64>,
}

impl Record {
    /// The record; `None` without a file. A file that cannot be read, or
    /// one from a newer dev-cache, counts as `needed`: access is then asked
    /// for again rather than assumed.
    #[must_use]
    pub fn load(fs: &dyn Fs, paths: &Paths) -> Option<Self> {
        let text = match fs.read_to_string(&paths.access_file()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(_) => return Some(Self::unreadable()),
        };
        Some(
            Json::parse(&text)
                .ok()
                .and_then(|json| Self::from_json(&json))
                .unwrap_or_else(Self::unreadable),
        )
    }

    const fn unreadable() -> Self {
        Self {
            state: State::Needed,
            certificate: None,
            changed_at: None,
        }
    }

    fn from_json(json: &Json) -> Option<Self> {
        if json.get("version")?.as_i64()? != VERSION {
            return None;
        }
        Some(Self {
            state: State::parse(json.get("state")?.as_str()?)?,
            certificate: json
                .get("certificate_sha1")
                .and_then(Json::as_str)
                .map(str::to_owned),
            changed_at: json.get("changed_at").and_then(Json::as_i64),
        })
    }

    fn save(&self, fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let file = paths.access_file();
        let json = Json::obj([
            ("version", Json::Int(VERSION)),
            ("state", Json::str(self.state.as_str())),
            ("certificate_sha1", Json::opt_str(self.certificate.clone())),
            ("changed_at", self.changed_at.map_or(Json::Null, Json::Int)),
        ]);
        fs.create_dir_all(&paths.state_dir())
            .and_then(|()| fs.write_atomic(&file, json.to_pretty().as_bytes()))
            .map_err(|e| Error::io("write", &file, &e))
    }

    /// The contract's `access`, with since when the volume does not answer.
    #[must_use]
    pub fn to_json(&self, not_answering_since: Option<i64>) -> Json {
        Json::obj([
            ("state", Json::str(self.state.as_str())),
            ("certificate_sha1", Json::opt_str(self.certificate.clone())),
            ("changed_at", self.changed_at.map_or(Json::Null, Json::Int)),
            (
                "not_answering_since",
                not_answering_since.map_or(Json::Null, Json::Int),
            ),
        ])
    }
}

/// Why no switch may reach the volume now; `None` when one may.
///
/// One may with no record, as before grants, or with one that says
/// `granted` for the certificate dev-cache is signed with now. Runs
/// `codesign` only with a record.
#[must_use]
pub fn closed(ctx: &Ctx<'_>) -> Option<String> {
    let record = Record::load(ctx.fs, &ctx.paths)?;
    match record.state {
        State::Needed => {
            return Some("dev-cache has not been granted access to removable volumes".to_owned());
        }
        State::Denied => {
            return Some("macOS denied dev-cache access to removable volumes".to_owned());
        }
        State::Granted => {}
    }
    match ctx.sys.certificate(&ctx.exe) {
        Ok(now) if same(now.as_deref(), record.certificate.as_deref()) => None,
        Ok(_) => Some(
            "dev-cache is signed with another certificate than the one granted access to \
             removable volumes"
                .to_owned(),
        ),
        Err(e) => Some(format!(
            "cannot tell whether dev-cache may access removable volumes: {e}"
        )),
    }
}

/// Two certificates, either missing; hex compared without case.
const fn same(a: Option<&str>, b: Option<&str>) -> bool {
    match (a, b) {
        (Some(a), Some(b)) => a.eq_ignore_ascii_case(b),
        (a, b) => a.is_none() && b.is_none(),
    }
}

/// What `grant-access` came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// The job reached the volume; recorded as `granted`.
    Granted,
    /// macOS denied access; recorded as `denied`.
    Denied,
    /// No volume of the name is attached; nothing recorded.
    NoVolume,
    /// Nobody answered within [`WAIT`]; nothing recorded.
    Unanswered,
    /// Another `grant-access` still waits for an answer.
    Busy,
}

/// Asks macOS for access through the probe job and records the answer.
///
/// `waiting` is called once the job takes longer than a moment: macOS then
/// likely shows its question. In a sandbox (`sandboxed`) the volumes are
/// folders and macOS never asks: access is recorded as granted at once.
///
/// A recorded answer, or none, starts a LaunchAgent run: it reaches the
/// volume now that it may, or leaves it now that it may not, or finds it
/// not answering while the question waits on screen.
///
/// # Errors
/// When `codesign`, `ps` or `launchctl` fails, the job finds an error, or a
/// file cannot be written.
pub fn grant(ctx: &Ctx<'_>, sandboxed: bool, waiting: &dyn Fn()) -> Result<Outcome> {
    let certificate = ctx.sys.certificate(&ctx.exe)?;
    if sandboxed {
        record(ctx, State::Granted, certificate)?;
        return Ok(Outcome::Granted);
    }
    if !clean(ctx)? {
        return Ok(Outcome::Busy);
    }
    let asked = ask(ctx, waiting);
    // A job launchd keeps, maybe blocked by the question, takes nothing
    // from the answer: the next grant-access or LaunchAgent run removes it.
    if let Err(e) = stop(ctx) {
        ctx.log(&format!("grant-access: {e}"));
    }
    let outcome = match asked? {
        None => Outcome::Unanswered,
        Some((found, text)) => match found.as_str() {
            "granted" => {
                record(ctx, State::Granted, certificate)?;
                Outcome::Granted
            }
            "denied" => {
                record(ctx, State::Denied, certificate)?;
                Outcome::Denied
            }
            "no_volume" => return Ok(Outcome::NoVolume),
            _ => return Err(Error::new(text)),
        },
    };
    if let Err(e) = ctx.sys.agent_kickstart() {
        ctx.log(&format!("grant-access: {e}"));
    }
    Ok(outcome)
}

/// Starts the job and waits up to [`WAIT`] for what it found, `(outcome,
/// text)`; `None` when nothing came.
fn ask(ctx: &Ctx<'_>, waiting: &dyn Fn()) -> Result<Option<(String, String)>> {
    let [plist, result, owner] = ctx.paths.access_probe_files();
    write(ctx.fs, &ctx.paths, &owner, &own(ctx)?.to_pretty())?;
    remove(ctx.fs, &result)?;
    write(ctx.fs, &ctx.paths, &plist, &plist_text(ctx, &result))?;
    ctx.sys.job_start(&plist)?;
    ctx.log(&format!("grant-access: started {}", probe_label()));
    let start = ctx.sys.now();
    let mut told = false;
    loop {
        if let Some(found) = read_result(ctx.fs, &result) {
            return Ok(Some(found));
        }
        let waited = ctx.sys.now().duration_since(start).unwrap_or_default();
        if waited >= WAIT {
            return Ok(None);
        }
        if waited >= QUIET && !told {
            waiting();
            told = true;
        }
        ctx.sys.sleep(POLL);
    }
}

/// Removes the job and then its files, the owner last.
fn stop(ctx: &Ctx<'_>) -> Result<()> {
    ctx.sys.job_stop(&probe_label())?;
    for file in ctx.paths.access_probe_files() {
        remove(ctx.fs, &file)?;
    }
    Ok(())
}

/// Removes a probe job and its files when the `grant-access` that started
/// it no longer runs: stopped, or killed. Returns `false`, and leaves them,
/// while it runs. Each LaunchAgent run calls it too.
///
/// # Errors
/// When `ps` or `launchctl` fails, or a file cannot be removed.
pub fn clean(ctx: &Ctx<'_>) -> Result<bool> {
    let [_, _, owner] = ctx.paths.access_probe_files();
    let Ok(text) = ctx.fs.read_to_string(&owner) else {
        return Ok(true);
    };
    let named = Json::parse(&text).ok().and_then(|json| {
        Some((
            u32::try_from(json.get("pid")?.as_i64()?).ok()?,
            json.get("started_at")?.as_i64()?,
        ))
    });
    if let Some((pid, started_at)) = named {
        let table = ctx.sys.process_table()?;
        // A later process that got the same pid does not count.
        if table
            .iter()
            .any(|p| p.pid == pid && p.started_at.abs_diff(started_at) <= 2)
        {
            return Ok(false);
        }
    }
    ctx.log(&format!(
        "removing {}, left by a grant-access that was stopped",
        probe_label()
    ));
    stop(ctx)?;
    Ok(true)
}

/// This process, as the owner file names it.
fn own(ctx: &Ctx<'_>) -> Result<Json> {
    let pid = ctx.sys.own_pid();
    let me = ctx
        .sys
        .process_table()?
        .into_iter()
        .find(|p| p.pid == pid)
        .ok_or_else(|| Error::new(format!("ps does not list this process ({pid})")))?;
    Ok(Json::obj([
        ("pid", Json::Int(i64::from(pid))),
        ("started_at", Json::Int(me.started_at)),
    ]))
}

/// The job's property list: this program, run by launchd as the
/// LaunchAgent is, with no program between them, once.
fn plist_text(ctx: &Ctx<'_>, result: &Path) -> String {
    let string = |s: &str| format!("        <string>{}</string>\n", agent::xml(s));
    let arguments: String = [
        ctx.exe.display().to_string(),
        PROBE_ARG.to_owned(),
        ctx.paths.volumes_dir().display().to_string(),
        ctx.paths.volume_name().to_owned(),
        result.display().to_string(),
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

/// What the job wrote, once it wrote it whole.
fn read_result(fs: &dyn Fs, file: &Path) -> Option<(String, String)> {
    let json = Json::parse(&fs.read_to_string(file).ok()?).ok()?;
    Some((
        json.get("outcome")?.as_str()?.to_owned(),
        json.get("text")?.as_str().unwrap_or_default().to_owned(),
    ))
}

/// Records `state` for `certificate`, and rewrites Agent Watch's state file
/// with it. Under the lock, which it waits for up to [`WAIT`], not the
/// usual limit: a LaunchAgent run that waits for the same answer holds it
/// until then.
fn record(ctx: &Ctx<'_>, state: State, certificate: Option<String>) -> Result<()> {
    let _lock = lock::acquire(&ctx.paths, ctx.sys, WAIT)?;
    let now = events::secs(ctx.sys.now());
    let changed_at = match Record::load(ctx.fs, &ctx.paths) {
        Some(last) if last.state == state => last.changed_at.or(Some(now)),
        _ => Some(now),
    };
    Record {
        state,
        certificate,
        changed_at,
    }
    .save(ctx.fs, &ctx.paths)?;
    ctx.log(&format!("access to removable volumes: {}", state.as_str()));
    adapter::write(ctx, &adapter::Update::default());
    Ok(())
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

/// What the probe job does: reads the first mount point named `name` under
/// `volumes`, and writes what came of it to `result`. macOS asks, if it
/// asks, in the name of this process, which launchd started.
pub fn answer(volumes: &Path, name: &str, result: &Path) {
    let paths = Paths::new(PathBuf::from("/"), volumes.to_path_buf(), name.to_owned());
    let (outcome, text) = found(&volume::mounted(&RealFs, &paths), name);
    let json = Json::obj([("outcome", Json::str(outcome)), ("text", Json::str(text))]);
    let _ = RealFs.write_atomic(result, json.to_pretty().as_bytes());
}

/// `granted` when the first of `mounts` can be listed, `denied` when macOS
/// refuses it, `no_volume` without one, else `failed`; and a text.
fn found(mounts: &[PathBuf], name: &str) -> (&'static str, String) {
    let Some(mount) = mounts.first() else {
        return ("no_volume", format!("no volume named {name} is attached"));
    };
    match std::fs::read_dir(mount) {
        Ok(_) => ("granted", format!("{} answered", mount.display())),
        Err(e) if e.raw_os_error() == Some(EPERM) => (
            "denied",
            format!("macOS denied reading {}: {e}", mount.display()),
        ),
        Err(e) => ("failed", format!("cannot read {}: {e}", mount.display())),
    }
}

#[cfg(test)]
mod tests;
