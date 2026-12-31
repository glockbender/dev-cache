//! Test helpers: temporary folders and doubles for `Fs` and `Sys` that share
//! one step counter, so a test can fail "the N-th change" across both.

use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result};
use crate::fs::{Fs, RealFs};
use crate::paths::Paths;
use crate::sys::{
    AgentRun, Attachment, CancelMark, CommandLine, Designated, Hold, Holder, Holders, JobInfo,
    Probe, Proc, ProcInfo, Signal, Signature, Sys, Toolchain,
};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A folder removed on drop.
#[derive(Debug)]
pub struct TempDir(PathBuf);

impl TempDir {
    /// A fresh folder under the system temporary folder (real path, no
    /// `/var` → `/private/var` symlink in it).
    pub fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = std::fs::canonicalize(std::env::temp_dir()).unwrap();
        let path = base.join(format!("dev-cache-test-{}-{n}", std::process::id()));
        let _ = RealFs.remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Self(path)
    }

    /// The folder.
    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = RealFs.remove_dir_all(&self.0);
    }
}

/// Paths on `<dir>/home` with volumes in `<dir>/volumes`, both created.
pub fn test_paths(dir: &TempDir) -> Paths {
    let home = dir.path().join("home");
    let volumes = dir.path().join("volumes");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&volumes).unwrap();
    Paths::new(home, volumes, "devcache".to_owned())
}

/// A shared counter of changing steps that can fail one of them.
#[derive(Debug, Default)]
pub struct Steps {
    /// What an injected failure starts with, to make it long.
    pub before: RefCell<String>,
    fail_at: Cell<Option<usize>>,
    count: Cell<usize>,
}

impl Steps {
    /// Never fails.
    pub fn none() -> Rc<Self> {
        Rc::new(Self::default())
    }

    /// Fails the step with zero-based index `n`.
    pub fn failing_at(n: usize) -> Rc<Self> {
        Rc::new(Self {
            before: RefCell::default(),
            fail_at: Cell::new(Some(n)),
            count: Cell::new(0),
        })
    }

    /// Starts counting again from zero, failing step `fail_at`.
    pub fn reset(&self, fail_at: Option<usize>) {
        self.fail_at.set(fail_at);
        self.count.set(0);
    }

    /// Steps taken so far (failed one included).
    pub fn count(&self) -> usize {
        self.count.get()
    }

    fn step(&self, what: &str) -> std::result::Result<(), String> {
        let n = self.count.get();
        self.count.set(n + 1);
        if self.fail_at.get() == Some(n) {
            Err(format!(
                "{}injected failure at step {n}: {what}",
                self.before.borrow()
            ))
        } else {
            Ok(())
        }
    }
}

/// The real file system with failure injection.
#[derive(Debug)]
pub struct FailFs(pub Rc<Steps>);

impl FailFs {
    fn step(&self, what: &str, path: &Path) -> io::Result<()> {
        self.0
            .step(&format!("{what} {}", path.display()))
            .map_err(io::Error::other)
    }
}

impl Fs for FailFs {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.step("mkdir", path)?;
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.step("write", path)?;
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.step("symlink", link)?;
        RealFs.replace_symlink(target, link)
    }
    fn create_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.step("symlink", link)?;
        RealFs.create_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.step("rm", path)?;
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.step("rmdir", path)?;
        RealFs.remove_dir_all(path)
    }
}

/// The real file system without change times, so recovery goes by the
/// mtimes a test sets, as it goes by the change times of files written long
/// ago on a real volume.
#[derive(Debug)]
pub struct MtimeOnly;

impl Fs for MtimeOnly {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn change_time(&self) -> fn(&std::fs::Metadata) -> Option<SystemTime> {
        |_| None
    }
}

/// A temporary folder that looks like a mount point to volume discovery.
pub struct Mounted(pub PathBuf);

impl Fs for Mounted {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        RealFs.symlink_metadata(if path == self.0 {
            Path::new("/dev")
        } else {
            path
        })
    }
}

/// [`Mounted`], for a disk that is pulled: as on a Mac, where the volumes
/// folder is root's, nothing can be made where it was.
pub struct Pulled {
    /// Where it is mounted.
    pub mount: PathBuf,
    /// The file whose next write pulls it.
    pub at_write: RefCell<Option<PathBuf>>,
}

impl Fs for Pulled {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        if path.starts_with(&self.mount) && !self.mount.exists() {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        RealFs.write_atomic(path, data)?;
        if self.at_write.borrow_mut().take_if(|p| p == path).is_some() {
            std::fs::remove_dir_all(&self.mount)?;
        }
        Ok(())
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<std::fs::Metadata> {
        Mounted(self.mount.clone()).symlink_metadata(path)
    }
}

/// A change to [`FakeSys::table`] at one of its reads.
#[derive(Debug, Clone)]
pub enum TableChange {
    /// A process starts.
    Start(ProcInfo),
    /// A process ends on its own.
    End(u32),
    /// `ps` fails from then on, with this message.
    Fails(String),
    /// `ps` works again.
    Works,
}

/// The certificate a [`FakeSys`] program is signed with.
pub const CERT: &str = "0123456789ABCDEF0123456789ABCDEF01234567";

/// The designated requirement of a [`FakeSys`] program: as `make install`
/// signs, with [`CERT`].
pub const REQUIREMENT: &str = "identifier \"io.github.glockbender.dev-cache\" and certificate \
                               leaf = H\"0123456789abcdef0123456789abcdef01234567\"";

/// [`REQUIREMENT`] and [`CERT`], as `designated` gives them.
#[must_use]
pub fn designated() -> Designated {
    Designated {
        requirement: Some(REQUIREMENT.to_owned()),
        certificate: Some(CERT.to_owned()),
    }
}

/// What a [`FakeSys`] does at its first `sleep`.
pub struct OnSleep(pub Box<dyn FnOnce(&FakeSys)>);

impl std::fmt::Debug for OnSleep {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnSleep")
    }
}

type Step = dyn Fn(&FakeSys, Duration);

/// What a [`FakeSys`] does at every step of a probe's wait, given how long
/// it lasted.
pub struct OnWait(pub Box<Step>);

impl std::fmt::Debug for OnWait {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("OnWait")
    }
}

/// How a [`FakeSys`]'s probes wait.
#[derive(Debug, Default)]
pub struct Waits {
    /// When a hung volume answers, counted from its probe's start; `None`
    /// for never.
    pub answers_after: Cell<Option<Duration>>,
    /// Whether the internal disk's probe runs out of time, one answer for
    /// each; the last one stays.
    pub internal_slow: RefCell<Vec<bool>>,
    /// Called at every step.
    pub on_wait: RefCell<Option<OnWait>>,
}

/// A scripted operating system.
#[derive(Debug)]
pub struct FakeSys {
    /// Runs once, at the first `sleep`: what happens while a lock is
    /// awaited.
    pub on_sleep: RefCell<Option<OnSleep>>,
    steps: Rc<Steps>,
    /// Current Spotlight state and writes, for the test volume.
    pub indexing: Cell<bool>,
    pub spotlight_changes: RefCell<Vec<(PathBuf, bool)>>,
    pub on_authorize: RefCell<Option<OnSleep>>,
    /// Volume UUID per mount point.
    pub uuids: RefCell<BTreeMap<PathBuf, String>>,
    /// Go's env file.
    pub go_file: RefCell<BTreeMap<String, String>>,
    /// Values `go env` prints when the env file has none.
    pub go_defaults: BTreeMap<String, String>,
    /// How long telling the time of day takes, really slept.
    pub clock_takes: Cell<Duration>,
    /// `launchctl` environment.
    pub launchctl: RefCell<BTreeMap<String, String>>,
    /// Whether the agent is loaded.
    pub loaded: Cell<bool>,
    /// What launchd says the loaded LaunchAgent runs.
    pub agent_program: RefCell<Option<PathBuf>>,
    /// Processes reported as running.
    pub procs: RefCell<Vec<Proc>>,
    /// How many more `processes_named` calls still see the processes.
    pub procs_for_calls: Cell<usize>,
    /// How many `processes_named` calls see nothing before the processes
    /// start.
    pub procs_start_after: Cell<usize>,
    /// `ps` fails with this message after the given number of calls.
    pub procs_error: RefCell<Option<(usize, String)>>,
    /// Files open for writing: (path, process).
    pub open: RefCell<Vec<(PathBuf, Proc)>>,
    /// Files open with no writing (read, mapped, a working folder).
    pub open_reading: RefCell<Vec<(PathBuf, Proc)>>,
    /// How many more `open_files_under` calls still see the open files.
    pub open_for_calls: Cell<usize>,
    /// Result of `open_files_under` (`lsof` failing to run).
    pub open_error: RefCell<Option<String>>,
    /// How many times `lsof` ran: `open_files_under` and `holders`.
    pub lsof_runs: Cell<usize>,
    /// Runs once, during `verify_volume`.
    pub on_verify: RefCell<Option<OnSleep>>,
    /// Runs at the next `lsof`.
    pub on_lsof: RefCell<Option<OnSleep>>,
    /// Result of `verify_volume`.
    pub verify_error: RefCell<Option<String>>,
    /// Result of `unmount_volume`.
    pub unmount_error: RefCell<Option<String>>,
    /// Mount points unmounted.
    pub unmounted: RefCell<Vec<PathBuf>>,
    /// Mount points unmounted with force.
    pub forced: RefCell<Vec<PathBuf>>,
    /// Running processes, for `process_table`, this one (pid 10) among
    /// them; `signal` ends them.
    pub table: RefCell<Vec<ProcInfo>>,
    /// What `ps` shows with command lines.
    pub commands: RefCell<Vec<CommandLine>>,
    /// Error of `process_table` (`ps` failing to run).
    pub table_error: RefCell<Option<String>>,
    /// Changes to `table` that happen just before its read with this
    /// number (the first read is 1): a process started, or one that ended
    /// on its own.
    pub table_changes: RefCell<Vec<(usize, TableChange)>>,
    /// How many times `process_table` was read.
    pub table_reads: Cell<usize>,
    /// Where `~/dev-cache` pointed at each read of `process_table`.
    pub table_links: RefCell<Vec<Option<PathBuf>>>,
    /// `~/dev-cache`.
    link: PathBuf,
    /// Whether `process_table` fails once a signal was sent.
    pub ps_fails_after_a_signal: Cell<bool>,
    /// Working folders with nothing else open in them: (folder, process).
    pub working: RefCell<Vec<(PathBuf, Proc)>>,
    /// Mapped files: (path, process).
    pub mapped: RefCell<Vec<(PathBuf, Proc)>>,
    /// Working folders, for `holders`.
    pub cwds: RefCell<BTreeMap<u32, PathBuf>>,
    /// The signal a process ends at; `None`: none ends it. A process not
    /// listed ends at the first, as do its children not listed.
    pub ends_at: RefCell<BTreeMap<u32, Option<Signal>>>,
    /// Signals sent.
    pub signals: RefCell<Vec<(u32, Signal)>>,
    /// Makes `signal` fail.
    pub signal_error: RefCell<Option<String>>,
    /// Open files that appear once a signal goes out: a holder that comes
    /// during a stop.
    pub open_after_signal: RefCell<Vec<(PathBuf, Proc)>>,
    /// A cancel comes with the first signal: from then on every look sees
    /// it, looking for builds fails, and `lsof_at_cancel` notes `lsof_runs`.
    pub cancel_at_signal: Cell<bool>,
    /// A file read at each signal, into [`FakeSys::read_at_signal`].
    pub file_at_signal: RefCell<Option<PathBuf>>,
    /// Each signal sent, with what [`FakeSys::file_at_signal`] held then.
    pub read_at_signal: RefCell<Vec<(Signal, Option<String>)>>,
    /// `lsof_runs` when [`FakeSys::cancel_at_signal`] cancelled.
    pub lsof_at_cancel: Cell<Option<usize>>,
    /// Open files that appear right before an eject's unmount.
    pub open_before_unmount: RefCell<Vec<(PathBuf, Proc)>>,
    /// What `start_of` answers for a pid instead of the table: a process
    /// that ended and whose pid another took after the last snapshot.
    pub started_since: RefCell<BTreeMap<u32, Option<i64>>>,
    /// Pids for which `start_of` fails, as a `ps` that does not end would.
    pub start_of_fails: RefCell<Vec<u32>>,
    /// Pids that end right before an eject's unmount, each taken by another
    /// process that works where it did.
    pub reused_before_unmount: RefCell<Vec<u32>>,
    /// A cancel comes during the first listing of holders after the pause
    /// before the unmount: 1 asks for it, 2 arms it.
    pub cancel_in_last_listing: Cell<u8>,
    /// Passes of the daily cleaning started.
    pub cleanings: Cell<usize>,
    /// What `free_bytes` answers; `None`: `df` fails.
    pub free: Cell<Option<u64>>,
    /// This process's id.
    pub own_pid: Cell<u32>,
    /// This process's arguments.
    pub own_args: RefCell<Vec<String>>,
    /// The mark that cancels this process, once named.
    cancel: RefCell<Option<CancelMark>>,
    /// Cancelled from this look on, counted from 1, mark or not.
    pub cancel_from: Cell<Option<usize>>,
    /// How often it was asked whether it was cancelled.
    pub cancel_looks: Cell<usize>,
    /// A `test_pause` point that panics: the process ends there.
    pub panic_at: RefCell<Option<&'static str>>,
    /// The clock; `sleep` advances it.
    pub now: Cell<SystemTime>,
    /// What `program_version` prints per program; a missing one cannot run.
    pub versions: RefCell<BTreeMap<String, String>>,
    /// rustup's toolchains; `None` without rustup.
    pub toolchains: RefCell<Option<Vec<Toolchain>>>,
    /// Result of `rustup_toolchains` (rustup failing).
    pub toolchains_error: RefCell<Option<String>>,
    /// Result of `agent_run`.
    pub agent_run: RefCell<std::result::Result<Option<AgentRun>, String>>,
    /// Result of `signature`.
    pub signature: RefCell<std::result::Result<Signature, String>>,
    /// The programs `designated` was asked about.
    pub designated_of: RefCell<Vec<PathBuf>>,
    /// Result of `designated`.
    pub designated: RefCell<std::result::Result<Designated, String>>,
    /// The property lists of the launchd jobs started, as they were then.
    pub jobs: RefCell<Vec<String>>,
    /// What an access probe job answers when it starts, `(outcome, text)`,
    /// with the token and into the file its arguments name; it ends then.
    /// Without one it keeps running, as when macOS asks.
    pub job_answer: RefCell<Option<(String, String)>>,
    /// What `job_info` gives: `None` while no job is loaded. `job_start`
    /// sets it as `job_answer` says, unless `job_started` or `job_dropped`
    /// says otherwise; `job_stop` clears it.
    pub job: RefCell<Option<JobInfo>>,
    /// What `job_info` gives once a job started, instead.
    pub job_started: RefCell<Option<JobInfo>>,
    /// Makes launchd drop a job once started: `job_info` gives `None`.
    pub job_dropped: Cell<bool>,
    /// How many times `job_info` and `designated` ran: each is a
    /// `launchctl` or `codesign` process on the real system.
    pub access_looks: Cell<u32>,
    /// Makes `job_start` fail; with `job_started`, loading that job all
    /// the same.
    pub job_error: RefCell<Option<String>>,
    /// The labels of the jobs stopped.
    pub jobs_stopped: RefCell<Vec<String>>,
    /// Why removing a launchd job fails, if it does.
    pub job_stop_error: RefCell<Option<String>>,
    /// Result of `attachment`, for every mount; `None` cannot be read. The
    /// default is attached at the start of 1970, before any write a test
    /// makes, so it bounds no recovery window.
    pub attachment: RefCell<Option<Attachment>>,
    /// Mounts whose probe hangs; its pid is 4242.
    pub hung: RefCell<Vec<PathBuf>>,
    /// Whether the last hung probe is still waiting.
    pub probe_still_waiting: Cell<bool>,
    /// How many probes of a volume were started.
    pub probes: Cell<usize>,
    /// How its probes wait.
    pub waits: Waits,
    /// How long every process has run, as `ps` tells.
    pub age: Cell<Option<Duration>>,
    /// Notifications posted: (title, text).
    pub notifications: RefCell<Vec<(String, String)>>,
    /// What `agent_kickstart` returns.
    pub kickstart: Cell<bool>,
    /// How often the agent was kickstarted.
    pub kickstarts: Cell<usize>,
    /// Each `git` run's first argument and time limit.
    pub git_runs: RefCell<Vec<(String, Duration)>>,
    /// Makes the next `git` run fail as one that ran too long.
    pub git_stalls: Cell<bool>,
}

/// This process, as `ps` lists it.
fn own_process() -> ProcInfo {
    ProcInfo {
        pid: 10,
        ppid: 9,
        uid: 501,
        started_at: 1_000_010,
        path: "/usr/local/bin/dev-cache".to_owned(),
    }
}

impl FakeSys {
    /// The probe a hung mount leaves, started now.
    pub fn hung_probe(&self) -> Probe {
        Probe {
            pid: 4242,
            started: crate::events::secs(self.now.get()),
        }
    }

    fn go_defaults(home: &Path) -> BTreeMap<String, String> {
        [
            ("GOCACHE", "Library/Caches/go-build"),
            ("GOMODCACHE", "go/pkg/mod"),
            ("GOPATH", "go"),
        ]
        .map(|(key, dir)| (key.to_owned(), home.join(dir).display().to_string()))
        .into()
    }

    /// A fake with Go defaults under `home`.
    pub fn new(home: &Path, steps: Rc<Steps>) -> Self {
        Self {
            steps,
            indexing: Cell::new(true),
            spotlight_changes: RefCell::default(),
            on_authorize: RefCell::default(),
            uuids: RefCell::default(),
            on_sleep: RefCell::default(),
            go_file: RefCell::default(),
            go_defaults: Self::go_defaults(home),
            clock_takes: Cell::new(Duration::ZERO),
            launchctl: RefCell::default(),
            loaded: Cell::new(false),
            agent_program: RefCell::default(),
            procs: RefCell::default(),
            open: RefCell::default(),
            open_reading: RefCell::default(),
            open_for_calls: Cell::new(usize::MAX),
            open_error: RefCell::default(),
            lsof_runs: Cell::new(0),
            procs_for_calls: Cell::new(usize::MAX),
            procs_start_after: Cell::new(0),
            procs_error: RefCell::default(),
            on_verify: RefCell::default(),
            on_lsof: RefCell::default(),
            verify_error: RefCell::default(),
            unmount_error: RefCell::default(),
            unmounted: RefCell::default(),
            forced: RefCell::default(),
            table: RefCell::new(vec![own_process()]),
            commands: RefCell::default(),
            table_error: RefCell::default(),
            table_changes: RefCell::default(),
            table_reads: Cell::new(0),
            table_links: RefCell::default(),
            link: home.join("dev-cache"),
            ps_fails_after_a_signal: Cell::new(false),
            working: RefCell::default(),
            mapped: RefCell::default(),
            cwds: RefCell::default(),
            ends_at: RefCell::default(),
            signals: RefCell::default(),
            signal_error: RefCell::default(),
            own_pid: Cell::new(10),
            own_args: RefCell::new(vec!["switch".to_owned()]),
            cancel: RefCell::default(),
            cancel_from: Cell::default(),
            cancel_looks: Cell::default(),
            panic_at: RefCell::default(),
            now: Cell::new(SystemTime::UNIX_EPOCH + Duration::from_secs(1_800_000_007)),
            versions: RefCell::default(),
            toolchains: RefCell::default(),
            toolchains_error: RefCell::default(),
            agent_run: RefCell::new(Ok(None)),
            signature: RefCell::new(Ok(Signature::Signed {
                identifier: "io.github.glockbender.dev-cache".to_owned(),
                authority: "dev-cache local signing".to_owned(),
            })),
            designated_of: RefCell::default(),
            designated: RefCell::new(Ok(designated())),
            jobs: RefCell::default(),
            job_answer: RefCell::default(),
            job: RefCell::default(),
            job_started: RefCell::default(),
            job_dropped: Cell::default(),
            access_looks: Cell::default(),
            job_error: RefCell::default(),
            jobs_stopped: RefCell::default(),
            job_stop_error: RefCell::default(),
            attachment: RefCell::new(Some(Attachment {
                boot: "boot-1".to_owned(),
                device: "disk9s1".to_owned(),
                since: 1,
            })),
            hung: RefCell::default(),
            probe_still_waiting: Cell::new(false),
            probes: Cell::new(0),
            waits: Waits::default(),
            age: Cell::new(None),
            notifications: RefCell::default(),
            kickstart: Cell::new(false),
            kickstarts: Cell::new(0),
            git_runs: RefCell::default(),
            git_stalls: Cell::new(false),
            open_after_signal: RefCell::default(),
            cancel_at_signal: Cell::new(false),
            file_at_signal: RefCell::default(),
            read_at_signal: RefCell::default(),
            lsof_at_cancel: Cell::new(None),
            started_since: RefCell::default(),
            start_of_fails: RefCell::default(),
            reused_before_unmount: RefCell::default(),
            cancel_in_last_listing: Cell::new(0),
            open_before_unmount: RefCell::default(),
            cleanings: Cell::new(0),
            free: Cell::new(Some(500 << 30)),
        }
    }

    fn step(&self, what: &str) -> Result<()> {
        self.steps.step(what).map_err(Error::new)
    }

    /// Adds a process of this user to `table`.
    pub fn run_proc(&self, pid: u32, parent: u32, path: &str) {
        self.table.borrow_mut().push(ProcInfo {
            pid,
            ppid: parent,
            uid: 501,
            started_at: 1_000_000 + i64::from(pid),
            path: path.to_owned(),
        });
    }

    /// Ends `pid`, and its children that do not end at a signal of their
    /// own; those that do outlive it, orphaned: launchd (pid 1) becomes
    /// their parent, as the build script `cargo` leaves at SIGINT.
    fn end(&self, pid: u32) {
        let children: Vec<u32> = self
            .table
            .borrow()
            .iter()
            .filter(|p| p.ppid == pid && !self.ends_at.borrow().contains_key(&p.pid))
            .map(|p| p.pid)
            .collect();
        for p in self.table.borrow_mut().iter_mut().filter(|p| p.ppid == pid) {
            p.ppid = 1;
        }
        self.table.borrow_mut().retain(|p| p.pid != pid);
        self.procs.borrow_mut().retain(|p| p.pid != pid);
        self.open.borrow_mut().retain(|(_, p)| p.pid != pid);
        self.open_reading.borrow_mut().retain(|(_, p)| p.pid != pid);
        self.working.borrow_mut().retain(|(_, p)| p.pid != pid);
        self.mapped.borrow_mut().retain(|(_, p)| p.pid != pid);
        for child in children {
            self.end(child);
        }
    }
}

impl Sys for FakeSys {
    fn program_version(&self, program: &str, _dir: &Path) -> Result<String> {
        self.versions
            .borrow()
            .get(program)
            .cloned()
            .ok_or_else(|| Error::new(format!("cannot run {program}: not found")))
    }
    fn rustup_toolchains(&self) -> Result<Option<Vec<Toolchain>>> {
        if let Some(e) = self.toolchains_error.borrow().clone() {
            return Err(Error::new(e));
        }
        Ok(self.toolchains.borrow().clone())
    }
    fn volume_uuid(&self, mount: &Path) -> Result<String> {
        self.uuids
            .borrow()
            .get(mount)
            .cloned()
            .ok_or_else(|| Error::new("no uuid"))
    }
    fn go_env(&self, var: &str) -> Result<String> {
        Ok(self
            .go_file
            .borrow()
            .get(var)
            .or_else(|| self.go_defaults.get(var))
            .cloned()
            .unwrap_or_default())
    }
    fn go_env_file_value(&self, var: &str) -> Result<Option<String>> {
        Ok(self.go_file.borrow().get(var).cloned())
    }
    fn go_env_set(&self, var: &str, value: &str) -> Result<()> {
        self.step(&format!("go env -w {var}"))?;
        self.go_file
            .borrow_mut()
            .insert(var.to_owned(), value.to_owned());
        Ok(())
    }
    fn go_env_unset(&self, var: &str) -> Result<()> {
        self.step(&format!("go env -u {var}"))?;
        self.go_file.borrow_mut().remove(var);
        Ok(())
    }
    fn launchctl_getenv(&self, var: &str) -> Result<Option<String>> {
        Ok(self.launchctl.borrow().get(var).cloned())
    }
    fn launchctl_setenv(&self, var: &str, value: &str) -> Result<()> {
        self.step(&format!("launchctl setenv {var}"))?;
        self.launchctl
            .borrow_mut()
            .insert(var.to_owned(), value.to_owned());
        Ok(())
    }
    fn launchctl_unsetenv(&self, var: &str) -> Result<()> {
        self.step(&format!("launchctl unsetenv {var}"))?;
        self.launchctl.borrow_mut().remove(var);
        Ok(())
    }
    fn git_within(&self, dir: &Path, args: &[&str], limit: Duration) -> Result<String> {
        self.git_runs.borrow_mut().push((args[0].to_owned(), limit));
        if self.git_stalls.take() {
            return Err(Error::new("git did not end within 10s"));
        }
        crate::sys::run_git(dir, args, limit)
    }
    fn agent_load(&self, _plist: &Path) -> Result<()> {
        self.step("agent load")?;
        self.loaded.set(true);
        Ok(())
    }
    fn agent_unload(&self) -> Result<()> {
        self.step("agent unload")?;
        self.loaded.set(false);
        // An unloaded job runs no program.
        self.agent_program.borrow_mut().take();
        Ok(())
    }
    fn agent_loaded(&self) -> Result<bool> {
        Ok(self.loaded.get())
    }
    fn agent_program(&self) -> Option<PathBuf> {
        self.agent_program.borrow().clone()
    }
    fn agent_run(&self) -> Result<Option<AgentRun>> {
        self.agent_run.borrow().clone().map_err(Error::new)
    }
    fn agent_kickstart(&self) -> Result<bool> {
        self.kickstarts.set(self.kickstarts.get() + 1);
        Ok(self.kickstart.get())
    }
    fn signature(&self, _program: &Path) -> Result<Signature> {
        self.signature.borrow().clone().map_err(Error::new)
    }
    fn designated(&self, program: &Path) -> Result<Designated> {
        self.designated_of.borrow_mut().push(program.to_path_buf());
        self.access_looks.set(self.access_looks.get() + 1);
        self.designated.borrow().clone().map_err(Error::new)
    }
    fn job_start(&self, plist: &Path) -> Result<()> {
        if let Some(e) = self.job_error.borrow().clone() {
            // A `launchctl` given up on may have loaded it all the same.
            if let Some(job) = self.job_started.borrow().clone() {
                *self.job.borrow_mut() = Some(job);
            }
            return Err(Error::new(e));
        }
        let text = std::fs::read_to_string(plist).map_err(|e| Error::new(e.to_string()))?;
        let answer = self.job_answer.borrow().clone();
        if let Some((outcome, said)) = &answer {
            // The probe's last two arguments: its result file and token.
            let array = text
                .split_once("<key>ProgramArguments</key>")
                .and_then(|(_, rest)| rest.split_once("</array>"))
                .map_or("", |(array, _)| array);
            let args: Vec<&str> = array
                .split("<string>")
                .filter_map(|a| a.split_once("</string>").map(|(a, _)| a))
                .collect();
            let [.., file, token] = args.as_slice() else {
                return Err(Error::new("the job names no result file"));
            };
            let json = crate::json::Json::obj([
                ("token", crate::json::Json::str(*token)),
                ("outcome", crate::json::Json::str(outcome.as_str())),
                ("text", crate::json::Json::str(said.as_str())),
            ]);
            std::fs::write(file, json.to_pretty()).map_err(|e| Error::new(e.to_string()))?;
        }
        self.jobs.borrow_mut().push(text);
        let started = self
            .job_started
            .borrow()
            .clone()
            .unwrap_or_else(|| JobInfo {
                running: answer.is_none(),
                runs: 1,
                last_exit: if answer.is_some() {
                    "0"
                } else {
                    "(never exited)"
                }
                .to_owned(),
            });
        *self.job.borrow_mut() = (!self.job_dropped.get()).then_some(started);
        Ok(())
    }
    fn job_stop(&self, label: &str) -> Result<()> {
        self.jobs_stopped.borrow_mut().push(label.to_owned());
        if let Some(e) = self.job_stop_error.borrow().clone() {
            return Err(Error::new(e));
        }
        *self.job.borrow_mut() = None;
        Ok(())
    }
    fn job_info(&self, _label: &str) -> Result<Option<JobInfo>> {
        self.access_looks.set(self.access_looks.get() + 1);
        Ok(self.job.borrow().clone())
    }
    fn processes_named(&self, names: &[&str]) -> Result<Vec<Proc>> {
        if let Some((calls, e)) = self.procs_error.borrow_mut().as_mut() {
            if *calls == 0 {
                return Err(Error::new(e.clone()));
            }
            *calls -= 1;
        }
        let before = self.procs_start_after.get();
        if before > 0 {
            self.procs_start_after.set(before - 1);
            return Ok(Vec::new());
        }
        let left = self.procs_for_calls.get();
        if left == 0 {
            return Ok(Vec::new());
        }
        self.procs_for_calls.set(left.saturating_sub(1));
        Ok(self
            .procs
            .borrow()
            .iter()
            .filter(|p| names.contains(&p.name.as_str()))
            .cloned()
            .collect())
    }
    fn open_files_under(
        &self,
        dirs: &[&Path],
        except: &[&Path],
        written: &[&Path],
    ) -> Result<Vec<Proc>> {
        self.lsof_runs.set(self.lsof_runs.get() + 1);
        let hook = self.on_lsof.borrow_mut().take();
        if let Some(OnSleep(hook)) = hook {
            hook(self);
        }
        if let Some(e) = self.open_error.borrow().clone() {
            return Err(Error::new(e));
        }
        let left = self.open_for_calls.get();
        if left == 0 {
            return Ok(Vec::new());
        }
        self.open_for_calls.set(left.saturating_sub(1));
        let under = |p: &Path, list: &[&Path]| list.iter().any(|d| p.starts_with(d));
        let looked = |p: &Path| under(p, dirs) && !under(p, except);
        let recovered = |p: &Path| under(p, written) && !under(p, except);
        let writing = self.open.borrow();
        let reading = self.open_reading.borrow();
        let working = self.working.borrow();
        let mapped = self.mapped.borrow();
        let mut found: Vec<Proc> = writing
            .iter()
            .filter(|(p, _)| looked(p) || recovered(p))
            .chain(reading.iter().filter(|(p, _)| looked(p)))
            .chain(working.iter().filter(|(p, _)| looked(p)))
            .chain(mapped.iter().filter(|(p, _)| looked(p)))
            .map(|(_, p)| p.clone())
            .collect();
        found.dedup();
        Ok(found)
    }
    fn verify_volume(&self, _mount: &Path) -> Result<()> {
        let hook = self.on_verify.borrow_mut().take();
        if let Some(OnSleep(hook)) = hook {
            hook(self);
        }
        self.verify_error
            .borrow()
            .clone()
            .map_or(Ok(()), |e| Err(Error::new(e)))
    }
    fn test_pause(&self, point: &str) {
        if point == "before-unmount" {
            if self.cancel_in_last_listing.get() == 1 {
                self.cancel_in_last_listing.set(2);
            }
            for pid in self.reused_before_unmount.borrow().iter() {
                for p in self.table.borrow_mut().iter_mut().filter(|p| p.pid == *pid) {
                    p.started_at += 1;
                }
            }
            self.open
                .borrow_mut()
                .append(&mut self.open_before_unmount.borrow_mut());
        }
        assert_ne!(
            *self.panic_at.borrow(),
            Some(point),
            "the process ends here"
        );
    }
    fn spotlight_enabled(&self, _mount: &Path) -> Result<bool> {
        Ok(self.indexing.get())
    }
    fn authorize_spotlight(&self) -> Result<()> {
        if let Some(OnSleep(f)) = self.on_authorize.borrow_mut().take() {
            f(self);
        }
        Ok(())
    }
    fn set_spotlight(&self, mount: &Path, enabled: bool) -> Result<()> {
        self.spotlight_changes
            .borrow_mut()
            .push((mount.to_owned(), enabled));
        self.indexing.set(enabled);
        Ok(())
    }
    fn unmount_volume(&self, mount: &Path, force: bool) -> Result<()> {
        self.step("unmount")?;
        if let Some(e) = self.unmount_error.borrow().clone() {
            return Err(Error::new(e));
        }
        self.unmounted.borrow_mut().push(mount.to_path_buf());
        if force {
            self.forced.borrow_mut().push(mount.to_path_buf());
        }
        Ok(())
    }
    fn holders(&self, mount: &Path) -> Result<Holders> {
        self.lsof_runs.set(self.lsof_runs.get() + 1);
        if self.cancel_in_last_listing.get() == 2 {
            self.cancel_in_last_listing.set(0);
            self.cancel_from.set(Some(self.cancel_looks.get() + 1));
        }
        if let Some(e) = self.open_error.borrow().clone() {
            return Err(Error::new(e));
        }
        let mut list: Vec<Holder> = Vec::new();
        // Strongest first: the first path of a process is the one it keeps.
        for (files, hold) in [
            (&self.open, Hold::Write),
            (&self.mapped, Hold::Mapped),
            (&self.open_reading, Hold::Read),
            (&self.working, Hold::Cwd),
        ] {
            for (path, proc) in files.borrow().iter().filter(|(p, _)| p.starts_with(mount)) {
                if !list.iter().any(|h| h.proc.pid == proc.pid) {
                    list.push(Holder {
                        proc: proc.clone(),
                        hold,
                        path: path.clone(),
                    });
                }
            }
        }
        list.sort_by(|a, b| a.proc.cmp(&b.proc));
        Ok(Holders {
            list,
            cwd: self.cwds.borrow().clone(),
        })
    }
    fn process_table(&self) -> Result<Vec<ProcInfo>> {
        let read = self.table_reads.get() + 1;
        self.table_reads.set(read);
        self.table_links
            .borrow_mut()
            .push(std::fs::read_link(&self.link).ok());
        let due: Vec<TableChange> = self
            .table_changes
            .borrow()
            .iter()
            .filter(|(at, _)| *at == read)
            .map(|(_, c)| c.clone())
            .collect();
        for change in due {
            match change {
                TableChange::Start(p) => self.table.borrow_mut().push(p),
                TableChange::End(pid) => self.end(pid),
                TableChange::Fails(why) => *self.table_error.borrow_mut() = Some(why),
                TableChange::Works => *self.table_error.borrow_mut() = None,
            }
        }
        if let Some(e) = self.table_error.borrow().clone() {
            return Err(Error::new(e));
        }
        if self.ps_fails_after_a_signal.get() && !self.signals.borrow().is_empty() {
            return Err(Error::new("ps failed"));
        }
        Ok(self.table.borrow().clone())
    }
    fn command_lines(&self) -> Result<Vec<CommandLine>> {
        self.table_error.borrow().clone().map_or_else(
            || Ok(self.commands.borrow().clone()),
            |e| Err(Error::new(e)),
        )
    }
    fn open_entries(&self, folders: &[&Path]) -> Result<BTreeSet<OsString>> {
        self.lsof_runs.set(self.lsof_runs.get() + 1);
        if let Some(e) = self.open_error.borrow().clone() {
            return Err(Error::new(e));
        }
        let kinds = [&self.open, &self.open_reading, &self.working, &self.mapped];
        Ok(kinds
            .iter()
            .flat_map(|files| files.borrow().clone())
            .filter_map(|(path, _)| {
                let below = folders.iter().find_map(|f| path.strip_prefix(f).ok())?;
                Some(below.components().next()?.as_os_str().to_owned())
            })
            .collect())
    }
    fn signal(&self, pid: u32, signal: Signal) -> Result<()> {
        self.signals.borrow_mut().push((pid, signal));
        if let Some(file) = &*self.file_at_signal.borrow() {
            let text = std::fs::read_to_string(file).ok();
            self.read_at_signal.borrow_mut().push((signal, text));
        }
        if self.cancel_at_signal.get() && self.lsof_at_cancel.get().is_none() {
            self.cancel_from.set(Some(self.cancel_looks.get() + 1));
            self.lsof_at_cancel.set(Some(self.lsof_runs.get()));
            *self.procs_error.borrow_mut() = Some((0, "looked for builds after a cancel".into()));
        }
        self.open
            .borrow_mut()
            .append(&mut self.open_after_signal.borrow_mut());
        if let Some(e) = self.signal_error.borrow().clone() {
            return Err(Error::new(e));
        }
        if !self.table.borrow().iter().any(|p| p.pid == pid) {
            return Err(Error::new("no such process"));
        }
        let ends = self
            .ends_at
            .borrow()
            .get(&pid)
            .copied()
            .unwrap_or(Some(Signal::Int))
            .is_some_and(|at| signal >= at);
        if ends {
            self.end(pid);
        }
        Ok(())
    }
    fn own_pid(&self) -> u32 {
        self.own_pid.get()
    }
    fn attachment(&self, _mount: &Path) -> Result<Attachment> {
        self.attachment
            .borrow()
            .clone()
            .ok_or_else(|| Error::new("diskutil info failed"))
    }
    fn probe_volume(
        &self,
        mount: &Path,
        wait: &mut dyn FnMut(Duration) -> bool,
    ) -> Result<Option<Probe>> {
        self.probes.set(self.probes.get() + 1);
        if !self.hung.borrow().iter().any(|m| m == mount) {
            return Ok(None);
        }
        let probe = self.hung_probe();
        let start = self.now.get();
        let waited = || self.now.get().duration_since(start).unwrap();
        let answered = || {
            self.waits
                .answers_after
                .get()
                .is_some_and(|a| waited() >= a)
        };
        while !answered() {
            if let Some(OnWait(f)) = self.waits.on_wait.borrow().as_ref() {
                f(self, waited());
            }
            if !wait(waited()) {
                // As the real one: `wait` may have taken seconds.
                return Ok((!answered()).then_some(probe));
            }
            self.now.set(self.now.get() + Duration::from_millis(100));
        }
        Ok(None)
    }
    fn probe_internal(&self, _file: &Path, timeout: Duration) -> Result<bool> {
        let slow = match &mut *self.waits.internal_slow.borrow_mut() {
            all if all.len() > 1 => all.remove(0),
            all => all.first().is_some_and(|s| *s),
        };
        if slow {
            self.now.set(self.now.get() + timeout);
        }
        Ok(!slow)
    }
    fn probe_waiting(&self, probe: Probe) -> bool {
        probe.pid == 4242 && self.probe_still_waiting.get()
    }
    fn process_age(&self, _pid: u32) -> Option<Duration> {
        self.age.get()
    }
    fn local_clock_within(&self, secs: i64, limit: Duration) -> Option<String> {
        let takes = self.clock_takes.get();
        std::thread::sleep(takes.min(limit));
        if takes > limit {
            return None;
        }
        // UTC stands for the Mac's own zone.
        let day = secs.rem_euclid(86_400);
        Some(format!(
            "{:02}:{:02}:{:02}",
            day / 3600,
            day % 3600 / 60,
            day % 60
        ))
    }
    fn start_of(&self, pid: u32) -> Result<Option<i64>> {
        if self.start_of_fails.borrow().contains(&pid) {
            return Err(Error::new("ps -p did not end within 10s"));
        }
        if let Some(since) = self.started_since.borrow().get(&pid) {
            return Ok(*since);
        }
        Ok(self
            .table
            .borrow()
            .iter()
            .find(|p| p.pid == pid)
            .map(|p| p.started_at))
    }
    fn own_args(&self) -> Vec<String> {
        self.own_args.borrow().clone()
    }
    fn cancel_on(&self, mark: PathBuf) {
        self.cancel.replace(Some(CancelMark::new(mark)));
    }
    fn cancelled(&self) -> bool {
        self.cancel_looks.set(self.cancel_looks.get() + 1);
        if self
            .cancel_from
            .get()
            .is_some_and(|n| self.cancel_looks.get() >= n)
        {
            return true;
        }
        self.cancel.borrow().as_ref().is_some_and(CancelMark::seen)
    }
    fn start_cleaning(&self) -> Result<()> {
        self.cleanings.set(self.cleanings.get() + 1);
        Ok(())
    }
    fn free_bytes(&self, _path: &Path) -> Result<u64> {
        self.free.get().ok_or_else(|| Error::new("df failed"))
    }
    fn notify(&self, title: &str, text: &str) -> Result<()> {
        self.notifications
            .borrow_mut()
            .push((title.to_owned(), text.to_owned()));
        Ok(())
    }
    fn now(&self) -> SystemTime {
        self.now.get()
    }
    fn sleep(&self, d: Duration) {
        self.now.set(self.now.get() + d);
        let hook = self.on_sleep.borrow_mut().take();
        if let Some(OnSleep(hook)) = hook {
            hook(self);
        }
    }
}
