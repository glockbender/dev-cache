//! The state file: chosen volume and, per tool, the exact previous setting.
//!
//! A tool record is written *before* the setting changes and removed only
//! after the previous value is back, so an interrupted `init`, `enable` or
//! `disable` can be re-run and never records its own value as "previous".

use std::collections::BTreeMap;
use std::io::ErrorKind;

use crate::codex;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::json::Json;
use crate::paths::Paths;

/// Version of the state file layout.
pub const VERSION: i64 = 1;

/// Where a tool record is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    /// Previous value recorded; the new setting may or may not be applied.
    Applying,
    /// The setting points at `~/dev-cache/<tool>`.
    Enabled,
    /// Restoring the previous value; may be partly done.
    Restoring,
}

impl Status {
    /// Short machine name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Applying => "applying",
            Self::Enabled => "enabled",
            Self::Restoring => "restoring",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s {
            "applying" => Some(Self::Applying),
            "enabled" => Some(Self::Enabled),
            "restoring" => Some(Self::Restoring),
            _ => None,
        }
    }
}

/// The setting as it was before `dev-cache` changed it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Previous {
    /// The value in Go's env file; `None` means unset (restored with
    /// `go env -u`, so it keeps following Go's default).
    GoEnv {
        /// Previous value in the env file.
        value: Option<String>,
    },
    /// An environment variable.
    EnvVar {
        /// Previous `launchctl getenv` value; `None` means unset.
        launchctl: Option<String>,
        /// The exact line added to the marked block in `~/.zshenv`.
        zshenv_line: String,
    },
    /// Links made per package; nothing global was changed. Disabling
    /// removes the links (see `swiftpm::unlink_all`).
    Links,
    /// Only remove the links pointing to this installation.
    UvShims(String),
}

/// One managed tool.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolRecord {
    /// Progress of the change.
    pub status: Status,
    /// The variable that was changed.
    pub var: String,
    /// What to restore.
    pub previous: Previous,
    /// When the setting took effect, in seconds since 1970; `None` in a
    /// record from before this was kept. doctor uses it to tell writes to
    /// the tool's old default folder that bypass the setting.
    pub enabled_at: Option<u64>,
}

/// The whole state file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct State {
    /// Name of the external volume.
    pub volume_name: String,
    /// UUID of the marked volume, once known.
    pub volume_uuid: Option<String>,
    /// Whether `dev-cache` created `~/.zshenv` (then removing the last line
    /// removes the file).
    pub zshenv_created: bool,
    /// Managed tools by id.
    pub tools: BTreeMap<String, ToolRecord>,
    /// What was added to Codex's settings for `go-tmp`.
    pub codex: Option<codex::Added>,
}

impl State {
    /// A fresh state for `volume_name`.
    #[must_use]
    pub const fn new(volume_name: String) -> Self {
        Self {
            volume_name,
            volume_uuid: None,
            zshenv_created: false,
            tools: BTreeMap::new(),
            codex: None,
        }
    }

    /// Serializes to JSON.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let tools = self
            .tools
            .iter()
            .map(|(id, r)| {
                let previous = match &r.previous {
                    Previous::GoEnv { value } => Json::obj([
                        ("kind", Json::str("go-env")),
                        ("value", Json::opt_str(value.clone())),
                    ]),
                    Previous::EnvVar {
                        launchctl,
                        zshenv_line,
                    } => Json::obj([
                        ("kind", Json::str("env-var")),
                        ("launchctl", Json::opt_str(launchctl.clone())),
                        ("zshenv_line", Json::str(zshenv_line.clone())),
                    ]),
                    Previous::UvShims(exe) => {
                        Json::obj([("kind", Json::str("uv-shims")), ("exe", Json::str(exe))])
                    }
                    Previous::Links => Json::obj([("kind", Json::str("links"))]),
                };
                let record = Json::obj([
                    ("status", Json::str(r.status.as_str())),
                    ("var", Json::str(r.var.clone())),
                    ("previous", previous),
                    (
                        "enabled_at",
                        r.enabled_at
                            .and_then(|t| i64::try_from(t).ok())
                            .map_or(Json::Null, Json::Int),
                    ),
                ]);
                (id.clone(), record)
            })
            .collect();
        Json::obj([
            ("version", Json::Int(VERSION)),
            ("volume_name", Json::str(self.volume_name.clone())),
            ("volume_uuid", Json::opt_str(self.volume_uuid.clone())),
            ("zshenv_created", Json::Bool(self.zshenv_created)),
            ("tools", Json::Obj(tools)),
            (
                "codex",
                self.codex
                    .as_ref()
                    .map_or(Json::Null, codex::Added::to_json),
            ),
        ])
    }

    /// Parses the JSON form.
    ///
    /// # Errors
    /// When a field is missing or has the wrong type, or the version is newer.
    pub fn from_json(json: &Json) -> std::result::Result<Self, String> {
        let version = json
            .get("version")
            .and_then(Json::as_i64)
            .ok_or("missing version")?;
        if version != VERSION {
            return Err(format!("unsupported state version {version}"));
        }
        let text = |j: &Json, key: &str| -> std::result::Result<String, String> {
            j.get(key)
                .and_then(Json::as_str)
                .map(str::to_owned)
                .ok_or_else(|| format!("missing {key}"))
        };
        let opt_text = |j: &Json, key: &str| -> std::result::Result<Option<String>, String> {
            match j.get(key) {
                Some(Json::Null) => Ok(None),
                Some(Json::Str(s)) => Ok(Some(s.clone())),
                _ => Err(format!("bad {key}")),
            }
        };
        let mut tools = BTreeMap::new();
        for (id, r) in json
            .get("tools")
            .and_then(Json::as_object)
            .ok_or("missing tools")?
        {
            let status = Status::parse(&text(r, "status")?).ok_or("bad status")?;
            let p = r.get("previous").ok_or("missing previous")?;
            let previous = match text(p, "kind")?.as_str() {
                "go-env" => Previous::GoEnv {
                    value: opt_text(p, "value")?,
                },
                "env-var" => Previous::EnvVar {
                    launchctl: opt_text(p, "launchctl")?,
                    zshenv_line: text(p, "zshenv_line")?,
                },
                "uv-shims" => Previous::UvShims(text(p, "exe")?),
                "links" => Previous::Links,
                other => return Err(format!("unknown previous kind {other}")),
            };
            // Only doctor reads it, so a bad value counts as missing rather
            // than blocking `disable` and `uninstall`.
            let enabled_at = r
                .get("enabled_at")
                .and_then(Json::as_i64)
                .and_then(|t| u64::try_from(t).ok());
            tools.insert(
                id.clone(),
                ToolRecord {
                    status,
                    var: text(r, "var")?,
                    previous,
                    enabled_at,
                },
            );
        }
        Ok(Self {
            volume_name: text(json, "volume_name")?,
            volume_uuid: opt_text(json, "volume_uuid")?,
            zshenv_created: json
                .get("zshenv_created")
                .and_then(Json::as_bool)
                .unwrap_or(false),
            tools,
            // Missing in a file from before this was kept. The line in
            // Codex's settings says itself whose it is.
            codex: json.get("codex").and_then(codex::Added::from_json),
        })
    }

    /// Loads the state file; `None` when there is none.
    ///
    /// # Errors
    /// When the file cannot be read or parsed.
    pub fn load(fs: &dyn Fs, paths: &Paths) -> Result<Option<Self>> {
        let file = paths.state_file();
        let text = match fs.read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::io("read", &file, &e)),
        };
        let json =
            Json::parse(&text).map_err(|e| Error::new(format!("{}: {e}", file.display())))?;
        Self::from_json(&json)
            .map(Some)
            .map_err(|e| Error::new(format!("{}: {e}", file.display())))
    }

    /// Writes the state file atomically.
    ///
    /// # Errors
    /// When the folder or the file cannot be written.
    pub fn save(&self, fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let dir = paths.state_dir();
        fs.create_dir_all(&dir)
            .map_err(|e| Error::io("create", &dir, &e))?;
        let file = paths.state_file();
        fs.write_atomic(&file, self.to_json().to_pretty().as_bytes())
            .map_err(|e| Error::io("write", &file, &e))
    }

    /// Removes the state file; succeeds when there is none.
    ///
    /// # Errors
    /// When the file exists and cannot be removed.
    pub fn remove(fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let file = paths.state_file();
        match fs.remove_file(&file) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &file, &e)),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{TempDir, test_paths};
    use proptest::prelude::*;

    fn sample() -> State {
        let mut s = State::new("devcache".into());
        s.volume_uuid = Some("U-1".into());
        s.codex = Some(codex::Added {
            file: "/h/.codex/config.toml".into(),
            created: false,
        });
        s.tools.insert(
            "go-build".into(),
            ToolRecord {
                status: Status::Enabled,
                var: "GOCACHE".into(),
                previous: Previous::GoEnv { value: None },
                enabled_at: Some(1_800_000_000),
            },
        );
        s.tools.insert(
            "tart".into(),
            ToolRecord {
                status: Status::Restoring,
                var: "TART_HOME".into(),
                previous: Previous::EnvVar {
                    launchctl: Some("/x".into()),
                    zshenv_line: "export TART_HOME='/y'".into(),
                },
                enabled_at: None,
            },
        );
        s
    }

    #[test]
    fn saves_and_loads() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        assert_eq!(State::load(&RealFs, &paths).unwrap(), None);
        sample().save(&RealFs, &paths).unwrap();
        assert_eq!(State::load(&RealFs, &paths).unwrap(), Some(sample()));
        State::remove(&RealFs, &paths).unwrap();
        State::remove(&RealFs, &paths).unwrap();
        assert_eq!(State::load(&RealFs, &paths).unwrap(), None);
    }

    #[test]
    fn rejects_corrupt_or_foreign_files() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        for bad in [
            "not json",
            "{}",
            r#"{"version": 2}"#,
            r#"{"version": 1, "volume_name": "d", "tools": {"a": {"status": "x", "var": "V", "previous": {"kind": "go-env", "value": null}}}}"#,
            r#"{"version": 1, "volume_name": "d", "tools": {"a": {"status": "enabled", "var": "V", "previous": {"kind": "zzz"}}}}"#,
            r#"{"version": 1, "volume_name": "d", "volume_uuid": 3, "tools": {}}"#,
        ] {
            std::fs::write(paths.state_file(), bad).unwrap();
            assert!(State::load(&RealFs, &paths).is_err(), "accepted {bad}");
        }
    }

    #[test]
    fn a_record_from_before_the_enable_time_was_kept_loads() {
        let json = Json::parse(
            r#"{"version": 1, "volume_name": "d", "volume_uuid": null, "tools": {"go-mod": {"status": "enabled", "var": "GOMODCACHE", "previous": {"kind": "go-env", "value": null}}}}"#,
        )
        .unwrap();
        let s = State::from_json(&json).unwrap();
        assert_eq!(s.tools["go-mod"].enabled_at, None);
        // A bad value counts as missing.
        for bad in ["-1", r#""today""#] {
            let json = Json::parse(&format!(
                r#"{{"version": 1, "volume_name": "d", "volume_uuid": null, "tools": {{"go-mod": {{"status": "enabled", "var": "GOMODCACHE", "previous": {{"kind": "go-env", "value": null}}, "enabled_at": {bad}}}}}}}"#
            ))
            .unwrap();
            assert_eq!(
                State::from_json(&json).unwrap().tools["go-mod"].enabled_at,
                None
            );
        }
    }

    #[test]
    fn unset_and_empty_previous_values_stay_distinct() {
        let mut s = State::new("d".into());
        for (id, value) in [("a", None), ("b", Some(String::new()))] {
            s.tools.insert(
                id.into(),
                ToolRecord {
                    status: Status::Applying,
                    var: "V".into(),
                    previous: Previous::GoEnv { value },
                    enabled_at: None,
                },
            );
        }
        let back = State::from_json(&Json::parse(&s.to_json().to_pretty()).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    proptest! {
        #[test]
        fn json_round_trip(
            name in "[a-z]{1,10}",
            uuid in proptest::option::of("[A-F0-9-]{1,36}"),
            value in proptest::option::of(".{0,30}"),
            launchctl in proptest::option::of(".{0,30}"),
            line in ".{0,30}",
            created in any::<bool>(),
            enabled_at in proptest::option::of(0..=i64::MAX as u64),
        ) {
            let mut s = State::new(name);
            s.volume_uuid = uuid;
            s.zshenv_created = created;
            s.tools.insert("go-mod".into(), ToolRecord { status: Status::Applying, var: "GOMODCACHE".into(), previous: Previous::GoEnv { value }, enabled_at });
            s.tools.insert("uv".into(), ToolRecord { status: Status::Enabled, var: "UV_CACHE_DIR".into(), previous: Previous::EnvVar { launchctl, zshenv_line: line }, enabled_at: None });
            let back = State::from_json(&Json::parse(&s.to_json().to_pretty()).unwrap()).unwrap();
            prop_assert_eq!(back, s);
        }
    }
}
