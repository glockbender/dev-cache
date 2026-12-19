//! Planned disconnect: flip to local, wait for open files to close, clear the
//! dirty flag and unmount the volume (never the other partitions of the disk).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::lock;
use crate::paths::Paths;
use crate::state::State;
use crate::switch::{self, describe_procs, procs_json};
use crate::sys::Proc;
use crate::volume::{self, Volume};

const POLL: Duration = Duration::from_secs(1);

/// The result of an eject.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Eject {
    /// Unmounted; safe to unplug once the disk's other partitions are ejected.
    Ejected(PathBuf),
    /// Files stayed open; nothing was unmounted and the link is back.
    Refused(PathBuf, Vec<Proc>),
    /// Builds were running, so the link was left alone: Cargo's build folder
    /// is not content-addressed, and a build that changes folders halfway
    /// can link outputs from both.
    Busy(PathBuf, Vec<Proc>),
}

impl Eject {
    /// Whether the volume was unmounted.
    #[must_use]
    pub const fn succeeded(&self) -> bool {
        matches!(self, Self::Ejected(_))
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let (outcome, mount, open, busy) = match self {
            Self::Ejected(m) => ("ejected", m, Vec::new(), Vec::new()),
            Self::Refused(m, open) => ("refused", m, open.clone(), Vec::new()),
            Self::Busy(m, busy) => ("busy", m, Vec::new(), busy.clone()),
        };
        Json::obj([
            ("outcome", Json::str(outcome)),
            ("mount", Json::str(mount.display().to_string())),
            ("open_by", procs_json(&open)),
            ("busy", procs_json(&busy)),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        match self {
            Self::Ejected(m) => vec![
                format!(
                    "{} is unmounted; ~/dev-cache points to the local folder",
                    m.display()
                ),
                "eject the disk's other partitions in Finder before unplugging".to_owned(),
            ],
            Self::Refused(m, open) => vec![format!(
                "not ejected: {} still has open files ({}); close them and try again",
                m.display(),
                describe_procs(open)
            )],
            Self::Busy(m, busy) => vec![format!(
                "not ejected: builds are running ({}); let them finish and try again; {} stays in use",
                describe_procs(busy),
                m.display()
            )],
        }
    }
}

/// Ejects the marked volume, waiting up to `timeout` for open files.
///
/// # Errors
/// When the volume is not attached and marked, or unmounting fails.
pub fn run(ctx: &Ctx<'_>, timeout: Duration) -> Result<Eject> {
    let state = ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    match volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref()) {
        Volume::Ready { mount, .. } => eject_mount(ctx, &state, &mount, timeout),
        other => Err(Error::new(format!(
            "nothing to eject: {}",
            other.describe()
        ))),
    }
}

/// Ejects the volume at `mount`, with the lock held.
///
/// # Errors
/// When a step fails; the link is then pointed back where it was.
pub fn eject_mount(ctx: &Ctx<'_>, state: &State, mount: &Path, timeout: Duration) -> Result<Eject> {
    let from = switch::current_link(ctx)?;
    let external = Paths::external_target(mount);
    let local = ctx.paths.local_target();
    let on_volume = from.as_deref() == Some(external.as_path());
    // One deadline for both waits, so the lock is held at most `timeout`.
    let deadline = ctx.sys.now() + timeout;

    // Only a flip can mix outputs, and there is none when the link is
    // already elsewhere (a switch still waiting for builds, say).
    let names = switch::unmixable_writers(state);
    if on_volume && !names.is_empty() {
        loop {
            let busy = ctx.sys.processes_named(&names)?;
            if busy.is_empty() {
                break;
            }
            if ctx.sys.now() >= deadline {
                ctx.log(&format!("eject refused: busy {}", describe_procs(&busy)));
                return Ok(Eject::Busy(mount.to_path_buf(), busy));
            }
            ctx.sys.sleep(POLL);
        }
    }

    switch::ensure_target(ctx, &local, state)?;
    if from.as_deref() != Some(local.as_path()) {
        switch::flip(ctx, &local)?;
    }
    // Anything but a finished eject points the link back where it was.
    let restore = |ctx: &Ctx<'_>| -> Result<()> {
        if on_volume {
            switch::mark_dirty(ctx, mount)?;
            switch::flip(ctx, &external)?;
        }
        Ok(())
    };
    match unmount_when_closed(ctx, mount, on_volume, deadline) {
        Ok(ejected @ Eject::Ejected(_)) => Ok(ejected),
        Ok(other) => {
            restore(ctx)?;
            Ok(other)
        }
        // The step's error is the one to report; a failed restore is added.
        Err(e) => Err(match restore(ctx) {
            Ok(()) => e,
            Err(r) => e.with_note(&format!(
                "~/dev-cache could not be pointed back to the volume: {}",
                r.message()
            )),
        }),
    }
}

/// With the link off the volume: waits until `deadline` for open files,
/// then clears the flag and unmounts. Leaves the link to the caller.
fn unmount_when_closed(
    ctx: &Ctx<'_>,
    mount: &Path,
    on_volume: bool,
    deadline: SystemTime,
) -> Result<Eject> {
    let open = loop {
        let open = ctx.sys.open_files_under(mount)?;
        if open.is_empty() || ctx.sys.now() >= deadline {
            break open;
        }
        ctx.sys.sleep(POLL);
    };
    if !open.is_empty() {
        ctx.log(&format!(
            "eject refused: open files by {}",
            describe_procs(&open)
        ));
        return Ok(Eject::Refused(mount.to_path_buf(), open));
    }

    // A flag found while the link points elsewhere is from an unclean
    // disconnect whose recovery has not run yet; it must survive.
    if on_volume {
        let flag = switch::dirty_flag(mount);
        match ctx.fs.remove_file(&flag) {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                return Err(Error::io("remove", &flag, &e));
            }
            _ => {}
        }
    }
    ctx.sys.unmount_volume(mount)?;
    ctx.log(&format!("ejected {}", mount.display()));
    Ok(Eject::Ejected(mount.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::state::{Previous, Status, ToolRecord};
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

    struct World {
        dir: TempDir,
        sys: FakeSys,
        paths: Paths,
        state: State,
    }

    impl World {
        fn new() -> Self {
            Self::with_tools(&[])
        }
        fn with_tools(ids: &[&str]) -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            let mut state = State::new("devcache".into());
            for id in ids {
                state.tools.insert(
                    (*id).into(),
                    ToolRecord {
                        status: Status::Enabled,
                        var: String::new(),
                        previous: Previous::GoEnv { value: None },
                    },
                );
            }
            Self {
                dir,
                sys,
                paths,
                state,
            }
        }
        fn ctx(&self) -> Ctx<'_> {
            Ctx {
                paths: self.paths.clone(),
                fs: &RealFs,
                sys: &self.sys,
                exe: PathBuf::from("/x"),
            }
        }
        fn mount(&self) -> PathBuf {
            self.dir.path().join("vol")
        }
        fn attach(&self) {
            std::fs::create_dir_all(self.mount()).unwrap();
            let v = Volume::Ready {
                mount: self.mount(),
                uuid: "U".into(),
            };
            switch::apply(&self.ctx(), &self.state, v, Duration::ZERO).unwrap();
        }
        fn link(&self) -> Option<PathBuf> {
            switch::current_link(&self.ctx()).unwrap()
        }
    }

    #[test]
    fn clean_eject_clears_the_flag_and_unmounts() {
        let w = World::new();
        w.attach();
        assert!(switch::dirty_flag(&w.mount()).exists());
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!switch::dirty_flag(&w.mount()).exists());
        assert_eq!(*w.sys.unmounted.borrow(), vec![w.mount()]);
        assert_eq!(
            e.to_json().get("outcome").unwrap().as_str(),
            Some("ejected")
        );
        assert_eq!(e.lines().len(), 2);
    }

    fn proc(pid: u32, name: &str) -> Proc {
        Proc {
            pid,
            name: name.into(),
        }
    }

    #[test]
    fn refuses_after_the_timeout_while_cargo_builds_and_leaves_the_link() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        let external = w.link();
        w.sys.procs.borrow_mut().push(proc(7, "cargo-nextest"));
        let start = w.sys.now.get();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::from_secs(3)).unwrap();
        assert!(matches!(e, Eject::Busy(..)));
        assert!(w.sys.now.get() >= start + Duration::from_secs(3));
        assert!(!e.succeeded());
        assert_eq!(w.link(), external);
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert!(e.lines()[0].contains("cargo-nextest (7)"));
        assert_eq!(e.to_json().get("outcome").unwrap().as_str(), Some("busy"));
    }

    #[test]
    fn a_tool_being_disabled_still_holds_eject() {
        let mut w = World::with_tools(&["cargo-build"]);
        w.state.tools.get_mut("cargo-build").unwrap().status = Status::Restoring;
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Busy(..)));
    }

    #[test]
    fn waits_for_a_cargo_build_that_ends() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "rustc"));
        w.sys.procs_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::from_secs(10)).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn go_builds_and_tools_not_set_up_do_not_hold_eject() {
        // Go's caches are content-addressed; cargo-build is not set up.
        let w = World::with_tools(&["go-build", "go-mod"]);
        w.attach();
        w.sys
            .procs
            .borrow_mut()
            .extend([proc(1, "go"), proc(2, "cargo")]);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO).unwrap();
        assert!(e.succeeded());
    }

    #[test]
    fn eject_with_the_link_already_local_ignores_builds_and_keeps_an_owed_flag() {
        // A switch waits for a build after an unclean disconnect: the link is
        // local and the volume still carries the flag recovery needs.
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        assert!(switch::dirty_flag(&w.mount()).exists());
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn waits_for_files_that_close() {
        let w = World::new();
        w.attach();
        w.sys.open.borrow_mut().push((
            w.mount().join("dev-cache/go-build/x"),
            Proc {
                pid: 3,
                name: "go".into(),
            },
        ));
        w.sys.open_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
    }

    #[test]
    fn refuses_with_open_files_and_points_back() {
        let w = World::new();
        w.attach();
        w.sys.open.borrow_mut().push((
            w.mount().join("dev-cache/go-build/x"),
            Proc {
                pid: 3,
                name: "go".into(),
            },
        ));
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::from_secs(3)).unwrap();
        assert_eq!(
            e,
            Eject::Refused(
                w.mount(),
                vec![Proc {
                    pid: 3,
                    name: "go".into()
                }]
            )
        );
        assert!(!e.succeeded());
        assert!(e.lines()[0].contains("go (3)"));
        assert_eq!(
            e.to_json()
                .get("open_by")
                .unwrap()
                .as_array()
                .unwrap()
                .len(),
            1
        );
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn failed_unmount_restores_the_link_and_flag() {
        let w = World::new();
        w.attach();
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO).unwrap_err();
        assert!(err.message().contains("busy"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_failing_lsof_points_the_link_back() {
        let w = World::new();
        w.attach();
        *w.sys.open_error.borrow_mut() = Some("lsof: cannot run".into());
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO).unwrap_err();
        assert!(err.message().contains("lsof"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn a_flag_that_cannot_be_removed_points_the_link_back() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        w.attach();
        let lock = |mode| {
            std::fs::set_permissions(w.mount(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO);
        lock(0o755);
        assert!(result.unwrap_err().message().starts_with("remove"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
    }

    #[test]
    fn a_failed_restore_is_added_to_the_unmount_error() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        w.attach();
        // No flag to remove, and none can be written back.
        std::fs::remove_file(switch::dirty_flag(&w.mount())).unwrap();
        let lock = |mode| {
            std::fs::set_permissions(w.mount(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO);
        lock(0o755);
        let err = result.unwrap_err();
        assert!(
            err.message()
                .starts_with("Resource busy; ~/dev-cache could not be pointed back")
        );
        assert_eq!(err.exit_code(), 1);
        // Without a flag the volume must not be used again: the link stays local.
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn eject_while_already_local_stays_local() {
        let w = World::new();
        std::fs::create_dir_all(w.mount()).unwrap();
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn run_needs_a_ready_volume() {
        let w = World::new();
        w.state.save(&RealFs, &w.paths).unwrap();
        let err = run(&w.ctx(), Duration::ZERO).unwrap_err();
        assert!(err.message().contains("nothing to eject"));
    }
}
