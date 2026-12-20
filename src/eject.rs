//! Planned disconnect: flip to local, wait for open files to close, clear the
//! dirty flag and unmount the volume (never the other partitions of the disk).

use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::{self, Events, Kind};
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
    /// Files stayed open; nothing was unmounted. The last field says where
    /// the link was left.
    Refused(PathBuf, Vec<Proc>, Left),
    /// Builds were running, so the link was left alone: Cargo's build folder
    /// is not content-addressed, and a build that changes folders halfway
    /// can link outputs from both.
    Busy(PathBuf, Vec<Proc>),
}

/// Where an eject that did not finish left the link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Left {
    /// Back on the volume, which stays in use (dirty flag set).
    Volume,
    /// On the local folder, where it was before the eject.
    Local,
    /// On the local folder, because Cargo builds started there during the
    /// eject and outlasted the wait for them. The dirty flag stays: eject
    /// gave up because the volume was in use, so a disk pulled now must be
    /// recovered. The next switch recovers it and moves the link back once
    /// the builds end.
    Building(Vec<Proc>),
    /// On the local folder, because the volume disappeared; its flag stays
    /// for the recovery on reattach.
    Gone,
}

impl Left {
    const fn as_str(&self) -> &'static str {
        match self {
            Self::Volume => "volume",
            _ => "local",
        }
    }

    /// What people need to know, if anything.
    fn describe(&self) -> Option<String> {
        match self {
            Self::Volume | Self::Local => None,
            Self::Building(busy) => Some(format!(
                "~/dev-cache stays on the local folder: Cargo builds started there during the \
                 eject ({}), and pointing it back would change their build folder halfway; the \
                 volume was in use, so it keeps its dirty flag, and `dev-cache switch` (the \
                 LaunchAgent runs it every minute) recovers it and moves the link back once they end",
                describe_procs(busy)
            )),
            Self::Gone => {
                Some("the volume disappeared; ~/dev-cache points to the local folder".to_owned())
            }
        }
    }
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
        let none = Vec::new();
        let (outcome, mount, open, busy, link, building) = match self {
            Self::Ejected(m) => ("ejected", m, &none, &none, "local", &none),
            Self::Refused(m, open, left) => {
                let building = match left {
                    Left::Building(b) => b,
                    _ => &none,
                };
                ("refused", m, open, &none, left.as_str(), building)
            }
            Self::Busy(m, busy) => ("busy", m, &none, busy, "volume", &none),
        };
        Json::obj([
            ("outcome", Json::str(outcome)),
            ("mount", Json::str(mount.display().to_string())),
            ("open_by", procs_json(open)),
            ("busy", procs_json(busy)),
            ("link", Json::str(link)),
            ("building", procs_json(building)),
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
            Self::Refused(m, open, left) => {
                let mut lines = vec![refused(m, open)];
                lines.extend(left.describe());
                lines
            }
            Self::Busy(m, busy) => vec![format!(
                "not ejected: builds are running ({}); let them finish and try again; {} stays in use",
                describe_procs(busy),
                m.display()
            )],
        }
    }
}

fn refused(mount: &Path, open: &[Proc]) -> String {
    format!(
        "not ejected: {} still has open files ({}); close them and try again",
        mount.display(),
        describe_procs(open)
    )
}

/// Ejects the marked volume, waiting up to `timeout` for open files.
///
/// # Errors
/// When the volume is not attached and marked, or unmounting fails.
pub fn run(ctx: &Ctx<'_>, timeout: Duration) -> Result<Eject> {
    let state = ctx.require_state()?;
    let _lock = lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    match volume::probe(ctx.fs, ctx.sys, &ctx.paths, state.volume_uuid.as_deref()) {
        Volume::Ready { mount, uuid } => eject_mount(ctx, &state, &mount, &uuid, timeout),
        other => Err(Error::new(format!(
            "nothing to eject: {}",
            other.describe()
        ))),
    }
}

/// Ejects the volume `uuid` at `mount`, with the lock held.
///
/// # Errors
/// When a step fails; the link is then pointed back where it was, unless
/// Cargo builds started in the local folder meanwhile.
pub fn eject_mount(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    uuid: &str,
    timeout: Duration,
) -> Result<Eject> {
    switch::settle_cleared_flag(ctx, mount, uuid)?;
    let from = switch::current_link(ctx)?;
    let external = Paths::external_target(mount);
    let local = ctx.paths.local_target();
    let on_volume = from.as_deref() == Some(external.as_path());
    // One deadline for the waits up to the unmount; pointing back may wait
    // another `timeout`, so the lock is held for about twice that at most,
    // plus the time lsof, ps and diskutil take.
    let deadline = ctx.sys.now() + timeout;

    // Only a flip can mix outputs, and there is none when the link is
    // already elsewhere (a switch still waiting for builds, say).
    let names = switch::unmixable_writers(state);
    if on_volume && !names.is_empty() {
        match switch::wait_for_builds(ctx, &names, &external, deadline)? {
            switch::Builds::Done => {}
            switch::Builds::Running(busy) => {
                ctx.log(&format!("eject refused: busy {}", describe_procs(&busy)));
                return Ok(Eject::Busy(mount.to_path_buf(), busy));
            }
            // As `switch` does when the volume is gone, without waiting for
            // the LaunchAgent, which this lock holds up.
            switch::Builds::VolumeGone => {
                switch::ensure_target(ctx, &local, state)?;
                switch::flip(ctx, &local)?;
                return Err(Error::new(format!(
                    "{} disappeared while eject waited for builds; ~/dev-cache now points to the local folder",
                    mount.display()
                )));
            }
        }
    }

    switch::ensure_target(ctx, &local, state)?;
    if from.as_deref() != Some(local.as_path()) {
        switch::flip(ctx, &local)?;
    }
    let back = |ctx: &Ctx<'_>| point_back(ctx, state, mount, uuid, on_volume, timeout);
    match unmount_when_closed(ctx, mount, uuid, on_volume, deadline) {
        Ok(Eject::Refused(m, open, _)) => match back(ctx) {
            Ok(left) => Ok(Eject::Refused(m, open, left)),
            Err(r) => Err(Error::new(refused(&m, &open)).with_note(r.message())),
        },
        Ok(other) => Ok(other),
        // The step's error is the one to report; where the link was left
        // is added.
        Err(e) => Err(match back(ctx) {
            Ok(left) => match left.describe() {
                Some(note) => e.with_note(&note),
                None => e,
            },
            Err(r) => e.with_note(r.message()),
        }),
    }
}

/// After an eject that did not finish, points the link back at the volume
/// it was on, unless that would move it under Cargo builds that started in
/// the local folder meanwhile: those get up to `timeout` to end.
///
/// # Errors
/// When the flag or the link cannot be written, or `ps` fails.
fn point_back(
    ctx: &Ctx<'_>,
    state: &State,
    mount: &Path,
    uuid: &str,
    on_volume: bool,
    timeout: Duration,
) -> Result<Left> {
    if !on_volume {
        return Ok(Left::Local);
    }
    let external = Paths::external_target(mount);
    let gone = |e: &std::io::Error| e.kind() == ErrorKind::NotFound;
    if matches!(ctx.fs.symlink_metadata(&external), Err(e) if gone(&e)) {
        return Ok(Left::Gone);
    }
    let not_back = |e: Error| {
        Error::new(format!(
            "~/dev-cache could not be pointed back to the volume: {}",
            e.message()
        ))
    };
    // In use again; set before the wait, so a disk pulled during it is
    // recovered.
    switch::mark_dirty(ctx, mount, uuid).map_err(not_back)?;
    let names = switch::unmixable_writers(state);
    if !names.is_empty() {
        let deadline = ctx.sys.now() + timeout;
        match switch::wait_for_builds(ctx, &names, &external, deadline).map_err(not_back)? {
            switch::Builds::Done => {}
            switch::Builds::VolumeGone => return Ok(Left::Gone),
            switch::Builds::Running(busy) => {
                // Do not move the link under the builds. The flag stays:
                // eject got here because the volume was in use (files open,
                // an unmount refused, `lsof` failing), so whatever holds
                // files on it may still write, and a disk pulled now must be
                // recovered on reattach.
                ctx.log(&format!(
                    "eject left the link local: building {}",
                    describe_procs(&busy)
                ));
                return Ok(Left::Building(busy));
            }
        }
    }
    switch::flip(ctx, &external).map_err(not_back)?;
    Ok(Left::Volume)
}

/// With the link off the volume: waits until `deadline` for open files,
/// then clears the flag and unmounts. Leaves the link to the caller.
fn unmount_when_closed(
    ctx: &Ctx<'_>,
    mount: &Path,
    uuid: &str,
    on_volume: bool,
    deadline: SystemTime,
) -> Result<Eject> {
    let open = loop {
        let open = ctx.sys.open_files_under(&[mount], &[])?;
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
        return Ok(Eject::Refused(mount.to_path_buf(), open, Left::Local));
    }
    // An earlier eject's flag, which the start found the disk still in, may
    // be owed since: the disk may have been pulled and attached again while
    // files were open. Before the flag below is cleared: a flag cleared
    // here names its attachment or none, and none would come back at once.
    switch::settle_cleared_flag(ctx, mount, uuid)?;

    // A flag found while the link points elsewhere is from an unclean
    // disconnect whose recovery has not run yet; it must survive. So must
    // one that names another attachment of the disk, or records when a run
    // found one: it was detached and attached again before any run noticed,
    // and its recovery is owed too. An attachment that cannot be read keeps
    // it as well; that costs at most a needless recovery.
    if on_volume {
        let current = switch::recorded_attachment(ctx, mount)
            .is_some()
            .then(|| switch::attachment(ctx, mount));
        let owed = current
            .as_ref()
            .is_some_and(|c| switch::reattached_since_flag(ctx, mount, c.as_ref()) != Some(false));
        let flag = switch::dirty_flag(mount);
        if owed {
            // Eject may be the first to see the other attachment (a long
            // prune held the lock meanwhile): what it was found as must
            // bound the recovery, or writes made since end its window.
            switch::record_reattached(ctx, mount, current.flatten().as_ref());
            ctx.log(&format!(
                "eject keeps the dirty flag on {}: the disk was attached again since it was \
                 last seen in use, and it is recovered on the next attach",
                mount.display()
            ));
        } else {
            match ctx.fs.read_to_string(&flag) {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                text => unflag(ctx, mount, uuid, &text.unwrap_or_default())?,
            }
        }
    }
    ctx.sys.test_pause("before-unmount");
    ctx.sys.unmount_volume(mount)?;
    crate::watch::WATCH.unmounted(mount);
    switch::drop_cleared_flag(ctx, uuid);
    ctx.log(&format!("ejected {}", mount.display()));
    note_ejected(ctx);
    Ok(Eject::Ejected(mount.to_path_buf()))
}

/// Removes the dirty flag on the volume `uuid` at `mount`, whose text is
/// `text`, once it is saved on the internal disk: should this process end
/// before the unmount (taken over, killed), the volume stays attached
/// without its flag, and a later run puts it back (see
/// [`switch::settle_cleared_flag`]). When it cannot be saved, or the file
/// holds another volume's flag, the flag stays: the next attach then
/// recovers a volume that was ejected cleanly.
///
/// # Errors
/// When the flag cannot be removed.
fn unflag(ctx: &Ctx<'_>, mount: &Path, uuid: &str, text: &str) -> Result<()> {
    let file = ctx.paths.cleared_flag();
    let saved = match switch::saved_flag(ctx, uuid) {
        switch::Saved::Other(other) => Err(format!(
            "it holds the flag of volume {other}, which an eject cleared before its unmount; \
             remove that file if volume {other} is gone for good"
        )),
        _ => ctx
            .fs
            .create_dir_all(&ctx.paths.state_dir())
            .and_then(|()| {
                ctx.fs
                    .write_atomic(&file, format!("{uuid}\n{text}").as_bytes())
            })
            .map_err(|e| e.to_string()),
    };
    if let Err(e) = saved {
        ctx.log(&format!(
            "eject keeps the dirty flag on {}, since it cannot be saved to {}: {e}",
            mount.display(),
            file.display()
        ));
        return Ok(());
    }
    let flag = switch::dirty_flag(mount);
    match ctx.fs.remove_file(&flag) {
        Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &flag, &e)),
        _ => Ok(()),
    }
}

/// Records the eject in the event file and shows it, for whoever started
/// the eject from a menu and does not see its output.
fn note_ejected(ctx: &Ctx<'_>) {
    crate::watch::guarded(|| note_ejected_now(ctx));
}

fn note_ejected_now(ctx: &Ctx<'_>) {
    let mut ev = Events::load(ctx.fs, &ctx.paths);
    ev.record(
        events::secs(ctx.sys.now()),
        Kind::Ejected,
        format!(
            "{} is ejected: eject the disk in Finder and unplug it.",
            ctx.paths.volume_name()
        ),
    );
    ev.hang = None;
    ev.situation = Some("absent".to_owned());
    ev.notify(ctx);
    if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
        ctx.log(&format!("could not record the eject: {e}"));
    }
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
                        enabled_at: None,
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(!switch::dirty_flag(&w.mount()).exists());
        assert_eq!(*w.sys.unmounted.borrow(), vec![w.mount()]);
        assert_eq!(
            e.to_json().get("outcome").unwrap().as_str(),
            Some("ejected")
        );
        assert_eq!(e.lines().len(), 2);
        let ev = Events::load(&RealFs, &w.paths);
        assert_eq!(ev.last(Kind::Ejected).unwrap().id, ev.next_id - 1);
        assert_eq!(ev.situation.as_deref(), Some("absent"));
        assert!(
            !w.paths.cleared_flag().exists(),
            "the unmount is seen through"
        );
        let shown = w.sys.notifications.borrow();
        assert!(
            shown.last().unwrap().1.contains("eject the disk in Finder"),
            "{shown:?}"
        );
    }

    #[test]
    fn an_eject_cut_off_before_its_unmount_leaves_a_record_of_the_flag() {
        let w = World::new();
        w.attach();
        let flag = switch::dirty_flag(&w.mount());
        let text = std::fs::read_to_string(&flag).unwrap();
        *w.sys.panic_at.borrow_mut() = Some("before-unmount");
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5))
        }));
        assert!(cut.is_err());
        assert!(!flag.exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let saved = std::fs::read_to_string(w.paths.cleared_flag()).unwrap();
        assert_eq!(saved, format!("U\n{text}"));
        // Ejected again, with the disk never gone: the record goes with the
        // unmount, and no flag is left for a recovery.
        *w.sys.panic_at.borrow_mut() = None;
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert!(!flag.exists());
        assert!(!w.paths.cleared_flag().exists());
    }

    #[test]
    fn a_disk_attached_again_while_eject_waits_gets_its_cleared_flag_back() {
        let w = World::new();
        w.attach();
        let flag = switch::dirty_flag(&w.mount());
        let text = std::fs::read_to_string(&flag).unwrap();
        // An earlier eject cut off before its unmount, then found the disk
        // still there; it was pulled and attached again while files were
        // open.
        *w.sys.panic_at.borrow_mut() = Some("before-unmount");
        let cut = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5))
        }));
        assert!(cut.is_err());
        *w.sys.panic_at.borrow_mut() = None;
        w.sys.attachment.borrow_mut().as_mut().unwrap().since = 2;
        let deadline = w.sys.now.get() + Duration::from_secs(5);
        let e = unmount_when_closed(&w.ctx(), &w.mount(), "U", false, deadline).unwrap();
        assert!(e.succeeded());
        assert_eq!(std::fs::read_to_string(&flag).unwrap(), text);
        assert!(!w.paths.cleared_flag().exists());
    }

    #[test]
    fn an_eject_that_cannot_record_the_flag_keeps_it() {
        let w = World::new();
        w.attach();
        // A folder in the way of the file.
        std::fs::create_dir_all(w.paths.cleared_flag().join("x")).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
        assert!(e.succeeded());
        assert!(switch::dirty_flag(&w.mount()).exists());
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("eject keeps the dirty flag"), "{log}");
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Busy(..)));
    }

    #[test]
    fn waits_for_a_cargo_build_that_ends() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "rustc"));
        w.sys.procs_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(10)).unwrap();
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn keeps_the_flag_of_a_disk_attached_again_unnoticed() {
        // The disk was pulled and put back before any run noticed, then
        // ejected: its recovery is still owed.
        let w = World::new();
        w.attach();
        let first = w.sys.attachment.borrow().clone().unwrap();
        *w.sys.attachment.borrow_mut() = Some(crate::sys::Attachment {
            since: first.since + 60,
            ..first.clone()
        });
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(w.link(), Some(w.paths.local_target()));
        let flag = std::fs::read_to_string(switch::dirty_flag(&w.mount())).unwrap();
        assert!(flag.contains(&first.id()), "{flag}");
        // Eject was the first to see the other attachment, so it records
        // when that was made: a later attach must not bound the recovery.
        let reattached = format!("reattached {}", first.since + 60);
        assert!(flag.contains(&reattached), "{flag}");
        let log = std::fs::read_to_string(w.paths.log_file()).unwrap();
        assert!(log.contains("eject keeps the dirty flag"), "{log}");
        // Attached once more and ejected again: the first time stays.
        w.attach();
        std::fs::write(switch::dirty_flag(&w.mount()), &flag).unwrap();
        *w.sys.attachment.borrow_mut() = Some(crate::sys::Attachment {
            since: first.since + 600,
            ..first
        });
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert_eq!(
            std::fs::read_to_string(switch::dirty_flag(&w.mount())).unwrap(),
            flag
        );
        // So does one whose attachment cannot be read, with nothing to add.
        let w = World::new();
        w.attach();
        *w.sys.attachment.borrow_mut() = None;
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        let kept = std::fs::read_to_string(switch::dirty_flag(&w.mount())).unwrap();
        assert!(!kept.contains("reattached"), "{kept}");
        // A flag from an older version, without an attachment, is cleared.
        let w = World::new();
        w.attach();
        std::fs::write(switch::dirty_flag(&w.mount()), "in use since 1; x\n").unwrap();
        *w.sys.attachment.borrow_mut() = None;
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(e.succeeded());
        assert!(!switch::dirty_flag(&w.mount()).exists());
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(5)).unwrap();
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
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert_eq!(
            e,
            Eject::Refused(
                w.mount(),
                vec![Proc {
                    pid: 3,
                    name: "go".into()
                }],
                Left::Volume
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
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().contains("busy"));
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_failing_lsof_points_the_link_back() {
        let w = World::new();
        w.attach();
        *w.sys.open_error.borrow_mut() = Some("lsof: cannot run".into());
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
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
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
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
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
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

    /// An editor keeps a file open on the volume, so eject is refused.
    fn hold_a_file(w: &World) {
        w.sys
            .open
            .borrow_mut()
            .push((w.mount().join("dev-cache/go-build/x"), proc(3, "vim")));
    }

    #[test]
    fn a_build_that_starts_during_the_wait_keeps_the_link_local() {
        // No build when eject starts; one starts in the local folder once
        // the link points there, and outlasts the wait.
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        hold_a_file(&w);
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.procs_start_after.set(1);
        let start = w.sys.now.get();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert!(!e.succeeded());
        // It waited a second timeout for the build before giving up.
        assert!(w.sys.now.get() >= start + Duration::from_secs(6));
        assert_eq!(w.link(), Some(w.paths.local_target()));
        // vim still holds a file on the volume: were the disk pulled now,
        // the flag must bring a recovery on reattach.
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert!(w.sys.unmounted.borrow().is_empty());
        assert_eq!(
            e,
            Eject::Refused(
                w.mount(),
                vec![proc(3, "vim")],
                Left::Building(vec![proc(7, "cargo")])
            )
        );
        let json = e.to_json();
        assert_eq!(json.get("link").unwrap().as_str(), Some("local"));
        assert_eq!(json.get("building").unwrap().as_array().unwrap().len(), 1);
        let lines = e.lines();
        assert_eq!(lines.len(), 2);
        assert!(lines[1].contains("stays on the local folder") && lines[1].contains("cargo (7)"));

        // Once the build ends, the LaunchAgent's switch recovers the volume
        // and moves back.
        w.sys.procs.borrow_mut().clear();
        w.sys.open.borrow_mut().clear();
        let ready = Volume::Ready {
            mount: w.mount(),
            uuid: "U".into(),
        };
        let s = switch::apply(&w.ctx(), &w.state, ready, Duration::ZERO).unwrap();
        assert_eq!(s.outcome, switch::Outcome::Flipped);
        assert!(s.recovery.is_some());
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_volume_gone_before_pointing_back_leaves_the_link_local() {
        let w = World::new();
        w.attach();
        hold_a_file(&w);
        std::fs::remove_dir_all(w.mount()).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
        assert!(matches!(e, Eject::Refused(_, _, Left::Gone)));
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(e.lines()[1].contains("disappeared"));
        assert_eq!(e.to_json().get("link").unwrap().as_str(), Some("local"));
    }

    #[test]
    fn waits_for_a_build_that_started_during_the_wait_before_pointing_back() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        hold_a_file(&w);
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        w.sys.procs_start_after.set(1);
        w.sys.procs_for_calls.set(2);
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(3)).unwrap();
        assert!(!e.succeeded());
        assert_eq!(w.link(), Some(Paths::external_target(&w.mount())));
        assert!(switch::dirty_flag(&w.mount()).exists());
        assert_eq!(e.lines().len(), 1);
        assert_eq!(e.to_json().get("link").unwrap().as_str(), Some("volume"));
    }

    #[test]
    fn a_failed_unmount_with_a_build_running_leaves_the_link_local() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        *w.sys.unmount_error.borrow_mut() = Some("Resource busy".into());
        w.sys.procs.borrow_mut().push(proc(7, "rustc"));
        w.sys.procs_start_after.set(1);
        let err = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap_err();
        assert!(err.message().starts_with("Resource busy; "), "{err}");
        assert!(err.message().contains("rustc (7)"), "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        // lsof saw nothing, yet the unmount was refused: something still
        // holds the volume, so the flag stays.
        assert!(switch::dirty_flag(&w.mount()).exists());
    }

    #[test]
    fn a_volume_pulled_while_eject_waits_for_builds_flips_local_at_once() {
        let w = World::with_tools(&["cargo-build"]);
        w.attach();
        w.sys.procs.borrow_mut().push(proc(7, "cargo"));
        std::fs::remove_dir_all(w.mount()).unwrap();
        let start = w.sys.now.get();
        let err =
            eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::from_secs(30)).unwrap_err();
        assert!(err.message().contains("disappeared"), "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
        assert!(w.sys.now.get() < start + Duration::from_secs(30));
    }

    #[test]
    fn a_refusal_that_cannot_point_back_says_both() {
        use std::os::unix::fs::PermissionsExt as _;
        let w = World::new();
        w.attach();
        hold_a_file(&w);
        // No flag, and none can be written back.
        std::fs::remove_file(switch::dirty_flag(&w.mount())).unwrap();
        let lock = |mode| {
            std::fs::set_permissions(w.mount(), std::fs::Permissions::from_mode(mode)).unwrap();
        };
        lock(0o555);
        let result = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO);
        lock(0o755);
        let err = result.unwrap_err();
        assert!(err.message().starts_with("not ejected: "), "{err}");
        assert!(err.message().contains("vim (3)"), "{err}");
        assert!(err.message().contains("could not be pointed back"), "{err}");
        assert_eq!(w.link(), Some(w.paths.local_target()));
    }

    #[test]
    fn eject_while_already_local_stays_local() {
        let w = World::new();
        std::fs::create_dir_all(w.mount()).unwrap();
        switch::apply(&w.ctx(), &w.state, Volume::Absent, Duration::ZERO).unwrap();
        let e = eject_mount(&w.ctx(), &w.state, &w.mount(), "U", Duration::ZERO).unwrap();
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
