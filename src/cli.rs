//! Argument parsing and command dispatch.

use std::fmt::Write as _;
use std::path::PathBuf;
use std::time::Duration;

use crate::adapter::state as adapter;
use crate::agent;
use crate::app::Ctx;
use crate::doctor;
use crate::eject;
use crate::error::{Error, Result};
use crate::events;
use crate::force::Holding;
use crate::json::Json;
use crate::lock;
use crate::logs;
use crate::ops::{self, Adopt, InitOptions, LeftUnmarked};
use crate::output::{Prompt, Report};
use crate::prune::{self, Disk};
use crate::state::State;
use crate::status;
use crate::switch;
use crate::tools::{self, TOOLS, Tool};
use crate::update::Options;
use crate::volume::{self, Volume};

/// Usage text.
pub const USAGE: &str = "\
dev-cache — keep rebuildable developer caches on an external APFS volume

Usage: dev-cache [--json] <command> [options]

Commands:
  init [--enable T,..] [--disable T,..] [--volume NAME] [--yes]
                     first setup; interactive checklist in a terminal
  enable <tool>...   point tools at ~/dev-cache/<tool>
  disable <tool>...  restore the tools' previous settings
  switch [--wait S]  point ~/dev-cache at the right target (run by the LaunchAgent)
  switch --force [--yes]
                     move ~/dev-cache onto the attached volume now; stops
                     Cargo and Swift builds and tart that hold the move
                     (after a confirmation, or with --yes); Go runs on
                     across it
  eject [--timeout S] [--force [--yes]]
                     wait for Cargo and Swift builds, flip to local, wait
                     for open files, unmount the volume; --force then stops
                     what still holds it (after a confirmation, or with
                     --yes)
  update [--check | --from FOLDER | --rollback | --force]
                     install the latest release, check, install local source,
                     restore the last pair, or accept losing a local fix
  status             where ~/dev-cache points and why
  spotlight status|off|on
                     show or change Spotlight indexing for the entire marked
                     volume (off/on use sudo when a change is needed)
  hook               the agent hook Agent Watch installs: reads the hook's
                     JSON on stdin, tells the agent once when errors come
                     from the cache disk, always exits 0
  doctor [--fix]     check (and repair) the whole setup
  prune [--local|--external] [--older-than DAYS] [--dry-run]
                     remove Cargo and SwiftPM build folders that nothing uses
                     and that had no build for 7 days on the volume, 1 day in
                     the local folder (or DAYS), and SwiftPM ones of packages
                     gone; on one disk only with --local or --external
  prune --all [--local|--external] [--dry-run] [--yes]
                     delete for good everything the caches hold there, except
                     tart VMs (after a confirmation, or with --yes)
  prune --auto on|off
                     run `prune` once a day by itself (off unless turned on)
  swiftpm add|remove <repo>
                     link .build in every worktree of a Swift package
                     repository, now and as worktrees are made (or stop)
  swiftpm link|unlink <package>
                     link one package's .build into ~/dev-cache/swiftpm
                     (only a missing or empty one), or remove that link
  uninstall [--yes]  restore every tool, remove the LaunchAgent and link; keep data
  tools              list supported tools
  agent              what the LaunchAgent runs: re-apply app variables, then switch
  adapter <describe|status> --json --contract 1
                     Agent Watch's tool adapter commands (JSON lines)

Tools: go-build, go-mod, cargo-build, tart, huggingface, uv, swiftpm, uv-isolated
";

/// A parsed command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// `init`.
    Init {
        /// `--enable`.
        enable: Vec<&'static Tool>,
        /// `--disable`.
        disable: Vec<&'static Tool>,
        /// `--volume`.
        volume: Option<String>,
        /// `--yes`.
        yes: bool,
    },
    /// `enable`.
    Enable(Vec<&'static Tool>),
    /// `disable`.
    Disable(Vec<&'static Tool>),
    /// `switch`.
    Switch(Duration),
    /// `switch --force`, with whether `--yes` was given.
    SwitchForce(bool),
    /// `eject`.
    Eject {
        /// `--timeout`.
        timeout: Duration,
        /// `--force`.
        force: bool,
        /// `--yes`.
        yes: bool,
    },
    /// Install or check a tagged release, local build or previous pair.
    Update(Options),
    /// Only for the installer, after it replaces a registered copy.
    RenewService,
    /// `status`.
    Status,
    /// `spotlight status` (None), `on` or `off`.
    Spotlight(Option<bool>),
    /// `doctor`.
    Doctor(bool),
    /// `prune`.
    Prune {
        /// `--local` or `--external`; `None`: both disks.
        only: Option<Disk>,
        /// `--older-than`.
        older_than_days: Option<u64>,
        /// `--dry-run`.
        dry_run: bool,
    },
    /// `prune --auto on|off`.
    PruneAuto(bool),
    /// One pass of the daily cleaning, which the LaunchAgent's run starts.
    Clean,
    /// `prune --all`.
    PruneAll {
        /// `--local` or `--external`; `None`: both disks.
        only: Option<Disk>,
        /// `--dry-run`.
        dry_run: bool,
        /// `--yes`.
        yes: bool,
    },
    /// `swiftpm <command> <path>`.
    Swiftpm(crate::swiftpm::Command, PathBuf),
    /// `uninstall`.
    Uninstall(bool),
    /// `tools`.
    Tools,
    /// `agent`.
    Agent,
    /// `help`.
    Help,
    /// `--version`.
    Version,
}

/// Parsed arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cli {
    /// `--json`.
    pub json: bool,
    /// The command.
    pub command: Command,
}

impl Cli {
    pub(crate) fn prompt<'a>(&self, terminal: &'a dyn Prompt) -> &'a dyn Prompt {
        if self.json && matches!(self.command, Command::Update(_) | Command::Spotlight(_)) {
            &crate::update::Silent
        } else {
            terminal
        }
    }
}

fn tool_list(text: &str) -> Result<Vec<&'static Tool>> {
    text.split(',')
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|id| {
            tools::find(id).ok_or_else(|| {
                Error::usage(format!("unknown tool `{id}`; known: {}", tools::ids()))
            })
        })
        .collect()
}

/// The longest wait accepted: a deadline past the clock's range would
/// panic, and a year is as good as forever here.
const MAX_SECONDS: u64 = 365 * 24 * 3600;

fn seconds(text: &str) -> Result<Duration> {
    text.parse::<u64>()
        .map(|s| Duration::from_secs(s.min(MAX_SECONDS)))
        .map_err(|_| Error::usage(format!("not a number of seconds: {text}")))
}

/// Arguments of one command, split into words and `--options`.
struct Args<'a> {
    name: &'a str,
    words: Vec<&'a str>,
    opts: Vec<(&'a str, Option<String>)>,
}

impl<'a> Args<'a> {
    fn split(name: &'a str, rest: impl Iterator<Item = &'a str>) -> Result<Self> {
        let mut words = Vec::new();
        let mut opts = Vec::new();
        let mut rest = rest;
        while let Some(arg) = rest.next() {
            let Some(flag) = arg.strip_prefix("--") else {
                words.push(arg);
                continue;
            };
            let (key, inline) = flag
                .split_once('=')
                .map_or((flag, None), |(k, v)| (k, Some(v.to_owned())));
            let takes_value = matches!(
                key,
                "enable"
                    | "disable"
                    | "volume"
                    | "wait"
                    | "timeout"
                    | "older-than"
                    | "auto"
                    | "from"
            );
            let value = match (takes_value, inline) {
                (true, Some(v)) => Some(v),
                (true, None) => Some(
                    rest.next()
                        .ok_or_else(|| Error::usage(format!("--{key} needs a value")))?
                        .to_owned(),
                ),
                (false, Some(_)) => return Err(Error::usage(format!("--{key} takes no value"))),
                (false, None) => None,
            };
            opts.push((key, value));
        }
        Ok(Self { name, words, opts })
    }

    fn only(&self, options: &[&str], words_allowed: bool) -> Result<()> {
        if let Some((bad, _)) = self.opts.iter().find(|(k, _)| !options.contains(k)) {
            return Err(Error::usage(format!(
                "`{}` does not take --{bad}",
                self.name
            )));
        }
        match self.words.first() {
            Some(w) if !words_allowed => Err(Error::usage(format!(
                "`{}` takes no argument `{w}`",
                self.name
            ))),
            _ => Ok(()),
        }
    }

    fn value(&self, key: &str) -> Option<String> {
        self.opts
            .iter()
            .rev()
            .find(|(k, _)| *k == key)
            .and_then(|(_, v)| v.clone())
    }

    fn flag(&self, key: &str) -> bool {
        self.opts.iter().any(|(k, _)| *k == key)
    }

    fn tools(&self, key: &str) -> Result<Vec<&'static Tool>> {
        self.value(key).map_or(Ok(Vec::new()), |v| tool_list(&v))
    }

    fn secs(&self, key: &str, default: Duration) -> Result<Duration> {
        self.value(key).map_or(Ok(default), |v| seconds(&v))
    }
}

/// `prune`: where (`--local`, `--external`, or both disks) and how much
/// (what is stale, or `--all`) are separate choices.
fn prune_command(a: &Args<'_>) -> Result<Command> {
    if let Some(value) = a.value("auto") {
        a.only(&["auto"], false)?;
        return match value.as_str() {
            "on" => Ok(Command::PruneAuto(true)),
            "off" => Ok(Command::PruneAuto(false)),
            _ => Err(Error::usage(format!(
                "`prune --auto` takes on or off, not `{value}`"
            ))),
        };
    }
    a.only(
        &["local", "external", "all", "older-than", "dry-run", "yes"],
        false,
    )?;
    let only = match (a.flag("local"), a.flag("external")) {
        (true, true) => {
            return Err(Error::usage(
                "`prune` takes --local or --external; without either it prunes both disks",
            ));
        }
        (true, false) => Some(Disk::Local),
        (false, true) => Some(Disk::External),
        (false, false) => None,
    };
    let dry_run = a.flag("dry-run");
    if a.flag("all") {
        if a.value("older-than").is_some() {
            return Err(Error::usage("`prune --all` takes no --older-than"));
        }
        return Ok(Command::PruneAll {
            only,
            dry_run,
            yes: a.flag("yes"),
        });
    }
    // `prune --local --yes` emptied the local folder once: a script that
    // still says so must not pass for having done it.
    if a.flag("yes") {
        return Err(Error::usage(
            "`prune` takes --yes only with --all: without it only stale build folders go, \
             unasked. To empty the local folder: `dev-cache prune --local --all --yes`",
        ));
    }
    let older_than_days = a
        .value("older-than")
        .map(|v| {
            v.parse::<u64>()
                .map_err(|_| Error::usage(format!("not a number of days: {v}")))
        })
        .transpose()?;
    Ok(Command::Prune {
        only,
        older_than_days,
        dry_run,
    })
}

fn update_options(a: &Args<'_>) -> Result<Options> {
    a.only(&["check", "rollback", "from", "force"], false)?;
    match a.opts.as_slice() {
        [] => Ok(Options::Release { force: false }),
        [("force", _)] => Ok(Options::Release { force: true }),
        [("rollback", _)] => Ok(Options::Rollback),
        [("check", _)] => Ok(Options::Check),
        [("from", Some(dir))] if !dir.is_empty() && !dir.starts_with("--") => {
            Ok(Options::Local(dir.into()))
        }
        _ => Err(Error::usage(
            "use update with one of --check, --rollback, --from FOLDER or --force",
        )),
    }
}

fn command(a: &Args<'_>) -> Result<Command> {
    Ok(match a.name {
        "init" => {
            a.only(&["enable", "disable", "volume", "yes"], false)?;
            let (enable, disable) = (a.tools("enable")?, a.tools("disable")?);
            if let Some(both) = enable.iter().find(|t| disable.contains(t)) {
                return Err(Error::usage(format!(
                    "{} is both enabled and disabled",
                    both.id
                )));
            }
            Command::Init {
                enable,
                disable,
                volume: a.value("volume"),
                yes: a.flag("yes"),
            }
        }
        "enable" | "disable" => {
            a.only(&[], true)?;
            if a.words.is_empty() {
                return Err(Error::usage(format!(
                    "`{}` needs at least one tool: {}",
                    a.name,
                    tools::ids()
                )));
            }
            let list = tool_list(&a.words.join(","))?;
            if a.name == "enable" {
                Command::Enable(list)
            } else {
                Command::Disable(list)
            }
        }
        "switch" => {
            a.only(&["wait", "force", "yes"], false)?;
            if a.flag("force") {
                if a.value("wait").is_some() {
                    return Err(Error::usage("`switch --force` takes no --wait"));
                }
                Command::SwitchForce(a.flag("yes"))
            } else if a.flag("yes") {
                return Err(Error::usage("`switch` takes --yes only with --force"));
            } else {
                Command::Switch(a.secs("wait", Duration::ZERO)?)
            }
        }
        "update" => Command::Update(update_options(a)?),
        "prune" => prune_command(a)?,
        "spotlight" => {
            a.only(&[], true)?;
            Command::Spotlight(match a.words.as_slice() {
                ["status"] => None,
                ["on"] => Some(true),
                ["off"] => Some(false),
                _ => return Err(Error::usage("usage: dev-cache spotlight status|off|on")),
            })
        }
        name if name == crate::sys::CLEAN_ARG => {
            a.only(&[], false)?;
            Command::Clean
        }
        "eject" => {
            a.only(&["timeout", "force", "yes"], false)?;
            if a.flag("yes") && !a.flag("force") {
                return Err(Error::usage("`eject` takes --yes only with --force"));
            }
            Command::Eject {
                timeout: a.secs("timeout", Duration::from_secs(30))?,
                force: a.flag("force"),
                yes: a.flag("yes"),
            }
        }
        "doctor" => {
            a.only(&["fix"], false)?;
            Command::Doctor(a.flag("fix"))
        }
        "uninstall" => {
            a.only(&["yes"], false)?;
            Command::Uninstall(a.flag("yes"))
        }
        name => {
            let simple = match name {
                "__renew-service" => Command::RenewService,
                "status" => Command::Status,
                "tools" => Command::Tools,
                "agent" => Command::Agent,
                "--version" | "-V" => Command::Version,
                "help" | "--help" | "-h" => Command::Help,
                other => {
                    return Err(Error::usage(format!(
                        "unknown command `{other}`; see `dev-cache help`"
                    )));
                }
            };
            a.only(&[], false)?;
            simple
        }
    })
}

/// `swiftpm <command> <path>`.
fn swiftpm_command(a: &Args<'_>) -> Result<Command> {
    a.only(&[], true)?;
    let usage = || {
        Error::usage("usage: dev-cache swiftpm add|remove <repo>, swiftpm link|unlink <package>")
    };
    let (Some(word), Some(path), None) = (a.words.first(), a.words.get(1), a.words.get(2)) else {
        return Err(usage());
    };
    let sub = crate::swiftpm::Command::parse(word).ok_or_else(usage)?;
    Ok(Command::Swiftpm(sub, PathBuf::from(path)))
}

/// Parses the arguments after the program name.
///
/// # Errors
/// A usage error for unknown commands, options or tools.
pub fn parse(args: &[String]) -> Result<Cli> {
    let json = args.iter().any(|a| a == "--json");
    let mut rest = args.iter().filter(|a| *a != "--json").map(String::as_str);
    let command = match rest.next() {
        None => Command::Help,
        Some("swiftpm") => swiftpm_command(&Args::split("swiftpm", rest)?)?,
        Some(name) => command(&Args::split(name, rest)?)?,
    };
    // The question would go to standard output, into the JSON.
    if json
        && matches!(
            command,
            Command::Eject {
                force: true,
                yes: false,
                ..
            }
        )
    {
        return Err(Error::usage("`eject --force --json` needs --yes"));
    }
    if json && command == Command::SwitchForce(false) {
        return Err(Error::usage("`switch --force --json` needs --yes"));
    }
    if json
        && matches!(
            command,
            Command::PruneAll {
                dry_run: false,
                yes: false,
                ..
            }
        )
    {
        return Err(Error::usage(
            "`prune --all --json` needs --yes or --dry-run",
        ));
    }
    Ok(Cli { json, command })
}

/// Applies one checklist answer: empty accepts, numbers toggle items.
/// Returns whether the list is accepted.
///
/// # Errors
/// When the answer names an item that does not exist.
pub fn toggle(selected: &mut [bool], answer: &str) -> std::result::Result<bool, String> {
    let picks: Vec<&str> = answer.split([' ', ',']).filter(|s| !s.is_empty()).collect();
    if picks.is_empty() {
        return Ok(true);
    }
    let mut indexes = Vec::new();
    for pick in picks {
        let n: usize = pick
            .parse()
            .map_err(|_| format!("`{pick}` is not an item number"))?;
        if n == 0 || n > selected.len() {
            return Err(format!("there is no item {n}"));
        }
        indexes.push(n - 1);
    }
    for i in indexes {
        if let Some(s) = selected.get_mut(i) {
            *s = !*s;
        }
    }
    Ok(false)
}

fn yes(answer: &str) -> bool {
    matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes")
}

fn ask(prompt: &dyn Prompt, text: &str) -> Result<String> {
    prompt
        .ask(text)
        .map_err(|e| Error::new(format!("cannot read the answer: {e}")))
}

/// Interactive `init`: checklist of tools, then the volume question.
fn init_choices(
    ctx: &Ctx<'_>,
    prompt: &dyn Prompt,
    state: Option<&State>,
    given: &Command,
) -> Result<Option<InitOptions>> {
    let Command::Init {
        enable, disable, ..
    } = given
    else {
        return Ok(None);
    };
    let recorded = recorded_uuid(ctx, state);
    if recorded.is_none() {
        ops::check_uuid(ctx)?;
    }
    let views = ops::tool_views(ctx, state);
    let mut selected: Vec<bool> = views
        .iter()
        .map(|v| {
            let default = state.map_or(matches!(v.tool.id, "go-build" | "go-mod"), |_| {
                v.status.is_some()
            });
            (default || enable.contains(&v.tool)) && !disable.contains(&v.tool)
        })
        .collect();
    loop {
        let mut text = String::from("Tools to keep under ~/dev-cache:\n");
        for (i, (v, on)) in views.iter().zip(&selected).enumerate() {
            let _ = writeln!(
                text,
                "  {}. [{}] {:<12} {} — now: {}",
                i + 1,
                if *on { 'x' } else { ' ' },
                v.tool.id,
                v.tool.what,
                v.current
            );
        }
        text.push_str("Numbers toggle (e.g. `3 5`), Enter accepts: ");
        match toggle(&mut selected, &ask(prompt, &text)?) {
            Ok(true) => break,
            Ok(false) => {}
            Err(e) => {
                ask(prompt, &format!("{e}; press Enter to continue "))?;
            }
        }
    }
    let mut options = InitOptions::default();
    for (v, on) in views.iter().zip(selected) {
        if on {
            options.enable.push(v.tool);
        } else if v.status.is_some() {
            options.disable.push(v.tool);
        }
    }
    let volume = volume::probe(
        ctx.fs,
        ctx.sys,
        &ctx.paths,
        state.and_then(|s| s.volume_uuid.as_deref()),
    );
    if let Volume::Unmarked { mount } = &volume {
        match ctx.sys.volume_uuid(mount) {
            Ok(uuid) => {
                let instead = recorded
                    .filter(|old| *old != uuid)
                    .map_or_else(String::new, |old| {
                        format!(" in place of the disk set up before (UUID {old}),")
                    });
                if yes(&ask(
                    prompt,
                    &format!(
                        "Use {} (UUID {uuid}) as the dev-cache volume{instead} and mark it? [y/N] ",
                        mount.display()
                    ),
                )?) {
                    options.adopt = Adopt::Asked(uuid);
                }
            }
            // No disk a yes could name: `init` may mark the one recorded,
            // should its UUID be read by then, and no other.
            Err(e) => match recorded {
                Some(uuid) => options.adopt = Adopt::Recorded(uuid.to_owned()),
                None => return Err(ops::no_uuid(mount, &e)),
            },
        }
    }
    let plan = format!(
        "Enable: {}. Disable: {}. Go settings change for every running session at once. Apply? [y/N] ",
        names(&options.enable),
        names(&options.disable)
    );
    Ok(yes(&ask(prompt, &plan)?).then_some(options))
}

fn names(list: &[&Tool]) -> String {
    if list.is_empty() {
        "none".to_owned()
    } else {
        list.iter().map(|t| t.id).collect::<Vec<_>>().join(", ")
    }
}

fn tools_report() -> Report {
    let lines = TOOLS
        .iter()
        .map(|t| {
            format!(
                "{:<12} {:<12} {} (default {})",
                t.id,
                t.mechanism.var(),
                t.what,
                t.default_location
            )
        })
        .collect();
    let json = Json::Arr(
        TOOLS
            .iter()
            .map(|t| {
                Json::obj([
                    ("id", Json::str(t.id)),
                    ("var", Json::str(t.mechanism.var())),
                    ("what", Json::str(t.what)),
                    ("default", Json::str(t.default_location)),
                ])
            })
            .collect(),
    );
    Report::ok(lines, json)
}

/// The UUID the settings record for the volume of this name.
fn recorded_uuid<'a>(ctx: &Ctx<'_>, state: Option<&'a State>) -> Option<&'a str> {
    state
        .filter(|s| s.volume_name == ctx.paths.volume_name())
        .and_then(|s| s.volume_uuid.as_deref())
}

/// Puts `new` wherever `json` says `old`.
fn replace_text(json: &mut Json, old: &str, new: &str) {
    match json {
        Json::Str(s) if s == old => new.clone_into(s),
        Json::Arr(items) => items.iter_mut().for_each(|j| replace_text(j, old, new)),
        Json::Obj(pairs) => pairs
            .iter_mut()
            .for_each(|(_, j)| replace_text(j, old, new)),
        _ => {}
    }
}

fn nothing_changed() -> Report {
    Report::ok(
        vec!["nothing changed".to_owned()],
        Json::obj([("applied", Json::Bool(false))]),
    )
}

fn init_cmd(ctx: &Ctx<'_>, command: &Command, prompt: &dyn Prompt) -> Result<Report> {
    let Command::Init {
        enable,
        disable,
        yes: confirmed,
        ..
    } = command
    else {
        return Err(Error::new("not an init command"));
    };
    let state = State::load(ctx.fs, &ctx.paths)?;
    let options = if *confirmed {
        InitOptions {
            enable: enable.clone(),
            disable: disable.clone(),
            // Marking takes the disk in place of one recorded, which may
            // only be away while an unrelated disk of the name is attached:
            // that takes a person's answer to a question naming both.
            adopt: Adopt::Unasked,
        }
    } else if prompt.interactive() {
        match init_choices(ctx, prompt, state.as_ref(), command)? {
            Some(o) => o,
            None => return Ok(nothing_changed()),
        }
    } else {
        return Err(Error::usage(
            "not a terminal: pass --yes, with --enable/--disable to choose tools",
        ));
    };
    let report = ops::init(ctx, &options)?;
    let mut lines = report.lines();
    let mut json = report.to_json();
    if let (Volume::Unmarked { mount }, Some(why)) = (&report.volume, &report.left_unmarked) {
        let mount = mount.display();
        let note = match why {
            LeftUnmarked::Replaces(old) => format!(
                "{mount} was left unmarked: a disk was set up under this name before (UUID \
                 {old}); to use this one in its place, run `dev-cache init` {}, which asks",
                if *confirmed { "without --yes" } else { "again" }
            ),
            LeftUnmarked::UuidUnreadable(e) => format!(
                "{mount} was left unmarked: its UUID cannot be read ({e}); dev-cache takes a \
                 disk only by its UUID, so it cannot use this one until `diskutil info` shows \
                 its Volume UUID"
            ),
            LeftUnmarked::Changed { asked, now } => format!(
                "{mount} was left unmarked: its UUID is now {now}, not {asked} as asked about; \
                 run `dev-cache init` again"
            ),
        };
        // In place of the volume's description, which says to run `init`.
        let described = report.volume.describe();
        replace_text(&mut json, &described, &note);
        let mut placed = false;
        for line in lines.iter_mut().filter(|l| l.contains(&described)) {
            *line = line.replace(&described, &note);
            placed = true;
        }
        if !placed {
            lines.push(note);
        }
    }
    if let Volume::Ready { mount, .. } = &report.volume {
        let access = agent::first_access(ctx, mount, &|t| prompt.say(t));
        if let Json::Obj(pairs) = &mut json {
            pairs.push(("agent_access".to_owned(), Json::str(access.clone())));
        }
        lines.push(access);
    }
    Ok(Report::ok(lines, json))
}

fn toggle_cmd(ctx: &Ctx<'_>, list: &[&'static Tool], on: bool) -> Result<Report> {
    // The state is read under the lock so a concurrent command cannot change
    // it between reading and saving.
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    let mut state = ctx.require_state()?;
    if on {
        ops::check_uv(ctx, Some(&state), list)?;
    }
    let mut changes = Vec::new();
    for tool in list {
        let change = if on {
            ops::enable(ctx, &mut state, tool)?
        } else {
            ops::disable(ctx, &mut state, tool.id)?
        };
        changes.push((tool.id, change));
    }
    let mut lines = ops::change_lines(&changes);
    let mut json = ops::changes_json(&changes);
    if list.iter().any(|t| t.id == tools::GO_TMP) {
        let notes = crate::codex::follow(ctx, &mut state)?;
        if let Json::Obj(pairs) = &mut json
            && !notes.is_empty()
        {
            pairs.push(("sandbox".to_owned(), ops::notes_json(&notes)));
        }
        lines.extend(notes);
    }
    // The LaunchAgent watches added repositories; disabling forgets them.
    if list.iter().any(|t| t.id == crate::swiftpm::TOOL)
        && let Some(note) = agent::rewatch_note(ctx, false)
    {
        lines.push(note);
    }
    Ok(Report::ok(lines, json))
}

fn uninstall_cmd(ctx: &Ctx<'_>, confirmed: bool, prompt: &dyn Prompt) -> Result<Report> {
    if !confirmed {
        if !prompt.interactive() {
            return Err(Error::usage("not a terminal: pass --yes to uninstall"));
        }
        let question = "Restore every tool's previous setting, remove the LaunchAgent and ~/dev-cache (data stays)? [y/N] ";
        if !yes(&ask(prompt, question)?) {
            return Ok(nothing_changed());
        }
    }
    let done = ops::uninstall(ctx)?;
    let changes = done.changes;
    let mut lines = ops::change_lines(&changes);
    lines.extend(done.sandbox.iter().cloned());
    lines.push(format!(
        "uninstalled; data stays in {} and on the volume",
        ctx.paths.local_target().display()
    ));
    Ok(Report::ok(
        lines,
        Json::obj([
            ("tools", ops::changes_json(&changes)),
            ("sandbox", ops::notes_json(&done.sandbox)),
            ("applied", Json::Bool(true)),
        ]),
    ))
}

fn eject_cmd(
    ctx: &Ctx<'_>,
    timeout: Duration,
    force: bool,
    confirmed: bool,
    prompt: &dyn Prompt,
) -> Result<Report> {
    eject_asking(force, confirmed, prompt, |confirm| {
        eject::run(ctx, timeout, confirm, &|text| prompt.say(text))
    })
}

/// `eject`, run by `run`: with `--force`, the list is confirmed through
/// `prompt` unless `confirmed` (`--yes`).
fn eject_asking(
    force: bool,
    confirmed: bool,
    prompt: &dyn Prompt,
    run: impl FnOnce(Option<eject::Confirm<'_>>) -> Result<eject::Eject>,
) -> Result<Report> {
    // Asked up front: the stop comes after the waits, too late to find
    // that nobody can answer.
    if force && !confirmed && !prompt.interactive() {
        return Err(Error::usage("not a terminal: pass --yes to eject --force"));
    }
    let confirm = |holders: &[Holding]| -> Result<bool> {
        if confirmed {
            return Ok(true);
        }
        confirm_stop(prompt, holders)
    };
    let e = run(force.then_some(&confirm as eject::Confirm<'_>))?;
    Ok(Report {
        lines: e.lines(),
        json: e.to_json(),
        exit_code: u8::from(!e.succeeded()),
    })
}

/// Lists what `eject --force` would stop, each with what it started, and
/// what it leaves running with the volume unmounted under it, and asks
/// whether to go on.
fn confirm_stop(prompt: &dyn Prompt, holders: &[Holding]) -> Result<bool> {
    let (stop, left): (Vec<&Holding>, Vec<&Holding>) = holders.iter().partition(|h| h.stoppable);
    if !stop.is_empty() {
        prompt.say("These still hold the volume; eject --force stops each with what it started:");
        for h in &stop {
            prompt.say(&format!("  {}", h.line()));
        }
    }
    if !left.is_empty() {
        prompt.say("Left running, the volume is unmounted under them with force:");
        for h in &left {
            prompt.say(&format!("  {}", h.line()));
        }
    }
    let question = match (stop.is_empty(), left.is_empty()) {
        (true, _) => "Unmount the volume under them? [y/N] ",
        (false, true) => "Send them SIGINT, then SIGTERM and SIGKILL to what keeps running? [y/N] ",
        (false, false) => {
            "Send the first ones SIGINT, then SIGTERM and SIGKILL to what keeps running, \
             and unmount the volume under the others? [y/N] "
        }
    };
    Ok(yes(&ask(prompt, question)?))
}

/// `switch --force`: what holds the move is confirmed through `prompt`
/// unless `confirmed` (`--yes`).
fn switch_force_cmd(ctx: &Ctx<'_>, confirmed: bool, prompt: &dyn Prompt) -> Result<Report> {
    if !confirmed && !prompt.interactive() {
        return Err(Error::usage("not a terminal: pass --yes to switch --force"));
    }
    let confirm = |holders: &[Holding]| -> Result<bool> {
        if confirmed {
            return Ok(true);
        }
        confirm_switch(prompt, holders)
    };
    let s = switch::forced::run(ctx, &confirm)?;
    Ok(Report {
        lines: s.lines(),
        json: s.to_json(),
        exit_code: u8::from(matches!(s.outcome, switch::Outcome::Deferred(_))),
    })
}

/// `prune --all`: the deletion is confirmed through `prompt` unless
/// `confirmed` (`--yes`).
fn prune_all_cmd(
    ctx: &Ctx<'_>,
    only: Option<Disk>,
    dry_run: bool,
    confirmed: bool,
    prompt: &dyn Prompt,
) -> Result<Report> {
    if !dry_run && !confirmed && !prompt.interactive() {
        return Err(Error::usage(
            "not a terminal: pass --yes or --dry-run to prune --all",
        ));
    }
    if !dry_run && !confirmed {
        prompt.say("Measuring the caches; one with millions of files takes minutes.");
    }
    let ask = |disks: &[prune::local::Cleared]| -> Result<bool> {
        if confirmed {
            return Ok(true);
        }
        confirm_prune_all(prompt, disks)
    };
    let all = prune::all::run(ctx, only, dry_run, &ask)?;
    Ok(Report {
        lines: all.lines(),
        json: all.to_json(),
        exit_code: u8::from(!all.complete()),
    })
}

/// Lists what each tool's folder takes on each disk, and asks whether to
/// delete it for good.
fn confirm_prune_all(prompt: &dyn Prompt, disks: &[prune::local::Cleared]) -> Result<bool> {
    for d in disks {
        if d.refused() {
            prompt.say(&format!("{} stays as it is:", d.folder.display()));
            for line in d.outcome_lines() {
                prompt.say(&format!("  {line}"));
            }
            continue;
        }
        prompt.say(&format!(
            "prune --all deletes for good what these folders in {} hold; the folders and tart \
             VMs stay:",
            d.folder.display()
        ));
        for s in &d.sizes {
            prompt.say(&format!("  {}: {}", s.tool, prune::size(s.bytes)));
        }
    }
    Ok(yes(&ask(
        prompt,
        "Delete it? The Trash is not used. [y/N] ",
    )?))
}

/// Lists what holds the move of the link to the volume, each with what it
/// started, and asks whether to stop it.
fn confirm_switch(prompt: &dyn Prompt, holders: &[Holding]) -> Result<bool> {
    prompt.say(
        "These hold the move of ~/dev-cache to the volume; switch --force stops each with \
         what it started:",
    );
    for h in holders {
        prompt.say(&format!("  {}", h.line()));
    }
    Ok(yes(&ask(
        prompt,
        "Send them SIGINT, then SIGTERM and SIGKILL to what keeps running? [y/N] ",
    )?))
}

/// A run of the LaunchAgent that takes this long, its wait for the lock
/// included, gets a line that says so.
const SLOW_RUN: Duration = Duration::from_secs(5);

/// The LaunchAgent's run. the listener appends what it prints to a log, so a
/// failure like that of the run before keeps its exit code and prints
/// nothing.
fn agent_cmd(ctx: &Ctx<'_>) -> Result<Report> {
    let start = ctx.sys.now();
    let since_start = || ctx.sys.now().duration_since(start).unwrap_or_default();
    // Under the lock, so it never re-applies a variable that uninstall or
    // disable is restoring at the same moment.
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    let waited = since_start();
    logs::cap(ctx);
    let ran = agent_run(ctx);
    if ran.as_ref().is_ok_and(|r| r.exit_code == 0)
        && std::env::var_os("DEV_CACHE_LISTENER").is_some()
    {
        crate::update::acknowledge(ctx);
    }
    let took = since_start();
    if took >= SLOW_RUN {
        ctx.log(&format!(
            "agent: the run took {} s, {} s of them waiting for the lock",
            took.as_secs(),
            waited.as_secs()
        ));
    }
    ran.or_else(|e| told_once(ctx, e))
}

/// Ends a run of the LaunchAgent whose settings cannot be read, for `e`:
/// told once and the logs capped, as for any failure of a run.
///
/// # Errors
/// `e` when the run before did not end with it, or that of the lock.
pub fn agent_without_settings(ctx: &Ctx<'_>, e: Error) -> Result<Report> {
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    logs::cap(ctx);
    told_once(ctx, e)
}

/// The failure `e`, or, when the run before ended with the same, a report
/// that prints nothing; under the lock.
fn told_once(ctx: &Ctx<'_>, e: Error) -> Result<Report> {
    if logs::news(ctx, &[format!("failed: {e}")]) {
        return Err(e);
    }
    Ok(Report {
        lines: Vec::new(),
        json: Json::obj([("error", Json::str(e.message()))]),
        exit_code: e.exit_code(),
    })
}

/// [`agent_cmd`], under the lock.
fn agent_run(ctx: &Ctx<'_>) -> Result<Report> {
    let Some(state) = State::load(ctx.fs, &ctx.paths)? else {
        return Ok(Report::ok(
            vec!["not set up".to_owned()],
            Json::obj([("set_up", Json::Bool(false))]),
        ));
    };
    // A probe job that a stopped `grant-access` left stays loaded; it is
    // removed once its process, which may wait for an answer, ended.
    if let Err(e) = crate::access::clean(ctx) {
        ctx.log(&format!("agent: {e}"));
    }
    let started_at = events::secs(ctx.sys.now());
    adapter::write(
        ctx,
        &adapter::Update {
            run: Some(adapter::Run::Started(started_at)),
            ..adapter::Update::default()
        },
    );
    let ran = agent::reapply_env(ctx, &state)
        .and_then(|set| Ok((set, switch::run_for_agent(ctx, &state)?)));
    adapter::write(
        ctx,
        &adapter::Update {
            run: Some(adapter::Run::Ended {
                started_at,
                ended_at: events::secs(ctx.sys.now()),
                error: ran
                    .as_ref()
                    .err()
                    .filter(|e| !e.is_for_eject())
                    .map(|e| (e.exit_code(), e.message().to_owned())),
            }),
            // The switch wrote what holds the volume; a run that failed
            // before it did not, and the old list must not stay.
            held_by: ran.is_err().then(|| adapter::held_now(ctx, &state)),
            ..adapter::Update::default()
        },
    );
    let (set, s) = match ran {
        // Not a failed run: launchd and the log would show one.
        Err(e) if e.is_for_eject() => {
            ctx.log(&format!("agent: {e}"));
            return Ok(Report::ok(
                vec![e.message().to_owned()],
                Json::obj([("stopped_for_eject", Json::Bool(true))]),
            ));
        }
        ran => ran?,
    };
    if matches!(s.volume, Volume::Ready { .. }) {
        events::access_reached(ctx);
    }
    // Here and below, changes only, in the log and in what the listener appends
    // to its own log: what stays the same would get a line each run. The
    // JSON has it all.
    let mut lines = s.lines();
    if logs::news(ctx, &lines) {
        ctx.log(&format!("agent: {}", lines.join("; ")));
    } else {
        lines.clear();
    }
    // After the switch, so the folders go where the link now points. It
    // never fails the run: a worktree it cannot link waits for the next.
    let swept = crate::swiftpm::sweep(ctx, &state);
    let swept_lines = crate::swiftpm::log_lines(ctx, &swept);
    for line in &swept_lines {
        ctx.log(&format!("agent: {line}"));
    }
    let cleared = crate::gotmp::sweep(ctx, &state, &s.volume);
    let mut cleared_lines = cleared.lines();
    let failed_file = ctx.paths.go_tmp_failed_file();
    cleared_lines.extend(crate::swiftpm::changed_failures(
        ctx,
        tools::GO_TMP,
        &failed_file,
        cleared.failures(),
    ));
    for line in &cleared_lines {
        ctx.log(&format!("agent: {line}"));
    }
    // Last: a pass waits for the lock this run holds. Not while the link
    // waits to move: what holds it are builds.
    if !matches!(s.outcome, switch::Outcome::Deferred(_)) {
        prune::auto::start_if_due(ctx);
    }
    lines.extend(swept_lines);
    lines.extend(cleared_lines);
    if !set.is_empty() {
        lines.insert(0, format!("re-applied for apps: {}", set.join(", ")));
    }
    let json = Json::obj([
        (
            "reapplied",
            Json::Arr(set.into_iter().map(Json::Str).collect()),
        ),
        ("switch", s.to_json()),
        ("swiftpm", swept.to_json()),
        ("go_tmp", cleared.to_json()),
    ]);
    Ok(Report::ok(lines, json))
}

/// Runs a parsed command.
///
/// # Errors
/// Whatever the command reports.
pub fn execute(ctx: &Ctx<'_>, command: &Command, prompt: &dyn Prompt) -> Result<Report> {
    match command {
        Command::Help => Ok(Report::ok(
            USAGE.lines().map(str::to_owned).collect(),
            Json::obj([("usage", Json::str(USAGE))]),
        )),
        Command::Version => Ok(crate::update::version()),
        Command::Update(options) => crate::update::run(ctx, options, prompt),
        Command::RenewService => {
            let _guard = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
            if agent::program(ctx).as_ref() == Some(&ctx.exe)
                && !agent::stopped(ctx)
                && agent::other_copy(ctx).is_none()
                && ctx.sys.agent_loaded()?
            {
                agent::install(ctx)?;
            }
            Ok(Report::ok(Vec::new(), Json::Null))
        }
        Command::Tools => Ok(tools_report()),
        Command::Init { .. } => init_cmd(ctx, command, prompt),
        Command::Enable(list) => toggle_cmd(ctx, list, true),
        Command::Disable(list) => toggle_cmd(ctx, list, false),
        Command::Switch(wait) => {
            let s = switch::run(ctx, *wait)?;
            let mut lines = s.lines();
            lines.extend(agent::eject_note(ctx));
            Ok(Report::ok(lines, s.to_json()))
        }
        Command::SwitchForce(confirmed) => switch_force_cmd(ctx, *confirmed, prompt),
        Command::Eject {
            timeout,
            force,
            yes,
        } => eject_cmd(ctx, *timeout, *force, *yes, prompt),
        Command::Spotlight(set) => crate::spotlight::run(ctx, *set, prompt),
        Command::Status => {
            let s = status::run(ctx)?;
            Ok(Report::ok(s.lines(), s.to_json()))
        }
        Command::Doctor(fix) => {
            let d = doctor::run(ctx, *fix)?;
            Ok(Report {
                lines: d.lines(),
                json: d.to_json(),
                exit_code: u8::from(!d.healthy()),
            })
        }
        Command::Prune {
            only,
            older_than_days,
            dry_run,
        } => {
            let ages = older_than_days.map_or_else(prune::Ages::default, prune::Ages::same);
            let p = prune::run(ctx, *only, ages, *dry_run)?;
            Ok(Report {
                lines: p.lines(),
                json: p.to_json(),
                exit_code: u8::from(!p.complete()),
            })
        }
        Command::PruneAuto(on) => {
            let cleaning = prune::auto::set(ctx, *on)?;
            let line = cleaning.line(events::secs(ctx.sys.now()));
            Ok(Report::ok(
                vec![
                    line.unwrap_or_else(|| "daily cleaning of stale build folders: off".to_owned()),
                ],
                cleaning.to_json(),
            ))
        }
        Command::Clean => {
            // A read of a disk that hangs cannot be interrupted: the process
            // ends. A folder half-deleted by then goes with the next pass.
            std::thread::spawn(|| {
                std::thread::sleep(prune::auto::LIMIT);
                std::process::exit(1);
            });
            prune::auto::pass(ctx)?;
            Ok(Report::ok(Vec::new(), Json::Null))
        }
        Command::PruneAll { only, dry_run, yes } => {
            prune_all_cmd(ctx, *only, *dry_run, *yes, prompt)
        }
        Command::Swiftpm(sub, path) => {
            let (lines, json) = crate::swiftpm::run(ctx, *sub, path)?;
            Ok(Report::ok(lines, json))
        }
        Command::Uninstall(confirmed) => uninstall_cmd(ctx, *confirmed, prompt),
        Command::Agent => agent_cmd(ctx),
    }
}

/// The volume name to use: `init --volume`, else the state file's, else the default.
#[must_use]
pub fn volume_name(command: &Command, state: Option<&State>) -> Option<String> {
    match command {
        Command::Init {
            volume: Some(v), ..
        } => Some(v.clone()),
        _ => state.map(|s| s.volume_name.clone()),
    }
}

/// The binary's own absolute path for the LaunchAgent.
#[must_use]
pub fn own_exe() -> PathBuf {
    std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .unwrap_or_else(|_| PathBuf::from("/usr/local/bin/dev-cache"))
}

#[cfg(test)]
mod tests;
