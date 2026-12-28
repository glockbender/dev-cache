//! Finding the external volume and deciding whether it counts.
//!
//! The volume counts only when it is a real mount, carries the marker with
//! its own UUID (matching the state file once known) and is writable, so
//! another disk with the same name is never picked up.

use std::fs::OpenOptions;
use std::os::unix::fs::MetadataExt as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::app::Ctx;
use crate::events::Events;
use crate::fs::Fs;
use crate::json::Json;
use crate::paths::{MARKER_NAME, Paths};
use crate::patience::{self, Verdict};
use crate::sys::{HANG_SWITCH, PROBE_TIMEOUT, Probe, SANDBOX_ENV, SLOW_SWITCH, Sys};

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
    /// Mounted but does not answer: macOS may be waiting for an answer to a
    /// disk access prompt, which holds up every program's access to it, or
    /// the disk or the system does not answer (see [`not_answering`]).
    Hung {
        /// Mount point.
        mount: PathBuf,
        /// The probe left waiting.
        probe: Probe,
    },
    /// Mounted, and the switch was cancelled before it answered. The link
    /// stays where it is.
    Cancelled {
        /// Mount point.
        mount: PathBuf,
    },
    /// Listed, and left untouched: dev-cache has no access to removable
    /// volumes for the certificate it is signed with now (see
    /// [`crate::access`]).
    NoAccess {
        /// The first mount listed with the volume's name; not looked at,
        /// so it may be a leftover folder.
        mount: PathBuf,
    },
    /// macOS refused this process a look at the volume (`EPERM`), maybe
    /// because access was turned off in System Settings. The link stays
    /// where it is: whether the refusal is that is not known, and a move off
    /// the volume would cost a recovery on the way back.
    Denied {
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
            Self::Hung { .. } => "hung",
            Self::Cancelled { .. } => "cancelled",
            Self::NoAccess { .. } => "no-access",
            Self::Denied { .. } => "denied",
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
            Self::Hung { mount, .. } => {
                format!(
                    "{} does not answer: {}",
                    mount.display(),
                    not_answering(false)
                )
            }
            Self::Cancelled { mount } => format!(
                "cancelled before {} answered; ~/dev-cache is left as it is",
                mount.display()
            ),
            Self::NoAccess { mount } => format!(
                "{} is left untouched: dev-cache has no access to removable volumes for the \
                 certificate it is signed with; run `dev-cache adapter grant-access --json \
                 --contract 1` while you are at the Mac",
                mount.display()
            ),
            Self::Denied { mount } => format!(
                "macOS refuses dev-cache access to {} (EPERM): allow it in System Settings > \
                 Privacy & Security > Files & Folders > dev-cache > Removable Volumes; \
                 ~/dev-cache is left as it is",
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
            | Self::Hung { mount, .. }
            | Self::Cancelled { mount }
            | Self::NoAccess { mount }
            | Self::Denied { mount } => (Some(mount), None),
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

/// Whether `path` is a folder on another device than `parent`: a mount
/// point. Looks at it (`lstat`).
///
/// # Errors
/// When either cannot be looked at.
pub fn mount_point(fs: &dyn Fs, path: &Path, parent: &Path) -> std::io::Result<bool> {
    let m = fs.symlink_metadata(path)?;
    let p = fs.metadata(parent)?;
    Ok(m.is_dir() && m.dev() != p.dev())
}

/// `EPERM`, what macOS gives a program it denies access to a volume.
/// (`EACCES` is a file's own permissions; `EROFS` a read-only volume.)
const EPERM: i32 = 1;

fn denied(e: &std::io::Error) -> bool {
    e.raw_os_error() == Some(EPERM)
}

/// Whether a file can be created at `mount`'s root.
fn writable(mount: &Path) -> std::io::Result<()> {
    let probe = mount.join(format!(".dev-cache-probe-{}", std::process::id()));
    OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)?;
    let _ = std::fs::remove_file(&probe);
    Ok(())
}

fn check(
    fs: &dyn Fs,
    sys: &dyn Sys,
    paths: &Paths,
    mount: PathBuf,
    expected: Option<&str>,
) -> Volume {
    match mount_point(fs, &mount, paths.volumes_dir()) {
        Ok(true) => check_marked(fs, sys, mount, expected),
        Err(e) if denied(&e) => Volume::Denied { mount },
        _ => Volume::NotMounted { path: mount },
    }
}

/// Everything after "it is a mount point": marker, UUIDs, writability.
fn check_marked(fs: &dyn Fs, sys: &dyn Sys, mount: PathBuf, expected: Option<&str>) -> Volume {
    let text = match fs.read_to_string(&mount.join(MARKER_NAME)) {
        Ok(text) => text,
        // Not "unmarked": that would take the link off the volume.
        Err(e) if denied(&e) => return Volume::Denied { mount },
        Err(_) => return Volume::Unmarked { mount },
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
    match writable(&mount) {
        Ok(()) => {}
        Err(e) if denied(&e) => return Volume::Denied { mount },
        Err(_) => return Volume::ReadOnly { mount },
    }
    Volume::Ready {
        mount,
        uuid: actual,
    }
}

/// Why a volume may not answer, for people.
///
/// The disk or the system may not answer (seen 2026-12-22: a restarted
/// `fseventsd` held up the whole system for over a minute), or macOS may
/// wait for an answer to a disk access prompt, which holds up every
/// program's access to the volume. `granted`: the LaunchAgent asks with
/// access granted, so the prompt can only be another program's, and the
/// system comes first.
#[must_use]
pub const fn not_answering(granted: bool) -> &'static str {
    if granted {
        "the disk or macOS is not answering, as when a system service is busy or restarting, \
         or a disk access prompt for another program is waiting (dev-cache itself was granted \
         access)"
    } else {
        "macOS may be waiting for an answer to a disk access prompt, which may be behind other \
         windows, or the disk or macOS is not answering, as when a system service is busy or \
         restarting"
    }
}

/// What the probe child does (see [`Sys::probe_volume`]).
///
/// Reads the marker and the dev-cache folder. In a sandbox it waits while
/// the hang switch is on, as a probe does while macOS waits for an answer to
/// a disk access prompt.
pub fn answer_probe(mount: &Path) {
    wait_while(&[HANG_SWITCH, SLOW_SWITCH]);
    let _ = std::fs::read(mount.join(MARKER_NAME));
    let _ = std::fs::metadata(Paths::external_target(mount));
}

/// What the probe child of the internal disk does (see
/// [`Sys::probe_internal`]): the same kind of reads.
pub fn answer_internal_probe(file: &Path) {
    wait_while(&[SLOW_SWITCH]);
    let _ = std::fs::read(file);
    let _ = file.parent().map(std::fs::metadata);
}

/// In a sandbox, waits while one of `switches` is on.
fn wait_while(switches: &[&str]) {
    if let Some(sandbox) = std::env::var_os(SANDBOX_ENV) {
        while switches
            .iter()
            .any(|s| Path::new(&sandbox).join(s).exists())
        {
            std::thread::sleep(Duration::from_millis(100));
        }
    }
}

/// The candidate mount points: `<name>` and `<name> N` under the volumes
/// folder, which is on the internal disk.
///
/// When it cannot be listed, the one the link points into, or left because
/// it did not answer: a failed listing is no detach.
#[must_use]
pub fn candidates(fs: &dyn Fs, paths: &Paths) -> Vec<PathBuf> {
    list(fs, paths).unwrap_or_else(|_| {
        linked(fs, paths)
            .or_else(|| Events::load(fs, paths).hang.map(|h| h.mount))
            .into_iter()
            .collect()
    })
}

/// Whether `mount` is still in the volumes folder, as far as that can be
/// told. Whatever its name: the hang watcher keeps the name its process began
/// with, and the settings may name another volume since.
#[must_use]
pub fn listed(fs: &dyn Fs, paths: &Paths, mount: &Path) -> bool {
    match fs.read_dir(paths.volumes_dir()) {
        Err(e) => e.kind() != std::io::ErrorKind::NotFound,
        Ok(all) => all.iter().any(|m| m == mount),
    }
}

/// Whether the volumes folder was read and has none of the volume's names:
/// a disk mounted again under another of them is not gone.
#[must_use]
pub fn none_listed(fs: &dyn Fs, paths: &Paths) -> bool {
    list(fs, paths).is_ok_and(|all| all.is_empty())
}

fn list(fs: &dyn Fs, paths: &Paths) -> std::io::Result<Vec<PathBuf>> {
    let mut all = match fs.read_dir(paths.volumes_dir()) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Vec::new(),
        all => all?,
    };
    all.retain(|m| {
        m.file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| paths.is_candidate_mount_name(n))
    });
    Ok(all)
}

/// The mount the link points into.
fn linked(fs: &dyn Fs, paths: &Paths) -> Option<PathBuf> {
    let target = fs.read_link(&paths.link()).ok()?;
    paths.mount_of(&target)
}

/// The volume as a switch without access finds it, touching nothing of it.
///
/// Only the volumes folder, on the internal disk, is listed:
/// [`Volume::Absent`] when nothing there has the volume's name, so that a
/// detach is still noticed; else [`Volume::NoAccess`].
#[must_use]
pub fn untouched(fs: &dyn Fs, paths: &Paths) -> Volume {
    candidates(fs, paths)
        .into_iter()
        .next()
        .map_or(Volume::Absent, |mount| Volume::NoAccess { mount })
}

/// The probe that finds `mount` not answering: the one an earlier run left
/// waiting there, if it still waits (no second one is started meanwhile),
/// or a new one. `None` when it answers. A probe that cannot be started
/// tells nothing, and the volume counts as answering.
fn unanswered(fs: &dyn Fs, sys: &dyn Sys, paths: &Paths, mount: &Path) -> Option<Probe> {
    patience::left_waiting(sys, &Events::load(fs, paths), mount).or_else(|| {
        sys.probe_volume(mount, &mut |waited| waited < PROBE_TIMEOUT)
            .ok()
            .flatten()
    })
}

/// Looks for the volume.
///
/// Checks `<name>` and `<name> N` mounts. A mount that does not answer a
/// probe is not touched. The one `~/dev-cache` points into goes first: when
/// it does not answer, the result is [`Volume::Hung`], since builds wait on
/// it; when macOS refuses it, [`Volume::Denied`] at once, since the
/// switch keeps the link there; and when it is ready, no other mount is
/// probed. Otherwise the first mount that is ready wins, then one that does
/// not answer, then the first one found explains why not. The ready one is watched while the
/// lock is held (see [`crate::watch`]).
#[must_use]
pub fn probe(fs: &dyn Fs, sys: &dyn Sys, paths: &Paths, expected_uuid: Option<&str>) -> Volume {
    look(fs, sys, paths, expected_uuid, &|mount| {
        unanswered(fs, sys, paths, mount).map_or(Verdict::Answers, Verdict::Hung)
    })
}

/// [`probe`] for a switch, which moves the link by what it finds: the mount
/// the link points into is [`patience::judge`]d, and may be
/// [`Volume::Cancelled`].
#[must_use]
pub fn probe_to_switch(ctx: &Ctx<'_>, expected_uuid: Option<&str>) -> Volume {
    look(ctx.fs, ctx.sys, &ctx.paths, expected_uuid, &|mount| {
        // The watcher would judge the same mount beside it. It looks again
        // for the reads of the volume that follow, which may block.
        let _alone = crate::watch::WATCH.judging();
        patience::judge(ctx, mount, &|| ctx.sys.cancelled())
    })
}

/// [`probe`], with `judge_linked` telling whether the mount the link points
/// into answers.
fn look(
    fs: &dyn Fs,
    sys: &dyn Sys,
    paths: &Paths,
    expected_uuid: Option<&str>,
    judge_linked: &dyn Fn(&Path) -> Verdict,
) -> Volume {
    let linked = linked(fs, paths);
    let mut mounts = candidates(fs, paths);
    // A stable sort: the linked one first, the others in name order.
    mounts.sort_by_key(|m| linked.as_ref() != Some(m));
    let (mut hung, mut first) = (None, None);
    for mount in mounts {
        if linked.as_ref() == Some(&mount) {
            match judge_linked(&mount) {
                Verdict::Answers => {}
                Verdict::Gone => continue,
                Verdict::Hung(probe) => return Volume::Hung { mount, probe },
                Verdict::Stopped => return Volume::Cancelled { mount },
            }
        } else if let Some(probe) = unanswered(fs, sys, paths, &mount) {
            hung.get_or_insert(Volume::Hung { mount, probe });
            continue;
        }
        let found = check(fs, sys, paths, mount.clone(), expected_uuid);
        if matches!(found, Volume::Ready { .. }) {
            crate::watch::WATCH.reached(&mount);
            sys.test_pause("after-probe");
            return found;
        }
        // Another mount that does not answer would lead the link to the
        // local folder, and its probe would be left behind on every run.
        if linked.as_ref() == Some(&mount) && matches!(found, Volume::Denied { .. }) {
            return found;
        }
        first.get_or_insert(found);
    }
    hung.or(first).unwrap_or(Volume::Absent)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, Mounted, Steps, TempDir, test_paths};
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
        let waiting = sys.hung_probe();
        let hung = Volume::Hung {
            mount: mount.clone(),
            probe: waiting,
        };
        // Not even its marker is read: a plain folder would be NotMounted.
        assert_eq!(probe(&RealFs, &sys, &paths, None), hung);
        assert_eq!(sys.probes.get(), 1, "only the candidate is probed");
        assert!(hung.describe().contains("behind other windows"));

        // A probe an earlier run left waiting is not joined by another.
        let ev = Events {
            hang: Some(crate::events::Hang {
                since: 1,
                mount: mount.clone(),
                probe: waiting,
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
    fn a_second_disk_that_does_not_answer_does_not_hide_the_volume() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ours = paths.volumes_dir().join("devcache");
        let other = paths.volumes_dir().join("devcache 1");
        let fs = Mounted(ours.clone());
        std::fs::create_dir_all(Paths::external_target(&ours)).unwrap();
        std::fs::write(ours.join(MARKER_NAME), marker_text("U-1")).unwrap();
        std::fs::create_dir(&other).unwrap();
        sys.uuids.borrow_mut().insert(ours.clone(), "U-1".into());
        sys.hung.borrow_mut().push(other.clone());
        let ready = Volume::Ready {
            mount: ours.clone(),
            uuid: "U-1".into(),
        };
        assert_eq!(probe(&fs, &sys, &paths, Some("U-1")), ready);
        // Once the link points into it, no other mount is probed.
        std::os::unix::fs::symlink(Paths::external_target(&ours), paths.link()).unwrap();
        let probes = sys.probes.get();
        assert_eq!(probe(&fs, &sys, &paths, Some("U-1")), ready);
        assert_eq!(sys.probes.get(), probes + 1);
        std::fs::remove_file(paths.link()).unwrap();

        // Without a ready one, the one that does not answer explains why.
        std::fs::remove_file(ours.join(MARKER_NAME)).unwrap();
        let waiting = sys.hung_probe();
        assert_eq!(
            probe(&fs, &sys, &paths, Some("U-1")),
            Volume::Hung {
                mount: other.clone(),
                probe: waiting
            }
        );

        // The one the link points into is judged first, and alone.
        std::os::unix::fs::symlink(Paths::external_target(&other), paths.link()).unwrap();
        let probes = sys.probes.get();
        assert!(matches!(
            probe(&fs, &sys, &paths, Some("U-1")),
            Volume::Hung { mount, .. } if mount == other
        ));
        assert_eq!(sys.probes.get(), probes + 1);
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

    /// [`Mounted`], where macOS refuses this process the marker, or the
    /// mount point itself, as it does a program it denies a volume.
    struct Refusing {
        mount: PathBuf,
        at_mount: bool,
    }

    impl Fs for Refusing {
        fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.create_dir_all(path)
        }
        fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
            RealFs.write_atomic(path, data)
        }
        fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
            RealFs.replace_symlink(target, link)
        }
        fn remove_file(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_file(path)
        }
        fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
            RealFs.remove_dir_all(path)
        }
        fn symlink_metadata(&self, path: &Path) -> std::io::Result<std::fs::Metadata> {
            if self.at_mount && path == self.mount {
                return Err(std::io::Error::from_raw_os_error(EPERM));
            }
            Mounted(self.mount.clone()).symlink_metadata(path)
        }
        fn read_to_string(&self, path: &Path) -> std::io::Result<String> {
            if path.starts_with(&self.mount) {
                return Err(std::io::Error::from_raw_os_error(EPERM));
            }
            RealFs.read_to_string(path)
        }
    }

    #[test]
    fn a_look_macos_refuses_is_denied_not_an_unmarked_or_missing_volume() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mount = paths.volumes_dir().join("devcache");
        std::fs::create_dir(&mount).unwrap();
        std::fs::write(mount.join(MARKER_NAME), marker_text("U-1")).unwrap();
        sys.uuids.borrow_mut().insert(mount.clone(), "U-1".into());
        assert!(matches!(
            probe(&Mounted(mount.clone()), &sys, &paths, None),
            Volume::Ready { .. }
        ));
        for at_mount in [false, true] {
            let fs = Refusing {
                mount: mount.clone(),
                at_mount,
            };
            assert_eq!(
                probe(&fs, &sys, &paths, None),
                Volume::Denied {
                    mount: mount.clone()
                },
                "{at_mount}"
            );
        }
        // Its own permissions are not macOS refusing: EACCES is not EPERM.
        assert!(!denied(&std::io::Error::from_raw_os_error(13)));
    }

    #[test]
    fn a_denial_of_the_linked_volume_outranks_another_mount_that_hangs() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let hung = paths.volumes_dir().join("devcache");
        let linked = paths.volumes_dir().join("devcache 1");
        for mount in [&hung, &linked] {
            std::fs::create_dir(mount).unwrap();
        }
        sys.hung.borrow_mut().push(hung.clone());
        std::os::unix::fs::symlink(Paths::external_target(&linked), paths.link()).unwrap();
        let fs = Refusing {
            mount: linked.clone(),
            at_mount: true,
        };
        // A hung answer would lead the switch to move the link off it.
        let probes = sys.probes.get();
        assert_eq!(
            probe(&fs, &sys, &paths, None),
            Volume::Denied { mount: linked }
        );
        assert_eq!(sys.probes.get(), probes + 1, "the hung mount is not probed");
        // Linked to neither, the one that hangs explains it, as before.
        std::fs::remove_file(paths.link()).unwrap();
        assert!(matches!(
            probe(&fs, &sys, &paths, None),
            Volume::Hung { mount, .. } if mount == hung
        ));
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
            Volume::Hung {
                mount: m.clone(),
                probe: Probe { pid: 1, started: 2 },
            },
            Volume::Cancelled { mount: m.clone() },
            Volume::NoAccess { mount: m.clone() },
            Volume::Denied { mount: m },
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
                "hung",
                "cancelled",
                "no-access",
                "denied"
            ]
        );
        for v in &all {
            assert!(!v.describe().is_empty());
            assert_eq!(v.to_json().get("state").unwrap().as_str(), Some(v.kind()));
        }
    }
}
