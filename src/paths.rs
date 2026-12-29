//! Every path the tool reads or writes, derived from one injected value.
//!
//! Tests build `Paths` on a temporary home and a temporary volumes folder, so
//! nothing below can reach the real account by accident.

use std::path::{Component, Path, PathBuf};

use crate::error::{Error, Result};
use crate::tools::Tool;

/// Default name of the external APFS volume.
pub const DEFAULT_VOLUME_NAME: &str = "devcache";

/// Why `name` cannot be the volume's name: it becomes one part of a path
/// under the volumes folder, and an argument of the access probe job.
///
/// # Errors
/// What is wrong with it, for people.
pub fn check_volume_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("it is empty".to_owned());
    }
    if name.len() > 255 {
        return Err("it is longer than 255 bytes".to_owned());
    }
    if name == "." || name == ".." {
        return Err(format!("it cannot be `{name}`"));
    }
    if let Some(c) = name
        .chars()
        .find(|&c| c == '/' || c == ':' || c.is_control())
    {
        return Err(format!("it cannot contain {c:?}"));
    }
    Ok(())
}
/// Label of the LaunchAgent.
pub const AGENT_LABEL: &str = "io.github.glockbender.dev-cache";
/// Name of the marker file at the root of the external volume.
pub const MARKER_NAME: &str = ".dev-cache-volume";
/// Name of the dirty flag at the root of the external volume.
pub const DIRTY_NAME: &str = ".dev-cache-dirty";
/// Environment variable that moves the volumes folder (tests only).
pub const VOLUMES_DIR_ENV: &str = "DEV_CACHE_VOLUMES_DIR";
/// Environment variable with which Agent Watch runs a test copy: the
/// sandbox of [`crate::sys::SANDBOX_ENV`] and the volumes folder at once.
pub const ADAPTER_SANDBOX_ENV: &str = "AGENT_WATCH_ADAPTER_SANDBOX";

/// A variable of this process's environment. A value that is not UTF-8
/// is none, except in the two that name a test copy: those come with the
/// bytes replaced, to be refused or heeded, not ignored.
#[must_use]
pub fn env_var(key: &str) -> Option<String> {
    match std::env::var_os(key)?.into_string() {
        Ok(value) => Some(value),
        Err(value) if key == ADAPTER_SANDBOX_ENV || key == crate::sys::SANDBOX_ENV => {
            Some(value.to_string_lossy().into_owned())
        }
        Err(_) => None,
    }
}

/// The folder of [`ADAPTER_SANDBOX_ENV`], when it is set.
///
/// # Errors
/// When it is set but is not UTF-8, is relative, or names no folder below
/// `/`: a test copy must never fall through to the real login session
/// and volumes.
pub fn adapter_sandbox(get: impl Fn(&str) -> Option<String>) -> Result<Option<PathBuf>> {
    let Some(dir) = get(ADAPTER_SANDBOX_ENV) else {
        return Ok(None);
    };
    let path = Path::new(&dir);
    let refused = |why: &str| {
        Err(Error::new(format!(
            "{ADAPTER_SANDBOX_ENV} must be {why}, not `{dir}`"
        )))
    };
    if dir.contains(char::REPLACEMENT_CHARACTER) {
        return refused("UTF-8");
    }
    if !path.is_absolute() {
        return refused("an absolute path");
    }
    let named = path.components().any(|c| matches!(c, Component::Normal(_)));
    if !named || path.components().any(|c| c == Component::ParentDir) {
        return refused("a folder below `/`, without `..`");
    }
    Ok(Some(PathBuf::from(dir)))
}

/// Roots and the derived locations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Paths {
    home: PathBuf,
    volumes_dir: PathBuf,
    volume_name: String,
    codex_dir: Option<PathBuf>,
    test_copy: bool,
}

impl Paths {
    /// Paths for `home`, looking for volumes in `volumes_dir`.
    #[must_use]
    pub const fn new(home: PathBuf, volumes_dir: PathBuf, volume_name: String) -> Self {
        Self {
            home,
            volumes_dir,
            volume_name,
            codex_dir: None,
            test_copy: false,
        }
    }

    /// Paths from `HOME` and the optional `DEV_CACHE_VOLUMES_DIR`, or the
    /// `Volumes` folder in [`ADAPTER_SANDBOX_ENV`]'s, which wins.
    ///
    /// # Errors
    /// Fails when `HOME` is unset, empty or relative, or as
    /// [`adapter_sandbox`] does.
    pub fn from_env(get: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let home = get("HOME").filter(|h| !h.is_empty()).map(PathBuf::from);
        let home = home
            .filter(|h| h.is_absolute())
            .ok_or_else(|| Error::new("HOME is not set to an absolute path"))?;
        let volumes = adapter_sandbox(&get)?.map_or_else(
            || {
                get(VOLUMES_DIR_ENV)
                    .filter(|v| !v.is_empty())
                    .map_or_else(|| PathBuf::from("/Volumes"), PathBuf::from)
            },
            |sandbox| sandbox.join("Volumes"),
        );
        let mut paths = Self::new(home, volumes, DEFAULT_VOLUME_NAME.to_owned());
        // A test copy has its own HOME; this would lead out of it.
        paths.test_copy = [ADAPTER_SANDBOX_ENV, crate::sys::SANDBOX_ENV]
            .iter()
            .any(|key| get(key).is_some());
        paths.codex_dir = get("CODEX_HOME")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute() && !paths.test_copy);
        Ok(paths)
    }

    /// The same paths with another volume name.
    #[must_use]
    pub fn with_volume_name(mut self, name: &str) -> Self {
        name.clone_into(&mut self.volume_name);
        self
    }

    /// The user's home folder.
    #[must_use]
    pub fn home(&self) -> &Path {
        &self.home
    }

    /// Where volumes are mounted (`/Volumes`).
    #[must_use]
    pub fn volumes_dir(&self) -> &Path {
        &self.volumes_dir
    }

    /// The volume name the tool looks for.
    #[must_use]
    pub fn volume_name(&self) -> &str {
        &self.volume_name
    }

    /// Codex's folder: `CODEX_HOME`, else `~/.codex`.
    #[must_use]
    pub fn codex_dir(&self) -> PathBuf {
        self.codex_dir
            .clone()
            .unwrap_or_else(|| self.home.join(".codex"))
    }

    /// Whether this process may read and change `file`, links followed: a
    /// test copy only what is in its own `HOME`, wherever a state file or a
    /// link copied into it leads.
    #[must_use]
    pub fn may_reach(&self, file: &Path) -> bool {
        let real = |p: &Path| std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
        // The file itself may not exist yet.
        let dir = file.parent().unwrap_or(file);
        !self.test_copy || real(dir).starts_with(real(&self.home))
    }

    /// The stable symlink, `~/dev-cache`.
    #[must_use]
    pub fn link(&self) -> PathBuf {
        self.home.join("dev-cache")
    }

    /// The local fallback target, `~/.dev-cache-local`.
    #[must_use]
    pub fn local_target(&self) -> PathBuf {
        self.home.join(".dev-cache-local")
    }

    /// The external target on a mounted volume.
    #[must_use]
    pub fn external_target(mount: &Path) -> PathBuf {
        mount.join("dev-cache")
    }

    /// The mount point whose dev-cache folder `target` is, when it is one
    /// in the volumes folder.
    #[must_use]
    pub fn mount_of(&self, target: &Path) -> Option<PathBuf> {
        let mount = target.parent()?;
        (target.file_name()? == "dev-cache" && mount.parent()? == self.volumes_dir())
            .then(|| mount.to_path_buf())
    }

    /// The lock taken by `switch`, `eject` and recovery.
    #[must_use]
    pub fn lock_file(&self) -> PathBuf {
        self.home.join(".dev-cache.lock")
    }

    /// Beside the lock: who holds it (see [`crate::lock::Holder`]).
    #[must_use]
    pub fn lock_holder_file(&self) -> PathBuf {
        self.home.join(".dev-cache.lock.holder")
    }

    /// The mark `adapter cancel` leaves for the dev-cache process `pid`,
    /// started at `started_at` (seconds since 1970, as `ps` gives it).
    #[must_use]
    pub fn cancel_mark(&self, pid: u32, started_at: i64) -> PathBuf {
        self.cancel_dir().join(format!("{pid}-{started_at}"))
    }

    /// Where the marks of [`Paths::cancel_mark`] are.
    #[must_use]
    pub fn cancel_dir(&self) -> PathBuf {
        self.state_dir().join("cancel")
    }

    /// The folder holding the state file.
    #[must_use]
    pub fn state_dir(&self) -> PathBuf {
        self.home.join("Library/Application Support/dev-cache")
    }

    /// The state file with previous values.
    #[must_use]
    pub fn state_file(&self) -> PathBuf {
        self.state_dir().join("state.json")
    }

    /// The setting of the daily cleaning and its last pass (see
    /// [`crate::prune::auto`]).
    #[must_use]
    pub fn cleaning_file(&self) -> PathBuf {
        self.state_dir().join("cleaning.json")
    }

    /// Locked while a pass of the daily cleaning runs.
    #[must_use]
    pub fn cleaning_lock(&self) -> PathBuf {
        self.state_dir().join("cleaning.lock")
    }

    /// The event file (see [`crate::events`]).
    #[must_use]
    pub fn events_file(&self) -> PathBuf {
        self.state_dir().join("events.json")
    }

    /// The recovery under way, and how long the last one took (see
    /// [`crate::recovering`]).
    #[must_use]
    pub fn recovery_file(&self) -> PathBuf {
        self.state_dir().join("recovery.json")
    }

    /// The process that waits to eject the volume (see
    /// [`crate::recovering`]).
    #[must_use]
    pub fn eject_wanted_dir(&self) -> PathBuf {
        self.state_dir().join("eject-wanted")
    }

    /// The state file of Agent Watch's adapter contract (see
    /// [`crate::adapter`]): on the internal disk, never behind the link.
    #[must_use]
    pub fn adapter_state_file(&self) -> PathBuf {
        self.state_dir().join("agentwatch-state.json")
    }

    /// The access dev-cache was granted to removable volumes (see
    /// [`crate::access`]).
    #[must_use]
    pub fn access_file(&self) -> PathBuf {
        self.state_dir().join("access.json")
    }

    /// The files of the access probe job: its property list, and what the
    /// job found.
    #[must_use]
    pub fn access_probe_files(&self) -> [PathBuf; 2] {
        let dir = self.state_dir();
        [
            dir.join("access-probe.plist"),
            dir.join("access-probe-result.json"),
        ]
    }

    /// The lock a `grant-access` holds while it runs. Never removed: a new
    /// file would let a second holder in beside the first.
    #[must_use]
    pub fn access_probe_lock(&self) -> PathBuf {
        self.state_dir().join("access-probe.lock")
    }

    /// The dirty flag eject cleared before an unmount it has not seen
    /// through; see `switch::settle_cleared_flag`.
    #[must_use]
    pub fn cleared_flag(&self) -> PathBuf {
        self.state_dir().join("cleared-flag")
    }

    /// The record `adapter stop` leaves while the LaunchAgent is stopped:
    /// the program it ran (see [`crate::agent::stopped`]).
    #[must_use]
    pub fn service_stopped(&self) -> PathBuf {
        self.state_dir().join("service-stopped")
    }

    /// The SwiftPM packages and repositories `.build` links are kept for.
    #[must_use]
    pub fn swiftpm_file(&self) -> PathBuf {
        self.state_dir().join("swiftpm.json")
    }

    /// What the LaunchAgent's sweep last logged as failing (see
    /// `swiftpm::log_lines`).
    #[must_use]
    pub fn swiftpm_failed_file(&self) -> PathBuf {
        self.state_dir().join("swiftpm-failed.json")
    }

    /// What the clearing of `go-tmp` last logged as failing (see
    /// `swiftpm::changed_failures`).
    #[must_use]
    pub fn go_tmp_failed_file(&self) -> PathBuf {
        self.state_dir().join("go-tmp-failed.json")
    }

    /// Which packages' folders could not be made at the last try, by
    /// target (see `swiftpm::ensure_folders`).
    #[must_use]
    pub fn swiftpm_folders_failed_file(&self) -> PathBuf {
        self.state_dir().join("swiftpm-folders-failed.json")
    }

    /// What the last run of the LaunchAgent had to say (see `logs::news`).
    #[must_use]
    pub fn agent_said_file(&self) -> PathBuf {
        self.state_dir().join("agent-said.json")
    }

    /// What the last full run of the LaunchAgent found (see `cheap`).
    #[must_use]
    pub fn last_run_file(&self) -> PathBuf {
        self.state_dir().join("agent-last-run.json")
    }

    /// A byte for each run since that ended at once.
    #[must_use]
    pub fn cheap_runs_file(&self) -> PathBuf {
        self.state_dir().join("agent-cheap-runs")
    }

    /// The step log.
    #[must_use]
    pub fn log_file(&self) -> PathBuf {
        self.home.join("Library/Logs/dev-cache.log")
    }

    /// Where launchd puts what the LaunchAgent and the access probe print.
    #[must_use]
    pub fn agent_log_file(&self) -> PathBuf {
        self.home.join("Library/Logs/dev-cache.agent.log")
    }

    /// The LaunchAgents folder.
    #[must_use]
    pub fn launch_agents_dir(&self) -> PathBuf {
        self.home.join("Library/LaunchAgents")
    }

    /// The LaunchAgent property list.
    #[must_use]
    pub fn agent_plist(&self) -> PathBuf {
        self.launch_agents_dir()
            .join(format!("{AGENT_LABEL}.plist"))
    }

    /// The `zsh` startup file that every `zsh` reads.
    #[must_use]
    pub fn zshenv(&self) -> PathBuf {
        self.home.join(".zshenv")
    }

    /// Where a tool's data lives through the link, `~/dev-cache/<id>`.
    #[must_use]
    pub fn tool_path(&self, id: &str) -> PathBuf {
        self.link().join(id)
    }

    /// The value a tool's setting gets: `~/dev-cache/<id>` plus the tool's
    /// suffix.
    #[must_use]
    pub fn tool_value(&self, tool: &Tool) -> String {
        format!("{}{}", self.tool_path(tool.id).display(), tool.value_suffix)
    }

    /// Mount points that may hold the volume: `<name>` and the `<name> N`
    /// names macOS gives to later volumes with the same name.
    #[must_use]
    pub fn is_candidate_mount_name(&self, file_name: &str) -> bool {
        file_name == self.volume_name
            || file_name
                .strip_prefix(&self.volume_name)
                .and_then(|rest| rest.strip_prefix(' '))
                .is_some_and(|n| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_volume_name_is_one_part_of_a_path() {
        for name in ["devcache", "Ext 1", "кэш", ".hidden", &"a".repeat(255)] {
            assert_eq!(check_volume_name(name), Ok(()), "{name}");
        }
        for (name, says) in [
            ("", "empty"),
            (".", "`.`"),
            ("..", "`..`"),
            ("a/b", "'/'"),
            ("a:b", "':'"),
            ("a\nb", "'\\n'"),
            (&"a".repeat(256), "255 bytes"),
        ] {
            let why = check_volume_name(name).unwrap_err();
            assert!(why.contains(says), "{name:?}: {why}");
        }
    }

    fn env(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
        let owned: Vec<(String, String)> = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        move |key| owned.iter().find(|(k, _)| k == key).map(|(_, v)| v.clone())
    }

    #[test]
    fn derives_locations_from_home() {
        let p = Paths::from_env(env(&[("HOME", "/h")])).unwrap();
        assert_eq!(p.link(), PathBuf::from("/h/dev-cache"));
        assert_eq!(p.local_target(), PathBuf::from("/h/.dev-cache-local"));
        assert_eq!(p.lock_file(), PathBuf::from("/h/.dev-cache.lock"));
        assert_eq!(
            p.state_file(),
            PathBuf::from("/h/Library/Application Support/dev-cache/state.json")
        );
        assert_eq!(p.log_file(), PathBuf::from("/h/Library/Logs/dev-cache.log"));
        assert_eq!(
            p.agent_plist(),
            PathBuf::from("/h/Library/LaunchAgents/io.github.glockbender.dev-cache.plist")
        );
        assert_eq!(p.zshenv(), PathBuf::from("/h/.zshenv"));
        assert_eq!(
            p.tool_path("go-build"),
            PathBuf::from("/h/dev-cache/go-build")
        );
        assert_eq!(p.volumes_dir(), Path::new("/Volumes"));
        assert_eq!(p.home(), Path::new("/h"));
        assert_eq!(
            Paths::external_target(Path::new("/Volumes/devcache")),
            PathBuf::from("/Volumes/devcache/dev-cache")
        );
    }

    #[test]
    fn honours_volumes_dir_override_and_name() {
        let p = Paths::from_env(env(&[("HOME", "/h"), (VOLUMES_DIR_ENV, "/tmp/v")]))
            .unwrap()
            .with_volume_name("other");
        assert_eq!(p.volumes_dir(), Path::new("/tmp/v"));
        assert_eq!(p.volume_name(), "other");
    }

    #[test]
    fn rejects_missing_or_relative_home() {
        assert!(Paths::from_env(env(&[])).is_err());
        assert!(Paths::from_env(env(&[("HOME", "")])).is_err());
        assert!(Paths::from_env(env(&[("HOME", "rel")])).is_err());
    }

    #[test]
    fn candidate_mount_names() {
        let p = Paths::from_env(env(&[("HOME", "/h")])).unwrap();
        assert!(p.is_candidate_mount_name("devcache"));
        assert!(p.is_candidate_mount_name("devcache 1"));
        assert!(p.is_candidate_mount_name("devcache 12"));
        assert!(!p.is_candidate_mount_name("devcache "));
        assert!(!p.is_candidate_mount_name("devcache x"));
        assert!(!p.is_candidate_mount_name("devcache2"));
        assert!(!p.is_candidate_mount_name("prvz"));
    }
}
