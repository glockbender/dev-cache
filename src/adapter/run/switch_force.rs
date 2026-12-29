//! `adapter run switch-force`: moves the link onto the volume now, as
//! `switch --force` does, asking first as `eject-force` does.
//!
//! Each step waits for the lock: the link, the dirty flag and the
//! processes it reads must not change under it. Run without `--confirm`,
//! it lists what would hold the move and ends `needs_confirmation` with a
//! token, changing nothing. Run again with that token, it switches,
//! stopping only what the token covers (see [`super::uncovered`]); anyone
//! else means `needs_confirmation` again. With the link already on the
//! volume, either step ends `done`, changing nothing: a disk attached again
//! before any run noticed is left to the LaunchAgent, which a mount starts.

use std::cell::RefCell;

use super::token::Claimed;
use super::{
    End, Ran, cancelled, confirmation, count, held, preflight, queued, uncovered, unready,
};
use crate::adapter::lifecycle::{logs, with_eject_note};
use crate::agent;
use crate::app::Ctx;
use crate::eject::Record;
use crate::error::Result;
use crate::events::secs;
use crate::force::{Holding, Survey};
use crate::json::Json;
use crate::paths::Paths;
use crate::state::State;
use crate::switch::forced::{self, Met};
use crate::switch::{self, Outcome, Switch, describe_procs};
use crate::volume::{self, Volume};

/// Its id, in `describe`, its tokens and the state file.
pub(super) const ID: &str = forced::ACTION;

/// Runs it, with the confirmation `claimed`, if `--confirm` gave a good
/// token.
pub(super) fn run(ctx: &Ctx<'_>, claimed: Option<&Claimed>, progress: &dyn Fn(&Json)) -> Ran {
    let (_lock, state, ctx) = match queued(ctx, progress) {
        Ok(queued) => queued,
        Err(ran) => return ran,
    };
    let ctx = &ctx;
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    if let Some(ran) = preflight(ctx, true) {
        return ran;
    }
    let found = volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref());
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    let Volume::Ready { mount, .. } = &found else {
        return unready(&state, &found, "not switched");
    };
    let link = match switch::current_link(ctx) {
        Ok(link) => link,
        Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
    };
    if link.as_deref() == Some(Paths::external_target(mount).as_path()) {
        let done = format!(
            "The caches are already on the {} disk; nothing was changed",
            state.volume_name
        );
        let text =
            agent::eject_note(ctx).map_or_else(|| done.clone(), |note| format!("{note}; {done}"));
        return (End::Done, text, Vec::new());
    }
    match claimed {
        // Expired while it waited for the lock: asked again.
        Some(c) if secs(ctx.sys.now()) < c.expires_at => confirmed(ctx, &state, found, c),
        _ => {
            let local = ctx.paths.local_target();
            // From another name of a disk that is to be recovered the link
            // goes local first. With it missing or elsewhere, the switch
            // waits for nobody, and nothing is looked for.
            let from_local =
                link.is_some_and(|at| at == local || switch::recovery_owed(ctx, mount));
            ask(ctx, &state, from_local.then_some(mount.as_path()))
        }
    }
}

/// The asking step: what would hold the move from the local folder onto
/// the volume at `from_local`, and a token to stop them. It changes
/// nothing and waits for nobody.
fn ask(ctx: &Ctx<'_>, state: &State, from_local: Option<&std::path::Path>) -> Ran {
    let survey = match from_local {
        Some(mount) => {
            let recovering = switch::recovery_owed(ctx, mount).then_some(mount);
            match forced::holders_now(ctx, state, recovering) {
                Ok(s) => s,
                Err(_) if ctx.sys.cancelled() => return cancelled("nothing was changed"),
                Err(e) => return (End::Failed, e.message().to_owned(), Vec::new()),
            }
        }
        None => Survey::default(),
    };
    // Asked while it looked: no question, and no token to forget.
    if ctx.sys.cancelled() {
        return cancelled("nothing was changed");
    }
    // No answer would let these be stopped.
    let kept = survey.protected();
    if !kept.is_empty() {
        let text = format!(
            "not switched: {} hold the move and are never stopped: dev-cache itself or what \
             started it, another user's processes or the system's; close them and try again",
            describe_procs(&kept)
        );
        return held(&text, &survey.holders);
    }
    question(ctx, state, &survey.holders)
}

/// `needs_confirmation` for `holders`, with a token for this action.
fn question(ctx: &Ctx<'_>, state: &State, holders: &[Holding]) -> Ran {
    let name = &state.volume_name;
    confirmation(ctx, ID, holders, |stopped, _| match stopped {
        0 => format!("Move the caches to the {name} disk now? Nothing holds the move."),
        n => format!(
            "Move the caches to the {name} disk now, stopping {}?",
            count(n)
        ),
    })
}

/// The confirmed step: the forced switch onto the ready `volume`, stopping
/// only what `claimed` covers.
fn confirmed(ctx: &Ctx<'_>, state: &State, volume: Volume, claimed: &Claimed) -> Ran {
    let shown = claimed.holders.as_slice();
    // The holders no token covers, when a stop came to them.
    let again: RefCell<Option<Vec<Holding>>> = RefCell::new(None);
    let check = |holders: &[Holding]| -> Result<bool> {
        // Cancelled, nothing is stopped: no `ps` to tell who is covered.
        if ctx.sys.cancelled() {
            return Ok(false);
        }
        let covered = uncovered(ctx, shown, holders)?.is_empty();
        if !covered {
            *again.borrow_mut() = Some(holders.to_vec());
        }
        Ok(covered)
    };
    let lines = Switch::told;
    let finish = |switched: Result<Switch>, met| {
        let cancel = met == Met::Cancel;
        let ran = match switched {
            Ok(s) if !matches!(s.outcome, Outcome::Deferred(_)) => {
                (End::Done, lines(&s), Vec::new())
            }
            Ok(s) if cancel => cancelled(&lines(&s)),
            // What has files open is not known.
            Ok(s) if s.lsof_failed.is_some() => (End::Failed, lines(&s), Vec::new()),
            Ok(s) => again.take().map_or_else(
                || {
                    let holders = s.forced.as_ref().map_or(&[][..], |f| f.holders.as_slice());
                    held(&lines(&s), holders)
                },
                |holders| question(ctx, state, &holders),
            ),
            Err(e) if cancel => with_eject_note(ctx, cancelled(e.message())),
            Err(e) if met == Met::NoDisk => {
                let text = forced::error_text(ctx, &e, met);
                let rest = (text != e.message()).then(|| e.message().to_owned());
                (End::Refused("no_volume"), text, logs(rest.as_slice()))
            }
            Err(e) if e.is_for_eject() => with_eject_note(ctx, cancelled(e.message())),
            Err(e) => with_eject_note(ctx, (End::Failed, e.message().to_owned(), Vec::new())),
        };
        // A question that could not be asked again fails, in the state
        // file too.
        let record = match ran.0 {
            End::Confirm { .. } => Record::AskedAgain,
            End::Failed => Record::Failed(ran.1.clone()),
            _ => Record::Outcome,
        };
        (ran, record)
    };
    forced::locked(ctx, state, volume, &check, finish)
}
