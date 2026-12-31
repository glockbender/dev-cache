//! Explicit, volume-wide Spotlight control. The LaunchAgent never calls sudo.

use std::path::{Path, PathBuf};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock;
use crate::output::{Prompt, Report};
use crate::switch;
use crate::volume::{self, Volume};

/// A volume name alone is not consent to change a disk's indexing policy.
fn target(ctx: &Ctx<'_>) -> Result<(PathBuf, String)> {
    let (state, ctx) = ctx.reloaded()?;
    let expected = state.volume_uuid.as_deref().ok_or_else(|| {
        Error::new("no volume UUID recorded; run `dev-cache init` with the cache volume attached")
    })?;
    match volume::probe(ctx.fs, ctx.sys, &ctx.paths, Some(expected)) {
        Volume::Ready { mount, uuid } => Ok((mount, uuid)),
        other => Err(Error::new(other.describe())),
    }
}

fn read(ctx: &Ctx<'_>, mount: &Path, uuid: &str) -> Result<bool> {
    let enabled = ctx.sys.spotlight_enabled(mount)?;
    if ctx.sys.volume_uuid(mount)? != uuid {
        return Err(Error::new(
            "the cache volume changed; retry the Spotlight command",
        ));
    }
    Ok(enabled)
}

/// Read the current setting or change it on the recorded external volume only.
///
/// # Errors
/// If the cache volume cannot be identified, authorization fails or
/// macOS cannot confirm the requested indexing state.
pub fn run(ctx: &Ctx<'_>, set: Option<bool>, prompt: &dyn Prompt) -> Result<Report> {
    let disk = target(ctx)?;
    let (mount, uuid) = &disk;
    let path = mount.display();
    let mut enabled = read(ctx, mount, uuid)?;
    let changed = if let Some(want) = set
        && enabled != want
    {
        // Waiting for a password must not hold up an eject. Both the settings
        // and the disk at this path may change while the user is away.
        if prompt.interactive() {
            prompt.say(&format!(
                "Changing Spotlight indexing for the entire volume {path}."
            ));
            ctx.sys.authorize_spotlight()?;
        }
        let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
        if target(ctx)? != disk {
            return Err(Error::new(
                "the cache volume changed; retry the Spotlight command",
            ));
        }
        enabled = read(ctx, mount, uuid)?;
        let changed = enabled != want;
        if changed {
            ctx.sys.set_spotlight(mount, want)?;
            enabled = read(ctx, mount, uuid)?;
            if enabled != want {
                return Err(Error::new(format!(
                    "could not confirm the change on {path}; check `dev-cache spotlight status`"
                )));
            }
        }
        changed
    } else {
        false
    };
    let label = if enabled { "on" } else { "off" };
    Ok(Report::ok(
        vec![format!(
            "Spotlight indexing for the entire volume {path}: {label}"
        )],
        Json::obj([
            ("mount", Json::str(path.to_string())),
            ("uuid", Json::str(uuid)),
            ("enabled", Json::Bool(enabled)),
            ("changed", Json::Bool(changed)),
        ]),
    ))
}
