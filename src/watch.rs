//! The watcher: a thread that ends a command holding the lock when the
//! volume stops answering.
//!
//! While macOS waits for an answer to a disk access prompt, every access to
//! the volume waits, and a command holding the lock holds up every other
//! command, the LaunchAgent's runs included. So while this process holds the
//! lock, a thread probes every few seconds the volume it found ready and the
//! mount the link points into. When one does not answer and the Mac as a
//! whole is not to blame (see [`crate::patience`]), the thread takes the
//! process over: it points the link to the local folder, records and
//! shows that, releases the lock and ends the process. The link and the
//! event file change only in [`guarded`] sections, so the two threads never
//! act on them at the same time, and the process stops before it releases
//! the lock once it is taken over.

use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread::{self, ThreadId};
use std::time::Duration;

use crate::adapter::state as adapter;
use crate::app::Ctx;
use crate::error::Error;
use crate::fs::RealFs;
use crate::output;
use crate::paths::Paths;
use crate::patience::{self, Verdict};
use crate::state::State;
use crate::switch;
use crate::sys::RealSys;
use crate::volume::{self, Volume};

/// How often the watcher probes.
pub const EVERY: Duration = Duration::from_secs(5);

/// What a command taken over reports. macOS asks about it in its
/// terminal's name, so dev-cache's own grant tells nothing of a prompt.
#[must_use]
pub fn stopped() -> String {
    format!(
        "the volume stopped answering while this command ran: {}. ~/dev-cache now points to the \
         local folder; run the command again once it answers",
        volume::not_answering(false)
    )
}

#[derive(Debug)]
struct Shared {
    /// Whether this process holds the lock.
    holding: bool,
    /// What a takeover must release before the process ends.
    early_release: Option<(File, Option<crate::lock::HolderRecord>)>,
    /// The volumes this process found ready while it held the lock.
    mounts: Vec<PathBuf>,
    /// Whether this process's switch found that it may reach the volume
    /// while it held the lock; a LaunchAgent run's watcher looks only then.
    may_reach: bool,
    /// The volumes this process moved the link off while it held the lock.
    left: Vec<PathBuf>,
    /// The volumes this process unmounted: a probe of one that ran into the
    /// unmount is no hang.
    unmounted: Vec<PathBuf>,
    /// The process's own first look judges the volume: the watcher waits.
    judging: bool,
    /// The thread that took the process over.
    taker: Option<ThreadId>,
}

/// While it lives, the process's own look judges the volume (see
/// [`Watch::judging`]).
#[derive(Debug)]
pub struct Judging<'a>(&'a Watch);

impl Drop for Judging<'_> {
    fn drop(&mut self) {
        self.0.lock().judging = false;
    }
}

/// What the command's threads and the watcher share.
#[derive(Debug)]
pub struct Watch {
    shared: Mutex<Shared>,
}

/// This process's.
pub static WATCH: Watch = Watch::new();

impl Default for Watch {
    fn default() -> Self {
        Self::new()
    }
}

impl Watch {
    /// Nothing held, nothing reached.
    #[must_use]
    pub const fn new() -> Self {
        Self {
            shared: Mutex::new(Shared {
                holding: false,
                early_release: None,
                mounts: Vec::new(),
                may_reach: false,
                left: Vec::new(),
                unmounted: Vec::new(),
                judging: false,
                taker: None,
            }),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The process took the lock, which a takeover may release early.
    pub(crate) fn hold(&self, early_release: Option<(File, Option<crate::lock::HolderRecord>)>) {
        let mut s = self.lock();
        s.holding = true;
        s.early_release = early_release;
        s.may_reach = false;
    }

    /// The process is about to release the lock. Once another thread took
    /// the process over, this waits for the end of the process instead.
    pub fn release(&self) {
        let mut s = self.lock();
        if overruled(&s) {
            drop(s);
            wait_for_exit();
        }
        s.holding = false;
        s.early_release = None;
        s.mounts.clear();
        s.may_reach = false;
        s.left.clear();
        s.unmounted.clear();
    }

    /// The process's switch found that it may reach the volume: decided
    /// once, until the lock is released.
    pub fn may_reach(&self) {
        let mut s = self.lock();
        if s.holding {
            s.may_reach = true;
        }
    }

    /// The process judges the volume itself, touching nothing of it, until
    /// what this returns is dropped: the watcher looks at none meanwhile.
    pub fn judging(&self) -> Judging<'_> {
        self.lock().judging = true;
        Judging(self)
    }

    /// The process found the volume at `mount` ready.
    pub fn reached(&self, mount: &Path) {
        let mut s = self.lock();
        if s.holding && !s.mounts.iter().any(|m| m == mount) {
            s.mounts.push(mount.to_path_buf());
        }
    }

    /// The process is moving the link off the volume at `mount`. A takeover
    /// then records the volume as left, as one that pointed there: a link
    /// eject or a switch moved first is no sign that the volume owes a
    /// recovery (see [`crate::events::Hang::left_volume`]).
    pub fn leaving(&self, mount: &Path) {
        let mut s = self.lock();
        if s.holding && !s.left.iter().any(|m| m == mount) {
            s.left.push(mount.to_path_buf());
        }
    }

    /// Whether the process moved the link off the volume at `mount`.
    #[must_use]
    pub fn has_left(&self, mount: &Path) -> bool {
        self.lock().left.iter().any(|m| m == mount)
    }

    /// The process unmounted the volume at `mount`: no longer watched, and
    /// a probe that ran into the unmount takes nothing over.
    pub fn unmounted(&self, mount: &Path) {
        let mut s = self.lock();
        s.mounts.retain(|m| m != mount);
        s.unmounted.push(mount.to_path_buf());
    }

    /// The mounts to watch; `None` while the lock is not held or the
    /// process judges the volume itself, and for a
    /// LaunchAgent run (`agent`) until its switch found that it may reach
    /// the volume: without access for the requirement dev-cache has, or
    /// when that cannot be told, the run touches nothing of the volume, and
    /// nor may the watcher. macOS would ask in dev-cache's own name, maybe
    /// with nobody at the Mac. A command run from a terminal is asked about
    /// in the terminal's name.
    pub(crate) fn watched(&self, agent: bool) -> Option<Vec<PathBuf>> {
        let s = self.lock();
        (s.holding && !s.judging && (!agent || s.may_reach)).then(|| s.mounts.clone())
    }

    /// Takes the process over for `mount`, which does not answer, unless
    /// the process no longer holds the lock, is taken over already, or
    /// unmounted that volume itself. Waits for a [`guarded`] section under
    /// way.
    pub fn take_over(&self, mount: &Path) -> bool {
        let mut s = self.lock();
        if !s.holding || s.taker.is_some() || s.unmounted.iter().any(|m| m == mount) {
            return false;
        }
        s.taker = Some(thread::current().id());
        true
    }

    /// Releases the lock of a process taken over. It may not end at once:
    /// a thread blocked by macOS can hold up the end of its process.
    pub fn unlock_early(&self) {
        let early_release = self.lock().early_release.take();
        if let Some((file, record)) = early_release {
            if let Some(record) = record {
                record.remove();
            }
            let _ = file.unlock();
        }
    }

    /// Runs `f` while no takeover can start; `None`, without running it,
    /// once another thread took the process over.
    pub fn try_guarded<T>(&self, f: impl FnOnce() -> T) -> Option<T> {
        let s = self.lock();
        if overruled(&s) {
            return None;
        }
        #[cfg(test)]
        let outer = SECTION.with(|now| now.replace(ENTERED.with(|n| n.get() + 1)));
        #[cfg(test)]
        ENTERED.with(|n| n.set(n.get() + 1));
        let out = f();
        #[cfg(test)]
        SECTION.with(|now| now.set(outer));
        drop(s);
        Some(out)
    }
}

#[cfg(test)]
thread_local! {
    /// The guarded section this thread is in, numbered from 1 in the order
    /// this thread entered them; 0 outside one.
    pub static SECTION: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many guarded sections this thread entered.
    static ENTERED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn overruled(s: &Shared) -> bool {
    s.taker.is_some_and(|t| t != thread::current().id())
}

fn wait_for_exit() -> ! {
    loop {
        thread::park();
    }
}

/// Runs `f`, which changes the link or the event file, while the watcher
/// cannot take the process over. Once it has, waits for the end of the
/// process instead.
pub fn guarded<T>(f: impl FnOnce() -> T) -> T {
    WATCH.try_guarded(f).unwrap_or_else(|| wait_for_exit())
}

/// A volume `watch` has to watch, or the one the link points into, that the
/// link should leave (see [`patience::judge`]). The look ends when there is
/// nothing to watch any more, and not for a cancel: a command cancelled
/// while the volume does not answer may be the one that never ends, and
/// holds the lock until it is taken over.
fn look(ctx: &Ctx<'_>, watch: &Watch, agent: bool) -> Option<Volume> {
    let mut mounts = watch.watched(agent)?;
    let stop = || watch.watched(agent).is_none();
    if let Some(m) = link_mount(ctx)
        && !mounts.contains(&m)
    {
        mounts.push(m);
    }
    mounts
        .into_iter()
        .find_map(|mount| match patience::judge(ctx, &mount, &stop) {
            Verdict::Hung(probe) => Some(Volume::Hung { mount, probe }),
            Verdict::Answers | Verdict::Gone | Verdict::Stopped => None,
        })
}

/// Who is told when the watcher takes the process over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Told {
    /// A LaunchAgent run, or the daily cleaning one started, which ends quietly.
    Agent,
    /// A command in a terminal, told [`stopped`] as an error, as JSON with
    /// `--json`.
    Terminal {
        /// `--json`.
        json: bool,
    },
    /// An `adapter` command: a `result` line, `failed`, as Agent Watch's
    /// contract has it.
    Adapter,
}

/// Starts the watcher. It probes only while the process holds the lock.
/// A command but the LaunchAgent's run reports [`stopped`] and fails.
pub fn start(paths: Paths, sys: RealSys, exe: PathBuf, told: Told) {
    let agent = told == Told::Agent;
    thread::spawn(move || {
        loop {
            thread::sleep(EVERY);
            let ctx = Ctx {
                paths: paths.clone(),
                fs: &RealFs,
                sys: &sys,
                exe: exe.clone(),
            };
            let Some(hung) = look(&ctx, &WATCH, agent) else {
                continue;
            };
            let Volume::Hung { mount, .. } = &hung else {
                continue;
            };
            if !WATCH.take_over(mount) {
                continue;
            }
            let end = End {
                code: i32::from(!agent),
            };
            hand_over(&ctx, hung, asked_by(agent));
            WATCH.unlock_early();
            match told {
                Told::Agent => {}
                Told::Terminal { json } => output::emit_error(&Error::new(stopped()), json),
                Told::Adapter => output::emit_lines(&[crate::adapter::stopped()]),
            }
            drop(end);
        }
    });
}

/// Ends a process taken over, when dropped. Every other thread waits for
/// that end, so it comes also when a step of the takeover panics: then
/// with a failure, and the lock released.
struct End {
    code: i32,
}

impl Drop for End {
    fn drop(&mut self) {
        WATCH.unlock_early();
        std::process::exit(if thread::panicking() { 1 } else { self.code });
    }
}

/// The mount the link points into, if it points to a volume.
fn link_mount(ctx: &Ctx<'_>) -> Option<PathBuf> {
    let target = ctx.fs.read_link(&ctx.paths.link()).ok()?;
    ctx.paths.mount_of(&target)
}

/// In whose name macOS asks about the volume: the LaunchAgent's own for
/// its run (`agent`), else the terminal's.
const fn asked_by(agent: bool) -> switch::By {
    if agent {
        switch::By::Agent
    } else {
        switch::By::Terminal
    }
}

/// What the watcher does once it has taken the process over: the switch a
/// new run would make for the volume that does not answer. `by`: whom macOS
/// asks about this process.
pub fn hand_over(ctx: &Ctx<'_>, hung: Volume, by: switch::By) {
    ctx.log("the volume stopped answering while a command held the lock; leaving it");
    // Told of instead of the disk that does not answer otherwise.
    crate::recovering::taken_over(ctx);
    let state = match State::load(ctx.fs, &ctx.paths) {
        Ok(Some(state)) => state,
        Ok(None) => return,
        Err(e) => {
            ctx.log(&format!("could not leave the volume: {e}"));
            return;
        }
    };
    // The settings may name another volume since this process began. But an
    // `init --volume` that did not save its own yet goes by that.
    let named = match &hung {
        Volume::Hung { mount, .. } => mount
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n != state.volume_name && ctx.paths.is_candidate_mount_name(n)),
        _ => true,
    };
    let renamed = Ctx {
        paths: ctx.paths.clone().with_volume_name(&state.volume_name),
        fs: ctx.fs,
        sys: ctx.sys,
        exe: ctx.exe.clone(),
    };
    let ctx = if named { ctx } else { &renamed };
    let (held, switch_error) = match switch::apply(ctx, &state, hung, Duration::ZERO) {
        Ok(s) => {
            ctx.log(&format!("left the volume: {}", s.lines().join("; ")));
            switch::note(ctx, &s, by);
            (adapter::held_after(ctx, &state, &s), None)
        }
        Err(e) => {
            ctx.log(&format!("could not leave the volume: {e}"));
            (adapter::held_now(ctx, &state), Some(e.message().to_owned()))
        }
    };
    // Also ends the action taken over, which never writes its end.
    adapter::write(
        ctx,
        &adapter::Update {
            held_by: Some(held),
            switch_error,
            ..adapter::Update::default()
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::Sys as _;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::mpsc::RecvTimeoutError;
    use std::time::Instant;

    fn v() -> &'static Path {
        Path::new("/V/a")
    }

    #[test]
    fn a_launchagent_run_is_watched_once_its_switch_may_reach_the_volume() {
        let watch = Watch::new();
        let mount = PathBuf::from("/Volumes/devcache");
        // Not before the lock is held.
        watch.may_reach();
        watch.hold(None);
        watch.reached(&mount);
        // Until its switch found that it may: without access, or when that
        // cannot be told, macOS would ask in dev-cache's own name.
        assert_eq!(watch.watched(true), None);
        // macOS asks a command run from a terminal in the terminal's name.
        assert_eq!(watch.watched(false), Some(vec![mount.clone()]));
        watch.may_reach();
        assert_eq!(watch.watched(true), Some(vec![mount]));
        // Decided for as long as the lock is held.
        watch.release();
        watch.hold(None);
        assert_eq!(watch.watched(true), None);
    }

    #[test]
    fn a_look_asks_nothing_of_access() {
        use crate::testutil::{FakeSys, REQUIREMENT, Steps, TempDir, test_paths};
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        let mount = paths.volumes_dir().join("devcache");
        std::fs::create_dir_all(&mount).unwrap();
        sys.hung.borrow_mut().push(mount.clone());
        // Once the run's switch decided: a binary replaced since, or
        // codesign failing, does not keep the watcher from a volume that
        // does not answer.
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        let record = crate::json::Json::obj([
            ("version", crate::json::Json::Int(1)),
            ("state", crate::json::Json::str("granted")),
            ("requirement", crate::json::Json::str(REQUIREMENT)),
            ("changed_at", crate::json::Json::Int(1)),
        ]);
        std::fs::write(paths.access_file(), record.to_line()).unwrap();
        *sys.designated.borrow_mut() = Err("codesign did not end within 5s".to_owned());
        let watch = Watch::new();
        watch.hold(None);
        watch.reached(&mount);
        assert_eq!(look(&ctx, &watch, true), None, "not decided yet");
        watch.may_reach();
        assert!(matches!(
            look(&ctx, &watch, true),
            Some(Volume::Hung { .. })
        ));
    }

    #[test]
    fn a_look_ends_with_the_lock_and_not_for_a_cancel() {
        use crate::testutil::{FakeSys, OnWait, Steps, TempDir, test_paths};
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        let mount = paths.volumes_dir().join("devcache");
        std::fs::create_dir_all(&mount).unwrap();
        sys.hung.borrow_mut().push(mount.clone());
        let watch = Arc::new(Watch::new());
        watch.hold(None);
        watch.reached(&mount);
        // The command was cancelled and is stuck on the volume all the same.
        sys.cancel_from.set(Some(0));
        assert!(sys.cancelled());
        assert!(matches!(
            look(&ctx, &watch, false),
            Some(Volume::Hung { .. })
        ));

        // The process's own look judges the volume.
        let judging = watch.judging();
        assert_eq!(watch.watched(false), None);
        assert_eq!(look(&ctx, &watch, false), None);
        drop(judging);
        assert_eq!(watch.watched(false), Some(vec![mount]));

        // The command ends while the watcher looks.
        let w = Arc::clone(&watch);
        *sys.waits.on_wait.borrow_mut() = Some(OnWait(Box::new(move |_, waited| {
            if waited > Duration::from_secs(4) {
                w.release();
            }
        })));
        assert_eq!(look(&ctx, &watch, false), None);
    }

    #[test]
    fn a_takeover_waits_for_a_guarded_section_and_shuts_the_others_out() {
        let watch = Arc::new(Watch::new());
        // Not holding the lock: nothing to take over.
        assert!(!watch.take_over(v()));
        watch.hold(None);
        let done = Arc::new(AtomicBool::new(false));
        let (w, d) = (Arc::clone(&watch), Arc::clone(&done));
        let (entered_tx, entered) = std::sync::mpsc::channel();
        let section = thread::spawn(move || {
            w.try_guarded(|| {
                entered_tx.send(()).unwrap();
                thread::sleep(Duration::from_millis(300));
                d.store(true, Ordering::SeqCst);
            })
        });
        entered.recv().unwrap();
        let start = Instant::now();
        assert!(watch.take_over(v()));
        assert!(
            done.load(Ordering::SeqCst),
            "the section ran to its end first"
        );
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(section.join().unwrap(), Some(()));
        assert!(!watch.take_over(v()), "taken over once");
        // The taker goes on; every other thread is shut out.
        assert_eq!(watch.try_guarded(|| 1), Some(1));
        let w = Arc::clone(&watch);
        assert_eq!(
            thread::spawn(move || w.try_guarded(|| 1)).join().unwrap(),
            None
        );
    }

    #[test]
    fn only_a_process_holding_the_lock_is_watched() {
        let watch = Watch::new();
        watch.reached(Path::new("/V/a"));
        assert_eq!(watch.watched(false), None);
        watch.hold(None);
        watch.reached(Path::new("/V/a"));
        watch.reached(Path::new("/V/a"));
        assert_eq!(watch.watched(false), Some(vec![PathBuf::from("/V/a")]));
        watch.release();
        assert_eq!(watch.watched(false), None);
        assert!(!watch.take_over(v()));
    }

    #[test]
    fn a_volume_the_process_unmounted_or_left_is_told_apart() {
        let watch = Watch::new();
        watch.leaving(v());
        assert!(!watch.has_left(v()), "only while the lock is held");
        watch.hold(None);
        watch.reached(v());
        watch.reached(Path::new("/V/b"));
        watch.leaving(v());
        watch.leaving(v());
        assert!(watch.has_left(v()));
        assert!(!watch.has_left(Path::new("/V/b")));
        // A probe that ran into the process's own unmount takes nothing over.
        watch.unmounted(v());
        assert_eq!(watch.watched(false), Some(vec![PathBuf::from("/V/b")]));
        assert!(!watch.take_over(v()));
        assert!(watch.take_over(Path::new("/V/b")));
        let fresh = Watch::new();
        fresh.hold(None);
        fresh.leaving(v());
        fresh.unmounted(v());
        fresh.release();
        fresh.hold(None);
        assert!(!fresh.has_left(v()), "a new holder starts afresh");
        assert!(fresh.take_over(v()));
    }

    /// Runs `f` on its own thread: `Ok` once it returned, a timeout while it
    /// is parked for the end of the process, which it never returns from, a
    /// disconnect when it panicked.
    fn parks(f: impl FnOnce() + Send + 'static) -> Result<(), RecvTimeoutError> {
        let (tx, rx) = std::sync::mpsc::channel();
        thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        rx.recv_timeout(Duration::from_millis(300))
    }

    #[test]
    fn once_taken_over_the_other_threads_wait_for_the_end() {
        let watch: &'static Watch = Box::leak(Box::new(Watch::new()));
        watch.hold(None);
        assert_eq!(
            parks(|| watch.release()),
            Ok(()),
            "not taken over: released"
        );
        watch.hold(None);
        assert!(watch.take_over(v()));
        let parked = Err(RecvTimeoutError::Timeout);
        assert_eq!(parks(|| watch.release()), parked);
        assert_eq!(
            parks(|| {
                watch.try_guarded(|| ()).unwrap_or_else(|| wait_for_exit());
            }),
            parked
        );
        assert_eq!(watch.watched(false), Some(Vec::new()), "still held");
        // The taker itself goes on, and releases.
        watch.release();
        assert_eq!(watch.watched(false), None);
    }

    #[test]
    fn a_process_taken_over_leaves_the_volume() {
        use crate::events::Events;
        use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        let mount = paths.volumes_dir().join("devcache");
        let hung = Volume::Hung {
            mount: mount.clone(),
            probe: sys.hung_probe(),
        };
        // Not set up: nothing to do.
        hand_over(&ctx, hung.clone(), switch::By::Agent);
        assert!(!paths.link().exists());
        State::new("devcache".into()).save(&RealFs, &paths).unwrap();
        std::fs::create_dir_all(Paths::external_target(&mount)).unwrap();
        std::os::unix::fs::symlink(Paths::external_target(&mount), paths.link()).unwrap();
        assert_eq!(link_mount(&ctx), Some(mount));
        // Agent Watch's file, as an eject taken over left it.
        let file = paths.adapter_state_file();
        std::fs::write(
            &file,
            r#"{"held_by": {"reason": "in_use", "since": 1, "list": [{"pid": 7}]},
                "last_action": {"id": "eject", "started_at": 1}}"#,
        )
        .unwrap();
        hand_over(&ctx, hung, switch::By::Agent);
        assert_eq!(
            std::fs::read_link(paths.link()).unwrap(),
            paths.local_target()
        );
        assert_eq!(link_mount(&ctx), None);
        let ev = Events::load(&RealFs, &paths);
        assert!(ev.hang.unwrap().left_volume);
        let doc = crate::json::Json::parse(&std::fs::read_to_string(file).unwrap()).unwrap();
        assert_eq!(doc.get("held_by"), Some(&crate::json::Json::Null));
        let action = doc.get("last_action").unwrap();
        assert_eq!(
            action.get("outcome").and_then(crate::json::Json::as_str),
            Some("failed")
        );
        assert_eq!(sys.notifications.borrow().len(), 1);
        let log = std::fs::read_to_string(paths.log_file()).unwrap();
        assert!(log.contains("while a command held the lock"), "{log}");
    }

    #[test]
    fn a_takeover_tells_of_the_volume_that_hangs_not_of_the_one_named_before() {
        use crate::testutil::{FakeSys, Steps, TempDir, test_paths};
        // An `init --volume` that ended before this process had the lock,
        // one that hangs before it saved its settings, and a new name that
        // macOS could also give to a second volume of the old one.
        for (began, saved, name) in [
            ("before", "new", "new"),
            ("new", "before", "new"),
            ("new", "new 1", "new 1"),
        ] {
            let dir = TempDir::new();
            let paths = test_paths(&dir).with_volume_name(began);
            let sys = FakeSys::new(paths.home(), Steps::none());
            let ctx = Ctx {
                paths: paths.clone(),
                fs: &RealFs,
                sys: &sys,
                exe: PathBuf::from("/a/dev-cache"),
            };
            State::new(saved.into()).save(&RealFs, &paths).unwrap();
            let hung = Volume::Hung {
                mount: paths.volumes_dir().join(name),
                probe: sys.hung_probe(),
            };
            hand_over(&ctx, hung, switch::By::Terminal);
            let shown = sys.notifications.borrow();
            let told = format!("{name} does not answer");
            assert!(shown[0].1.starts_with(&told), "{shown:?}");
        }
    }

    #[test]
    fn only_the_launchagent_s_takeover_reads_its_grant() {
        use crate::events::Events;
        use crate::testutil::{FakeSys, REQUIREMENT, Steps, TempDir, test_paths};
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        let mount = paths.volumes_dir().join("devcache");
        State::new("devcache".into()).save(&RealFs, &paths).unwrap();
        std::fs::create_dir_all(Paths::external_target(&mount)).unwrap();
        let record = crate::json::Json::obj([
            ("version", crate::json::Json::Int(1)),
            ("state", crate::json::Json::str("granted")),
            ("requirement", crate::json::Json::str(REQUIREMENT)),
            ("changed_at", crate::json::Json::Int(1)),
        ]);
        std::fs::write(paths.access_file(), record.to_line()).unwrap();
        let told = |agent: bool| {
            let _ = std::fs::remove_file(paths.link());
            std::os::unix::fs::symlink(Paths::external_target(&mount), paths.link()).unwrap();
            Events::remove(&RealFs, &paths).unwrap();
            let hung = Volume::Hung {
                mount: mount.clone(),
                probe: sys.hung_probe(),
            };
            hand_over(&ctx, hung, asked_by(agent));
            sys.notifications.borrow().last().unwrap().1.clone()
        };
        let agent = told(true);
        assert!(
            agent.starts_with("devcache does not answer: the disk or macOS is not answering"),
            "{agent}"
        );
        // A terminal is asked in its own name: the grant tells nothing.
        let terminal = told(false);
        assert!(terminal.contains("behind other windows"), "{terminal}");
    }

    #[test]
    fn a_takeover_that_cannot_leave_the_volume_says_so() {
        use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mount = paths.volumes_dir().join("devcache");
        State::new("devcache".into()).save(&RealFs, &paths).unwrap();
        std::fs::create_dir_all(Paths::external_target(&mount)).unwrap();
        std::os::unix::fs::symlink(Paths::external_target(&mount), paths.link()).unwrap();
        // Its first step fails.
        let failing = FailFs(Steps::failing_at(0));
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &failing,
            sys: &sys,
            exe: PathBuf::from("/a/dev-cache"),
        };
        let hung = Volume::Hung {
            mount: mount.clone(),
            probe: sys.hung_probe(),
        };
        hand_over(&ctx, hung, switch::By::Agent);
        assert_eq!(link_mount(&ctx), Some(mount), "still there");
        let text = std::fs::read_to_string(paths.adapter_state_file()).unwrap();
        let doc = crate::json::Json::parse(&text).unwrap();
        let line = doc.get("status").and_then(|s| s.get("line"));
        assert_eq!(
            line.and_then(crate::json::Json::as_str),
            Some("Caches: devcache — switch failed")
        );
    }

    #[test]
    fn a_takeover_releases_the_lock_early() {
        let dir = crate::testutil::TempDir::new();
        let path = dir.path().join("lock");
        let file = File::create(&path).unwrap();
        file.lock().unwrap();
        let watch = Watch::new();
        watch.hold(Some((file.try_clone().unwrap(), None)));
        assert!(watch.take_over(v()));
        let other = File::open(&path).unwrap();
        assert!(other.try_lock().is_err());
        watch.unlock_early();
        other.try_lock().unwrap();
    }
}
