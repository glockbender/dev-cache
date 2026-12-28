//! `adapter run prune-local`: empties the local folder's tool folders as
//! `prune --local --all` does, asking first.
//!
//! Run without `--confirm`, it takes no lock and writes nothing, as
//! `prune --local --all` asks before it takes the lock: it measures each tool's
//! folder, looks for what keeps them, and ends `needs_confirmation` with
//! the total and a token naming the tools it measured. Run again with that
//! token, it waits for the lock, checks all again, and deletes for good
//! what the token names. Each step needs the link on the volume, and the
//! token the link as the question found it: moved since (an eject and the
//! disk attached again), what was written to the local folder meanwhile
//! was not shown, and it asks again.

use std::os::unix::fs::MetadataExt as _;

use super::token;
use super::{End, Ran, cancelled, held, load_state, preflight, queued, unready};
use crate::adapter::state::holdings;
use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::secs;
use crate::json::Json;
use crate::paths::Paths;
use crate::prune::local::{self, Cleared};
use crate::prune::size;
use crate::state::State;
use crate::switch;
use crate::volume::{self, Volume};

/// Its id, in `describe`, its tokens and the state file.
pub(super) const ID: &str = local::ACTION;

/// What a token of the asking step agreed to: the tool folders it
/// measured, until when, and the link as it found it (see [`link_seen`]).
struct Agreed {
    tools: Vec<String>,
    expires_at: i64,
    link: String,
}

impl Agreed {
    fn from_json(subject: &Json) -> Option<Self> {
        Some(Self {
            tools: subject
                .get("tools")?
                .as_array()?
                .iter()
                .map(|t| t.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            expires_at: subject.get("expires_at")?.as_i64()?,
            link: subject.get("link")?.as_str()?.to_owned(),
        })
    }
}

/// The link `~/dev-cache` as it is now: each flip makes a new one, so its
/// file number and change time, to the nanosecond, tell whether it moved
/// since.
///
/// # Errors
/// When it cannot be looked at.
pub(in crate::adapter) fn link_seen(ctx: &Ctx<'_>) -> Result<String> {
    let link = ctx.paths.link();
    let meta = ctx
        .fs
        .symlink_metadata(&link)
        .map_err(|e| Error::io("inspect", &link, &e))?;
    Ok(format!(
        "{}:{}.{}",
        meta.ino(),
        meta.ctime(),
        meta.ctime_nsec()
    ))
}

/// A token for deleting the folders of `tools`, bound to `link`, as
/// [`link_seen`] found it before they were measured: returns it and when it
/// expires.
///
/// # Errors
/// When the token cannot be stored.
pub(in crate::adapter) fn issue(
    ctx: &Ctx<'_>,
    tools: &[&str],
    link: &str,
) -> Result<(String, i64)> {
    let subject = Json::obj([
        (
            "tools",
            Json::Arr(tools.iter().map(|&t| Json::str(t)).collect()),
        ),
        // Its own copy of the token's end, to look at once the lock is held.
        ("expires_at", Json::Int(secs(ctx.sys.now()) + token::LIFE)),
        ("link", Json::str(link)),
    ]);
    token::issue_for(ctx, ID, subject)
}

/// Runs it, with what a token agreed to, `subject`, if `--confirm` gave a
/// good one.
pub(super) fn run(ctx: &Ctx<'_>, subject: Option<&Json>, progress: &dyn Fn(&Json)) -> Ran {
    let Some(subject) = subject else {
        let state = match load_state(ctx.fs, &ctx.paths) {
            Ok(state) => state,
            Err(ran) => return ran,
        };
        return reached(ctx, &state).unwrap_or_else(|| ask(ctx, &state));
    };
    let (_lock, state, ctx) = match queued(ctx, progress) {
        Ok(queued) => queued,
        Err(ran) => return ran,
    };
    let ctx = &ctx;
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    if let Some(ran) = preflight(ctx, true).or_else(|| reached(ctx, &state)) {
        return ran;
    }
    // Expired while it waited for the lock, or asked before the link last
    // moved: asked again.
    let now = secs(ctx.sys.now());
    let Some(claimed) = Agreed::from_json(subject)
        .filter(|a| now < a.expires_at && link_seen(ctx).is_ok_and(|l| l == a.link))
    else {
        return ask(ctx, &state);
    };
    let agreed: Vec<&str> = claimed.tools.iter().map(String::as_str).collect();
    match local::locked(ctx, &state, &agreed) {
        Err(e) if ctx.sys.cancelled() => cancelled(e.message()),
        Err(e) => (End::Failed, e.message().to_owned(), Vec::new()),
        // Cancelled once it found what keeps the folder: none is named.
        Ok(l) if l.cancelled => ended(&l),
        Ok(l) => refusal(ctx, &state, &l).unwrap_or_else(|| ended(&l)),
    }
}

/// How it ends when the link is not on the ready volume; `None` when it
/// is.
fn reached(ctx: &Ctx<'_>, state: &State) -> Option<Ran> {
    let found = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    if ctx.sys.cancelled() {
        return Some(cancelled("nothing was changed"));
    }
    let Volume::Ready { mount, .. } = &found else {
        return Some(unready(state, &found, "not pruned"));
    };
    let on = Paths::external_target(mount);
    match switch::current_link(ctx) {
        Ok(link) if link.as_deref() == Some(on.as_path()) => None,
        // A code the contract does not list: Agent Watch logs it.
        Ok(link) => Some((
            End::Refused("off_volume"),
            format!(
                "The caches are not on the {} disk: ~/dev-cache points to {}; the local \
                 folder is cleared only while they are",
                state.volume_name,
                link.map_or_else(|| "nothing".to_owned(), |l| l.display().to_string())
            ),
            Vec::new(),
        )),
        Err(e) => Some((End::Failed, e.message().to_owned(), Vec::new())),
    }
}

/// The asking step, with the link on the volume: each tool's size as a
/// `log` line, and a token naming the tools. It changes nothing.
fn ask(ctx: &Ctx<'_>, state: &State) -> Ran {
    // Seen before the size walk, which can take minutes: a flip during it
    // must not bind the new link to sizes measured before.
    let link = match link_seen(ctx) {
        Ok(l) => l,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    let local = match local::measured(ctx, state, false) {
        Ok(l) => l,
        Err(_) if ctx.sys.cancelled() => return cancelled("nothing was changed"),
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    // Cancelled while it measured: no question, and no token to forget.
    if local.cancelled {
        return cancelled("nothing was changed");
    }
    if let Some(ran) = refusal(ctx, state, &local) {
        return ran;
    }
    let tools: Vec<&str> = local.sizes.iter().map(|s| s.tool).collect();
    let (token, expires_at) = match issue(ctx, &tools, &link) {
        Ok(t) => t,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    let mut lines: Vec<Json> = local
        .sizes
        .iter()
        .map(|s| log(format!("{}: {}", s.tool, size(s.bytes))))
        .collect();
    lines.extend(
        local
            .skipped
            .iter()
            .map(|s| log(format!("left alone: {s}"))),
    );
    let total: u64 = local.sizes.iter().map(|s| s.bytes).sum();
    let text = format!(
        "Delete {} from {} for good? Each tool rebuilds or downloads what it misses.",
        size(total),
        local.folder.display()
    );
    let end = End::Confirm {
        token,
        expires_at,
        holders: Json::Arr(Vec::new()),
    };
    (end, text, lines)
}

/// An `info` line.
fn log(text: String) -> Json {
    Json::obj([
        ("type", Json::str("log")),
        ("text", Json::str(text)),
        ("level", Json::str("info")),
    ])
}

/// How it ends when something keeps the folder: `failed` without a list
/// of open files, else `refused` `held` with whom; `None` when nothing
/// does. A prune stops nothing: none is stoppable.
fn refusal(ctx: &Ctx<'_>, state: &State, local: &Cleared) -> Option<Ran> {
    let text = local.outcome_lines().join("; ");
    if local.lsof_failed.is_some() {
        return Some((End::Failed, text, Vec::new()));
    }
    if !local.refused() {
        return None;
    }
    let mut procs = local.open_by.clone();
    procs.extend(
        local
            .before_flip
            .iter()
            .filter(|p| !local.open_by.contains(p))
            .cloned(),
    );
    let holders = holdings(
        ctx,
        &local::watched(ctx, state, &local.folder),
        &procs,
        std::slice::from_ref(&local.folder),
    );
    Some(held(&text, &holders))
}

/// How a prune that ran ends: what it freed, each tool's in a `log` line.
fn ended(local: &Cleared) -> Ran {
    let lines: Vec<Json> = local
        .sizes
        .iter()
        .filter_map(|s| Some(log(format!("{}: {} freed", s.tool, size(s.freed?)))))
        .collect();
    let freed = size(local.sizes.iter().filter_map(|s| s.freed).sum());
    let folder = local.folder.display();
    if local.cancelled {
        let (end, text, _) = cancelled(&format!(
            "{freed} freed in {folder}; what was not deleted stays"
        ));
        return (end, text, lines);
    }
    if let Some((path, why)) = local.failed.first() {
        let n = local.failed.len();
        let text = format!(
            "{freed} freed in {folder}, but {} could not be deleted, as {}: {why}",
            if n == 1 {
                "1 item".to_owned()
            } else {
                format!("{n} items")
            },
            path.display()
        );
        return (End::Failed, text, lines);
    }
    let text = format!("{freed} freed in {folder}; the tool folders stay");
    (End::Done, text, lines)
}
