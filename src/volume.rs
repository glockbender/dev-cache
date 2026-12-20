//! Finding the external volume and deciding whether it counts.
//!
//! The volume counts only when it is a real mount, carries the marker with
//! its own UUID (matching the state file once known) and is writable, so
//! another disk with the same name is never picked up.

use std::fs::OpenOptions;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::events::Events;
use crate::fs::Fs;
use crate::json::Json;
use crate::paths::{MARKER_NAME, Paths};
use crate::sys::{HANG_SWITCH, PROBE_TIMEOUT, SANDBOX_ENV, Sys};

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
    /// Mounted but does not answer: macOS is likely waiting for an answer to
    /// a disk access prompt, which holds up every program's access to it.
    Hung {
        /// Mount point.
        mount: PathBuf,
        /// The probe left waiting.
        probe: u32,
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
            Self::Hung { .. } => "hung",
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
            Self::Hung { mount, .. } => format!(
                "{} does not answer: macOS is likely waiting for an answer to a disk access \
                 prompt (it may be behind other windows)",
                mount.display()
            ),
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
            | Self::ReadOnly { mount }
            | Self::Hung { mount, .. } => (Some(mount), None),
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

/// What a probe child does (see [`Sys::probe_volume`]).
///
/// The accesses a switch starts with: reading the marker and looking at the
/// dev-cache folder. In a sandbox with the hang switch on, it waits instead, as a
/// probe does while macOS waits for an answer to a disk access prompt.
pub fn answer_probe(mount: &Path) {
    if std::env::var_os(SANDBOX_ENV).is_some_and(|s| Path::new(&s).join(HANG_SWITCH).exists()) {
        std::thread::sleep(Duration::from_hours(24));
    }
    let _ = std::fs::read(mount.join(MARKER_NAME));
    let _ = std::fs::metadata(Paths::external_target(mount));
}

/// The candidate mount points: `<name>` and `<name> N` under the volumes
/// folder, which is on the internal disk.
fn candidates(fs: &dyn Fs, paths: &Paths) -> Vec<PathBuf> {
    fs.read_dir(paths.volumes_dir())
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| paths.is_candidate_mount_name(n))
        })
        .collect()
}

/// The probe left waiting at `mount` by an earlier run, if it still waits:
/// no second one is started meanwhile.
fn waiting_probe(fs: &dyn Fs, sys: &dyn Sys, paths: &Paths, mount: &Path) -> Option<u32> {
    Events::load(fs, paths)
        .hang
        .filter(|h| h.mount == mount && sys.probe_waiting(h.probe))
        .map(|h| h.probe)
}

/// The first candidate mount that does not answer a probe, with the probe
/// left waiting. Touches no volume itself. A probe that cannot be started
/// tells nothing, and the volume counts as answering.
#[must_use]
pub fn hung(fs: &dyn Fs, sys: &dyn Sys, paths: &Paths) -> Option<Volume> {
    candidates(fs, paths).into_iter().find_map(|mount| {
        let probe = waiting_probe(fs, sys, paths, &mount)
            .or_else(|| sys.probe_volume(&mount, PROBE_TIMEOUT).ok().flatten())?;
        Some(Volume::Hung { mount, probe })
    })
}

/// Looks for the volume.
///
/// Checks `<name>` and `<name> N` mounts; the first that is ready wins,
/// otherwise the first one found explains why not. A mount that does not
/// answer a probe is [`Volume::Hung`] and is not touched.
#[must_use]
pub fn probe(fs: &dyn Fs, sys: &dyn Sys, paths: &Paths, expected_uuid: Option<&str>) -> Volume {
    if let Some(hung) = hung(fs, sys, paths) {
        return hung;
    }
    let mut first = None;
    for mount in candidates(fs, paths) {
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
    fn a_volume_that_does_not_answer_is_left_untouched() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mount = paths.volumes_dir().join("devcache");
        std::fs::create_dir(&mount).unwrap();
        std::fs::create_dir(paths.volumes_dir().join("prvz")).unwrap();
        sys.hung.borrow_mut().push(mount.clone());
        let hung = Volume::Hung {
            mount: mount.clone(),
            probe: 4242,
        };
        // Not even its marker is read: a plain folder would be NotMounted.
        assert_eq!(probe(&RealFs, &sys, &paths, None), hung);
        assert_eq!(sys.probes.get(), 1, "only the candidate is probed");
        assert!(hung.describe().contains("disk access prompt"));

        // A probe an earlier run left waiting is not joined by another.
        let ev = Events {
            hang: Some(crate::events::Hang {
                since: 1,
                mount: mount.clone(),
                probe: 4242,
                left_volume: true,
            }),
            ..Events::default()
        };
        ev.save(&RealFs, &paths).unwrap();
        sys.probe_still_waiting.set(true);
        sys.hung.borrow_mut().clear();
        assert_eq!(probe(&RealFs, &sys, &paths, None), hung);
        assert_eq!(sys.probes.get(), 1);
        // Once it is gone, a new probe decides.
        sys.probe_still_waiting.set(false);
        assert_eq!(
            probe(&RealFs, &sys, &paths, None),
            Volume::NotMounted { path: mount }
        );
        assert_eq!(sys.probes.get(), 2);
    }

    #[test]
    fn the_probe_child_reads_the_volume() {
        let dir = TempDir::new();
        // Nothing there: it answers all the same.
        answer_probe(dir.path());
    }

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
            Volume::ReadOnly { mount: m.clone() },
            Volume::Hung { mount: m, probe: 1 },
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
                "read-only",
                "hung"
            ]
        );
        for v in &all {
            assert!(!v.describe().is_empty());
            assert_eq!(v.to_json().get("state").unwrap().as_str(), Some(v.kind()));
        }
    }
}
