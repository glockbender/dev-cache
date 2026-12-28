//! The context every command runs in, and the step log.

use std::fs::OpenOptions;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::paths::Paths;
use crate::state::State;
use crate::sys::Sys;

/// Paths, file system, operating system and the binary's own path.
pub struct Ctx<'a> {
    /// All locations.
    pub paths: Paths,
    /// File-system access.
    pub fs: &'a dyn Fs,
    /// External commands.
    pub sys: &'a dyn Sys,
    /// Absolute path of this binary, for the LaunchAgent.
    pub exe: PathBuf,
}

impl Ctx<'_> {
    /// The settings as they are now, and the context for the volume they name:
    /// for a command that waited for the lock, whose holder may have changed
    /// them (`enable` adds a tool, `init --volume` names another volume).
    ///
    /// # Errors
    /// As [`Self::require_state`].
    pub fn reloaded(&self) -> Result<(State, Self)> {
        let state = self.require_state()?;
        let ctx = Self {
            paths: self.paths.clone().with_volume_name(&state.volume_name),
            fs: self.fs,
            sys: self.sys,
            exe: self.exe.clone(),
        };
        Ok((state, ctx))
    }

    /// Appends a line to the step log. Logging never fails a command.
    pub fn log(&self, message: &str) {
        let file = self.paths.log_file();
        if let Some(dir) = file.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let secs = self
            .sys
            .now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&file) {
            let _ = writeln!(f, "{secs} [{}] {message}", std::process::id());
        }
    }

    /// The state file, which must exist.
    ///
    /// # Errors
    /// When `dev-cache init` has not run or the file is broken.
    pub fn require_state(&self) -> Result<State> {
        State::load(self.fs, &self.paths)?
            .ok_or_else(|| Error::new("dev-cache is not set up; run `dev-cache init` first"))
    }

    /// Saves the state file.
    ///
    /// # Errors
    /// When writing fails.
    pub fn save(&self, state: &State) -> Result<()> {
        state.save(self.fs, &self.paths)
    }

    /// Creates a folder, with a readable error.
    ///
    /// # Errors
    /// When creating fails.
    pub fn mkdir(&self, path: &Path) -> Result<()> {
        self.fs
            .create_dir_all(path)
            .map_err(|e| Error::io("create", path, &e))
    }
}
