//! `init`, `enable`, `disable` and `uninstall`.
//!
//! Every step is idempotent and logged. The previous value is recorded and
//! saved before anything changes, and the record is dropped only after the
//! previous value is back, so an interrupted run can simply be repeated.

use std::io::ErrorKind;
use std::path::PathBuf;
use std::time::{Duration, UNIX_EPOCH};

use crate::agent;
use crate::app::Ctx;
use crate::codex;
use crate::error::{Error, Result};
use crate::events::{self, Events};
use crate::json::Json;
use crate::lock;
use crate::paths::MARKER_NAME;
use crate::state::{Previous, State, Status, ToolRecord};
use crate::swiftpm;
use crate::switch::{self, Switch};
use crate::tools::{self, Mechanism, TOOLS, Tool};
use crate::volume::{self, Volume, marker_text};
use crate::zshenv;

// Enabling runs before disabling. Count pending records too: repair may finish them.
pub(crate) fn check_uv(ctx: &Ctx<'_>, state: Option<&State>, requested: &[&Tool]) -> Result<()> {
    let selected = |id: &str| {
        requested.iter().any(|t| t.id == id) || state.is_some_and(|s| s.tools.contains_key(id))
    };
    if selected("uv") && selected(tools::UV_ISOLATED) {
        return Err(Error::new(
            "choose either uv or uv-isolated; disable the other mode first",
        ));
    }
    if requested.iter().any(|t| t.id == tools::UV_ISOLATED) {
        let saved = state.and_then(|s| s.tools.get(tools::UV_ISOLATED));
        let owned = matches!(
            saved.map(|r| &r.previous),
            Some(Previous::UvShims(exe)) if std::path::Path::new(exe) == ctx.exe
        );
        if saved.is_some() && !owned {
            return Err(Error::new(
                "disable uv-isolated before moving it to another copy",
            ));
        }
        for link in uv_links(ctx)? {
            match ctx.fs.symlink_metadata(&link) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(Error::io("inspect", &link, &e)),
                Ok(_) if owned && ctx.fs.read_link(&link).is_ok_and(|p| p == ctx.exe) => {}
                Ok(_) => {
                    return Err(Error::new(format!(
                        "uv-isolated will not replace {}",
                        link.display()
                    )));
                }
            }
        }
    }
    Ok(())
}

pub(crate) fn uv_links(ctx: &Ctx<'_>) -> Result<[PathBuf; 2]> {
    let bin = ctx.paths.home().join(".local/bin");
    // Either parent may be a copied link, and bin need not exist yet.
    if !ctx.paths.may_reach(&bin) || !ctx.paths.may_reach(&bin.join("uv")) {
        return Err(Error::new(
            "uv-isolated: ~/.local/bin points outside the test home",
        ));
    }
    Ok(["uv", "uvx"].map(|name| bin.join(name)))
}

/// What happened to one tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Now points at `~/dev-cache/<tool>`.
    Enabled,
    /// Already did; settings re-applied where they had drifted.
    AlreadyEnabled,
    /// Previous value restored.
    Disabled,
    /// Was not managed; nothing to do.
    NotEnabled,
}

impl Change {
    /// Short machine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Enabled => "enabled",
            Self::AlreadyEnabled => "already-enabled",
            Self::Disabled => "disabled",
            Self::NotEnabled => "not-enabled",
        }
    }
}

/// One tool's current setting, for the checklist and `status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolView {
    /// The registry entry.
    pub tool: &'static Tool,
    /// Record status, when managed.
    pub status: Option<Status>,
    /// The current setting in words.
    pub current: String,
}

impl ToolView {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("id", Json::str(self.tool.id)),
            ("var", Json::str(self.tool.mechanism.var())),
            ("managed", Json::Bool(self.status.is_some())),
            ("status", Json::opt_str(self.status.map(Status::as_str))),
            ("current", Json::str(self.current.clone())),
        ])
    }
}

/// Describes the current setting of every tool.
#[must_use]
pub fn tool_views(ctx: &Ctx<'_>, state: Option<&State>) -> Vec<ToolView> {
    TOOLS
        .iter()
        .map(|tool| {
            let var = tool.mechanism.var();
            let current = match tool.mechanism {
                Mechanism::GoEnv(_) => match ctx.sys.go_env_file_value(var) {
                    Ok(Some(v)) => format!("{var}={v} in Go's env file"),
                    Ok(None) => format!("{var} unset (default {})", tool.default_location),
                    Err(e) => format!("cannot ask go: {e}"),
                },
                Mechanism::EnvVar(_) => match ctx.sys.launchctl_getenv(var) {
                    Ok(Some(v)) => format!("{var}={v} for apps"),
                    Ok(None) => format!("{var} unset (default {})", tool.default_location),
                    Err(e) => format!("cannot ask launchctl: {e}"),
                },
                Mechanism::UvShims => {
                    if uv_links(ctx).is_ok_and(|links| {
                        links
                            .iter()
                            .all(|p| ctx.fs.read_link(p).is_ok_and(|v| v == ctx.exe))
                    }) {
                        "uv and uvx via ~/.local/bin".to_owned()
                    } else {
                        "uv and uvx not linked to this copy".to_owned()
                    }
                }
                Mechanism::Link(_) => link_view(ctx, tool),
            };
            let status = state.and_then(|s| s.tools.get(tool.id)).map(|r| r.status);
            let sandbox = (tool.id == tools::GO_TMP && status.is_some())
                .then(|| codex::setting(ctx, state).describe())
                .flatten();
            let current = sandbox.map_or_else(|| current.clone(), |s| format!("{current}; {s}"));
            ToolView {
                tool,
                status,
                current,
            }
        })
        .collect()
}

/// The `.build` links in words: how many, and how many worktrees are not
/// linked (doctor says why).
fn link_view(ctx: &Ctx<'_>, tool: &Tool) -> String {
    match swiftpm::survey(ctx) {
        Ok(s) if s.linked.is_empty() && s.repos.is_empty() && s.left.is_empty() => {
            format!("no package linked (default {})", tool.default_location)
        }
        Ok(s) => {
            let off = s.left.len() + s.free.len() + s.dangling.len() + s.failed.len();
            format!(
                "{} packages linked, {} repositories added{}",
                s.linked.len(),
                s.repos.len(),
                if off > 0 {
                    format!("; {off} not linked or broken (`dev-cache doctor` says why)")
                } else {
                    String::new()
                }
            )
        }
        Err(e) => e.message().to_owned(),
    }
}

/// The real `~/.zshenv` to edit (following a dotfiles symlink), its text, and
/// whether it exists.
fn zshenv_file(ctx: &Ctx<'_>) -> Result<(PathBuf, String, bool)> {
    let link = ctx.paths.zshenv();
    let path = match ctx.fs.symlink_metadata(&link) {
        Ok(m) if m.file_type().is_symlink() => {
            std::fs::canonicalize(&link).map_err(|e| Error::io("resolve", &link, &e))?
        }
        _ => link,
    };
    match ctx.fs.read_to_string(&path) {
        Ok(text) => Ok((path, text, true)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok((path, String::new(), false)),
        Err(e) => Err(Error::io("read", &path, &e)),
    }
}

fn write_zshenv(ctx: &Ctx<'_>, path: &std::path::Path, text: &str) -> Result<()> {
    ctx.fs
        .write_atomic(path, text.as_bytes())
        .map_err(|e| Error::io("write", path, &e))?;
    ctx.log(&format!("updated {}", path.display()));
    Ok(())
}

fn tool_dir_value(ctx: &Ctx<'_>, tool: &Tool) -> String {
    ctx.paths.tool_value(tool)
}

/// Records `tool`'s previous setting, `applying`, unless it has a record:
/// from then on an interruption leaves it for `doctor --fix` to finish.
///
/// # Errors
/// When the setting cannot be read or the state file written.
pub fn record_previous(ctx: &Ctx<'_>, state: &mut State, tool: &'static Tool) -> Result<()> {
    if add_previous(ctx, state, tool)? {
        ctx.save(state)?;
        ctx.log(&format!(
            "{}: recorded previous setting of {}",
            tool.id,
            tool.mechanism.var()
        ));
    }
    Ok(())
}

/// [`record_previous`] without the save, for a caller that saves several
/// records at once; `true` when it added one.
///
/// # Errors
/// When the setting cannot be read.
pub fn add_previous(ctx: &Ctx<'_>, state: &mut State, tool: &'static Tool) -> Result<bool> {
    if state.tools.contains_key(tool.id) {
        return Ok(false);
    }
    let var = tool.mechanism.var();
    let value = tool_dir_value(ctx, tool);
    let previous = match tool.mechanism {
        Mechanism::GoEnv(_) => Previous::GoEnv {
            value: ctx.sys.go_env_file_value(var)?,
        },
        Mechanism::EnvVar(_) => {
            let (_, _, exists) = zshenv_file(ctx)?;
            if !exists {
                state.zshenv_created = true;
            }
            Previous::EnvVar {
                launchctl: ctx.sys.launchctl_getenv(var)?,
                zshenv_line: zshenv::export_line(var, &value),
            }
        }
        Mechanism::UvShims => Previous::UvShims(ctx.exe.display().to_string()),
        Mechanism::Link(_) => Previous::Links,
    };
    state.tools.insert(
        tool.id.to_owned(),
        ToolRecord {
            status: Status::Applying,
            var: var.to_owned(),
            previous,
            enabled_at: None,
        },
    );
    Ok(true)
}

/// Points `tool` at `~/dev-cache/<tool>`.
///
/// # Errors
/// When `init` has not created the link yet or a step fails; re-running
/// finishes the job.
pub fn enable(ctx: &Ctx<'_>, state: &mut State, tool: &'static Tool) -> Result<Change> {
    if switch::current_link(ctx)?.is_none() {
        return Err(Error::new(
            "~/dev-cache does not exist yet; run `dev-cache init` first",
        ));
    }
    check_uv(ctx, Some(state), &[tool])?;
    let was_enabled = state
        .tools
        .get(tool.id)
        .is_some_and(|r| r.status == Status::Enabled);
    record_previous(ctx, state, tool)?;
    let var = tool.mechanism.var();
    let value = tool_dir_value(ctx, tool);

    // The folder first, so the tool never sees a missing directory.
    ctx.mkdir(&ctx.paths.local_target().join(tool.id))?;
    if let Some(target) = switch::current_link(ctx)?.filter(|t| t.is_dir()) {
        ctx.mkdir(&target.join(tool.id))?;
    }

    match tool.mechanism {
        Mechanism::GoEnv(_) => {
            if ctx.sys.go_env_file_value(var)?.as_deref() != Some(value.as_str()) {
                ctx.sys.go_env_set(var, &value)?;
                ctx.log(&format!("{}: go env -w {var}={value}", tool.id));
            }
        }
        Mechanism::EnvVar(_) => {
            let (path, text, _) = zshenv_file(ctx)?;
            let line = zshenv::export_line(var, &value);
            let updated = zshenv::set_var(&text, var, &line).map_err(Error::new)?;
            if updated != text {
                write_zshenv(ctx, &path, &updated)?;
            }
            if ctx.sys.launchctl_getenv(var)?.as_deref() != Some(value.as_str()) {
                ctx.sys.launchctl_setenv(var, &value)?;
                ctx.log(&format!("{}: launchctl setenv {var}", tool.id));
            }
        }
        Mechanism::UvShims => {
            ctx.mkdir(&ctx.paths.home().join(".local/bin"))?;
            for link in uv_links(ctx)? {
                if !ctx.fs.read_link(&link).is_ok_and(|p| p == ctx.exe) {
                    ctx.fs
                        .create_symlink(&ctx.exe, &link)
                        .map_err(|e| Error::io("link", &link, &e))?;
                }
            }
        }
        // Nothing global: `swiftpm add` and `swiftpm link` make the links.
        // Their folders, for packages already recorded (re-applying).
        Mechanism::Link(_) => {
            let state_now = state.clone();
            swiftpm::ensure_folders(ctx, &ctx.paths.local_target(), &state_now)?;
            if let Some(target) = switch::current_link(ctx)?.filter(|t| t.is_dir()) {
                swiftpm::ensure_folders(ctx, &target, &state_now)?;
            }
        }
    }

    if let Some(record) = state.tools.get_mut(tool.id)
        && record.status != Status::Enabled
    {
        record.status = Status::Enabled;
        // Set when the setting first takes effect; re-applying an enabled
        // tool keeps it, as writes to the old default folder since then
        // still bypassed the setting. Rounded up: a write earlier in the
        // same second came before the setting.
        record.enabled_at = ctx
            .sys
            .now()
            .duration_since(UNIX_EPOCH)
            .ok()
            .map(|d| d.as_secs() + u64::from(d.subsec_nanos() > 0));
        ctx.save(state)?;
    }
    ctx.log(&format!("{}: enabled", tool.id));
    Ok(if was_enabled {
        Change::AlreadyEnabled
    } else {
        Change::Enabled
    })
}

/// Restores `tool`'s previous setting. Data on either target stays.
///
/// # Errors
/// When a step fails; re-running finishes the job.
pub fn disable(ctx: &Ctx<'_>, state: &mut State, id: &str) -> Result<Change> {
    let Some(record) = state.tools.get_mut(id) else {
        return Ok(Change::NotEnabled);
    };
    if record.status != Status::Restoring {
        record.status = Status::Restoring;
        ctx.save(state)?;
    }
    let Some(record) = state.tools.get(id).cloned() else {
        return Ok(Change::NotEnabled);
    };
    let var = record.var.as_str();

    match &record.previous {
        Previous::GoEnv { value } => {
            let now = ctx.sys.go_env_file_value(var)?;
            match value {
                Some(v) if now.as_ref() != Some(v) => ctx.sys.go_env_set(var, v)?,
                None if now.is_some() => ctx.sys.go_env_unset(var)?,
                _ => {}
            }
        }
        Previous::EnvVar { launchctl, .. } => {
            let (path, text, exists) = zshenv_file(ctx)?;
            let updated = zshenv::remove_var(&text, var).map_err(Error::new)?;
            let other_env_tools = state
                .tools
                .iter()
                .any(|(other, r)| other != id && matches!(r.previous, Previous::EnvVar { .. }));
            if exists && updated.is_empty() && state.zshenv_created && !other_env_tools {
                ctx.fs
                    .remove_file(&path)
                    .map_err(|e| Error::io("remove", &path, &e))?;
                ctx.log(&format!(
                    "removed {} (dev-cache created it)",
                    path.display()
                ));
            } else if updated != text {
                write_zshenv(ctx, &path, &updated)?;
            }
            let now = ctx.sys.launchctl_getenv(var)?;
            match launchctl {
                Some(v) if now.as_ref() != Some(v) => ctx.sys.launchctl_setenv(var, v)?,
                None if now.is_some() => ctx.sys.launchctl_unsetenv(var)?,
                _ => {}
            }
        }
        Previous::UvShims(exe) => {
            for link in uv_links(ctx)? {
                match ctx.fs.read_link(&link) {
                    Ok(p) if p == std::path::Path::new(exe) => {}
                    Ok(_) => continue,
                    Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::InvalidInput) => {
                        continue;
                    }
                    Err(e) => return Err(Error::io("read link", &link, &e)),
                }
                ctx.fs
                    .remove_file(&link)
                    .map_err(|e| Error::io("remove", &link, &e))?;
            }
        }
        // Once ~/dev-cache is gone a link would break every build there.
        Previous::Links => {
            for package in swiftpm::unlink_all(ctx)? {
                ctx.log(&format!("{id}: removed the link in {}", package.display()));
            }
        }
    }

    state.tools.remove(id);
    if !state
        .tools
        .values()
        .any(|r| matches!(r.previous, Previous::EnvVar { .. }))
    {
        state.zshenv_created = false;
    }
    ctx.save(state)?;
    ctx.log(&format!(
        "{id}: disabled, previous setting of {var} restored"
    ));
    Ok(Change::Disabled)
}

/// Choices for `init`.
#[derive(Debug, Clone, Default)]
pub struct InitOptions {
    /// Tools to enable.
    pub enable: Vec<&'static Tool>,
    /// Tools to disable.
    pub disable: Vec<&'static Tool>,
    /// Whether to write the marker on an attached, unmarked volume.
    pub adopt: Adopt,
}

/// Whether `init` marks an attached disk with no marker. Decided under the
/// lock, from the settings and the disk as they are then.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Adopt {
    /// It leaves it alone.
    #[default]
    No,
    /// Unasked (`--yes`): only where no UUID is recorded for the name, or
    /// the disk is the one recorded and lost its marker.
    Unasked,
    /// Only the disk of this UUID, recorded when a person was asked nothing
    /// about it, and only while it still is the one recorded.
    Recorded(String),
    /// A person's yes to the disk of this UUID.
    Asked(String),
}

/// Why `init` left a disk with no marker alone.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LeftUnmarked {
    /// Unasked, and the settings record another disk for the name: its
    /// UUID.
    Replaces(String),
    /// Unasked, and the disk's UUID cannot be read: why.
    UuidUnreadable(String),
    /// The disk is not the one a person said yes to.
    Changed {
        /// The UUID asked about.
        asked: String,
        /// The UUID it has now.
        now: String,
    },
}

/// What `init` did.
#[derive(Debug, Clone)]
pub struct InitReport {
    /// The volume after marking.
    pub volume: Volume,
    /// Whether the marker was written now.
    pub marked: bool,
    /// Why a disk with no marker was left alone, where it was asked for.
    pub left_unmarked: Option<LeftUnmarked>,
    /// The link.
    pub switch: Switch,
    /// Per-tool changes.
    pub changes: Vec<(&'static str, Change)>,
    /// What was done about Codex's sandbox.
    pub sandbox: Vec<String>,
    /// Whether the LaunchAgent was written or loaded now.
    pub agent_changed: bool,
}

impl InitReport {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("volume", self.volume.to_json()),
            ("marked", Json::Bool(self.marked)),
            ("switch", self.switch.to_json()),
            ("tools", changes_json(&self.changes)),
            ("sandbox", notes_json(&self.sandbox)),
            ("agent_changed", Json::Bool(self.agent_changed)),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if self.marked {
            lines.push(format!("marked the volume: {}", self.volume.describe()));
        }
        lines.extend(self.switch.lines());
        lines.extend(change_lines(&self.changes));
        lines.extend(self.sandbox.iter().cloned());
        lines.push(if self.agent_changed {
            "LaunchAgent installed and loaded".to_owned()
        } else {
            "LaunchAgent already installed".to_owned()
        });
        lines
    }
}

/// Changes as JSON.
#[must_use]
pub fn changes_json(changes: &[(&str, Change)]) -> Json {
    Json::Obj(
        changes
            .iter()
            .map(|(id, c)| ((*id).to_owned(), Json::str(c.as_str())))
            .collect(),
    )
}

/// What was done about Codex's sandbox, as JSON.
#[must_use]
pub fn notes_json(notes: &[String]) -> Json {
    Json::Arr(notes.iter().cloned().map(Json::str).collect())
}

/// Changes for people.
#[must_use]
pub fn change_lines(changes: &[(&str, Change)]) -> Vec<String> {
    changes
        .iter()
        .map(|(id, c)| {
            let note = match (c, tools::find(id).map(|t| t.mechanism)) {
                (Change::Enabled, Some(Mechanism::UvShims)) => "; put ~/.local/bin before uv and uvx on PATH; open a new shell",
                (Change::Enabled, Some(Mechanism::EnvVar(_))) => "; open a new shell, restart apps",
                (Change::Enabled, Some(Mechanism::Link(_))) => {
                    "; link packages with `dev-cache swiftpm add <repo>` or `swiftpm link <package>`"
                }
                (Change::Disabled, Some(Mechanism::Link(_))) => {
                    "; links removed, the next build makes .build folders again"
                }
                (Change::Enabled | Change::Disabled, Some(Mechanism::GoEnv(_))) => {
                    "; every go command picks it up now"
                }
                _ => "",
            };
            let extra = match (*id, c) {
                ("tart", Change::Enabled) => "; existing VMs stay in ~/.tart until moved by hand",
                (tools::GO_TMP, Change::Enabled) => {
                    "; an agent's sandbox may not be able to write there (see README)"
                }
                _ => "",
            };
            format!("{id}: {}{note}{extra}", c.as_str())
        })
        .collect()
}

/// Marks the volume at `mount` as dev-cache's, naming its UUID, which it
/// returns.
///
/// # Errors
/// When the UUID cannot be read or the marker written.
pub fn mark_volume(ctx: &Ctx<'_>, mount: &std::path::Path) -> Result<String> {
    let uuid = ctx.sys.volume_uuid(mount)?;
    write_marker(ctx, mount, &uuid)?;
    Ok(uuid)
}

fn write_marker(ctx: &Ctx<'_>, mount: &std::path::Path, uuid: &str) -> Result<()> {
    let marker_file = mount.join(MARKER_NAME);
    ctx.fs
        .write_atomic(&marker_file, marker_text(uuid).as_bytes())
        .map_err(|e| Error::io("write", &marker_file, &e))?;
    ctx.log(&format!("marked {} (UUID {uuid})", mount.display()));
    Ok(())
}

/// The refusal of a disk with no marker at `mount`, whose UUID cannot be
/// read, for `e`, before anything changed.
#[must_use]
pub fn no_uuid(mount: &std::path::Path, e: &Error) -> Error {
    let mount = mount.display();
    Error::new(format!(
        "{mount} cannot be used: its UUID cannot be read ({e}), and dev-cache takes a disk only \
         by its UUID. Nothing was changed. Check that `diskutil info \"{mount}\"` shows a Volume \
         UUID, then run `dev-cache init` again; or detach the disk to set up without it, or \
         name another volume with `--volume`"
    ))
}

/// Refuses, before a first `init` asks anything, the attached disk that it
/// could not mark for want of a UUID.
///
/// # Errors
/// When the disk has no marker and its UUID cannot be read.
pub fn check_uuid(ctx: &Ctx<'_>) -> Result<()> {
    if let Volume::Unmarked { mount } = volume::probe(ctx.fs, ctx.sys, &ctx.paths, None) {
        ctx.sys
            .volume_uuid(&mount)
            .map_err(|e| no_uuid(&mount, &e))?;
    }
    Ok(())
}

/// The UUID to mark the disk at `mount` with, or why it is left alone.
/// Called under the lock, with the settings read under it: a disk swapped
/// or another UUID recorded while the lock was awaited counts.
fn adoption(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &std::path::Path,
    adopt: &Adopt,
) -> Result<Option<std::result::Result<String, LeftUnmarked>>> {
    Ok(Some(match (adopt, state.volume_uuid.as_deref()) {
        (Adopt::No, _) => return Ok(None),
        (Adopt::Recorded(then), now) if now != Some(then.as_str()) => {
            return Err(Error::new(
                "the settings changed while `dev-cache init` waited: they name another disk, or \
                 none. Nothing was changed. Run `dev-cache init` again",
            ));
        }
        // The first one: its UUID it must have.
        (Adopt::Unasked | Adopt::Recorded(_), None) => {
            Ok(ctx.sys.volume_uuid(mount).map_err(|e| no_uuid(mount, &e))?)
        }
        (Adopt::Unasked | Adopt::Recorded(_), Some(old)) => match ctx.sys.volume_uuid(mount) {
            Ok(uuid) if uuid == old => Ok(uuid),
            Ok(_) => Err(LeftUnmarked::Replaces(old.to_owned())),
            Err(e) => Err(LeftUnmarked::UuidUnreadable(e.message().to_owned())),
        },
        (Adopt::Asked(asked), _) => {
            match ctx.sys.volume_uuid(mount).map_err(|e| no_uuid(mount, &e))? {
                uuid if uuid == *asked => Ok(uuid),
                now => Err(LeftUnmarked::Changed {
                    asked: asked.clone(),
                    now,
                }),
            }
        }
    }))
}

/// First setup: targets, marker, link, tools, LaunchAgent. Safe to re-run.
///
/// # Errors
/// When `~/dev-cache` is real data, or any step fails (re-run to finish).
pub fn init(ctx: &Ctx<'_>, options: &InitOptions) -> Result<InitReport> {
    switch::current_link(ctx)?;
    // Held to the end: a second init or enable running at the same time would
    // record this run's settings as the "previous" ones.
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    let mut state = State::load(ctx.fs, &ctx.paths)?
        .unwrap_or_else(|| State::new(ctx.paths.volume_name().to_owned()));
    check_uv(ctx, Some(&state), &options.enable)?;
    if state.volume_name != ctx.paths.volume_name() {
        // The UUID was the old volume's.
        ctx.paths.volume_name().clone_into(&mut state.volume_name);
        state.volume_uuid = None;
    }
    // Decided before the first save: a disk refused for its UUID leaves
    // nothing half set up.
    let mut volume = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    let adopted = match &volume {
        Volume::Unmarked { mount } => adoption(ctx, &state, mount, &options.adopt)?,
        _ => None,
    };
    ctx.save(&state)?;
    ctx.mkdir(&ctx.paths.local_target())?;

    let mut marked = false;
    let mut left_unmarked = None;
    if let Volume::Unmarked { mount } = &volume {
        match adopted {
            // The disk just marked is the volume, whatever was recorded: a
            // replaced or reformatted one a person said yes to would
            // otherwise read as foreign.
            Some(Ok(uuid)) => {
                write_marker(ctx, mount, &uuid)?;
                marked = true;
                state.volume_uuid = Some(uuid.clone());
                ctx.save(&state)?;
                volume = volume::probe(ctx.fs, ctx.sys, &ctx.paths, Some(&uuid));
            }
            Some(Err(why)) => left_unmarked = Some(why),
            None => {}
        }
    }
    if let Volume::Ready { uuid, .. } = &volume
        && state.volume_uuid.is_none()
    {
        state.volume_uuid = Some(uuid.clone());
        ctx.save(&state)?;
    }
    let switched = switch::run_locked(ctx, &state, Duration::ZERO)?;

    let mut changes = Vec::new();
    for tool in &options.enable {
        changes.push((tool.id, enable(ctx, &mut state, tool)?));
    }
    for tool in &options.disable {
        changes.push((tool.id, disable(ctx, &mut state, tool.id)?));
    }
    let sandbox = codex::follow(ctx, &mut state)?;
    if matches!(volume, Volume::Ready { .. }) {
        // Under the lock, so that the run that loading the agent starts,
        // which waits for it, sees the question.
        crate::watch::guarded(|| {
            let mut ev = Events::load(ctx.fs, &ctx.paths);
            ev.access_asked = Some(events::secs(ctx.sys.now()));
            if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
                ctx.log(&format!("could not ask for the LaunchAgent's access: {e}"));
            }
        });
    }
    // A person's `init` loads a LaunchAgent `adapter stop` stopped, as it
    // did before there was a stop; Agent Watch's `setup` does not.
    let agent_changed = agent::forget_stop(ctx)? | agent::install(ctx)?;
    Ok(InitReport {
        volume,
        marked,
        left_unmarked,
        switch: switched,
        changes,
        sandbox,
        agent_changed,
    })
}

/// Restores every tool, removes the LaunchAgent and the link; data stays.
///
/// # Errors
/// When a step fails; re-running finishes the job.
pub fn uninstall(ctx: &Ctx<'_>) -> Result<Uninstalled> {
    uninstall_with(ctx, |expected| {
        volume::probe(ctx.fs, ctx.sys, &ctx.paths, expected)
    })
}

/// [`uninstall`], finding the volume with `probe`, given the UUID the state
/// file names.
fn uninstall_with(
    ctx: &Ctx<'_>,
    probe: impl FnOnce(Option<&str>) -> Volume,
) -> Result<Uninstalled> {
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    uninstall_locked(ctx, probe, &|| false)
}

/// What an uninstall did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Uninstalled {
    /// Per-tool changes.
    pub changes: Vec<(&'static str, Change)>,
    /// What was done about Codex's sandbox.
    pub sandbox: Vec<String>,
    /// Whether it got to its end; otherwise it was stopped before
    /// removing the service, and running it again finishes.
    pub done: bool,
}

/// [`uninstall`] with the lock held, asking `stop` before each tool and
/// before removing the service whether to end there.
///
/// # Errors
/// When a step fails; re-running finishes the job.
pub fn uninstall_locked(
    ctx: &Ctx<'_>,
    probe: impl FnOnce(Option<&str>) -> Volume,
    stop: &dyn Fn() -> bool,
) -> Result<Uninstalled> {
    let mut changes = Vec::new();
    let mut sandbox = Vec::new();
    let state = State::load(ctx.fs, &ctx.paths)?;
    // The flag an eject cut off before its unmount cleared goes back on its
    // volume, if ready. Otherwise it stays saved: it names its volume, which
    // takes it back once used again, and no other volume ever takes it.
    if ctx.fs.symlink_metadata(&ctx.paths.cleared_flag()).is_ok() {
        let expected = state.as_ref().and_then(|s| s.volume_uuid.as_deref());
        if let Volume::Ready { mount, uuid } = probe(expected) {
            switch::put_back_cleared_flag(ctx, &mount, &uuid)?;
        }
    }
    if let Some(mut state) = state {
        let ids: Vec<String> = state.tools.keys().cloned().collect();
        for id in ids {
            if stop() {
                return Ok(Uninstalled {
                    changes,
                    sandbox,
                    done: false,
                });
            }
            let change = disable(ctx, &mut state, &id)?;
            let id = tools::find(&id).map_or("unknown", |t| t.id);
            changes.push((id, change));
        }
        sandbox = codex::follow(ctx, &mut state)?;
    }
    if stop() {
        return Ok(Uninstalled {
            changes,
            sandbox,
            done: false,
        });
    }
    agent::remove(ctx)?;
    // In one guarded section: a takeover in between would point the link to
    // the local folder again and record that, as the state still says set up.
    crate::watch::guarded(|| {
        if switch::current_link(ctx)?.is_some() {
            let link = ctx.paths.link();
            ctx.fs
                .remove_file(&link)
                .map_err(|e| Error::io("remove", &link, &e))?;
        }
        // Agent Watch's file first: written only while the state says set
        // up, so no run recreates it once that is gone.
        crate::adapter::state::remove(ctx);
        // Or the same would go unlogged after the next setup.
        let _ = ctx.fs.remove_file(&ctx.paths.go_tmp_failed_file());
        let _ = ctx.fs.remove_file(&ctx.paths.agent_said_file());
        let _ = ctx
            .fs
            .remove_file(&crate::listener::request_file(&ctx.paths));
        crate::recovering::remove(ctx);
        // Left behind, it would turn the daily cleaning on in the next setup.
        let cleaning = ctx.paths.cleaning_file();
        match ctx.fs.remove_file(&cleaning) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(Error::io("remove", &cleaning, &e));
            }
            _ => {}
        }
        State::remove(ctx.fs, &ctx.paths)?;
        Events::remove(ctx.fs, &ctx.paths)
    })?;
    ctx.log("uninstalled; data left in place");
    Ok(Uninstalled {
        changes,
        sandbox,
        done: true,
    })
}

#[cfg(test)]
mod tests;
