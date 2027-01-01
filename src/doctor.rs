//! `doctor`: checks the link, LaunchAgent, volume and every enabled tool.
//!
//! Each enabled tool must really resolve to `~/dev-cache/<tool>`. With
//! `--fix`, it repairs what it can by re-running the idempotent steps.

use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::access;
use crate::agent;
use crate::app::Ctx;
use crate::codex;
use crate::error::Result;
use crate::events::Events;
use crate::json::Json;
use crate::lock;
use crate::ops;
use crate::prune;
use crate::recovering;
use crate::state::{State, Status, ToolRecord};
use crate::status;
use crate::swiftpm;
use crate::switch;
use crate::sys;
use crate::tools::{self, Mechanism, Needs, OldDefault, Tool, Under};
use crate::volume::{self, Volume};
use crate::zshenv;

/// Severity of a finding.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Level {
    /// Fine.
    Ok,
    /// Worth knowing; nothing is broken.
    Warn,
    /// Broken.
    Fail,
}

impl Level {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Warn => "warn",
            Self::Fail => "fail",
        }
    }
}

/// One finding.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Check {
    /// What was checked.
    pub name: String,
    /// How it went.
    pub level: Level,
    /// Details for people.
    pub detail: String,
}

fn check(name: &str, level: Level, detail: impl Into<String>) -> Check {
    Check {
        name: name.to_owned(),
        level,
        detail: detail.into(),
    }
}

/// The doctor's findings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Doctor {
    /// Findings after any repair.
    pub checks: Vec<Check>,
    /// Repairs made.
    pub fixed: Vec<String>,
    /// Whether repairs were attempted (`--fix`).
    pub repaired: bool,
}

impl Doctor {
    /// No finding failed.
    #[must_use]
    pub fn healthy(&self) -> bool {
        self.checks.iter().all(|c| c.level != Level::Fail)
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("healthy", Json::Bool(self.healthy())),
            (
                "checks",
                Json::Arr(
                    self.checks
                        .iter()
                        .map(|c| {
                            Json::obj([
                                ("name", Json::str(c.name.clone())),
                                ("level", Json::str(c.level.as_str())),
                                ("detail", Json::str(c.detail.clone())),
                            ])
                        })
                        .collect(),
                ),
            ),
            (
                "fixed",
                Json::Arr(self.fixed.iter().cloned().map(Json::Str).collect()),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self.fixed.iter().map(|f| format!("fixed: {f}")).collect();
        lines.extend(
            self.checks
                .iter()
                .map(|c| format!("[{}] {}: {}", c.level.as_str(), c.name, c.detail)),
        );
        if !self.healthy() {
            lines.push(
                if self.repaired {
                    "`--fix` cannot repair what still fails; see each line"
                } else {
                    "run `dev-cache doctor --fix` to repair what can be repaired"
                }
                .to_owned(),
            );
        }
        lines
    }
}

/// How long a LaunchAgent run lasts before doctor says it may be stuck and
/// stops reading the volume.
///
/// A run takes seconds; a recovery's disk check
/// can take minutes, and so can a silent disk on a Mac that is slow as a
/// whole (see [`crate::patience`]); the warning says so.
pub const STUCK_AFTER: Duration = Duration::from_secs(60);

/// Runs the checks, repairing first when `fix` is set.
///
/// # Errors
/// Only when a repair step fails.
pub fn run(ctx: &Ctx<'_>, fix: bool) -> Result<Doctor> {
    let agent_run = ctx.sys.agent_run();
    let stuck = matches!(&agent_run, Ok(Some(r)) if r.elapsed > STUCK_AFTER);
    // Repairs take the lock that run holds: they would only time out.
    let fixed = if fix && !stuck {
        repair(ctx)?
    } else {
        Vec::new()
    };
    Ok(Doctor {
        checks: checks(ctx, &agent_run),
        fixed,
        repaired: fix && !stuck,
    })
}

fn repair(ctx: &Ctx<'_>) -> Result<Vec<String>> {
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    repair_locked(ctx, switch::By::Terminal, &|| false).map(|r| r.fixed)
}

/// What a repair did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repaired {
    /// What it fixed, for people.
    pub fixed: Vec<String>,
    /// Whether it got to its end; otherwise it was stopped between steps,
    /// and repairing again finishes.
    pub done: bool,
}

/// The repairs of `doctor --fix`, with the lock held.
///
/// They are the switch as `by` switches, each tool, the LaunchAgent (a stopped one stays stopped for the agent, a person's loads it) and
/// SwiftPM's links. `stop` is asked between the steps whether to end there.
///
/// # Errors
/// When a step fails; repairing again goes on from there.
pub fn repair_locked(ctx: &Ctx<'_>, by: switch::By, stop: &dyn Fn() -> bool) -> Result<Repaired> {
    let mut fixed = Vec::new();
    // The link first: re-applying a tool needs it.
    let state = ctx.require_state()?;
    let s = match by {
        switch::By::Agent => switch::run_for_agent(ctx, &state)?,
        switch::By::Terminal => switch::run_locked(ctx, &state, Duration::ZERO)?,
    };
    if s.outcome == switch::Outcome::Flipped {
        fixed.push(format!("~/dev-cache now points to {}", s.to.display()));
    }
    let mut state = ctx.require_state()?;
    let records: Vec<(String, Status)> = state
        .tools
        .iter()
        .map(|(id, r)| (id.clone(), r.status))
        .collect();
    for (id, status) in records {
        if stop() {
            return Ok(Repaired { fixed, done: false });
        }
        if status == Status::Restoring {
            ops::disable(ctx, &mut state, &id)?;
            fixed.push(format!("{id}: finished restoring the previous setting"));
        } else if let Some(tool) = tools::find(&id) {
            ops::enable(ctx, &mut state, tool)?;
            fixed.push(format!("{id}: settings re-applied"));
        }
    }
    fixed.extend(codex::follow(ctx, &mut state)?);
    if stop() {
        return Ok(Repaired { fixed, done: false });
    }
    // A person's `--fix` loads a LaunchAgent `adapter stop` stopped, as it
    // loads one that is not loaded; Agent Watch's `repair` keeps it stopped.
    if by == switch::By::Terminal && agent::forget_stop(ctx)? {
        agent::install(ctx)?;
        fixed.push("the LaunchAgent `dev-cache adapter stop` stopped is loaded again".to_owned());
    } else if agent::install(ctx)? {
        fixed.push(if agent::stopped(ctx) {
            "the stopped LaunchAgent is now this copy's; it stays stopped".to_owned()
        } else {
            "LaunchAgent rewritten and loaded".to_owned()
        });
    }
    fixed.extend(swiftpm::sweep(ctx, &state).lines());
    Ok(Repaired { fixed, done: true })
}

fn checks(ctx: &Ctx<'_>, agent_run: &Result<Option<sys::AgentRun>>) -> Vec<Check> {
    let state = match State::load(ctx.fs, &ctx.paths) {
        Ok(Some(s)) => s,
        Ok(None) => {
            return vec![check(
                "setup",
                Level::Fail,
                "not set up; run `dev-cache init`",
            )];
        }
        Err(e) => return vec![check("state file", Level::Fail, e.message())],
    };
    let mut out = vec![check(
        "state file",
        Level::Ok,
        ctx.paths.state_file().display().to_string(),
    )];
    let missing = access::missing(ctx);
    out.extend(
        missing
            .iter()
            .map(|m| check("disk access", Level::Warn, m.text.clone())),
    );
    let missing = missing.filter(|m| m.keeps_off);
    let stuck = matches!(agent_run, Ok(Some(r)) if r.elapsed > STUCK_AFTER);
    let recovering = recovering::now(ctx);
    out.extend(recovering.map(|r| {
        let now = crate::events::secs(ctx.sys.now());
        check(
            "disk check",
            Level::Warn,
            r.describe(ctx.paths.volume_name(), now),
        )
    }));
    match agent_run {
        // Not stuck: it does what the line above says.
        _ if recovering.is_some() => {
            out.push(check(
                "volume",
                Level::Warn,
                "not checked, nor the link, until that is over",
            ));
        }
        Ok(Some(r)) if r.elapsed > STUCK_AFTER => {
            let granted = access::granted(ctx.fs, &ctx.paths);
            out.push(check(
                "LaunchAgent run",
                Level::Warn,
                stuck_text(*r, granted),
            ));
            out.push(check(
                "volume",
                Level::Warn,
                "not checked, nor the link: reading the volume may hang while that run lasts",
            ));
        }
        other => {
            if let Err(e) = other {
                out.push(check("LaunchAgent run", Level::Warn, e.message()));
            }
            out.extend(volume_checks(ctx, &state, missing.as_ref()));
        }
    }
    let local = ctx.paths.local_target();
    out.push(if local.is_dir() {
        check("local folder", Level::Ok, local.display().to_string())
    } else {
        check(
            "local folder",
            Level::Fail,
            format!("{} is missing", local.display()),
        )
    });
    out.extend(go_tmp_check(ctx, &state, &local));
    out.extend(sandbox_checks(ctx, &state));
    out.extend(agent_checks(ctx));
    if stuck {
        // `go env` may download a toolchain into GOMODCACHE, on the volume.
        out.push(check(
            "tools",
            Level::Warn,
            "not checked: `go env` may read the volume while that run lasts",
        ));
    } else {
        for (id, record) in &state.tools {
            out.extend(tool_checks(ctx, id, record));
        }
    }
    out
}

/// `granted`: the access record says granted, so macOS asks the run, the
/// LaunchAgent's, nothing more (see [`volume::not_answering`]).
fn stuck_text(run: sys::AgentRun, granted: bool) -> String {
    format!(
        "the run with pid {} has lasted {} min: {}; or a recovery is checking the disk, which \
         can take minutes; or the whole Mac is slow and the disk silent, and the run gives it \
         about 2 minutes before ~/dev-cache leaves it. While it lasts, other programs' access to the volume may hang too, \
         doctor reads nothing on the volume and `--fix` repairs nothing",
        run.pid,
        run.elapsed.as_secs() / 60,
        volume::not_answering(granted)
    )
}

/// The link and the volume: both read the volume. `missing`: the access that
/// keeps the link off it, if any.
fn volume_checks(ctx: &Ctx<'_>, state: &State, missing: Option<&access::Missing>) -> Vec<Check> {
    let mut out = Vec::new();
    let volume = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    let local = ctx.paths.local_target();
    let desired = switch::desired_target(&ctx.paths, &volume);
    let link = switch::current_link(ctx);
    let recovering = matches!(&volume, Volume::Ready { mount, .. }
        if ctx.fs.symlink_metadata(&switch::dirty_flag(mount)).is_ok());
    let lsof_failed = match (&volume, &link) {
        (Volume::Ready { mount, .. }, Ok(Some(p))) if *p == local && desired != local => {
            status::switch_waits(ctx, Some(state), recovering.then_some(mount.as_path()))
                .lsof_failed
        }
        _ => None,
    };
    out.push(match &link {
        Err(e) => check("link", Level::Fail, e.message()),
        Ok(None) => check("link", Level::Fail, "~/dev-cache is missing"),
        Ok(Some(p)) if *p == desired => {
            check("link", Level::Ok, format!("~/dev-cache -> {}", p.display()))
        }
        // A switch leaves it where it is while macOS refuses: the volume
        // line says why.
        Ok(Some(p)) if matches!(volume, Volume::Denied { .. }) => check(
            "link",
            Level::Warn,
            format!("~/dev-cache -> {}, left as it is", p.display()),
        ),
        // Not left yet: the volume line says why.
        Ok(Some(p)) if stays_on_silent(&volume, p) => check(
            "link",
            Level::Warn,
            format!("~/dev-cache -> {}", p.display()),
        ),
        Ok(Some(p)) if *p == local => check(
            "link",
            Level::Warn,
            missing.map_or_else(
                || flip_waits_text(state, recovering, lsof_failed.as_deref()),
                |m| {
                    format!(
                        "~/dev-cache -> {}, {}",
                        p.display(),
                        m.of_link("not on the disk until dev-cache has access to it")
                    )
                },
            ),
        ),
        Ok(Some(p)) => check(
            "link",
            Level::Fail,
            format!(
                "~/dev-cache -> {}, expected {}",
                p.display(),
                desired.display()
            ),
        ),
    });
    out.push(match &volume {
        Volume::Ready { .. } => check("volume", Level::Ok, volume.describe()),
        Volume::Absent => check("volume", Level::Ok, "not attached; using the local folder"),
        Volume::Hung { .. } if matches!(&link, Ok(Some(p)) if stays_on_silent(&volume, p)) => {
            check(
                "volume",
                Level::Warn,
                format!(
                    "{}. Answer a disk access prompt if one is on screen. ~/dev-cache still \
                     points to it: the LaunchAgent's next run, or `dev-cache switch`, \
                     moves it to the local folder once it is clear that the disk, not the whole \
                     Mac, is slow, or after about 2 minutes on a Mac that stays slow",
                    volume.describe()
                ),
            )
        }
        Volume::Hung { .. } => check(
            "volume",
            Level::Warn,
            format!(
                "{}. Answer a disk access prompt if one is on screen; until the volume answers, \
                 ~/dev-cache points to the local folder",
                volume.describe()
            ),
        ),
        _ => check("volume", Level::Warn, volume.describe()),
    });
    if let Some(text) = status::last_detach_text(ctx.sys.now(), &Events::load(ctx.fs, &ctx.paths)) {
        out.push(check("detach", Level::Ok, text));
    }
    if matches!(volume, Volume::Ready { .. }) && matches!(&link, Ok(Some(p)) if *p == desired) {
        out.extend(go_tmp_check(ctx, state, &desired));
    }
    if let (Volume::Ready { mount, .. }, Ok(link)) = (&volume, &link) {
        out.extend(recovery_check(ctx, state, mount, link.as_deref()));
    }
    out
}

/// Whether the link, at `link`, still points into a volume that does not
/// answer: a switch takes longer than a check to leave it.
fn stays_on_silent(volume: &Volume, link: &Path) -> bool {
    matches!(volume, Volume::Hung { mount, .. } if link == crate::paths::Paths::external_target(mount))
}

/// Why the link stays local with the volume attached: what the switch
/// waits for, or the `lsof` that failed.
fn flip_waits_text(state: &State, recovering: bool, lsof_failed: Option<&str>) -> String {
    let waits = lsof_failed.map_or_else(
        || {
            format!(
                "for {}files open under it outside Go's caches{} to close",
                match switch::awaited_writers(state).join(", ") {
                    w if w.is_empty() => String::new(),
                    w => format!("{w} to finish and for "),
                },
                if recovering {
                    ", or open for writing in the volume's dev-cache folder, which is recovered \
                     first,"
                } else {
                    ""
                }
            )
        },
        |e| format!("until dev-cache can list open files ({e})"),
    );
    format!(
        "the volume is attached but ~/dev-cache still points to the local folder; the switch \
         waits {waits} (the LaunchAgent retries every minute)"
    )
}

/// A warning while a recovery is owed for a disk detached and attached
/// again before any run noticed, as `status` tells it.
fn recovery_check(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    link: Option<&Path>,
) -> Option<Check> {
    (status::reattached(ctx, mount, link) == Some(true)).then(|| {
        check(
            "recovery",
            Level::Warn,
            format!(
                "owed: the disk was detached and attached again before any run noticed; {} \
                 (the LaunchAgent switches every minute)",
                status::owed_text(&status::switch_waits(ctx, Some(state), Some(mount)))
            ),
        )
    })
}

/// The LaunchAgent's file, whether it is loaded and how the program it runs
/// is signed.
fn agent_checks(ctx: &Ctx<'_>) -> Vec<Check> {
    let mut out = Vec::new();
    // Stopped on purpose: a warning, not a failure, and no property list is
    // expected.
    if agent::stopped(ctx) {
        out.push(match ctx.sys.agent_loaded() {
            Ok(false) => check("LaunchAgent", Level::Warn, STOPPED),
            Ok(true) => check(
                "LaunchAgent",
                Level::Warn,
                "stopped, but its job stays loaded until logout: the stop did not finish; \
                 `dev-cache adapter stop --json --contract 1` finishes it",
            ),
            Err(e) => check("LaunchAgent", Level::Warn, e.message()),
        });
        out.push(signature_check(ctx));
        return out;
    }
    out.push(if agent::plist_current(ctx) {
        check(
            "LaunchAgent file",
            Level::Ok,
            ctx.paths.agent_plist().display().to_string(),
        )
    } else {
        check(
            "LaunchAgent file",
            Level::Fail,
            // An update of the program does not renew the list.
            if agent::program(ctx).as_ref() == Some(&ctx.exe) {
                format!(
                    "{} is not as this dev-cache writes it (an older one wrote it, or it was \
                     edited); `dev-cache doctor --fix` writes it anew and reloads the LaunchAgent",
                    ctx.paths.agent_plist().display()
                )
            } else {
                format!(
                    "{} is missing or does not run {}",
                    ctx.paths.agent_plist().display(),
                    ctx.exe.display()
                )
            },
        )
    });
    out.push(match ctx.sys.agent_loaded() {
        Ok(true) => check("LaunchAgent", Level::Ok, "loaded"),
        Ok(false) => check("LaunchAgent", Level::Fail, "not loaded"),
        Err(e) => check("LaunchAgent", Level::Warn, e.message()),
    });
    out.push(signature_check(ctx));
    out
}

/// Why apps lack a variable while the service is stopped.
pub const ENV_STOPPED: &str = "the service is stopped (`dev-cache adapter stop`), and only it \
     sets the variable at login, so they use their own folders on this Mac until it starts \
     (`dev-cache doctor --fix` starts it)";

/// What `doctor` says of a LaunchAgent `adapter stop` stopped.
pub const STOPPED: &str = "stopped by `dev-cache adapter stop`: the link does not follow the disk \
     until it starts again (`dev-cache doctor --fix` starts it); before unplugging the disk, run \
     `dev-cache eject`";

fn signature_check(ctx: &Ctx<'_>) -> Check {
    let exe = ctx.exe.display();
    let unstable = |how: &str| {
        check(
            "signature",
            Level::Warn,
            format!(
                "{exe} is {how}, so macOS takes each build for a new program and asks again \
                 whether it may access removable volumes; until someone answers, the \
                 LaunchAgent waits and other programs' access to the volume may hang. \
                 Reinstall with `make install` (see README)"
            ),
        )
    };
    match ctx.sys.signature(&ctx.exe) {
        Ok(sys::Signature::Signed {
            identifier,
            authority,
        }) => check(
            "signature",
            Level::Ok,
            format!("{exe} is signed by {authority} as {identifier}"),
        ),
        Ok(sys::Signature::AdHoc) => unstable("signed ad hoc"),
        Ok(sys::Signature::Unsigned) => unstable("not signed"),
        Err(e) => check("signature", Level::Warn, e.message()),
    }
}

fn uv_check(ctx: &Ctx<'_>, id: &str, link: &Path) -> Check {
    if !ctx.fs.read_link(link).is_ok_and(|p| p == ctx.exe) {
        return check(id, Level::Fail, format!("check {}", link.display()));
    }
    let name = link.file_name().unwrap_or_default().to_string_lossy();
    let dirs = crate::uv::path_dirs();
    if crate::programs::find(ctx.fs, &name, &dirs, &[ctx.paths.volumes_dir()]).as_deref()
        != Some(link)
    {
        return check(
            id,
            Level::Warn,
            format!("put ~/.local/bin before {name} on PATH"),
        );
    }
    if crate::uv::real_program(
        ctx.fs,
        &name,
        &dirs,
        &[ctx.paths.volumes_dir(), &ctx.exe],
        ctx.fs.symlink_metadata(&ctx.exe).ok().as_ref(),
    )
    .is_none()
    {
        return check(id, Level::Warn, format!("no other {name} on PATH"));
    }
    check(
        id,
        Level::Ok,
        format!("{} links to dev-cache", link.display()),
    )
}

fn tool_checks(ctx: &Ctx<'_>, id: &str, record: &ToolRecord) -> Vec<Check> {
    let Some(tool) = tools::find(id) else {
        return vec![check(id, Level::Warn, "unknown tool in the state file")];
    };
    if record.status != Status::Enabled {
        return vec![check(
            id,
            Level::Fail,
            format!("interrupted while {}", record.status.as_str()),
        )];
    }
    let var = tool.mechanism.var();
    let expected = ctx.paths.tool_value(tool);
    let mut out = match tool.mechanism {
        Mechanism::GoEnv(_) => vec![go_check(ctx, id, var, &expected)],
        Mechanism::EnvVar(_) => env_checks(ctx, id, var, &expected),
        Mechanism::UvShims => match ops::uv_links(ctx) {
            Ok(links) => links.map(|p| uv_check(ctx, id, &p)).into(),
            Err(e) => vec![check(id, Level::Fail, e.message())],
        },
        Mechanism::Link(_) => swiftpm_checks(ctx, id),
    };
    if let Some(needs) = tool.needs {
        out.push(version_check(ctx, id, needs));
        if needs.per_toolchain {
            out.extend(toolchain_checks(ctx, id, needs));
        }
    }
    if let Some(old) = tool.old_default {
        out.extend(old_default_checks(
            ctx,
            tool,
            old,
            record.enabled_at,
            WALK_LIMIT,
        ));
    }
    out
}

/// A failure when `go-tmp` is set up and its folder in `target` is missing:
/// Go makes no `GOTMPDIR`, so every build and test then fails.
fn go_tmp_check(ctx: &Ctx<'_>, state: &State, target: &Path) -> Option<Check> {
    let folder = target.join(tools::GO_TMP);
    let missing = state.tools.contains_key(tools::GO_TMP)
        && !ctx.fs.metadata(&folder).is_ok_and(|m| m.is_dir());
    missing.then(|| {
        check(
            tools::GO_TMP,
            Level::Fail,
            format!(
                "{} is missing, so every `go build` and `go test` fails while ~/dev-cache \
                 points there; `dev-cache doctor --fix` makes it",
                folder.display()
            ),
        )
    })
}

/// Whether Go can work in the sandboxes of coding agents, which let it
/// write to `/tmp` but not to `go-tmp`.
fn sandbox_checks(ctx: &Ctx<'_>, state: &State) -> Vec<Check> {
    const NAME: &str = "sandbox";
    if !state.tools.contains_key(tools::GO_TMP) {
        return state
            .codex
            .iter()
            .map(|added| {
                check(
                    NAME,
                    Level::Warn,
                    format!(
                        "Codex: {} still has the line dev-cache added for go-tmp; `dev-cache \
                         doctor --fix` removes it",
                        added.file.display()
                    ),
                )
            })
            .collect();
    }
    let codex = codex::setting(ctx, Some(state));
    let level = match codex {
        codex::Setting::Missing(_) | codex::Setting::Unclear(..) => Level::Warn,
        _ => Level::Ok,
    };
    let fix = if matches!(codex, codex::Setting::Missing(_)) {
        "; `dev-cache doctor --fix` sets it"
    } else {
        ""
    };
    let mut out: Vec<Check> = codex
        .describe()
        .map(|text| check(NAME, level, format!("{text}{fix}")))
        .into_iter()
        .collect();
    let settings = codex::claude_settings(ctx);
    match codex::claude_gap(ctx) {
        Ok(gap) if gap.is_empty() => {}
        Ok(gap) => out.push(check(
            NAME,
            Level::Warn,
            format!(
                "Claude Code: its sandbox is on, and a `go build` in it fails while go-tmp is \
                 in a folder it cannot write to; add {} to `sandbox.filesystem.allowWrite` in {}",
                gap.iter()
                    .map(|p| format!("\"{}\"", p.display()))
                    .collect::<Vec<_>>()
                    .join(" and "),
                settings.display()
            ),
        )),
        Err(e) => out.push(check(
            NAME,
            Level::Warn,
            format!(
                "Claude Code: cannot tell whether its sandbox is on: {}",
                e.message()
            ),
        )),
    }
    out
}

/// The `.build` links: each recorded package's and each added
/// repository's worktrees'. A link whose folder is missing fails every
/// build there (`doctor --fix` makes it); a `.build` left alone, as it
/// holds a build, only keeps its build on the internal disk.
fn swiftpm_checks(ctx: &Ctx<'_>, id: &str) -> Vec<Check> {
    let s = match swiftpm::survey(ctx) {
        Ok(s) => s,
        Err(e) => return vec![check(id, Level::Fail, e.message())],
    };
    let mut out = vec![check(
        id,
        Level::Ok,
        format!(
            "{} packages linked; {} repositories added",
            s.linked.len(),
            s.repos.len()
        ),
    )];
    for p in &s.dangling {
        out.push(check(
            id,
            Level::Fail,
            format!(
                "{} leads to a folder that does not exist, so builds there fail; \
                 `dev-cache doctor --fix` makes it",
                p.join(swiftpm::LINKED).display()
            ),
        ));
    }
    for p in &s.free {
        out.push(check(
            id,
            Level::Warn,
            format!(
                "{} is not linked yet; the LaunchAgent links it within a minute",
                p.join(swiftpm::LINKED).display()
            ),
        ));
    }
    for (p, why) in &s.left {
        out.push(check(id, Level::Warn, format!("{}: {why}", p.display())));
    }
    for p in &s.gone {
        out.push(check(
            id,
            Level::Ok,
            format!(
                "{} is gone; `dev-cache prune` removes its build folder",
                p.display()
            ),
        ));
    }
    for (p, why) in &s.failed {
        out.push(check(id, Level::Warn, format!("{}: {why}", p.display())));
    }
    out
}

/// How far back writes to an old default folder count when the state file
/// does not say when the tool was enabled (a record from an older dev-cache).
const UNDATED_WINDOW: Duration = Duration::from_hours(7 * 24);

/// Entries the walks of one old default folder may list together, so that
/// even a huge cache costs a moment, not minutes.
const WALK_LIMIT: usize = 200_000;

/// What is left of [`WALK_LIMIT`].
struct Budget(usize);

impl Budget {
    /// Takes one entry; `false` once none is left.
    const fn take(&mut self) -> bool {
        let left = self.0 > 0;
        self.0 = self.0.saturating_sub(1);
        left
    }
}

/// Whether the tool's old default folder was written after the tool was
/// enabled. Then some process bypasses the setting, and its data piles up on
/// the internal disk again. The walks of each folder list at most `limit`
/// entries together.
fn old_default_checks(
    ctx: &Ctx<'_>,
    tool: &Tool,
    old: OldDefault,
    enabled_at: Option<u64>,
    limit: usize,
) -> Vec<Check> {
    let now = ctx.sys.now();
    let recorded = enabled_at.map(|secs| UNIX_EPOCH + Duration::from_secs(secs));
    let (since, when) = match recorded {
        Some(at) if at <= now => (
            at,
            format!("since {} was enabled {}", tool.id, ago(now, at)),
        ),
        // No time, or one ahead of the clock (it was set ahead then).
        _ => (
            now.checked_sub(UNDATED_WINDOW).unwrap_or(UNIX_EPOCH),
            if recorded.is_some() {
                format!(
                    "in the last 7 days (the recorded enable time of {} is in the future)",
                    tool.id
                )
            } else {
                format!(
                    "in the last 7 days (the state file does not say when {} was enabled)",
                    tool.id
                )
            },
        ),
    };
    let mut seen = Vec::new();
    old_default_folders(ctx, old)
        .into_iter()
        .filter_map(|folder| {
            // A symlink in its place routes the writes elsewhere.
            let meta = std::fs::symlink_metadata(&folder)
                .ok()
                .filter(std::fs::Metadata::is_dir)?;
            // One folder reached by two paths (a symlinked ~/go) warns once.
            let key = (meta.dev(), meta.ino());
            if seen.contains(&key) {
                return None;
            }
            seen.push(key);
            // So does a symlink on the way to the searched sub-folder.
            let mut probe = folder.clone();
            for part in Path::new(old.probe).components() {
                probe.push(part);
                if !std::fs::symlink_metadata(&probe).is_ok_and(|m| m.is_dir()) {
                    return None;
                }
            }
            let mut budget = Budget(limit);
            let (last, searched_all) = newest_write(&probe, since, &mut budget);
            let Some(last) = last else {
                return (!searched_all).then(|| {
                    check(
                        tool.id,
                        Level::Warn,
                        format!(
                            "{} holds more entries than doctor reads ({limit}), so it cannot \
                             tell whether the folder was written {when}; if nothing should use \
                             it, move it to the Trash",
                            folder.display()
                        ),
                    )
                });
            };
            let size = match tree_size(&folder, &mut budget) {
                (bytes, true) => prune::size(bytes),
                (0, false) => "size not counted".to_owned(),
                (bytes, false) => format!("over {}", prune::size(bytes)),
            };
            Some(check(
                tool.id,
                Level::Warn,
                format!(
                    "{} ({size}, last written {}{}) was written {when}, so something bypasses \
                     the setting: {}; once it is found, move the folder to the Trash so that \
                     the next such write shows here",
                    folder.display(),
                    ago(now, last),
                    if searched_all {
                        String::new()
                    } else {
                        format!(" or later: the search stopped after {limit} entries")
                    },
                    old.bypass,
                ),
            ))
        })
        .collect()
}

/// Where the old default folder can be.
fn old_default_folders(ctx: &Ctx<'_>, old: OldDefault) -> Vec<PathBuf> {
    let home = ctx.paths.home();
    match old.under {
        Under::Home => vec![home.join(old.path)],
        Under::GoPath => {
            // Go's default GOPATH, and the one set here: a process with
            // GOENV=off still reads a GOPATH environment variable.
            let mut out = vec![home.join("go").join(old.path)];
            if let Ok(gopath) = ctx.sys.go_env("GOPATH")
                && let Some(first) = gopath.split(':').next().filter(|p| !p.is_empty())
            {
                out.push(Path::new(first).join(old.path));
            }
            out
        }
    }
}

/// The newest file written after `since` under `root`, if any, and whether
/// every entry was looked at before the budget ran out. It does not read
/// every file: adding a file changes its folder's modification time,
/// so only the files of folders changed since then are looked at. A file
/// rewritten in place in an older folder is missed; Go writes new files.
/// Entry kinds come from the folder listing, so files cost nothing until
/// then. What cannot be read is skipped, a symlink is never followed, and
/// names starting with a dot do not count: Go writes none there, and Finder
/// leaves a `.DS_Store` in a folder someone opens.
fn newest_write(root: &Path, since: SystemTime, budget: &mut Budget) -> (Option<SystemTime>, bool) {
    let mut newest = None;
    let mut folders = vec![root.to_path_buf()];
    while let Some(dir) = folders.pop() {
        let Ok(meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        let changed = meta.modified().is_ok_and(|t| t > since);
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !budget.take() {
                return (newest, false);
            }
            if entry.file_name().as_encoded_bytes().starts_with(b".") {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            if kind.is_dir() {
                folders.push(entry.path());
            } else if changed
                && let Ok(t) = entry.metadata().and_then(|m| m.modified())
                && t > since
            {
                newest = newest.max(Some(t));
            }
        }
    }
    (newest, true)
}

/// Bytes of the files under `root`, and whether all were counted before the
/// budget ran out.
fn tree_size(root: &Path, budget: &mut Budget) -> (u64, bool) {
    let mut bytes = 0u64;
    let mut folders = vec![root.to_path_buf()];
    while let Some(dir) = folders.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if !budget.take() {
                return (bytes, false);
            }
            match entry.file_type() {
                Ok(kind) if kind.is_dir() => folders.push(entry.path()),
                Ok(_) => bytes += entry.metadata().map_or(0, |m| m.len()),
                Err(_) => {}
            }
        }
    }
    (bytes, true)
}

/// How long before `now` a moment was, in words.
pub(crate) fn ago(now: SystemTime, then: SystemTime) -> String {
    match now.duration_since(then).map_or(0, |d| d.as_secs()) {
        s if s < 60 => "just now".to_owned(),
        s if s < 2 * 3600 => format!("{} min ago", s / 60),
        s if s < 48 * 3600 => format!("{} h ago", s / 3600),
        s => format!("{} days ago", s / 86_400),
    }
}

/// Whether the installed program is new enough to read the setting. Run in
/// the home folder: that is the toolchain a workspace without its own
/// toolchain file gets.
fn version_check(ctx: &Ctx<'_>, id: &str, needs: Needs) -> Check {
    let program = needs.program;
    let (major, minor) = needs.min;
    match ctx.sys.program_version(program, ctx.paths.home()) {
        Ok(line) => match sys::parse_version(&line).map(|v| v.meets(needs.min)) {
            Some(Some(true)) => check(id, Level::Ok, format!("{line} ({})", needs.scope)),
            Some(Some(false)) => check(
                id,
                Level::Fail,
                format!(
                    "{line}: {} (needs {program} {major}.{minor} or newer; {}); {}",
                    needs.otherwise, needs.scope, needs.remedy
                ),
            ),
            Some(None) => check(
                id,
                Level::Warn,
                format!(
                    "{line}: cannot tell whether this pre-release of {program} {major}.{minor} \
                     is new enough, since some predate what it needs; if not, {} ({}); {}",
                    needs.otherwise, needs.scope, needs.remedy
                ),
            ),
            None => check(
                id,
                Level::Warn,
                format!("cannot read the version {program} printed: {line}"),
            ),
        },
        Err(e) => check(
            id,
            Level::Warn,
            format!(
                "{}; it needs {program} {major}.{minor} or newer",
                e.message()
            ),
        ),
    }
}

/// Whether every toolchain rustup has installed has a new enough program.
/// doctor cannot know which workspace pins which, so an old one is only a
/// warning; one that is pinned but not installed yet is not seen. Without
/// rustup a toolchain file means nothing, so nothing is said. The default
/// counts too: the home folder may run another program (an override for
/// it, another cargo earlier in PATH); when it prints the same version line,
/// [`version_check`] has judged it already.
fn toolchain_checks(ctx: &Ctx<'_>, id: &str, needs: Needs) -> Vec<Check> {
    let program = needs.program;
    let (major, minor) = needs.min;
    let toolchains = match ctx.sys.rustup_toolchains() {
        Ok(Some(list)) => list,
        Ok(None) => return Vec::new(),
        Err(e) => {
            return vec![check(
                id,
                Level::Warn,
                format!("cannot list the rustup toolchains: {}", e.message()),
            )];
        }
    };
    let home = toolchains
        .iter()
        .any(|t| t.default)
        .then(|| ctx.sys.program_version(program, ctx.paths.home()).ok())
        .flatten();
    let mut old = Vec::new();
    let mut unsure = Vec::new();
    let mut unread = Vec::new();
    for t in &toolchains {
        let name = if t.default {
            format!("{} (default)", t.name)
        } else {
            t.name.clone()
        };
        // A toolchain without the program (a linked one, say) borrows it
        // from another.
        let path = t.dir.join("bin").join(program);
        if ctx.fs.metadata(&path).is_err() {
            continue;
        }
        match ctx
            .sys
            .program_version(&path.to_string_lossy(), ctx.paths.home())
        {
            Ok(line) if t.default && home.as_deref() == Some(line.as_str()) => {}
            Ok(line) => match sys::parse_version(&line).map(|v| v.meets(needs.min)) {
                Some(Some(true)) => {}
                Some(Some(false)) => old.push(format!("{name} ({line})")),
                Some(None) => unsure.push(format!("{name} ({line})")),
                None => unread.push(format!("{name}: {line}")),
            },
            Err(e) => unread.push(format!("{name}: {}", e.message())),
        }
    }
    let mut out = Vec::new();
    if !old.is_empty() {
        out.push(check(
            id,
            Level::Warn,
            format!(
                "rustup toolchains older than {program} {major}.{minor}: {}; in a workspace whose \
                 rust-toolchain.toml pins one, {}; move the pin to a newer release, or remove a \
                 toolchain nothing uses with `rustup toolchain uninstall <name>`",
                old.join(", "),
                needs.otherwise
            ),
        ));
    }
    if !unsure.is_empty() {
        out.push(check(
            id,
            Level::Warn,
            format!(
                "cannot tell whether these rustup toolchains, pre-releases of {program} \
                 {major}.{minor}, are new enough, since some predate what it needs: {}; if not, \
                 in a workspace whose rust-toolchain.toml pins one, {}; pin a release instead",
                unsure.join(", "),
                needs.otherwise
            ),
        ));
    }
    if !unread.is_empty() {
        out.push(check(
            id,
            Level::Warn,
            format!(
                "cannot read the {program} version of rustup toolchains: {}",
                unread.join("; ")
            ),
        ));
    }
    out
}

fn go_check(ctx: &Ctx<'_>, id: &str, var: &str, expected: &str) -> Check {
    match ctx.sys.go_env(var) {
        Ok(v) if v == expected => check(id, Level::Ok, format!("go env {var} = {v}")),
        Ok(v) if ctx.sys.go_env_file_value(var).ok().flatten().as_deref() == Some(expected) => {
            check(
                id,
                Level::Fail,
                format!(
                    "go env {var} = {v}: an environment variable {var} overrides Go's env file here"
                ),
            )
        }
        Ok(v) => check(
            id,
            Level::Fail,
            format!("go env {var} = {v}, expected {expected}"),
        ),
        Err(e) => check(id, Level::Warn, format!("cannot run go: {e}")),
    }
}

fn env_checks(ctx: &Ctx<'_>, id: &str, var: &str, expected: &str) -> Vec<Check> {
    let mut out = Vec::new();
    let text = ctx
        .fs
        .read_to_string(&ctx.paths.zshenv())
        .unwrap_or_default();
    let line = zshenv::export_line(var, expected);
    out.push(match zshenv::block_line(&text, var) {
        Ok(Some(l)) if l == line => check(id, Level::Ok, format!("~/.zshenv sets {var}")),
        Ok(_) => check(
            id,
            Level::Fail,
            format!("~/.zshenv does not set {var} in the dev-cache block"),
        ),
        Err(e) => check(id, Level::Fail, e),
    });
    if let Ok(over) = zshenv::overriding_lines(&text, var)
        && !over.is_empty()
    {
        out.push(check(
            id,
            Level::Warn,
            format!("later ~/.zshenv lines override it: {}", over.join("; ")),
        ));
    }
    out.push(match ctx.sys.launchctl_getenv(var) {
        Ok(Some(v)) if v == expected => check(id, Level::Ok, format!("apps get {var} = {v}")),
        // As `stop` said: at login only the service sets it.
        Ok(None) if agent::stopped(ctx) => check(
            id,
            Level::Warn,
            format!("apps opened from the Dock or Finder do not get {var}: {ENV_STOPPED}"),
        ),
        Ok(v) => check(
            id,
            Level::Fail,
            format!(
                "apps get {var} = {}, expected {expected}",
                v.as_deref().unwrap_or("(unset)")
            ),
        ),
        Err(e) => check(id, Level::Warn, e.message()),
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::ops::{InitOptions, init};
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
    use std::fs;
    use std::path::PathBuf;

    fn setup() -> (TempDir, crate::paths::Paths, FakeSys) {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        (dir, paths, sys)
    }

    #[test]
    fn a_missing_go_tmp_folder_fails_and_is_made_again() {
        let (_dir, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-tmp").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let failing = || -> Vec<String> {
            let d = run(&ctx, false).unwrap();
            d.checks
                .iter()
                .filter(|c| c.name == "go-tmp" && c.level == Level::Fail)
                .map(|c| c.detail.clone())
                .collect()
        };
        assert_eq!(failing(), [""; 0]);
        let folder = paths.local_target().join("go-tmp");
        fs::remove_dir(&folder).unwrap();
        let found = failing();
        assert!(
            found.len() == 1 && found[0].contains("go-tmp is missing"),
            "{found:?}"
        );
        run(&ctx, true).unwrap();
        assert!(folder.is_dir());
        assert_eq!(failing(), [""; 0]);
    }

    #[test]
    fn a_link_kept_local_names_what_the_switch_waits_for() {
        let mut state = State::new("devcache".into());
        state.tools.insert(
            "go-build".into(),
            ToolRecord {
                status: Status::Enabled,
                var: "GOCACHE".into(),
                previous: crate::state::Previous::GoEnv { value: None },
                enabled_at: None,
            },
        );
        let text = flip_waits_text(&state, true, None);
        assert!(
            text.contains(
                "the switch waits for files open under it outside Go's caches, or open for \
                 writing in the volume's dev-cache folder"
            ),
            "{text}"
        );
        // Go runs on across the switch; Cargo holds it.
        state.tools.insert(
            "cargo-build".into(),
            ToolRecord {
                status: Status::Enabled,
                var: "CARGO_BUILD_BUILD_DIR".into(),
                previous: crate::state::Previous::GoEnv { value: None },
                enabled_at: None,
            },
        );
        let text = flip_waits_text(&state, false, None);
        assert!(
            text.contains(
                "the switch waits for cargo, cargo-llvm-cov, cargo-nextest, rustc to finish and \
                 for files open under it outside Go's caches to close"
            ),
            "{text}"
        );
        let text = flip_waits_text(&state, false, Some("lsof failed (exit status: 1)"));
        assert!(
            text.contains(
                "the switch waits until dev-cache can list open files (lsof failed (exit status: \
                 1))"
            ),
            "{text}"
        );
    }

    #[test]
    fn warns_while_a_recovery_is_owed_for_a_disk_attached_again_unnoticed() {
        let (dir, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let mount = dir.path().join("vol");
        fs::create_dir_all(&mount).unwrap();
        let on_volume = crate::paths::Paths::external_target(&mount);
        let mut state = State::new("devcache".into());
        state.tools.insert(
            "cargo-build".into(),
            ToolRecord {
                status: Status::Enabled,
                var: "CARGO_BUILD_BUILD_DIR".into(),
                previous: crate::state::Previous::GoEnv { value: None },
                enabled_at: None,
            },
        );
        let current = sys.attachment.borrow().clone().unwrap().id();
        let flag = switch::dirty_flag(&mount);
        fs::write(
            &flag,
            format!("in use since 1; seen 2; attach {current}; x\n"),
        )
        .unwrap();
        assert!(recovery_check(&ctx, &state, &mount, Some(&on_volume)).is_none());
        fs::write(
            &flag,
            "in use since 1; seen 2; attach boot-0/disk9s1/1; x\n",
        )
        .unwrap();
        let c = recovery_check(&ctx, &state, &mount, Some(&on_volume)).unwrap();
        assert_eq!(c.level, Level::Warn);
        assert!(
            c.detail.contains("the next switch recovers it"),
            "{}",
            c.detail
        );
        // With the link local, the switch's own warning tells the rest.
        let local = paths.local_target();
        assert!(recovery_check(&ctx, &state, &mount, Some(&local)).is_none());
        sys.procs.borrow_mut().push(sys::Proc {
            pid: 7,
            name: "cargo".into(),
        });
        let c = recovery_check(&ctx, &state, &mount, Some(&on_volume)).unwrap();
        assert!(c.detail.contains("waits for cargo (7)"), "{}", c.detail);
    }

    #[test]
    fn not_set_up() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let d = run(&ctx, false).unwrap();
        assert!(!d.healthy());
        assert!(d.lines().iter().any(|l| l.contains("not set up")));
        assert!(run(&ctx, true).is_err());
    }

    /// The real file system, except that any path at or under one of `.0`
    /// panics: the volume behind it would hang.
    struct OffVolume(Vec<PathBuf>);

    impl OffVolume {
        fn guard(&self, path: &Path) {
            assert!(
                !self.0.iter().any(|root| path.starts_with(root)),
                "doctor touched {}",
                path.display()
            );
        }
    }

    impl crate::fs::Fs for OffVolume {
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.guard(path);
            RealFs.create_dir_all(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
            self.guard(path);
            RealFs.write_atomic(path, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
            self.guard(link);
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            self.guard(path);
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            self.guard(path);
            RealFs.remove_dir_all(path)
        }
        fn remove_dir(&self, path: &Path) -> std::io::Result<()> {
            self.guard(path);
            RealFs.remove_dir(path)
        }
        fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
            self.guard(path);
            RealFs.read_to_string(path)
        }
        fn read_link(&self, path: &Path) -> std::io::Result<PathBuf> {
            self.guard(path);
            RealFs.read_link(path)
        }
        fn symlink_metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
            self.guard(path);
            RealFs.symlink_metadata(path)
        }
        fn metadata(&self, path: &Path) -> std::io::Result<fs::Metadata> {
            self.guard(path);
            RealFs.metadata(path)
        }
        fn read_dir(&self, path: &Path) -> std::io::Result<Vec<PathBuf>> {
            self.guard(path);
            RealFs.read_dir(path)
        }
    }

    #[test]
    fn a_long_run_that_recovers_the_disk_is_told_as_that_and_not_as_stuck() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        init(&ctx, &InitOptions::default()).unwrap();
        *sys.agent_run.borrow_mut() = Ok(Some(sys::AgentRun {
            pid: 10,
            elapsed: STUCK_AFTER + Duration::from_secs(60),
        }));
        let _lock = lock::acquire(&paths, &sys, Duration::ZERO).unwrap();
        let _recovery =
            recovering::Run::start(&ctx, &paths.volumes_dir().join("devcache")).unwrap();
        let d = run(&ctx, false).unwrap();
        let find = |name: &str| d.checks.iter().find(|c| c.name == name);
        let told = &find("disk check").unwrap().detail;
        assert!(told.contains("run `dev-cache eject`"), "{told}");
        assert!(find("LaunchAgent run").is_none(), "{:#?}", d.checks);
        assert!(
            find("volume")
                .unwrap()
                .detail
                .contains("until that is over")
        );
        // `status` says the same.
        let s = status::run(&ctx).unwrap();
        assert!(s.lines().contains(told), "{:#?}", s.lines());
        assert!(s.to_json().get("recovering").unwrap().get("step").is_some());
    }

    #[test]
    fn a_long_agent_run_warns_and_keeps_doctor_off_the_volume() {
        let (_d, paths, sys) = setup();
        let real = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-build").unwrap()],
            ..InitOptions::default()
        };
        init(&real, &options).unwrap();
        // The volume, both where it is mounted and through ~/dev-cache.
        let off = OffVolume(vec![paths.volumes_dir().to_path_buf(), paths.link()]);
        let ctx = Ctx {
            paths,
            fs: &off,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let long = sys::AgentRun {
            pid: 4242,
            elapsed: STUCK_AFTER + Duration::from_secs(60),
        };
        *sys.agent_run.borrow_mut() = Ok(Some(long));
        for fix in [false, true] {
            let d = run(&ctx, fix).unwrap();
            let find = |name: &str| d.checks.iter().find(|c| c.name == name).unwrap();
            let agent = find("LaunchAgent run");
            assert_eq!(agent.level, Level::Warn);
            assert!(
                agent.detail.contains("pid 4242 has lasted 2 min"),
                "{}",
                agent.detail
            );
            assert!(
                agent
                    .detail
                    .contains("disk access prompt, which may be behind other windows")
                    && agent
                        .detail
                        .contains("a system service is busy or restarting")
                    && agent.detail.contains("a recovery is checking the disk"),
                "{}",
                agent.detail
            );
            assert!(find("volume").detail.starts_with("not checked"));
            assert!(find("tools").detail.starts_with("not checked"));
            assert!(d.checks.iter().all(|c| c.name != "link"));
            assert!(
                d.checks.iter().all(|c| !c.name.starts_with("go-build")),
                "{:#?}",
                d.checks
            );
            assert!(!d.repaired);
            assert!(d.fixed.is_empty(), "{:?}", d.fixed);
            assert!(d.healthy(), "{:#?}", d.checks);
        }

        // A run of a few minutes or less is not news, and the volume is read.
        *sys.agent_run.borrow_mut() = Ok(Some(sys::AgentRun {
            pid: 4242,
            elapsed: STUCK_AFTER,
        }));
        let d = run(&real, false).unwrap();
        assert!(d.checks.iter().all(|c| c.name != "LaunchAgent run"));
        assert!(d.checks.iter().any(|c| c.name == "link"));
        assert!(d.checks.iter().any(|c| c.name.starts_with("go-build")));

        // launchctl or ps failing is a warning, and the volume is read.
        *sys.agent_run.borrow_mut() = Err("launchctl print failed".to_owned());
        let d = run(&real, false).unwrap();
        let agent = d
            .checks
            .iter()
            .find(|c| c.name == "LaunchAgent run")
            .unwrap();
        assert_eq!(
            (agent.level, agent.detail.as_str()),
            (Level::Warn, "launchctl print failed")
        );
        assert!(d.checks.iter().any(|c| c.name == "link"));
    }

    #[test]
    fn a_long_agent_run_with_access_granted_names_the_system_first() {
        // macOS asks the run, the LaunchAgent's, nothing more.
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        init(&ctx, &InitOptions::default()).unwrap();
        *sys.agent_run.borrow_mut() = Ok(Some(sys::AgentRun {
            pid: 4242,
            elapsed: STUCK_AFTER + Duration::from_secs(60),
        }));
        let file = ctx.paths.access_file();
        fs::create_dir_all(file.parent().unwrap()).unwrap();
        let granted = Json::obj([
            ("version", Json::Int(1)),
            ("state", Json::str("granted")),
            ("requirement", Json::str("req")),
            ("certificate_sha1", Json::Null),
            ("changed_at", Json::Int(5)),
        ]);
        fs::write(&file, granted.to_line()).unwrap();
        let d = run(&ctx, false).unwrap();
        let agent = d
            .checks
            .iter()
            .find(|c| c.name == "LaunchAgent run")
            .unwrap();
        assert!(
            agent
                .detail
                .contains("has lasted 2 min: the disk or macOS is not answering")
                && agent
                    .detail
                    .contains("a disk access prompt for another program")
                && !agent.detail.contains("behind other windows"),
            "{}",
            agent.detail
        );
    }

    #[test]
    fn warns_when_the_program_the_agent_runs_is_not_signed_by_a_certificate() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/bin/dev-cache"),
        };
        init(&ctx, &InitOptions::default()).unwrap();
        let signature = || {
            let d = run(&ctx, false).unwrap();
            let c = d.checks.iter().find(|c| c.name == "signature").unwrap();
            (c.level, c.detail.clone())
        };
        let (level, detail) = signature();
        assert_eq!(level, Level::Ok);
        assert_eq!(
            detail,
            "/bin/dev-cache is signed by dev-cache local signing as io.github.glockbender.dev-cache"
        );
        for (how, text) in [
            (
                sys::Signature::AdHoc,
                "/bin/dev-cache is signed ad hoc, so macOS",
            ),
            (
                sys::Signature::Unsigned,
                "/bin/dev-cache is not signed, so macOS",
            ),
        ] {
            *sys.signature.borrow_mut() = Ok(how);
            let (level, detail) = signature();
            assert_eq!(level, Level::Warn);
            assert!(detail.starts_with(text), "{detail}");
            assert!(detail.contains("`make install`"), "{detail}");
        }
        *sys.signature.borrow_mut() =
            Err("cannot read the signature of /bin/dev-cache: x".to_owned());
        assert_eq!(
            signature(),
            (
                Level::Warn,
                "cannot read the signature of /bin/dev-cache: x".to_owned()
            )
        );
    }

    #[test]
    fn healthy_after_init_and_repairs_drift() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-build").unwrap(), tools::find("uv").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        assert_eq!(d.to_json().get("healthy").unwrap().as_bool(), Some(true));

        // An older dev-cache's list, which an update of the program keeps.
        let plist = paths.agent_plist();
        let old = fs::read_to_string(&plist)
            .unwrap()
            .replace("<string>Standard</string>", "<string>Background</string>");
        fs::write(&plist, old).unwrap();
        let list = |d: &Doctor| {
            let c = d.checks.iter().find(|c| c.name == "LaunchAgent file");
            c.map(|c| (c.level, c.detail.clone())).unwrap()
        };
        let (level, detail) = list(&run(&ctx, false).unwrap());
        assert_eq!(level, Level::Fail);
        assert!(detail.contains("an older one wrote it"), "{detail}");
        assert!(detail.contains("doctor --fix"), "{detail}");
        let d = run(&ctx, true).unwrap();
        assert!(d.healthy() && sys.loaded.get(), "{:#?}", d.checks);
        assert!(d.fixed.iter().any(|f| f.contains("LaunchAgent rewritten")));
        // Another program's list is told apart.
        fs::write(&plist, agent::plist_text(Path::new("/y"), &paths, &[])).unwrap();
        let (_, detail) = list(&run(&ctx, false).unwrap());
        assert!(detail.contains("does not run /x"), "{detail}");
        run(&ctx, true).unwrap();

        // Drift: Go setting reset, session variable lost, agent unloaded, link gone.
        sys.go_file.borrow_mut().remove("GOCACHE");
        sys.launchctl.borrow_mut().clear();
        sys.loaded.set(false);
        fs::remove_file(paths.link()).unwrap();
        let d = run(&ctx, false).unwrap();
        let failed: Vec<&str> = d
            .checks
            .iter()
            .filter(|c| c.level == Level::Fail)
            .map(|c| c.name.as_str())
            .collect();
        assert_eq!(failed, ["link", "LaunchAgent", "go-build", "uv"]);
        assert!(d.lines().last().unwrap().contains("--fix"));

        let d = run(&ctx, true).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        assert!(d.fixed.iter().any(|f| f.contains("now points to")));
        assert!(d.lines().iter().any(|l| l.starts_with("fixed:")));
    }

    #[test]
    fn a_stopped_agent_is_a_warning_that_init_and_fix_load_again() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-build").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        agent::stop(&ctx).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        let agent = d.checks.iter().find(|c| c.name == "LaunchAgent").unwrap();
        assert_eq!((agent.level, agent.detail.as_str()), (Level::Warn, STOPPED));
        assert!(!d.checks.iter().any(|c| c.name == "LaunchAgent file"));
        // After a login nothing sets the variables apps get: a warning
        // while it is stopped, not a failure.
        let uv = tools::find("uv").unwrap();
        ops::enable(
            &ctx,
            &mut State::load(&RealFs, &ctx.paths).unwrap().unwrap(),
            uv,
        )
        .unwrap();
        sys.launchctl.borrow_mut().remove("UV_CACHE_DIR");
        let d = run(&ctx, false).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        assert!(
            d.checks
                .iter()
                .any(|c| c.level == Level::Warn && c.detail.ends_with(ENV_STOPPED)),
            "{:#?}",
            d.checks
        );
        // Agent Watch's repair fixes the rest and keeps it stopped, taking
        // it over for another copy.
        sys.go_file.borrow_mut().remove("GOCACHE");
        let other = Ctx {
            exe: PathBuf::from("/y"),
            ..ctx
        };
        let r = repair_locked(&other, switch::By::Agent, &|| false).unwrap();
        assert!(
            r.done
                && r.fixed
                    .iter()
                    .any(|f| f.contains("GOCACHE") || f.contains("go-build"))
        );
        assert!(
            r.fixed.iter().any(|f| f.contains("stays stopped")),
            "{:?}",
            r.fixed
        );
        assert!(agent::stopped(&other) && !sys.loaded.get());
        // A stop that left its job loaded is still a warning.
        sys.loaded.set(true);
        let d = run(&other, false).unwrap();
        let agent = d.checks.iter().find(|c| c.name == "LaunchAgent").unwrap();
        assert_eq!(agent.level, Level::Warn);
        assert!(agent.detail.contains("until logout"), "{}", agent.detail);
        // A person's `--fix` and `init` load it again, as they load one that
        // is not loaded.
        sys.loaded.set(false);
        let d = run(&other, true).unwrap();
        assert!(d.healthy(), "{:#?}", d.checks);
        assert!(!agent::stopped(&other) && sys.loaded.get());
        assert!(
            d.fixed.iter().any(|f| f.contains("loaded again")),
            "{:?}",
            d.fixed
        );
        agent::stop(&other).unwrap();
        let report = init(&other, &options).unwrap();
        assert!(report.agent_changed && !agent::stopped(&other) && sys.loaded.get());
        // Started again, a missing job is a failure again.
        sys.loaded.set(false);
        let d = run(&other, false).unwrap();
        assert!(!d.healthy());
    }

    #[test]
    fn reports_overrides_and_interrupted_records() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-mod").unwrap(), tools::find("tart").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let mut text = fs::read_to_string(paths.zshenv()).unwrap();
        text.push_str("export TART_HOME=/elsewhere\n");
        fs::write(paths.zshenv(), text).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(
            d.checks
                .iter()
                .any(|c| c.level == Level::Warn && c.detail.contains("override"))
        );

        let mut state = State::load(&RealFs, &paths).unwrap().unwrap();
        state.tools.get_mut("go-mod").unwrap().status = Status::Restoring;
        state.save(&RealFs, &paths).unwrap();
        let d = run(&ctx, false).unwrap();
        assert!(
            d.checks
                .iter()
                .any(|c| c.name == "go-mod" && c.detail.contains("interrupted"))
        );
        let d = run(&ctx, true).unwrap();
        assert!(
            d.fixed
                .iter()
                .any(|f| f.contains("go-mod: finished restoring"))
        );
        assert!(
            !State::load(&RealFs, &paths)
                .unwrap()
                .unwrap()
                .tools
                .contains_key("go-mod")
        );
    }

    const OLD_CARGO: &str = "cargo 1.90.0 (840b83a10 2025-07-30)";
    const NEW_CARGO: &str = "cargo 1.98.1 (x 2026-08-05)";

    /// A set-up home with `cargo-build` enabled and a new enough cargo in
    /// the home folder.
    fn cargo_setup() -> (TempDir, crate::paths::Paths, FakeSys) {
        let (d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("cargo-build").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        sys.versions
            .borrow_mut()
            .insert("cargo".to_owned(), NEW_CARGO.to_owned());
        (d, paths, sys)
    }

    /// A toolchain folder under `d`; `version` is what its cargo prints,
    /// `None` for a toolchain without cargo (a linked one).
    fn toolchain(
        d: &TempDir,
        sys: &FakeSys,
        name: &str,
        default: bool,
        version: Option<&str>,
    ) -> sys::Toolchain {
        let dir = d.path().join("rustup").join(name);
        fs::create_dir_all(dir.join("bin")).unwrap();
        if let Some(v) = version {
            let cargo = dir.join("bin/cargo");
            fs::write(&cargo, "").unwrap();
            sys.versions
                .borrow_mut()
                .insert(cargo.display().to_string(), v.to_owned());
        }
        sys::Toolchain {
            name: name.to_owned(),
            dir,
            default,
        }
    }

    /// doctor's lines about rustup toolchains.
    fn toolchain_lines(d: &Doctor) -> Vec<(Level, String)> {
        d.checks
            .iter()
            .filter(|c| c.name == "cargo-build" && c.detail.contains("toolchains"))
            .map(|c| (c.level, c.detail.clone()))
            .collect()
    }

    #[test]
    fn warns_about_installed_toolchains_older_than_cargo_1_91() {
        let (d, paths, sys) = cargo_setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let toolchain = |name: &str, default: bool, version: Option<&str>| {
            toolchain(&d, &sys, name, default, version)
        };
        let old = OLD_CARGO;
        let lines = toolchain_lines;

        *sys.toolchains.borrow_mut() = Some(vec![
            // The default the home folder runs: checked on its own.
            toolchain("stable", true, Some(NEW_CARGO)),
            toolchain("1.90.0", false, Some(old)),
            toolchain(
                "nightly-2025-08-01",
                false,
                Some("cargo 1.91.0-nightly (a 2025-08-01)"),
            ),
            toolchain("beta", false, Some("cargo 1.91.0-beta.3 (b 2025-09-20)")),
            toolchain("1.98.1", false, Some("cargo 1.98.1 (x 2026-08-05)")),
            toolchain("linked", false, None),
        ]);
        let d = run(&ctx, false).unwrap();
        let found = lines(&d);
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found.iter().all(|(level, _)| *level == Level::Warn));
        assert!(found[0].1.starts_with(
            "rustup toolchains older than cargo 1.91: 1.90.0 (cargo 1.90.0 (840b83a10 2025-07-30)); \
             in a workspace whose rust-toolchain.toml pins one, older Cargo ignores \
             CARGO_BUILD_BUILD_DIR"
        ), "{found:?}");
        // A 1.91 nightly may predate build.build-dir; its beta came after.
        assert!(
            found[1].1.starts_with(
                "cannot tell whether these rustup toolchains, pre-releases of cargo 1.91, are new \
             enough, since some predate what it needs: nightly-2025-08-01 (cargo 1.91.0-nightly \
             (a 2025-08-01)); if not, in a workspace whose rust-toolchain.toml pins one, older \
             Cargo ignores CARGO_BUILD_BUILD_DIR"
            ),
            "{found:?}"
        );
        assert!(d.healthy(), "{:#?}", d.checks);

        // All new enough: nothing to say.
        *sys.toolchains.borrow_mut() =
            Some(vec![toolchain("1.98.1", false, Some("cargo 1.98.1 (x)"))]);
        assert!(lines(&run(&ctx, false).unwrap()).is_empty());

        // A cargo that cannot be read, and rustup failing, are warnings; an
        // old toolchain does not hide one that cannot be read.
        let broken = toolchain("broken", false, Some("cargo ?"));
        *sys.toolchains.borrow_mut() =
            Some(vec![broken.clone(), toolchain("1.90.0", false, Some(old))]);
        let found = lines(&run(&ctx, false).unwrap());
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(
            found[0]
                .1
                .starts_with("rustup toolchains older than cargo 1.91: 1.90.0")
        );
        assert!(
            found[1]
                .1
                .starts_with("cannot read the cargo version of rustup toolchains: broken: cargo ?"),
            "{found:?}"
        );
        *sys.toolchains.borrow_mut() = Some(vec![broken]);
        sys.versions
            .borrow_mut()
            .retain(|k, _| !k.ends_with("broken/bin/cargo"));
        let found = lines(&run(&ctx, false).unwrap());
        assert!(found[0].1.contains("broken: cannot run"), "{found:?}");
        *sys.toolchains_error.borrow_mut() = Some("rustup: broken".into());
        let found = lines(&run(&ctx, false).unwrap());
        assert_eq!(
            found[0],
            (
                Level::Warn,
                "cannot list the rustup toolchains: rustup: broken".to_owned()
            )
        );
    }

    #[test]
    fn checks_the_default_toolchain_unless_the_home_folder_runs_it() {
        let (d, paths, sys) = cargo_setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        // An old default the home folder does not run (a Homebrew cargo
        // earlier in PATH, say) is checked like any other.
        *sys.toolchains.borrow_mut() =
            Some(vec![toolchain(&d, &sys, "stable", true, Some(OLD_CARGO))]);
        let found = toolchain_lines(&run(&ctx, false).unwrap());
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].1.starts_with(
                "rustup toolchains older than cargo 1.91: stable (default) (cargo 1.90.0"
            ),
            "{found:?}"
        );
        // When the home folder runs it, its own check fails, and only there.
        sys.versions
            .borrow_mut()
            .insert("cargo".to_owned(), OLD_CARGO.to_owned());
        let doctor = run(&ctx, false).unwrap();
        assert!(toolchain_lines(&doctor).is_empty(), "{:#?}", doctor.checks);
        assert!(!doctor.healthy());
    }

    #[test]
    fn checks_the_cargo_version_only_for_cargo_build() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![
                tools::find("go-build").unwrap(),
                tools::find("cargo-build").unwrap(),
            ],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let cargo = |d: &Doctor| -> Vec<(Level, String)> {
            d.checks
                .iter()
                .filter(|c| c.name == "cargo-build")
                .map(|c| (c.level, c.detail.clone()))
                .collect()
        };
        let set = |v: &str| {
            sys.versions
                .borrow_mut()
                .insert("cargo".to_owned(), v.to_owned());
        };

        let d = run(&ctx, false).unwrap();
        let last = cargo(&d).pop().unwrap();
        assert_eq!(last.0, Level::Warn);
        assert!(last.1.contains("cannot run cargo") && last.1.contains("1.91 or newer"));
        assert!(d.healthy());

        set("cargo 1.91.0 (ea2d97820 2025-10-10)");
        let d = run(&ctx, false).unwrap();
        let last = cargo(&d).pop().unwrap();
        assert_eq!(last.0, Level::Ok);
        assert!(
            last.1
                .starts_with("cargo 1.91.0 (ea2d97820 2025-10-10) (default toolchain)")
        );
        assert!(d.healthy(), "{:#?}", d.checks);

        set("cargo 1.90.0 (840b83a10 2025-07-30)");
        let d = run(&ctx, false).unwrap();
        let last = cargo(&d).pop().unwrap();
        assert_eq!(last.0, Level::Fail);
        assert!(last.1.contains("builds into target/") && last.1.contains("rustup default"));
        assert!(!d.healthy());
        assert!(
            d.lines()
                .last()
                .unwrap()
                .contains("run `dev-cache doctor --fix`")
        );
        // --fix cannot change the toolchain, and says so.
        let d = run(&ctx, true).unwrap();
        assert!(!d.healthy());
        assert!(d.lines().last().unwrap().contains("cannot repair"));

        // A 1.91 nightly may predate build.build-dir: doctor cannot tell.
        set("cargo 1.91.0-nightly (abc 2025-08-01)");
        let last = cargo(&run(&ctx, false).unwrap()).pop().unwrap();
        assert_eq!(last.0, Level::Warn);
        assert!(
            last.1.starts_with(
                "cargo 1.91.0-nightly (abc 2025-08-01): cannot tell whether this pre-release of \
                 cargo 1.91 is new enough"
            ),
            "{last:?}"
        );
        // A 1.91 beta branched after it was stable.
        set("cargo 1.91.0-beta.3 (abc 2025-09-20)");
        assert_eq!(
            cargo(&run(&ctx, false).unwrap()).pop().unwrap().0,
            Level::Ok
        );

        set("cargo unknown");
        assert_eq!(
            cargo(&run(&ctx, false).unwrap()).pop().unwrap().0,
            Level::Warn
        );

        // Without rustup there is no toolchain line.
        assert!(
            cargo(&run(&ctx, false).unwrap())
                .iter()
                .all(|(_, d)| !d.contains("toolchains"))
        );

        // Only cargo-build asks: Go tools get no version line.
        assert!(
            run(&ctx, false)
                .unwrap()
                .checks
                .iter()
                .filter(|c| c.name == "go-build")
                .all(|c| !c.detail.contains("--version"))
        );
    }

    /// Sets the modification time of a file or folder.
    fn stamp(path: &Path, t: SystemTime) {
        use std::fs::{File, FileTimes};
        File::open(path)
            .unwrap()
            .set_times(FileTimes::new().set_modified(t))
            .unwrap();
    }

    /// The warnings about writes to `id`'s old default folder.
    fn bypasses(d: &Doctor, id: &str) -> Vec<String> {
        d.checks
            .iter()
            .filter(|c| c.name == id && c.detail.contains("bypasses"))
            .inspect(|c| assert_eq!(c.level, Level::Warn))
            .map(|c| c.detail.clone())
            .collect()
    }

    #[test]
    fn warns_when_an_old_default_folder_is_written_after_enable() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        // Enabled a day ago by the fake clock; files written below carry
        // the real time.
        let real = SystemTime::now();
        sys.now.set(real - Duration::from_hours(24));
        let options = InitOptions {
            enable: vec![
                tools::find("go-build").unwrap(),
                tools::find("go-mod").unwrap(),
            ],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        sys.now.set(real + Duration::from_secs(30));
        let doctor = || run(&ctx, false).unwrap();
        assert!(bypasses(&doctor(), "go-build").is_empty());

        // A cache kept from before the enable is fine.
        let cache = paths.home().join("Library/Caches/go-build");
        let before = real - Duration::from_hours(48);
        for name in ["README", "00/a-d", "00/b-d", "ff/c-a"] {
            let file = cache.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "x").unwrap();
            stamp(&file, before);
        }
        for dir in ["00", "ff", ""] {
            stamp(&cache.join(dir), before);
        }
        assert!(bypasses(&doctor(), "go-build").is_empty());
        // Removing an entry changes its folder, but writes nothing.
        fs::remove_file(cache.join("00/b-d")).unwrap();
        assert!(bypasses(&doctor(), "go-build").is_empty());
        // Only the files of changed folders are read: a new file in a
        // folder whose time was set back is not seen.
        fs::write(cache.join("00/late-d"), "x").unwrap();
        stamp(&cache.join("00"), before);
        assert!(bypasses(&doctor(), "go-build").is_empty());
        // Finder's .DS_Store is no bypass.
        fs::write(cache.join(".DS_Store"), "x").unwrap();
        assert!(bypasses(&doctor(), "go-build").is_empty());

        // Go run with GOENV=off writes a new entry.
        fs::write(cache.join("ff/d-d"), vec![0u8; 3000]).unwrap();
        let d = doctor();
        let found = bypasses(&d, "go-build");
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(
            found[0],
            format!(
                "{} (2.9 KiB, last written just now) was written since go-build was enabled \
                 24 h ago, so something bypasses the setting: a process that runs Go with \
                 GOENV=off (Go then skips its env file) or with GOCACHE in its own \
                 environment, or a program started before go-build was enabled that kept the \
                 old location; once it is found, move the folder to the Trash so that the next \
                 such write shows here",
                cache.display()
            )
        );
        assert!(d.healthy(), "{:#?}", d.checks);
        assert!(bypasses(&d, "go-mod").is_empty());

        // A symlink in its place leads elsewhere and is not followed.
        let moved = paths.home().join("moved-go-build");
        fs::rename(&cache, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &cache).unwrap();
        assert!(bypasses(&doctor(), "go-build").is_empty());

        // go-mod: only the download cache is searched, never through a
        // symlink, and Go's default GOPATH, which `go env GOPATH` prints
        // too, warns once.
        let modcache = paths.home().join("go/pkg/mod");
        let extracted = modcache.join("example.com/m@v1.0.0/m.go");
        fs::create_dir_all(extracted.parent().unwrap()).unwrap();
        fs::write(&extracted, "package m").unwrap();
        assert!(bypasses(&doctor(), "go-mod").is_empty());
        let routed = paths.home().join("routed");
        let download = |root: &Path| {
            let info = root.join("download/example.com/m/@v/v1.0.0.info");
            fs::create_dir_all(info.parent().unwrap()).unwrap();
            fs::write(&info, "{}").unwrap();
        };
        download(&routed);
        std::os::unix::fs::symlink(&routed, modcache.join("cache")).unwrap();
        assert!(bypasses(&doctor(), "go-mod").is_empty());
        fs::remove_file(modcache.join("cache")).unwrap();
        download(&modcache.join("cache"));
        let found = bypasses(&doctor(), "go-mod");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].starts_with(&format!("{} (11 B,", modcache.display())));
        let moved = paths.home().join("moved-mod");
        fs::rename(&modcache, &moved).unwrap();
        std::os::unix::fs::symlink(&moved, &modcache).unwrap();
        assert!(bypasses(&doctor(), "go-mod").is_empty());
        let gopath = paths.home().join("work");
        sys.go_file
            .borrow_mut()
            .insert("GOPATH".into(), format!("{}:/elsewhere", gopath.display()));
        let info = gopath.join("pkg/mod/cache/download/example.com/m/@v/v1.0.0.info");
        fs::create_dir_all(info.parent().unwrap()).unwrap();
        fs::write(&info, "{}").unwrap();
        let found = bypasses(&doctor(), "go-mod");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(&format!(
                "{} (2 B, last written just now) was written since go-mod was enabled",
                gopath.join("pkg/mod").display()
            )) && found[0].contains("GOMODCACHE in its own environment"),
            "{found:?}"
        );
    }

    #[test]
    fn without_an_enable_time_the_last_seven_days_count() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let options = InitOptions {
            enable: vec![tools::find("go-build").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let mut state = State::load(&RealFs, &paths).unwrap().unwrap();
        state.tools.get_mut("go-build").unwrap().enabled_at = None;
        state.save(&RealFs, &paths).unwrap();
        let real = SystemTime::now();
        sys.now.set(real);

        let cache = paths.home().join("Library/Caches/go-build");
        let entry = cache.join("0a/e-d");
        fs::create_dir_all(entry.parent().unwrap()).unwrap();
        fs::write(&entry, "x").unwrap();
        let age = |days: u64| {
            let t = real - Duration::from_hours(days * 24);
            for p in [&entry, &cache.join("0a"), &cache] {
                stamp(p, t);
            }
        };
        age(8);
        assert!(bypasses(&run(&ctx, false).unwrap(), "go-build").is_empty());
        age(6);
        let found = bypasses(&run(&ctx, false).unwrap(), "go-build");
        assert!(
            found[0].contains(
                "(1 B, last written 6 days ago) was written in the last 7 days (the state \
                 file does not say when go-build was enabled)"
            ),
            "{found:?}"
        );

        // An enable time ahead of the clock would hide every write.
        let ahead = real + Duration::from_hours(24);
        state.tools.get_mut("go-build").unwrap().enabled_at =
            Some(ahead.duration_since(UNIX_EPOCH).unwrap().as_secs());
        state.save(&RealFs, &paths).unwrap();
        let found = bypasses(&run(&ctx, false).unwrap(), "go-build");
        assert!(
            found[0].contains(
                "was written in the last 7 days (the recorded enable time of go-build is in \
                 the future)"
            ),
            "{found:?}"
        );
    }

    #[test]
    fn sizes_stop_counting_at_the_limit() {
        let dir = TempDir::new();
        for (name, len) in [("a", 10), ("b/c", 20), ("b/d", 30)] {
            let file = dir.path().join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, vec![0u8; len]).unwrap();
        }
        assert_eq!(tree_size(dir.path(), &mut Budget(10)), (60, true));
        assert!(!tree_size(dir.path(), &mut Budget(2)).1);
        assert_eq!(
            tree_size(&dir.path().join("none"), &mut Budget(10)),
            (0, true)
        );
        // Both walks share one budget, and the search stops when it runs out.
        let mut budget = Budget(4);
        let long_ago = SystemTime::UNIX_EPOCH;
        assert!(newest_write(dir.path(), long_ago, &mut budget).0.is_some());
        assert!(!tree_size(dir.path(), &mut budget).1);
        assert_eq!(
            newest_write(dir.path(), long_ago, &mut Budget(0)),
            (None, false)
        );
        assert!(newest_write(dir.path(), long_ago, &mut Budget(10)).1);
    }

    #[test]
    fn a_search_cut_short_says_so() {
        let (_d, paths, sys) = setup();
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let tool = tools::find("go-build").unwrap();
        let old = tool.old_default.unwrap();
        let real = SystemTime::now();
        sys.now.set(real + Duration::from_secs(30));
        let enabled = real - Duration::from_hours(24);
        let enabled = Some(enabled.duration_since(UNIX_EPOCH).unwrap().as_secs());
        let lines = |limit| -> Vec<String> {
            old_default_checks(&ctx, tool, old, enabled, limit)
                .into_iter()
                .inspect(|c| assert_eq!(c.level, Level::Warn))
                .map(|c| c.detail)
                .collect()
        };
        let cache = paths.home().join("Library/Caches/go-build");

        // Old entries only, more than the search may list: it says it
        // cannot tell.
        let before = real - Duration::from_hours(48);
        for name in ["00/a-d", "01/b-d"] {
            let file = cache.join(name);
            fs::create_dir_all(file.parent().unwrap()).unwrap();
            fs::write(&file, "x").unwrap();
            stamp(&file, before);
            stamp(file.parent().unwrap(), before);
        }
        stamp(&cache, before);
        assert!(lines(10).is_empty());
        let found = lines(1);
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(
            found[0].starts_with(&format!(
                "{} holds more entries than doctor reads (1), so it cannot tell whether the \
                 folder was written since go-build was enabled 24 h ago",
                cache.display()
            )),
            "{found:?}"
        );

        // A new entry found with the last of the budget: no size to show.
        let (_d2, paths2, _) = setup();
        let ctx2 = Ctx {
            paths: paths2.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let lines2 = || -> Vec<String> {
            old_default_checks(&ctx2, tool, old, enabled, 1)
                .into_iter()
                .map(|c| c.detail)
                .collect()
        };
        let only = paths2.home().join("Library/Caches/go-build");
        fs::create_dir_all(&only).unwrap();
        fs::write(only.join("e-d"), "x").unwrap();
        let found = lines2();
        assert!(
            found[0].contains("(size not counted, last written just now) was written"),
            "{found:?}"
        );
        // Found before the budget ran out, with entries left unread.
        fs::write(only.join("f-d"), "x").unwrap();
        let found = lines2();
        assert!(
            found[0].contains(
                "(size not counted, last written just now or later: the search stopped after \
                 1 entries) was written"
            ),
            "{found:?}"
        );
    }

    #[test]
    fn ages_read_well() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_hours(1000);
        let ago_by = |secs: u64| ago(now, now - Duration::from_secs(secs));
        assert_eq!(ago_by(59), "just now");
        assert_eq!(ago_by(60 * 61), "61 min ago");
        assert_eq!(ago_by(3600 * 47), "47 h ago");
        assert_eq!(ago_by(3600 * 49), "2 days ago");
        assert_eq!(ago(now, now + Duration::from_secs(5)), "just now");
    }
}
