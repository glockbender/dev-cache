//! Finding the external volume and deciding whether it counts.
//!
//! The volume counts only when it is a real mount, carries the marker with
//! its own UUID (matching the state file once known) and is writable, so
//! another disk with the same name is never picked up.

use std::fs::OpenOptions;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};

use crate::fs::Fs;
use crate::json::Json;
use crate::paths::{MARKER_NAME, Paths};
use crate::sys::Sys;

/// What was found where the volume should be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Volume {
    /// Mounted, marked, ours and writable.
    Ready {
        /// Mount point.
        mount: PathBuf,
        /// APFS volume UUID.
        uuid: String,
    },
    /// Nothing with the volume's name is mounted.
    Absent,
    /// A folder with the volume's name that is not a mount point (left over
    /// after the disk was pulled out).
    NotMounted {
        /// The folder.
        path: PathBuf,
    },
    /// Mounted without the marker: another disk, or not set up yet.
    Unmarked {
        /// Mount point.
        mount: PathBuf,
    },
    /// The marker does not match this volume or the recorded UUID.
    Foreign {
        /// Mount point.
        mount: PathBuf,
        /// Why it does not count.
        reason: String,
    },
    /// Mounted and marked but not writable.
    ReadOnly {
        /// Mount point.
        mount: PathBuf,
    },
}

impl Volume {
    /// Short machine name of the state.
    #[must_use]
    pub const fn kind(&self) -> &'static str {
        match self {
            Self::Ready { .. } => "ready",
            Self::Absent => "absent",
            Self::NotMounted { .. } => "not-mounted",
            Self::Unmarked { .. } => "unmarked",
            Self::Foreign { .. } => "foreign",
            Self::ReadOnly { .. } => "read-only",
        }
    }

    /// One line for people.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Ready { mount, uuid } => {
                format!("{} is attached and marked (UUID {uuid})", mount.display())
            }
            Self::Absent => "volume is not attached".to_owned(),
            Self::NotMounted { path } => format!(
                "{} is a leftover folder, not a mounted volume",
                path.display()
            ),
            Self::Unmarked { mount } => {
                format!(
                    "{} has no dev-cache marker; run `dev-cache init` to adopt it",
                    mount.display()
                )
            }
            Self::Foreign { mount, reason } => format!("{} is ignored: {reason}", mount.display()),
            Self::ReadOnly { mount } => format!("{} is mounted read-only", mount.display()),
        }
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let (mount, uuid) = match self {
            Self::Ready { mount, uuid } => (Some(mount), Some(uuid.clone())),
            Self::NotMounted { path: mount }
            | Self::Unmarked { mount }
            | Self::Foreign { mount, .. }
            | Self::ReadOnly { mount } => (Some(mount), None),
            Self::Absent => (None, None),
        };
        Json::obj([
            ("state", Json::str(self.kind())),
            (
                "mount",
                Json::opt_str(mount.map(|m| m.display().to_string())),
            ),
            ("uuid", Json::opt_str(uuid)),
            ("detail", Json::str(self.describe())),
        ])
    }
}

/// The marker file's text for `uuid`.
#[must_use]
pub fn marker_text(uuid: &str) -> String {
    format!("dev-cache volume marker; do not copy to another disk\nuuid={uuid}\n")
}

/// The UUID a marker names.
#[must_use]
pub fn parse_marker(text: &str) -> Option<&str> {
    text.lines()
        .find_map(|l| l.strip_prefix("uuid="))
        .map(str::trim)
        .filter(|u| !u.is_empty())
}

fn is_mount_point(fs: &dyn Fs, path: &Path, parent: &Path) -> bool {
    match (fs.symlink_metadata(path), fs.metadata(parent)) {
        (Ok(m), Ok(p)) => m.is_dir() && m.dev() != p.dev(),
        _ => false,
    }
}

fn is_writable(mount: &Path) -> bool {
    let probe = mount.join(format!(".dev-cache-probe-{}", std::process::id()));
    let created = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
        .is_ok();
    if created {
        let _ = std::fs::remove_file(&probe);
    }
    created
}

fn check(
    fs: &dyn Fs,
    sys: &dyn Sys,
    paths: &Paths,
    mount: PathBuf,
    expected: Option<&str>,
) -> Volume {
    if is_mount_point(fs, &mount, paths.volumes_dir()) {
        check_marked(fs, sys, mount, expected)
    } else {
        Volume::NotMounted { path: mount }
    }
}

/// Everything after "it is a mount point": marker, UUIDs, writability.
fn check_marked(fs: &dyn Fs, sys: &dyn Sys, mount: PathBuf, expected: Option<&str>) -> Volume {
    let Ok(text) = fs.read_to_string(&mount.join(MARKER_NAME)) else {
        return Volume::Unmarked { mount };
    };
    let Some(marked) = parse_marker(&text).map(str::to_owned) else {
        return Volume::Foreign {
            mount,
            reason: "the marker is unreadable".to_owned(),
        };
    };
    let actual = match sys.volume_uuid(&mount) {
        Ok(u) => u,
        Err(e) => {
            return Volume::Foreign {
                mount,
                reason: format!("cannot read its UUID: {e}"),
            };
        }
    };
    if marked != actual {
        return Volume::Foreign {
            mount,
            reason: format!("the marker names UUID {marked} but this volume is {actual}"),
        };
    }
    if let Some(expected) = expected.filter(|e| *e != actual) {
        return Volume::Foreign {
            mount,
            reason: format!("this is UUID {actual}, set up for {expected}"),
        };
    }
    if !is_writable(&mount) {
        return Volume::ReadOnly { mount };
    }
    Volume::Ready {
        mount,
        uuid: actual,
    }
}

/// Looks for the volume. Checks `<name>` and `<name> N` mounts; the first
/// that is ready wins, otherwise the first one found explains why not.
#[must_use]
pub fn probe(fs: &dyn Fs, sys: &dyn Sys, paths: &Paths, expected_uuid: Option<&str>) -> Volume {
    let Ok(entries) = fs.read_dir(paths.volumes_dir()) else {
        return Volume::Absent;
    };
    let mut first = None;
    for mount in entries {
        let Some(name) = mount.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !paths.is_candidate_mount_name(name) {
            continue;
        }
        let found = check(fs, sys, paths, mount, expected_uuid);
        if matches!(found, Volume::Ready { .. }) {
            return found;
        }
        first.get_or_insert(found);
    }
    first.unwrap_or(Volume::Absent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
    use std::os::unix::fs::PermissionsExt as _;

    #[test]
    fn marker_round_trip() {
        assert_eq!(parse_marker(&marker_text("AB-1")), Some("AB-1"));
        assert_eq!(parse_marker("uuid=\n"), None);
        assert_eq!(parse_marker("nothing"), None);
    }

    #[test]
    fn absent_when_nothing_matches() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        std::fs::create_dir(paths.volumes_dir().join("prvz")).unwrap();
        assert_eq!(probe(&RealFs, &sys, &paths, None), Volume::Absent);
        let gone = Paths::new(
            paths.home().to_path_buf(),
            dir.path().join("missing"),
            "devcache".into(),
        );
        assert_eq!(probe(&RealFs, &sys, &gone, None), Volume::Absent);
    }

    #[test]
    fn a_plain_folder_is_not_a_volume() {
        // On one file system every folder shares the parent's device, which is
        // exactly how a leftover `/Volumes/devcache` folder looks.
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let folder = paths.volumes_dir().join("devcache");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join(MARKER_NAME), marker_text("U")).unwrap();
        let found = probe(&RealFs, &sys, &paths, None);
        assert_eq!(found, Volume::NotMounted { path: folder });
        assert_eq!(found.kind(), "not-mounted");
        assert!(found.describe().contains("leftover"));
        assert_eq!(
            found.to_json().get("state").unwrap().as_str(),
            Some("not-mounted")
        );
    }

    #[test]
    fn marker_and_uuid_rules() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mount = dir.path().join("vol");
        std::fs::create_dir(&mount).unwrap();
        let run = |expected: Option<&str>| check_marked(&RealFs, &sys, mount.clone(), expected);

        assert_eq!(
            run(None),
            Volume::Unmarked {
                mount: mount.clone()
            }
        );
        std::fs::write(mount.join(MARKER_NAME), "garbage").unwrap();
        assert!(
            matches!(run(None), Volume::Foreign { ref reason, .. } if reason.contains("unreadable"))
        );
        std::fs::write(mount.join(MARKER_NAME), marker_text("U-1")).unwrap();
        assert!(
            matches!(run(None), Volume::Foreign { ref reason, .. } if reason.contains("cannot read"))
        );
        sys.uuids.borrow_mut().insert(mount.clone(), "U-2".into());
        assert!(
            matches!(run(None), Volume::Foreign { ref reason, .. } if reason.contains("names UUID U-1"))
        );
        sys.uuids.borrow_mut().insert(mount.clone(), "U-1".into());
        assert!(
            matches!(run(Some("U-9")), Volume::Foreign { ref reason, .. } if reason.contains("set up for U-9"))
        );
        assert_eq!(
            run(Some("U-1")),
            Volume::Ready {
                mount: mount.clone(),
                uuid: "U-1".into()
            }
        );
        assert_eq!(
            run(None),
            Volume::Ready {
                mount: mount.clone(),
                uuid: "U-1".into()
            }
        );

        std::fs::set_permissions(&mount, std::fs::Permissions::from_mode(0o555)).unwrap();
        assert_eq!(
            run(None),
            Volume::ReadOnly {
                mount: mount.clone()
            }
        );
        std::fs::set_permissions(&mount, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    #[test]
    fn describes_every_state() {
        let m = PathBuf::from("/V/devcache");
        let all = [
            Volume::Ready {
                mount: m.clone(),
                uuid: "U".into(),
            },
            Volume::Absent,
            Volume::NotMounted { path: m.clone() },
            Volume::Unmarked { mount: m.clone() },
            Volume::Foreign {
                mount: m.clone(),
                reason: "r".into(),
            },
            Volume::ReadOnly { mount: m },
        ];
        let kinds: Vec<&str> = all.iter().map(Volume::kind).collect();
        assert_eq!(
            kinds,
            [
                "ready",
                "absent",
                "not-mounted",
                "unmarked",
                "foreign",
                "read-only"
            ]
        );
        for v in &all {
            assert!(!v.describe().is_empty());
            assert_eq!(v.to_json().get("state").unwrap().as_str(), Some(v.kind()));
        }
    }
}
