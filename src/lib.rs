//! `dev-cache` keeps rebuildable developer caches on an external APFS volume
//! behind one stable symlink, `~/dev-cache`, and falls back to a local folder
//! when the volume is absent. See `DESIGN.md` for the full model.

use std::process::ExitCode;

/// Runs the command line and returns the process exit code.
#[must_use]
pub fn run_main() -> ExitCode {
    if std::env::args().nth(1).is_none() {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn skeleton_builds() {
        assert_eq!(1 + 1, 2);
    }
}
