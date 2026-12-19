//! Planned disconnect: flip to local, wait for open files to close, clear the
//! dirty flag and unmount the volume (never the other partitions of the disk).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::Duration;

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
    let busy = ctx.sys.processes_named(switch::BUSY_NAMES)?;
    if !busy.is_empty() {
        ctx.log(&format!("eject refused: busy {}", describe_procs(&busy)));
        return Ok(Eject::Busy(mount.to_path_buf(), busy));
    }
    let from = switch::current_link(ctx)?;
    let external = Paths::external_target(mount);
    let local = ctx.paths.local_target();
    switch::ensure_target(ctx, &local, state)?;
    if from.as_deref() != Some(local.as_path()) {
        switch::flip(ctx, &local)?;
    }
    let restore = |ctx: &Ctx<'_>| -> Result<()> {
        if from.as_deref() == Some(external.as_path()) {
            switch::mark_dirty(ctx, mount)?;
            switch::flip(ctx, &external)?;
        }
        Ok(())
    };

    let deadline = ctx.sys.now() + timeout;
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
        restore(ctx)?;
        return Ok(Eject::Refused(mount.to_path_buf(), open));
    }

    let flag = switch::dirty_flag(mount);
    match ctx.fs.remove_file(&flag) {
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::io("remove", &flag, &e)),
        _ => {}
    }
    if let Err(e) = ctx.sys.unmount_volume(mount) {
        restore(ctx)?;
        return Err(e);
    }
    ctx.log(&format!("ejected {}", mount.display()));
    Ok(Eject::Ejected(mount.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

    struct World {
        dir: TempDir,
        sys: FakeSys,
        paths: Paths,
        state: State,
    }

    impl World {
        fn new() -> Self {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            Self {
                dir,
                sys,
                paths,
                state: State::new("devcache".into()),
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

    #[test]
    fn refuses_while_builds_run_and_leaves_the_link() {
        let w = World::new();
        w.attach();
        let external = w.link();
        w.sys.procs.borrow_mut().push(Proc {
            pid: 7,
            name: "cargo-nextest".into(),
        });
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), Duration::from_secs(3)).unwrap();
        assert!(matches!(e, Eject::Busy(..)));
        assert!(!e.succeeded());
        assert_eq!(w.link(), external);
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert!(e.lines()[0].contains("cargo-nextest (7)"));
        assert_eq!(e.to_json().get("outcome").unwrap().as_str(), Some("busy"));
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
