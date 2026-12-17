//! `dev-cache` keeps rebuildable developer caches on an external APFS volume
//! behind one stable symlink, `~/dev-cache`, and falls back to a local folder
//! when the volume is absent. See `DESIGN.md` for the full model.

use std::process::ExitCode;

pub mod agent;
pub mod app;
pub mod eject;
pub mod error;
pub mod fs;
pub mod goenv;
pub mod json;
pub mod lock;
pub mod ops;
pub mod paths;
pub mod recovery;
pub mod state;
pub mod switch;
pub mod sys;
pub mod tools;
pub mod volume;
pub mod zshenv;

#[cfg(test)]
mod testutil;

/// Runs the command line and returns the process exit code.
#[must_use]
pub fn run_main() -> ExitCode {
    if std::env::args().nth(1).is_none() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}
