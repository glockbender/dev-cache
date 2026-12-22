//! The commands Agent Watch runs: `dev-cache adapter <command> --json
//! --contract N`.
//!
//! By its tool adapter contract (version 1): one JSON object per line on
//! standard output, the last one the `result`, and exit codes paired with
//! its `outcome` and `code`.
//!
//! `describe`, `grant-access`, `run`, `cancel`, the lifecycle commands
//! (`setup`, `repair`, `uninstall`, `start` and `stop`, in `adapter/lifecycle.rs`)
//! and `status`, which is dev-cache's own: Agent Watch reads the state file
//! ([`state`]) itself, and `status` only prints it. `describe` and `status`
//! take no lock, run no program and never touch the volume;
//! `grant-access` leaves that to its probe job (see [`crate::access`]).

mod cancel;
mod cap;
mod run;
pub mod state;
mod token;

mod lifecycle;

use std::path::{Path, PathBuf};

use crate::access::{self, Outcome};
use crate::app::Ctx;
use crate::error::Error;
use crate::fs::Fs;
use crate::json::Json;
use crate::paths::{self, AGENT_LABEL, Paths};
use crate::programs;
use crate::state::State;
use crate::sys::{SANDBOX_ENV, Sys};
use crate::tools::{Mechanism, TOOLS};

/// The contract versions this dev-cache speaks.
pub const CONTRACT: i64 = 1;

/// What a command printed, and its exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Output {
    /// The lines, the `result` last.
    pub lines: Vec<Json>,
    /// The exit code, paired with the result's `outcome` and `code`.
    pub exit_code: u8,
}

/// How a command ended: the contract's `outcome`, `code` and exit code.
#[derive(Debug, Clone, PartialEq, Eq)]
enum End {
    Done,
    /// `refused` with `code` `held` and the `holders`, exit 1.
    Held(Json),
    /// `needs_confirmation`, with its `token`, `expires_at` and `holders`,
    /// exit 0.
    Confirm {
        token: String,
        expires_at: i64,
        holders: Json,
    },
    /// `cancelled`: `adapter cancel` asked, exit 130.
    Cancelled,
    /// `refused` with `code` `arguments`, exit 2.
    Arguments,
    /// `refused` with `code` `contract`, exit 64.
    Contract,
    /// `refused` with another `code`, exit 1.
    Refused(&'static str),
    /// `refused` with `code` `busy`, exit 75.
    Busy,
    /// `failed`, exit 1.
    Failed,
    /// `failed` with a `code`, exit 1.
    FailedWith(&'static str),
}

impl End {
    fn result(&self, text: &str) -> Json {
        let text = clip(text, MAX_TEXT);
        let (outcome, code) = match *self {
            Self::Done => ("done", None),
            Self::Held(_) => ("refused", Some("held")),
            Self::Confirm { .. } => ("needs_confirmation", None),
            Self::Cancelled => ("cancelled", None),
            Self::Arguments => ("refused", Some("arguments")),
            Self::Contract => ("refused", Some("contract")),
            Self::Refused(code) => ("refused", Some(code)),
            Self::Busy => ("refused", Some("busy")),
            Self::Failed => ("failed", None),
            Self::FailedWith(code) => ("failed", Some(code)),
        };
        let mut pairs = vec![
            ("type".to_owned(), Json::str("result")),
            ("outcome".to_owned(), Json::str(outcome)),
            ("text".to_owned(), Json::str(text)),
        ];
        if let Some(code) = code {
            pairs.push(("code".to_owned(), Json::str(code)));
        }
        match self {
            Self::Held(holders) => pairs.push(("holders".to_owned(), holders.clone())),
            Self::Confirm {
                token,
                expires_at,
                holders,
            } => pairs.extend([
                ("token".to_owned(), Json::str(token)),
                ("expires_at".to_owned(), Json::Int(*expires_at)),
                ("holders".to_owned(), holders.clone()),
            ]),
            _ => {}
        }
        Json::Obj(pairs)
    }

    const fn exit_code(&self) -> u8 {
        match self {
            Self::Done | Self::Confirm { .. } => 0,
            Self::Cancelled => 130,
            Self::Arguments => 2,
            Self::Contract => 64,
            Self::Busy => 75,
            Self::Held(_) | Self::Refused(_) | Self::Failed | Self::FailedWith(_) => 1,
        }
    }
}

/// A command and the lines before its result.
type Ran = (End, String, Vec<Json>);

/// `refused` `other_copy` when the LaunchAgent runs another copy of
/// dev-cache: what this one changes, the service would not use.
fn other_copy(ctx: &Ctx<'_>) -> Option<Ran> {
    crate::agent::other_copy(ctx).map(|theirs| other_copy_refusal(ctx, &theirs))
}

fn other_copy_refusal(ctx: &Ctx<'_>, theirs: &Path) -> Ran {
    let text = format!(
        "The service runs another copy of dev-cache, {}; this one, {}, changes nothing until \
         its setup moves the service to it",
        theirs.display(),
        ctx.exe.display()
    );
    (End::Refused("other_copy"), text, Vec::new())
}

/// The most of a result's text that is printed: a line is at most 64 KB.
const MAX_TEXT: usize = 4096;

/// `text`, cut to at most `max` bytes at a character boundary, with `…`
/// when cut.
fn clip(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let room = max.saturating_sub('…'.len_utf8());
    let end = text
        .char_indices()
        .map(|(at, c)| at + c.len_utf8())
        .take_while(|&end| end <= room)
        .last()
        .unwrap_or(0);
    format!("{}…", text.get(..end).unwrap_or_default())
}

/// The `result` line of a command the hang watcher took over: it ends
/// then, with exit 1.
#[must_use]
pub fn stopped() -> Json {
    End::Failed.result(&crate::watch::stopped())
}

/// The paths the hang watcher looks with for `adapter <args>`.
///
/// Only for the commands that take the lock and may reach the volume:
/// `run`, `setup`, `repair` and `uninstall`. The volume is the one the settings name; for
/// `setup`, the one its answers name, else that, else `init`'s.
#[must_use]
pub fn watched(args: &[String], fs: &dyn Fs, paths: Paths) -> Option<Paths> {
    let command = args.first()?.as_str();
    if !["run", "setup", "repair", "uninstall"].contains(&command) {
        return None;
    }
    let set_up = State::load(fs, &paths)
        .ok()
        .flatten()
        .map(|s| s.volume_name);
    let name = if command == "setup" {
        let answered = args
            .iter()
            .position(|a| a == "--answers")
            .and_then(|at| args.get(at + 1))
            .and_then(|file| answered_volume(fs, Path::new(file)).ok().flatten());
        answered
            .or(set_up)
            .unwrap_or_else(|| paths::DEFAULT_VOLUME_NAME.to_owned())
    } else {
        set_up?
    };
    Some(paths.with_volume_name(&name))
}

/// What a command runs with.
pub struct Env<'a> {
    /// The environment's variables.
    pub get: &'a dyn Fn(&str) -> Option<String>,
    /// The file system.
    pub fs: &'a dyn Fs,
    /// The operating system, sandboxed as the environment asks.
    pub sys: &'a dyn Sys,
    /// This program.
    pub exe: PathBuf,
}

/// Runs `adapter <args>` in `env`. Lines that tell how a long command goes
/// are passed to `progress` at once; the others come in the output.
pub fn run(args: &[String], env: &Env<'_>, progress: &dyn Fn(&Json)) -> Output {
    run_with_output(args, env, progress, |_| ())
}

pub(crate) fn run_with_output(
    args: &[String],
    env: &Env<'_>,
    progress: &dyn Fn(&Json),
    emit: impl FnOnce(&[Json]),
) -> Output {
    let (get, fs) = (env.get, env.fs);
    // Every line within the contract's 64 KB, as it comes.
    let progress = &|line: &Json| progress(&cap::line(line.clone()));
    // Agent Watch can send SIGTERM when cancel finds no registration.
    let ((end, text, lines), _watch) = match parse(args) {
        Err((end, text)) => ((end, text, Vec::new()), None),
        Ok(Command::Describe) => (describe(get, fs), None),
        Ok(Command::Status) => (status(get, fs), None),
        Ok(Command::GrantAccess { answers }) => cancellable(env, |paths| {
            grant_access(env, paths, answers.as_deref(), progress)
        }),
        Ok(Command::Run { action, confirm }) => cancellable(env, |paths| {
            run::run(env, paths, &action, confirm.as_deref(), progress)
        }),
        Ok(Command::Lifecycle {
            name,
            answers,
            confirm,
        }) => cancellable(env, |paths| {
            lifecycle::run(
                env,
                &paths,
                name,
                answers.as_deref(),
                confirm.as_deref(),
                progress,
            )
        }),
        Ok(Command::Cancel { pid }) => (cancel::cancel(env, pid), None),
    };
    let (lines, exit_code) = printed(&end, &text, lines);
    emit(&lines);
    Output { lines, exit_code }
}

/// `lines` and the result `end` and `text` make, each within 64 KB, and
/// the exit code of the result as printed: one the cap turned `failed` (a
/// question too long for a line) exits as a failure, not as the question.
fn printed(end: &End, text: &str, mut lines: Vec<Json>) -> (Vec<Json>, u8) {
    let result = end.result(text);
    let outcome = |l: &Json| l.get("outcome").cloned();
    let meant = outcome(&result);
    lines.push(result);
    let lines: Vec<Json> = lines.into_iter().map(cap::line).collect();
    let exit_code = if lines.last().and_then(outcome) == meant {
        end.exit_code()
    } else {
        End::Failed.exit_code()
    };
    (lines, exit_code)
}

fn cancellable<'a>(
    env: &Env<'a>,
    run: impl FnOnce(Paths) -> Ran,
) -> (Ran, Option<cancel::Watching<'a>>) {
    match env_paths(env.get) {
        Ok(paths) => {
            let watch = cancel::watch(env, &paths);
            (run(paths), watch)
        }
        Err((end, text)) => ((end, text, Vec::new()), None),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Command {
    Describe,
    Status,
    GrantAccess {
        /// Agent Watch's answers file, which names the volume before setup.
        answers: Option<PathBuf>,
    },
    Run {
        /// One of [`run::ACTIONS`].
        action: String,
        /// The token of a confirmation, for `eject-force`.
        confirm: Option<String>,
    },
    Cancel {
        /// The process of the command to cancel.
        pid: u32,
    },
    /// One of [`lifecycle::COMMANDS`].
    Lifecycle {
        name: &'static str,
        /// Agent Watch's answers file, for `setup`.
        answers: Option<PathBuf>,
        /// The token of a confirmation.
        confirm: Option<String>,
    },
}

/// `<command> --json --contract N`, in any order after the command.
fn parse(args: &[String]) -> Result<Command, (End, String)> {
    let usage = |text: String| (End::Arguments, text);
    let Some((name, rest)) = args.split_first() else {
        return Err(usage("adapter needs a command".to_owned()));
    };
    let mut json = false;
    let mut contract = None;
    let mut answers = None;
    let mut action = None;
    let mut confirm = None;
    let mut pid = None;
    // Told after the version: a newer Agent Watch's arguments are not
    // known here, and its version is what it must hear about.
    let mut unknown = None;
    let mut rest = rest.iter();
    while let Some(arg) = rest.next() {
        match arg.as_str() {
            "--json" => json = true,
            "--answers" if name == "grant-access" || name == "setup" => {
                let file = rest
                    .next()
                    .ok_or_else(|| usage("--answers needs a file".to_owned()))?;
                answers = Some(PathBuf::from(file));
            }
            "--confirm" if name == "run" || lifecycle::CONFIRMED.contains(&name.as_str()) => {
                let token = rest
                    .next()
                    .ok_or_else(|| usage("--confirm needs a token".to_owned()))?;
                confirm = Some(token.clone());
            }
            "--pid" if name == "cancel" => {
                let n = rest
                    .next()
                    .ok_or_else(|| usage("--pid needs a process id".to_owned()))?;
                pid = Some(
                    n.parse::<u32>()
                        .ok()
                        .filter(|&n| n > 0)
                        .ok_or_else(|| usage(format!("`{n}` is not a process id")))?,
                );
            }
            "--contract" => {
                let n = rest
                    .next()
                    .ok_or_else(|| usage("--contract needs a version".to_owned()))?;
                contract = Some(
                    n.parse::<i64>()
                        .map_err(|_| usage(format!("`{n}` is not a contract version")))?,
                );
            }
            other if name == "run" && action.is_none() && !other.starts_with('-') => {
                action = Some(other.to_owned());
            }
            other => {
                unknown.get_or_insert_with(|| other.to_owned());
            }
        }
    }
    let Some(contract) = contract else {
        return Err(usage("adapter needs --contract".to_owned()));
    };
    if contract != CONTRACT {
        return Err((
            End::Contract,
            format!("this dev-cache speaks contract {CONTRACT}, not {contract}"),
        ));
    }
    let command = match name.as_str() {
        "describe" => Command::Describe,
        "status" => Command::Status,
        "grant-access" => Command::GrantAccess { answers },
        "run" => match action {
            Some(a) if confirm.is_some() && !run::CONFIRMED.contains(&a.as_str()) => {
                return Err(usage(format!("`{a}` takes no --confirm")));
            }
            Some(a) if run::ACTIONS.contains(&a.as_str()) => Command::Run { action: a, confirm },
            Some(a) => return Err(usage(format!("unknown action `{a}`"))),
            None => return Err(usage("run needs an action".to_owned())),
        },
        "cancel" => match pid {
            Some(pid) => Command::Cancel { pid },
            None => return Err(usage("cancel needs --pid".to_owned())),
        },
        n => match lifecycle::COMMANDS.iter().find(|c| **c == n) {
            Some(&"setup") if answers.is_none() => {
                return Err(usage("setup needs --answers".to_owned()));
            }
            Some(name) => Command::Lifecycle {
                name,
                answers,
                confirm,
            },
            None => return Err(usage(format!("unknown adapter command `{n}`"))),
        },
    };
    if let Some(arg) = unknown {
        return Err(usage(format!("unknown argument `{arg}`")));
    }
    if !json {
        return Err(usage("adapter needs --json".to_owned()));
    }
    Ok(command)
}

/// The paths of this environment, or how the command ends without them.
fn env_paths(get: &dyn Fn(&str) -> Option<String>) -> Result<Paths, (End, String)> {
    if let Err(e) = paths::adapter_sandbox(get) {
        return Err((End::Refused("sandbox"), e.message().to_owned()));
    }
    Paths::from_env(get).map_err(|e| (End::Failed, e.message().to_owned()))
}

/// What dev-cache tells about itself. It reads no file but the programs it
/// looks for, and never one under the volumes folder or behind the link.
fn describe(get: &dyn Fn(&str) -> Option<String>, fs: &dyn Fs) -> Ran {
    let paths = match env_paths(get) {
        Ok(p) => p,
        Err((end, text)) => return (end, text, Vec::new()),
    };
    let version = env!("CARGO_PKG_VERSION");
    let line = Json::obj([
        ("type", Json::str("describe")),
        ("contract", Json::Int(CONTRACT)),
        (
            "tool",
            Json::obj([
                ("id", Json::str("dev-cache")),
                ("version", Json::str(version)),
            ]),
        ),
        ("sandbox", Json::Bool(true)),
        (
            "service",
            Json::obj([
                ("kind", Json::str("launchd")),
                ("label", Json::str(AGENT_LABEL)),
            ]),
        ),
        ("requirements", requirements(get, fs, &paths)),
        (
            "access",
            Json::obj([
                ("kind", Json::str("removable_volumes")),
                ("title", Json::str("Access to removable volumes")),
            ]),
        ),
        ("setup", lifecycle::described(fs, &paths)),
        ("actions", run::described()),
        ("agent_hook", agent_hook()),
        ("rollback_floor", Json::Null),
    ]);
    (End::Done, format!("dev-cache {version}"), vec![line])
}

/// The agent hook `dev-cache hook` (see [`crate::hook`]), as the contract
/// has `describe` declare it: Agent Watch turns the triggers into each
/// agent's events and writes the hook entry.
fn agent_hook() -> Json {
    Json::obj([
        (
            "triggers",
            Json::Arr(vec![Json::str("tool_failure"), Json::str("turn_start")]),
        ),
        ("arguments", Json::Arr(vec![Json::str(crate::hook::ARG)])),
        ("timeout", Json::Int(5)),
        ("output_reaches_agent", Json::Bool(true)),
        ("optional", Json::Bool(true)),
        (
            "purpose",
            Json::str(
                "Tells agents when errors come from the cache disk, so that they rerun instead of fixing",
            ),
        ),
    ])
}

/// `go`, `cargo`, `rustup` and `git`: where each is, and the tools that need
/// it.
fn requirements(get: &dyn Fn(&str) -> Option<String>, fs: &dyn Fs, paths: &Paths) -> Json {
    let dirs = programs::search_dirs(
        get("PATH").as_deref(),
        paths.home(),
        get("CARGO_HOME").as_deref(),
    );
    let link = paths.link();
    // The real volumes folder too: a sandbox moves only the one dev-cache
    // uses, and a program on a real volume may still be in `PATH`.
    let avoid = [link.as_path(), paths.volumes_dir(), Path::new("/Volumes")];
    let ids = |keep: &dyn Fn(&crate::tools::Tool) -> bool| -> Vec<Json> {
        TOOLS
            .iter()
            .filter(|t| keep(t))
            .map(|t| Json::str(t.id))
            .collect()
    };
    let found = |program: &str| {
        Json::opt_str(programs::find(fs, program, &dirs, &avoid).map(|p| p.display().to_string()))
    };
    let entry = |program: &str, needed_for: Option<Vec<Json>>| {
        let mut pairs = vec![
            ("program".to_owned(), Json::str(program)),
            ("found".to_owned(), found(program)),
        ];
        if let Some(ids) = needed_for {
            pairs.push(("needed_for".to_owned(), Json::Arr(ids)));
        }
        Json::Obj(pairs)
    };
    Json::Arr(vec![
        entry(
            "go",
            Some(ids(&|t| matches!(t.mechanism, Mechanism::GoEnv(_)))),
        ),
        entry(
            "cargo",
            Some(ids(&|t| t.needs.is_some_and(|n| n.program == "cargo"))),
        ),
        // Optional: with it, doctor checks every toolchain, not only the
        // default one.
        entry("rustup", None),
        // Lists an added repository's worktrees for the `.build` links.
        entry(
            "git",
            Some(ids(&|t| matches!(t.mechanism, Mechanism::Link(_)))),
        ),
    ])
}

/// Prints the state file as the last service run or command wrote it.
fn status(get: &dyn Fn(&str) -> Option<String>, fs: &dyn Fs) -> Ran {
    let paths = match env_paths(get) {
        Ok(p) => p,
        Err((end, text)) => return (end, text, Vec::new()),
    };
    let file = paths.adapter_state_file();
    match fs.read_to_string(&file) {
        Ok(text) => match Json::parse(&text) {
            Ok(doc) => {
                let line = doc
                    .get("status")
                    .and_then(|s| s.get("line"))
                    .and_then(Json::as_str)
                    .unwrap_or("state read")
                    .to_owned();
                let out = Json::obj([("type", Json::str("state")), ("state", doc)]);
                (End::Done, line, vec![out])
            }
            Err(e) => (
                End::Failed,
                format!("{} is not JSON: {e}", file.display()),
                Vec::new(),
            ),
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => not_written(fs, &paths),
        Err(e) => (
            End::Failed,
            Error::io("read", &file, &e).message().to_owned(),
            Vec::new(),
        ),
    }
}

/// Asks macOS for access to removable volumes through a probe job (see
/// [`access::grant`]), on the volume the answers file names, else the one
/// in dev-cache's settings. The access step comes before setup, which
/// reads and writes the volume; the answers are then the ones setup takes,
/// and with no volume among them, the name `init` uses by default.
fn grant_access(
    env: &Env<'_>,
    paths: Paths,
    answers: Option<&Path>,
    progress: &dyn Fn(&Json),
) -> Ran {
    let answered = match answers.map(|file| answered_volume(env.fs, file)) {
        Some(Err((end, text))) => return (end, text, Vec::new()),
        Some(Ok(name)) => name,
        None => None,
    };
    let set_up = match State::load(env.fs, &paths) {
        Ok(state) => state.map(|s| s.volume_name),
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    let volume_name = match (answered, set_up, answers) {
        (Some(name), _, _) | (None, Some(name), _) => name,
        (None, None, Some(_)) => paths::DEFAULT_VOLUME_NAME.to_owned(),
        (None, None, None) => {
            return (
                End::Refused("not_set_up"),
                "dev-cache is not set up: run `dev-cache init`, or pass the answers file"
                    .to_owned(),
                Vec::new(),
            );
        }
    };
    let ctx = Ctx {
        paths: paths.with_volume_name(&volume_name),
        fs: env.fs,
        sys: env.sys,
        exe: env.exe.clone(),
    };
    // The record is this copy's signature's, and the service's would not
    // match it.
    if let Some(ran) = other_copy(&ctx) {
        return ran;
    }
    // Either sandbox: its volumes are folders, and macOS never asks.
    let sandboxed =
        (env.get)(paths::ADAPTER_SANDBOX_ENV).is_some() || (env.get)(SANDBOX_ENV).is_some();
    let waiting = || {
        progress(&Json::obj([
            ("type", Json::str("progress")),
            (
                "text",
                Json::str("Waiting for your answer in the macOS dialog"),
            ),
        ]));
    };
    let granted = access::grant(&ctx, sandboxed, &waiting);
    let (end, text) = match granted {
        Ok(Outcome::Granted) => (
            End::Done,
            "dev-cache may access removable volumes".to_owned(),
        ),
        Ok(Outcome::Denied) => (
            End::Refused("denied"),
            "macOS denied dev-cache access to removable volumes. To allow it: System Settings > \
             Privacy & Security > Files & Folders > dev-cache > Removable Volumes."
                .to_owned(),
        ),
        Ok(Outcome::NoVolume) => (
            End::Refused("no_volume"),
            format!("The {volume_name} disk is not attached: attach it, then allow access."),
        ),
        Ok(Outcome::Unanswered) => (
            End::FailedWith("unanswered"),
            "Nobody answered the macOS dialog within 5 minutes. If it is still on screen, \
             answer it, then allow access again."
                .to_owned(),
        ),
        Ok(Outcome::Unrecorded) => (
            End::Busy,
            "macOS answered, but another dev-cache run held its lock for 5 minutes, so the \
             answer is not recorded: allow access again."
                .to_owned(),
        ),
        Ok(Outcome::OtherCopy(theirs)) => return other_copy_refusal(&ctx, &theirs),
        Ok(Outcome::Busy) => (
            End::Busy,
            "Another grant-access, or the macOS dialog an earlier one raised, is waiting for an \
             answer."
                .to_owned(),
        ),
        Ok(Outcome::Cancelled) => (
            End::Cancelled,
            "Cancelled: nothing is recorded. If the macOS dialog is still on screen, answer it, \
             then allow access again."
                .to_owned(),
        ),
        Err(e) => (End::Failed, e.message().to_owned()),
    };
    (end, text, Vec::new())
}

/// The volume's name the answers file gives, `None` when it gives none.
/// Other answers are setup's.
fn answered_volume(fs: &dyn Fs, file: &Path) -> Result<Option<String>, (End, String)> {
    let refuse = |why: String| (End::Refused("answers"), why);
    let text = fs
        .read_to_string(file)
        .map_err(|e| refuse(Error::io("read", file, &e).message().to_owned()))?;
    let Ok(Json::Obj(pairs)) = Json::parse(&text) else {
        return Err(refuse(format!("{} is not a JSON object", file.display())));
    };
    let Some((_, value)) = pairs.iter().find(|(k, _)| k == "volume") else {
        return Ok(None);
    };
    let name = value
        .as_str()
        .ok_or_else(|| refuse("Volume name: the answer is not text".to_owned()))?;
    paths::check_volume_name(name).map_err(|why| refuse(format!("Volume name: {why}")))?;
    Ok(Some(name.to_owned()))
}

/// [`status`] without a state file.
fn not_written(fs: &dyn Fs, paths: &Paths) -> Ran {
    match State::load(fs, paths) {
        Ok(None) => (
            End::Refused("not_set_up"),
            "dev-cache is not set up".to_owned(),
            Vec::new(),
        ),
        Ok(Some(_)) => (
            End::Done,
            "no state written yet: the LaunchAgent writes it on its next run".to_owned(),
            Vec::new(),
        ),
        Err(e) => (End::Failed, e.message().to_owned(), Vec::new()),
    }
}

#[cfg(test)]
mod tests;
