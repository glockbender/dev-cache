//! External commands (`go`, `launchctl`, `diskutil`, `lsof`, `ps`) behind a
//! trait so tests can replace them and inject failures.
//!
//! With `DEV_CACHE_SANDBOX=<dir>` the real implementation keeps every
//! login-session effect (`launchctl` environment and agents) and the process
//! probe inside `<dir>`, so host integration tests never reach the real
//! session. Volume commands stay real: tests use their own disk images.

use std::collections::{BTreeMap, BTreeSet};
use std::ffi::OsString;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::os::unix::fs::MetadataExt as _;
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::error::{Error, Result};
use crate::paths::AGENT_LABEL;
use crate::patience::Patience;

/// Environment variable that turns on the sandbox (tests only).
pub const SANDBOX_ENV: &str = "DEV_CACHE_SANDBOX";

/// The hidden subcommand a volume probe runs as (see [`Sys::probe_volume`]).
pub const PROBE_ARG: &str = "__probe-volume";

/// The hidden subcommand a probe of the internal disk runs as (see
/// [`Sys::probe_internal`]).
pub const INTERNAL_PROBE_ARG: &str = "__probe-internal";

/// A file in the sandbox folder that makes every volume probe hang, as one
/// does while macOS waits for an answer to a disk access prompt.
pub const HANG_SWITCH: &str = "volume-hangs";

/// A file in the sandbox folder that makes every probe hang, the internal
/// disk's too, as on a Mac that is slow as a whole.
pub const SLOW_SWITCH: &str = "mac-is-slow";

/// A file in the sandbox folder with other limits than
/// [`Patience::default`]: `<answers> <looks>`.
const PATIENCE_FILE: &str = "patience";

/// How long a disk has to answer a probe before it counts as silent.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(3);

/// How long a system-wide `lsof` may run. It takes a fraction of a second,
/// but a volume that stopped answering can block it, and `status` and
/// `doctor` run it without the hang watcher.
pub const LSOF_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `codesign` may take to read dev-cache's own signature.
///
/// It takes about 17 ms; a switch runs it under the lock, and the hang
/// watcher on the only thread that leaves a volume that does not answer.
pub const CODESIGN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long `launchctl bootout` of a job may take.
const JOB_STOP_TIMEOUT: Duration = Duration::from_secs(15);

/// How long `launchctl` may take to look up, load or start a job, or to
/// read or set a variable, and `id` to tell the user id. They take a
/// fraction of a second; several run under the lock.
pub const LAUNCHCTL_TIMEOUT: Duration = Duration::from_secs(10);

/// The longest a `git` run may take: it only reads a repository's own
/// records, which takes milliseconds.
///
/// The LaunchAgent's sweep runs it under the lock, which a switch after a
/// detach waits for, and tries again a minute later.
pub const GIT_TIMEOUT: Duration = Duration::from_secs(10);

/// [`GIT_TIMEOUT`] for the `git` runs of `swiftpm add`, `link` and
/// `remove` that find the repository: without them `add` and `link` fail,
/// and at a load of 50 on 14 cores one ran past 10 s.
pub const GIT_COMMAND_TIMEOUT: Duration = Duration::from_secs(30);

/// How long `ps` may take to list processes or tell one's age. It takes a
/// fraction of a second, even at a high load; it runs under the lock and
/// on the hang watcher's thread.
pub const PS_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `launchctl bootout` of the LaunchAgent may take: past launchd's
/// 20 s before it kills a process that does not end.
const AGENT_STOP_TIMEOUT: Duration = Duration::from_secs(30);

/// The hidden subcommand that shows a notification (see [`Sys::notify`]).
pub const NOTIFY_ARG: &str = "__notify";

/// The hidden command the LaunchAgent's run starts for a pass of the daily
/// cleaning (see [`Sys::start_cleaning`]).
pub const CLEAN_ARG: &str = "__clean";

/// How long a notification may take to post before it is given up.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);

/// How long `date` gets to tell the time of day: a line of `status`
/// waits for it.
const CLOCK_TIMEOUT: Duration = Duration::from_secs(2);

/// A volume probe that did not answer in time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Probe {
    /// Its process.
    pub pid: u32,
    /// When it started, in seconds since 1970: with the pid, it tells this
    /// probe from a later process that got the same pid.
    pub started: i64,
}

/// Seconds since 1970 of `t`.
fn epoch_secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Waits up to `timeout` for `child` to exit; returns whether it did.
fn wait_up_to(child: &mut std::process::Child, timeout: Duration) -> bool {
    let start = Instant::now();
    loop {
        if matches!(child.try_wait(), Ok(Some(_))) {
            return true;
        }
        if start.elapsed() >= timeout {
            return false;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// Starts this program as the hidden subcommand `arg` on `path`.
fn spawn_probe(arg: &str, path: &Path) -> Result<std::process::Child> {
    let exe = std::env::current_exe().map_err(|e| {
        Error::new(format!(
            "cannot find this program to probe {}: {e}",
            path.display()
        ))
    })?;
    Command::new(exe)
        .arg(arg)
        .arg(path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| Error::new(format!("cannot probe {}: {e}", path.display())))
}

/// Kills a probe. It is reaped when it dies now; one blocked by macOS stays
/// until the prompt is answered, and `probe_waiting` finds it.
fn give_up(child: &mut std::process::Child) {
    let _ = child.kill();
    wait_up_to(child, Duration::from_millis(500));
}

/// What a notifier child does (see [`Sys::notify`]): shows the notification
/// with `osascript`, which gets 10 s.
pub fn show_notification(title: &str, text: &str) {
    // The text goes in as arguments, never into the script, since process
    // names are part of it.
    let child = Command::new("/usr/bin/osascript")
        .args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 2 of argv) with title (item 1 of argv)",
            "-e",
            "end run",
            title,
            text,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    if let Ok(mut child) = child
        && !wait_up_to(&mut child, NOTIFY_TIMEOUT)
    {
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// A process that blocks a switch or an eject.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Proc {
    /// Process id.
    pub pid: u32,
    /// Command name.
    pub name: String,
}

/// How a process holds files on a volume; a later kind is the stronger.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Hold {
    /// Only its working folder.
    Cwd,
    /// A file open for reading, or an entry of a kind not known here: a
    /// forced unmount would make its next access fail.
    Read,
    /// A file mapped into memory, the program itself among them: a forced
    /// unmount would crash it (SIGBUS) at its next access.
    Mapped,
    /// A file open for writing.
    Write,
}

/// A process with something on a volume, and the strongest way it holds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// The process.
    pub proc: Proc,
    /// How it holds the volume.
    pub hold: Hold,
    /// The first file held that way.
    pub path: PathBuf,
}

/// What holds a volume, from one `lsof` run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Holders {
    /// The processes with something on it.
    pub list: Vec<Holder>,
    /// The working folder of every process `lsof` listed.
    pub cwd: BTreeMap<u32, PathBuf>,
}

/// One running process, as `ps` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcInfo {
    /// Process id.
    pub pid: u32,
    /// Its parent's.
    pub ppid: u32,
    /// Its user's.
    pub uid: u32,
    /// When it started, in seconds since 1970: with the pid, it tells this
    /// process from a later one that got the same pid.
    pub started_at: i64,
    /// Its program, a full path when `ps` knows one.
    pub path: String,
}

impl ProcInfo {
    /// The program's file name.
    #[must_use]
    pub fn name(&self) -> &str {
        Path::new(&self.path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&self.path)
    }
}

/// One running process with its command line, as `ps` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandLine {
    /// Process id.
    pub pid: u32,
    /// Its parent's.
    pub ppid: u32,
    /// When it started, in seconds since 1970.
    pub started_at: i64,
    /// The program's file name, cut at 16 bytes.
    pub name: String,
    /// The program and its arguments, separated by spaces.
    pub line: String,
}

/// A signal `eject --force` sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Signal {
    /// What Ctrl-C sends: a build stops cleanly.
    Int,
    /// A request to end.
    Term,
    /// The end, which cannot be caught.
    Kill,
}

impl Signal {
    /// The name `kill -s` takes.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Int => "INT",
            Self::Term => "TERM",
            Self::Kill => "KILL",
        }
    }
}

/// One attachment of a disk.
///
/// It tells one attachment from the next time the same disk is attached at
/// the same place: the volume UUID, the device name and the device number
/// all come back the same; the device node does not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Attachment {
    /// The boot session (`kern.bootsessionuuid`): a restart attaches every
    /// disk anew.
    pub boot: String,
    /// The volume's device, such as `disk5s1`.
    pub device: String,
    /// When devfs made the device node, in whole seconds since 1970: when the
    /// disk was attached. Unmounting and mounting again, which `diskutil
    /// verifyVolume` does, keeps the node; detaching removes it.
    pub since: u64,
}

impl Attachment {
    /// The id the dirty flag records: `<boot>/<device>/<since>`.
    #[must_use]
    pub fn id(&self) -> String {
        format!("{}/{}/{}", self.boot, self.device, self.since)
    }

    /// When the disk was attached; `None` past what `SystemTime` holds.
    #[must_use]
    pub fn time(&self) -> Option<SystemTime> {
        UNIX_EPOCH.checked_add(Duration::from_secs(self.since))
    }
}

/// A toolchain rustup has installed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Toolchain {
    /// Its name, such as `1.90.0-aarch64-apple-darwin`.
    pub name: String,
    /// Its folder; the programs are in `bin`.
    pub dir: PathBuf,
    /// Whether it is rustup's default.
    pub default: bool,
}

/// How a program is signed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Signature {
    /// Not signed at all.
    Unsigned,
    /// Signed ad hoc, as the linker and `cargo install` leave a build. macOS
    /// knows such a program only by its hash, so each build is a new one.
    AdHoc,
    /// Signed with a certificate.
    Signed {
        /// The identifier it was signed with.
        identifier: String,
        /// The certificate's name: the first `Authority` line.
        authority: String,
    },
}

/// What macOS keeps its answers about a program for: its designated
/// requirement, as `codesign -d -r-` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Designated {
    /// The requirement's text; `None` for a program not signed at all. An
    /// ad-hoc signature's is the binary's hash, `cdhash H"…"`.
    pub requirement: Option<String>,
    /// The SHA-1 of the certificate it names (`certificate leaf = H"…"`),
    /// in capitals; `None` when it names none: signed ad hoc, by Apple, or
    /// with a Developer ID, whose requirement names the team.
    pub certificate: Option<String>,
}

/// A launchd job as `launchctl print` shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JobInfo {
    /// Its process runs.
    pub running: bool,
    /// How many times launchd started it.
    pub runs: u32,
    /// How its last process ended, as launchd says it: an exit code, or
    /// `signal …`; `(never exited)` or empty while none did.
    pub last_exit: String,
}

impl JobInfo {
    /// Whether a process of it ended and none runs now. launchd shows a
    /// job it is starting neither running nor with an exit code.
    #[must_use]
    pub fn ended(&self) -> bool {
        let code = self.last_exit.split(':').next().unwrap_or_default().trim();
        !self.running && (code.parse::<i64>().is_ok() || self.last_exit.starts_with("signal "))
    }
}

/// The LaunchAgent's process while launchd runs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AgentRun {
    /// Process id.
    pub pid: u32,
    /// How long it has run.
    pub elapsed: Duration,
}

/// What kind of build a version is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pre {
    /// A release.
    Release,
    /// A beta, such as `1.91.0-beta.3`.
    Beta,
    /// A nightly or any other pre-release, such as `1.91.0-nightly` or
    /// `1.91.0-dev`.
    Other,
}

/// A program's version: major, minor and what kind of build it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Version {
    /// Major version.
    pub major: u32,
    /// Minor version.
    pub minor: u32,
    /// Whether, and how, it is a pre-release.
    pub pre: Pre,
}

impl Version {
    /// Whether this is release `min` (major, minor) or later; `None` when
    /// that cannot be told. A beta of `min` is: a release's beta branches
    /// once what the release brings is in. A nightly or other build of `min`
    /// itself may predate it, as `build.build-dir` became stable during the
    /// 1.91 nightlies, and its version does not say.
    #[must_use]
    pub fn meets(self, min: (u32, u32)) -> Option<bool> {
        let v = (self.major, self.minor);
        if v != min {
            return Some(v > min);
        }
        match self.pre {
            Pre::Release | Pre::Beta => Some(true),
            Pre::Other => None,
        }
    }
}

/// Everything the tool asks of the operating system.
pub trait Sys {
    /// The APFS volume UUID of the volume mounted at `mount`.
    ///
    /// # Errors
    /// When `diskutil` fails or prints no UUID.
    fn volume_uuid(&self, mount: &Path) -> Result<String>;

    /// The first line `<program> --version` prints, run in `dir` so that a
    /// toolchain file in the current folder does not choose the version.
    ///
    /// # Errors
    /// When the program is missing or fails.
    fn program_version(&self, program: &str, dir: &Path) -> Result<String>;

    /// The toolchains rustup has installed (`rustup toolchain list -v`);
    /// `None` when rustup is not installed.
    ///
    /// # Errors
    /// When rustup fails.
    fn rustup_toolchains(&self) -> Result<Option<Vec<Toolchain>>>;

    /// `go env <var>`: the value Go uses.
    ///
    /// # Errors
    /// When `go` is missing or fails.
    fn go_env(&self, var: &str) -> Result<String>;

    /// The value of `var` in Go's env file (`go env GOENV`); `None` when
    /// unset there, even though `go env <var>` then prints a default.
    ///
    /// # Errors
    /// When `go` fails, Go's env file is turned off, or it cannot be read.
    fn go_env_file_value(&self, var: &str) -> Result<Option<String>>;

    /// `go env -w <var>=<value>`.
    ///
    /// # Errors
    /// When `go` fails.
    fn go_env_set(&self, var: &str, value: &str) -> Result<()>;

    /// `go env -u <var>`.
    ///
    /// # Errors
    /// When `go` fails.
    fn go_env_unset(&self, var: &str) -> Result<()>;

    /// `launchctl getenv`; `None` when unset.
    ///
    /// # Errors
    /// When `launchctl` fails.
    fn launchctl_getenv(&self, var: &str) -> Result<Option<String>>;

    /// `launchctl setenv`.
    ///
    /// # Errors
    /// When `launchctl` fails.
    fn launchctl_setenv(&self, var: &str, value: &str) -> Result<()>;

    /// `launchctl unsetenv`.
    ///
    /// # Errors
    /// When `launchctl` fails.
    fn launchctl_unsetenv(&self, var: &str) -> Result<()>;

    /// Loads the LaunchAgent into the login session.
    ///
    /// # Errors
    /// When `launchctl bootstrap` fails.
    fn agent_load(&self, plist: &Path) -> Result<()>;

    /// Unloads the LaunchAgent; succeeds when it is not loaded.
    ///
    /// # Errors
    /// When `launchctl bootout` fails for another reason.
    fn agent_unload(&self) -> Result<()>;

    /// Whether the LaunchAgent is loaded.
    ///
    /// # Errors
    /// When `launchctl` cannot be run.
    fn agent_loaded(&self) -> Result<bool>;

    /// The program named by the loaded LaunchAgent, when launchd can tell.
    fn agent_program(&self) -> Option<PathBuf>;

    /// The LaunchAgent's process and how long it has run; `None` when it is
    /// not running or not loaded.
    ///
    /// # Errors
    /// When `launchctl` or `ps` cannot be run or prints what cannot be read.
    fn agent_run(&self) -> Result<Option<AgentRun>>;

    /// Requests a run, including from an already running listener. Returns
    /// `false` in a sandbox or when launchd did not accept the kickstart.
    ///
    /// # Errors
    /// When `launchctl` cannot be run or the request cannot be written.
    fn agent_kickstart(&self) -> Result<bool>;

    /// How `program` is signed (`codesign -dvv`).
    ///
    /// # Errors
    /// When `codesign` cannot be run or cannot read the program.
    fn signature(&self, program: &Path) -> Result<Signature>;

    /// The designated requirement of `program` (`codesign -d -r-`), which
    /// gets [`CODESIGN_TIMEOUT`].
    ///
    /// # Errors
    /// When `codesign` cannot be run, cannot read the program, or does not
    /// end in time.
    fn designated(&self, program: &Path) -> Result<Designated>;

    /// Loads the launchd job in `plist` into the login session; it starts
    /// at once.
    ///
    /// # Errors
    /// When `launchctl bootstrap` fails, and always in a sandbox.
    fn job_start(&self, plist: &Path) -> Result<()>;

    /// Removes the launchd job `label`, ending its process; succeeds when it
    /// is not loaded, and does nothing in a sandbox.
    ///
    /// # Errors
    /// When `launchctl bootout` fails for another reason or does not end.
    fn job_stop(&self, label: &str) -> Result<()>;

    /// The launchd job `label`; `None` when it is not loaded, and always in
    /// a sandbox.
    ///
    /// # Errors
    /// When `launchctl` cannot be run.
    fn job_info(&self, label: &str) -> Result<Option<JobInfo>>;

    /// Running processes whose command name is one of `names`.
    ///
    /// # Errors
    /// When `ps` fails.
    fn processes_named(&self, names: &[&str]) -> Result<Vec<Proc>>;

    /// The standard output of `git -C <dir> <args>`, run within
    /// [`GIT_TIMEOUT`]. Only commands that read a repository are run, so
    /// the tests' doubles run the real one.
    ///
    /// # Errors
    /// When git cannot run, fails or runs too long.
    fn git(&self, dir: &Path, args: &[&str]) -> Result<String> {
        self.git_within(dir, args, GIT_TIMEOUT)
    }

    /// [`Sys::git`], run within `limit`.
    ///
    /// # Errors
    /// When git cannot run, fails or runs too long.
    fn git_within(&self, dir: &Path, args: &[&str], limit: Duration) -> Result<String> {
        run_git(dir, args, limit)
    }

    /// Processes with a file open under any of `dirs`, or open for writing
    /// under any of `written`, from one `lsof` run; files under any of
    /// `except` do not count.
    ///
    /// Under `written` a working folder, a mapped file or a file open only
    /// for reading does not count.
    ///
    /// # Errors
    /// When `lsof` fails.
    fn open_files_under(
        &self,
        dirs: &[&Path],
        except: &[&Path],
        written: &[&Path],
    ) -> Result<Vec<Proc>>;

    /// `diskutil verifyVolume`.
    ///
    /// # Errors
    /// When verification fails; the message carries `diskutil`'s output.
    fn verify_volume(&self, mount: &Path) -> Result<()>;

    /// Whether macOS indexes the volume, not any one folder on it.
    ///
    /// # Errors
    /// If `mdutil` fails or the state is unknown.
    fn spotlight_enabled(&self, mount: &Path) -> Result<bool>;

    /// Let sudo ask for credentials in the terminal before taking the lock.
    ///
    /// # Errors
    /// When sudo cannot authorize the change.
    fn authorize_spotlight(&self) -> Result<()>;

    /// Set indexing on a verified mount without waiting for a password.
    ///
    /// # Errors
    /// When sudo or mdutil refuses or times out.
    fn set_spotlight(&self, mount: &Path, enabled: bool) -> Result<()>;

    /// `diskutil unmount` of one volume (never the whole disk); `force`
    /// unmounts it even with processes working in it.
    ///
    /// # Errors
    /// When `diskutil` refuses.
    fn unmount_volume(&self, mount: &Path, force: bool) -> Result<()>;

    /// What holds `mount`, and every process's working folder, from one
    /// `lsof` run.
    ///
    /// # Errors
    /// When `lsof` fails.
    fn holders(&self, mount: &Path) -> Result<Holders>;

    /// Every running process, from one `ps` run.
    ///
    /// # Errors
    /// When `ps` fails.
    fn process_table(&self) -> Result<Vec<ProcInfo>>;

    /// Every running process with its command line, from one `ps` run.
    ///
    /// # Errors
    /// When `ps` fails.
    fn command_lines(&self) -> Result<Vec<CommandLine>>;

    /// The names directly under any of `folders` that something is open at
    /// or below, a working folder or a mapped file included, from one
    /// `lsof` run.
    ///
    /// # Errors
    /// When `lsof` fails.
    fn open_entries(&self, folders: &[&Path]) -> Result<BTreeSet<OsString>>;

    /// Sends `signal` to the process `pid`. In a sandbox it is only
    /// recorded, in the file `signals`.
    ///
    /// # Errors
    /// When `kill` fails (the process ended, say).
    fn signal(&self, pid: u32, signal: Signal) -> Result<()>;

    /// This process's id.
    fn own_pid(&self) -> u32 {
        std::process::id()
    }

    /// When process `pid` started, in whole seconds since 1970, as `ps`
    /// gives it (`lstart`), the same as [`ProcInfo::started_at`]; `None`
    /// when it is gone or `ps` cannot tell.
    fn started_at(&self, pid: u32) -> Option<i64> {
        self.start_of(pid).ok().flatten()
    }

    /// [`Sys::started_at`], telling a process that is gone (`None`) from
    /// a `ps` that failed.
    ///
    /// # Errors
    /// When `ps` cannot run, does not end in time or prints no start.
    fn start_of(&self, pid: u32) -> Result<Option<i64>>;

    /// This process's arguments after the program's name: `agent` for the
    /// LaunchAgent, `adapter run eject …` for Agent Watch.
    fn own_args(&self) -> Vec<String> {
        std::env::args().skip(1).collect()
    }

    /// Makes [`Sys::cancelled`] look for `mark`, which `adapter cancel`
    /// leaves for this process. Only a command Agent Watch may cancel calls
    /// it: for any other, nothing is ever cancelled.
    fn cancel_on(&self, _mark: PathBuf) {}

    /// Whether `adapter cancel` asked this process to stop. A wait that may
    /// take long ends then, as at its deadline, and nothing more is
    /// stopped or started.
    fn cancelled(&self) -> bool {
        false
    }

    /// Which attachment of its disk the volume mounted at `mount` is.
    ///
    /// # Errors
    /// When `diskutil`, the device node or `sysctl` cannot be read.
    fn attachment(&self, mount: &Path) -> Result<Attachment>;

    /// Reads the marker and looks at the `dev-cache` folder of `mount` in
    /// a child process, which a volume that does not answer can hold up
    /// without holding up this one. While the child runs, `wait` is asked,
    /// with how long it has run, whether to go on waiting; `Some` when it
    /// was given up (killed, though one blocked by macOS may live on).
    ///
    /// # Errors
    /// When the child cannot be started.
    fn probe_volume(
        &self,
        mount: &Path,
        wait: &mut dyn FnMut(Duration) -> bool,
    ) -> Result<Option<Probe>>;

    /// Whether `file`, on the internal disk, is read within `timeout` in a
    /// child process started as [`Self::probe_volume`]'s is.
    ///
    /// # Errors
    /// When the child cannot be started.
    fn probe_internal(&self, file: &Path, timeout: Duration) -> Result<bool>;

    /// How long a silent volume is given.
    fn patience(&self) -> Patience {
        Patience::default()
    }

    /// How long an entry of `go-tmp` must be unchanged to be cleared.
    fn go_tmp_idle(&self) -> Duration {
        crate::gotmp::IDLE
    }

    /// Whether `probe` is still running and waiting for an answer.
    fn probe_waiting(&self, probe: Probe) -> bool;

    /// How long process `pid` has run; `None` when it is gone or `ps`
    /// cannot tell.
    fn process_age(&self, pid: u32) -> Option<Duration>;

    /// `secs` seconds since 1970 as the time of day on this Mac's clock,
    /// `HH:MM:SS`; `None` when it cannot be told.
    fn local_clock(&self, secs: i64) -> Option<String> {
        self.local_clock_within(secs, CLOCK_TIMEOUT)
    }

    /// [`Self::local_clock`], given up after `limit`.
    fn local_clock_within(&self, secs: i64, limit: Duration) -> Option<String>;

    /// Starts a pass of the daily cleaning as a process of its own, which
    /// outlives this one.
    ///
    /// # Errors
    /// When it cannot be started.
    fn start_cleaning(&self) -> Result<()>;

    /// Bytes free to this user on the disk `path` is on (`df`).
    ///
    /// # Errors
    /// When `df` fails or prints what cannot be read.
    fn free_bytes(&self, path: &Path) -> Result<u64>;

    /// Shows a macOS notification and does not wait for it.
    ///
    /// # Errors
    /// When it cannot be posted.
    fn notify(&self, title: &str, text: &str) -> Result<()>;

    /// Waits at the named point of a run when a test asks for it: the tests
    /// make the volume stop answering in the middle of a run that way.
    fn test_pause(&self, _point: &str) {}

    /// The current time.
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    /// Sleeps; tests make it instant.
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// The real operating system, optionally sandboxed.
#[derive(Debug, Clone, Default)]
pub struct RealSys {
    sandbox: Option<PathBuf>,
    /// Another `lsof`, for tests.
    lsof: Option<PathBuf>,
    /// Another `codesign`, for tests.
    codesign: Option<PathBuf>,
    /// Another `launchctl`, for tests.
    launchctl: Option<PathBuf>,
    /// Another `ps`, for tests.
    ps: Option<PathBuf>,
    /// Another time limit for them than [`LSOF_TIMEOUT`],
    /// [`CODESIGN_TIMEOUT`], [`LAUNCHCTL_TIMEOUT`] and [`PS_TIMEOUT`], for
    /// tests.
    timeout: Option<Duration>,
    /// The mark that cancels this process, once named.
    cancel: std::sync::OnceLock<std::sync::Arc<CancelMark>>,
}

#[derive(Debug)]
pub(crate) struct CancelMark {
    path: PathBuf,
    seen: std::sync::atomic::AtomicBool,
}

impl CancelMark {
    pub(crate) const fn new(path: PathBuf) -> Self {
        Self {
            path,
            seen: std::sync::atomic::AtomicBool::new(false),
        }
    }

    pub(crate) fn seen(&self) -> bool {
        use std::sync::atomic::Ordering::Relaxed;
        if self.seen.load(Relaxed) {
            return true;
        }
        if self.path.symlink_metadata().is_ok() {
            self.seen.store(true, Relaxed);
        }
        self.seen.load(Relaxed)
    }
}

impl RealSys {
    /// The real system; `sandbox` keeps session effects in a folder.
    #[must_use]
    pub const fn new(sandbox: Option<PathBuf>) -> Self {
        Self {
            sandbox,
            lsof: None,
            codesign: None,
            launchctl: None,
            ps: None,
            timeout: None,
            cancel: std::sync::OnceLock::new(),
        }
    }

    /// A system-wide listing of open files: `-w` silences warnings. One
    /// that runs past its time limit is killed and failed.
    fn lsof(&self) -> Result<Output> {
        let program = self
            .lsof
            .as_deref()
            .unwrap_or_else(|| Path::new("/usr/sbin/lsof"));
        let timeout = self.timeout.unwrap_or(LSOF_TIMEOUT);
        run_within(program, &["-n", "-P", "-w", "-F", "pcfan"], timeout)
    }

    /// `codesign` with `args`, within [`CODESIGN_TIMEOUT`].
    fn codesign(&self, args: &[&str]) -> Result<Output> {
        let program = self
            .codesign
            .as_deref()
            .unwrap_or_else(|| Path::new("/usr/bin/codesign"));
        run_within(program, args, self.timeout.unwrap_or(CODESIGN_TIMEOUT))
    }

    /// `ps` with `args`, within [`PS_TIMEOUT`]. The C locale keeps a start
    /// time to the five words parsed, and UTC makes it a time without a
    /// zone.
    fn ps(&self, args: &[&str]) -> Result<Output> {
        let program = self.ps.as_deref().unwrap_or_else(|| Path::new("/bin/ps"));
        run_within_env(
            program,
            args,
            &[("LC_ALL", Some("C")), ("TZ", Some("UTC"))],
            self.timeout.unwrap_or(PS_TIMEOUT),
        )
    }

    /// How long process `pid` has run; `None` when it is gone.
    ///
    /// # Errors
    /// When `ps` cannot be run, does not end or prints what cannot be read.
    pub fn process_elapsed(&self, pid: u32) -> Result<Option<Duration>> {
        let Some(text) = self.ps_field("etime", pid)? else {
            return Ok(None);
        };
        parse_etime(&text)
            .map(Some)
            .ok_or_else(|| Error::new(format!("cannot read how long pid {pid} has run: {text}")))
    }

    /// What `ps -o <field>= -p <pid>` prints; `None` when no such process
    /// runs, which `ps` tells by exiting 1 with nothing on either stream.
    /// Its own errors exit 1 too, with a message.
    fn ps_field(&self, field: &str, pid: u32) -> Result<Option<String>> {
        let out = self.ps(&["-o", &format!("{field}="), "-p", &pid.to_string()])?;
        if out.status.success() {
            return Ok(Some(String::from_utf8_lossy(&out.stdout).into_owned()));
        }
        let err = String::from_utf8_lossy(&out.stderr);
        if out.status.code() == Some(1)
            && out.stdout.trim_ascii().is_empty()
            && err.trim().is_empty()
        {
            return Ok(None);
        }
        Err(Error::new(format!(
            "ps failed for pid {pid} ({}): {}",
            out.status,
            err.trim()
        )))
    }

    fn launchctl_path(&self) -> &Path {
        self.launchctl
            .as_deref()
            .unwrap_or_else(|| Path::new("/bin/launchctl"))
    }

    /// `launchctl` with `args`, within [`LAUNCHCTL_TIMEOUT`].
    fn launchctl(&self, args: &[&str]) -> Result<Output> {
        self.launchctl_within(args, LAUNCHCTL_TIMEOUT)
    }

    fn launchctl_within(&self, args: &[&str], limit: Duration) -> Result<Output> {
        run_within(self.launchctl_path(), args, self.timeout.unwrap_or(limit))
    }

    /// [`Self::launchctl`], failed when it fails; its output.
    fn launchctl_ok(&self, args: &[&str]) -> Result<String> {
        succeeded("launchctl", args, &self.launchctl(args)?)
    }

    fn sandbox_env_file(&self, var: &str) -> Option<PathBuf> {
        self.sandbox
            .as_ref()
            .map(|s| s.join("launchctl/env").join(var))
    }
}

fn run(program: &str, args: &[&str]) -> Result<Output> {
    Command::new(program)
        .args(args)
        .output()
        .map_err(|e| Error::new(format!("cannot run {program}: {e}")))
}

/// Reads all of `pipe` on a thread of its own.
fn drain<R: std::io::Read + Send + 'static>(pipe: Option<R>) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut out = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut out);
        }
        out
    })
}

/// Runs `program` and fails it once it runs past `timeout`: killed, and
/// not waited for, since one that macOS blocks may never end.
pub(crate) fn run_within(program: &Path, args: &[&str], timeout: Duration) -> Result<Output> {
    run_within_env(program, args, &[], timeout)
}

/// See [`Sys::git_within`].
pub(crate) fn run_git(dir: &Path, args: &[&str], limit: Duration) -> Result<String> {
    let git = crate::programs::locate("git");
    let mut all = vec!["-C", path_arg(dir)?];
    all.extend_from_slice(args);
    // English words, which callers match; and the repository of `dir`, not
    // one a calling git hook names.
    let env = [
        ("LC_ALL", Some("C")),
        ("GIT_DIR", None),
        ("GIT_WORK_TREE", None),
        ("GIT_COMMON_DIR", None),
        ("GIT_INDEX_FILE", None),
        ("GIT_OBJECT_DIRECTORY", None),
        ("GIT_ALTERNATE_OBJECT_DIRECTORIES", None),
    ];
    let out = run_within_env(&git, &all, &env, limit)?;
    succeeded("git", &all, &out)
}

/// [`run_within`], with `env` set in the environment, or taken out of it
/// where the value is `None`.
fn run_within_env(
    program: &Path,
    args: &[&str],
    env: &[(&str, Option<&str>)],
    timeout: Duration,
) -> Result<Output> {
    let name = program.file_name().map_or_else(
        || program.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let cannot = |e: std::io::Error| Error::new(format!("cannot run {name}: {e}"));
    let mut command = Command::new(program);
    for (key, value) in env {
        match value {
            Some(v) => command.env(key, v),
            None => command.env_remove(key),
        };
    }
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(cannot)?;
    // Read while it runs: a full pipe would stop it.
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    if !wait_up_to(&mut child, timeout) {
        let _ = child.kill();
        return Err(Error::new(format!("{name} did not end within {timeout:?}")));
    }
    let status = child.wait().map_err(cannot)?;
    Ok(Output {
        status,
        stdout: stdout.join().unwrap_or_default(),
        stderr: stderr.join().unwrap_or_default(),
    })
}

/// `go`, as [`crate::programs::locate`] finds it.
fn go() -> String {
    crate::programs::locate("go").to_string_lossy().into_owned()
}

fn run_ok(program: &str, args: &[&str]) -> Result<String> {
    succeeded(program, args, &run(program, args)?)
}

/// How long `df` gets: it asks the file system once.
const DF_TIMEOUT: Duration = Duration::from_secs(10);

/// The bytes `df -Pk` calls available: its fourth column, after a device
/// name that may hold spaces, so counted from the capacity column's `%`.
fn parse_free(text: &str) -> Option<u64> {
    let words: Vec<&str> = text.lines().nth(1)?.split_whitespace().collect();
    let capacity = words.iter().position(|w| {
        w.strip_suffix('%')
            .is_some_and(|n| n.parse::<u64>().is_ok())
    })?;
    let kib: u64 = words.get(capacity.checked_sub(1)?)?.parse().ok()?;
    kib.checked_mul(1024)
}

/// The output of `program`, run with `args`, if it succeeded.
fn succeeded(program: &str, args: &[&str], out: &Output) -> Result<String> {
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(Error::new(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

fn uid() -> Result<String> {
    let out = run_within(Path::new("/usr/bin/id"), &["-u"], LAUNCHCTL_TIMEOUT)?;
    Ok(succeeded("/usr/bin/id", &["-u"], &out)?.trim().to_owned())
}

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::new(format!("path is not UTF-8: {}", path.display())))
}

fn sandbox_io(action: &str, path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.to_path_buf();
    let action = action.to_owned();
    move |e| Error::io(&action, &path, &e)
}

/// The job's process id while launchd runs it, from `launchctl print`. Only
/// the job's own `state` and `pid` lines count: nested blocks, one tab
/// deeper, have a `state` of their own.
#[must_use]
pub fn parse_job_pid(text: &str) -> Option<u32> {
    let mut running = false;
    let mut pid = None;
    for line in text.lines() {
        let Some(rest) = line.strip_prefix('\t') else {
            continue;
        };
        match rest.split_once(" = ") {
            Some(("state", value)) => running = value == "running",
            Some(("pid", value)) => pid = value.parse().ok(),
            _ => {}
        }
    }
    pid.filter(|_| running)
}

/// A process's elapsed time as `ps -o etime=` prints it: `[[dd-]hh:]mm:ss`.
#[must_use]
pub fn parse_etime(text: &str) -> Option<Duration> {
    let text = text.trim();
    let (days, clock) = match text.split_once('-') {
        Some((days, clock)) => (days.parse::<u64>().ok()?, clock),
        None => (0, text),
    };
    let parts: Vec<&str> = clock.split(':').collect();
    if !(2..=3).contains(&parts.len()) {
        return None;
    }
    let mut secs = 0;
    for part in parts {
        secs = secs * 60 + part.parse::<u64>().ok()?;
    }
    Some(Duration::from_secs(days * 86_400 + secs))
}

/// What `codesign -dvv` reports about a program it could read; it writes
/// that to standard error.
#[must_use]
pub fn parse_signature(text: &str) -> Signature {
    if text.lines().any(|l| l == "Signature=adhoc") {
        return Signature::AdHoc;
    }
    let field = |key: &str| {
        text.lines()
            .find_map(|l| l.strip_prefix(key))
            .unwrap_or_default()
            .to_owned()
    };
    Signature::Signed {
        identifier: field("Identifier="),
        authority: field("Authority="),
    }
}

/// The designated requirement in `codesign -d -r-` output, and the
/// certificate SHA-1 it names, in capitals; `None` without one.
///
/// `codesign` prints the requirement as `designated => …`, and an ad-hoc
/// signature's, which only the binary's hash makes, as a comment: `#
/// designated => cdhash H"…"`. A certificate appears as `certificate leaf =
/// H"…"`.
#[must_use]
pub fn parse_designated(text: &str) -> Option<Designated> {
    let requirement = text.lines().find_map(|l| {
        l.strip_prefix("# ")
            .unwrap_or(l)
            .strip_prefix("designated => ")
            .map(|r| r.trim().to_owned())
            .filter(|r| !r.is_empty())
    });
    let certificate = requirement.as_deref().and_then(|r| {
        let (_, rest) = r.split_once("certificate leaf = H\"")?;
        let (hex, _) = rest.split_once('"')?;
        (hex.len() == 40 && hex.chars().all(|c| c.is_ascii_hexdigit()))
            .then(|| hex.to_ascii_uppercase())
    });
    requirement.is_some().then_some(Designated {
        requirement,
        certificate,
    })
}

/// A job from `launchctl print`: its own lines are indented by one tab,
/// those of its parts by more.
#[must_use]
pub fn parse_job_info(text: &str) -> JobInfo {
    let field = |name: &str| {
        text.lines().find_map(|l| {
            let l = l.strip_prefix('\t').filter(|l| !l.starts_with('\t'))?;
            let (key, value) = l.split_once(" = ")?;
            (key == name).then(|| value.trim().to_owned())
        })
    };
    let exit = field("last exit code").filter(|e| e != "(never exited)");
    let signal = field("last terminating signal").map(|s| format!("signal {s}"));
    JobInfo {
        running: field("state").as_deref() == Some("running"),
        runs: field("runs").and_then(|r| r.parse().ok()).unwrap_or(0),
        last_exit: exit
            .or(signal)
            .or_else(|| field("last exit code"))
            .unwrap_or_default(),
    }
}

/// A field of `diskutil info` output, such as `Volume UUID`.
#[must_use]
pub fn parse_info_field(info: &str, field: &str) -> Option<String> {
    info.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == field)
            .then(|| value.trim().to_owned())
            .filter(|v| !v.is_empty())
    })
}

/// Parses `diskutil info` output for the volume UUID.
#[must_use]
pub fn parse_volume_uuid(info: &str) -> Option<String> {
    parse_info_field(info, "Volume UUID")
}

/// The version in a `--version` line such as
/// `cargo 1.98.1 (abc123 2026-10-01)`: the first word that starts with a
/// digit.
///
/// A `-` in it marks a pre-release: `-beta` a beta, anything else
/// (`-nightly`, `-dev`) another kind.
#[must_use]
pub fn parse_version(line: &str) -> Option<Version> {
    let word = line
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = word.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    let pre = match word.split_once('-') {
        None => Pre::Release,
        Some((_, tag)) if tag.starts_with("beta") => Pre::Beta,
        Some(_) => Pre::Other,
    };
    Some(Version { major, minor, pre })
}

/// Parses `rustup toolchain list -v`: lines of a name, optional tags in
/// parentheses, and the toolchain's folder. Blank lines and `no installed
/// toolchains` are skipped.
///
/// # Errors
/// On any other line: a format this does not know could hide a toolchain.
pub fn parse_toolchains(text: &str) -> Result<Vec<Toolchain>> {
    let toolchain = |line: &str| {
        let (name, rest) = line.split_once(char::is_whitespace)?;
        let rest = rest.trim_start();
        let (tags, dir) = match rest.strip_prefix('(') {
            Some(r) => r.split_once(')')?,
            None => ("", rest),
        };
        let dir = dir.trim();
        dir.starts_with('/').then(|| Toolchain {
            name: name.to_owned(),
            dir: PathBuf::from(dir),
            default: tags.split(',').any(|t| t.trim() == "default"),
        })
    };
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && *line != "no installed toolchains")
        .map(|line| {
            toolchain(line).ok_or_else(|| {
                Error::new(format!(
                    "cannot read this line of `rustup toolchain list -v`: {line}"
                ))
            })
        })
        .collect()
}

fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let parent = path.parent().unwrap_or(path);
    match (fs::metadata(path), fs::metadata(parent)) {
        (Ok(m), Ok(p)) => m.dev() != p.dev(),
        _ => false,
    }
}

/// Parses `ps -axo pid=,comm=` output, keeping processes named in `names`.
#[must_use]
pub fn parse_ps(output: &str, names: &[&str]) -> Vec<Proc> {
    output
        .lines()
        .filter_map(|line| {
            let (pid, comm) = line.trim_start().split_once(char::is_whitespace)?;
            let name = Path::new(comm.trim()).file_name()?.to_str()?;
            names
                .contains(&name)
                .then(|| {
                    Some(Proc {
                        pid: pid.parse().ok()?,
                        name: name.to_owned(),
                    })
                })
                .flatten()
        })
        .collect()
}

/// Parses `ps -axo pid=,ppid=,uid=,lstart=,comm=` output, run with
/// `LC_ALL=C TZ=UTC`.
///
/// The start time is five words (`Sun Dec 20 17:16:04 2026`), in UTC; the
/// program, the rest of the line, may hold spaces. A process that ended and
/// was not reaped yet keeps its pid and start time, shown as `<defunct>`:
/// it is left out.
#[must_use]
pub fn parse_process_table(output: &str) -> Vec<ProcInfo> {
    output
        .lines()
        .filter_map(|line| {
            let mut words = line.split_whitespace();
            let pid = words.next()?.parse().ok()?;
            let parent = words.next()?.parse().ok()?;
            let uid = words.next()?.parse().ok()?;
            let started_at = lstart_secs(&words.by_ref().take(5).collect::<Vec<_>>())?;
            let path = words.collect::<Vec<_>>().join(" ");
            (!path.is_empty() && path != "<defunct>").then_some(ProcInfo {
                pid,
                ppid: parent,
                uid,
                started_at,
                path,
            })
        })
        .collect()
}

/// Parses `ps -o pid=,ppid=,lstart=,ucomm=,command=`. `ps` pads the name,
/// which may hold spaces, to 16 columns; one longer than that is cut.
///
/// # Errors
/// On a line it cannot read: that process may be the one asked about.
pub fn parse_command_lines(output: &str) -> Result<Vec<CommandLine>> {
    output
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(|line| {
            // Not quoted: arguments may hold a secret, and this is logged.
            read_command_line(line)
                .ok_or_else(|| Error::new("ps printed a line that cannot be read"))
        })
        .collect()
}

fn read_command_line(line: &str) -> Option<CommandLine> {
    let mut rest = line;
    let mut word = || {
        rest = rest.trim_start();
        let (word, after) = rest.split_once(' ')?;
        rest = after;
        Some(word)
    };
    let pid = word()?.parse().ok()?;
    let parent = word()?.parse().ok()?;
    let start = [word()?, word()?, word()?, word()?, word()?];
    let started_at = lstart_secs(&start)?;
    // `lstart` is padded too: the name starts after more spaces.
    let rest = rest.trim_start();
    let cut = rest
        .char_indices()
        .nth(UCOMM_WIDTH)
        .map_or(rest.len(), |(i, _)| i);
    let (name, line) = rest.split_at(cut);
    Some(CommandLine {
        pid,
        ppid: parent,
        started_at,
        name: name.trim_end().to_owned(),
        line: line.trim().to_owned(),
    })
}

/// The width of `ps`'s `ucomm` column.
const UCOMM_WIDTH: usize = 16;

/// Parses `lsof -F pcfan` output into the names directly under any of
/// `folders` that something is open at or below.
#[must_use]
pub fn parse_open_entries(output: &str, folders: &[PathBuf]) -> BTreeSet<OsString> {
    output
        .lines()
        .filter_map(|line| line.strip_prefix('n'))
        .filter_map(|path| {
            let below = folders
                .iter()
                .find_map(|f| Path::new(path).strip_prefix(f).ok())?;
            Some(below.components().next()?.as_os_str().to_owned())
        })
        .collect()
}

/// What a system-wide `lsof` run printed. That always lists something
/// (lsof itself), so any status but success means it failed, and what it
/// printed may be only part of the list: an error, never "the rest holds
/// nothing".
fn lsof_listing(out: &Output) -> Result<std::borrow::Cow<'_, str>> {
    if !out.status.success() {
        return Err(Error::new(format!(
            "lsof failed ({}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr).trim()
        )));
    }
    Ok(String::from_utf8_lossy(&out.stdout))
}

/// What holds `mount`, from a system-wide `lsof` run.
fn holders_from(out: &Output, mount: &Path) -> Result<Holders> {
    Ok(parse_holders(&lsof_listing(out)?, mount))
}

/// [`parse_lsof`] of a system-wide `lsof` run.
fn open_files_from(
    out: &Output,
    dirs: &[PathBuf],
    except: &[PathBuf],
    written: &[PathBuf],
) -> Result<Vec<Proc>> {
    Ok(parse_lsof(&lsof_listing(out)?, dirs, except, written))
}

/// Seconds since 1970 of a UTC time `ps` shows as `Sun Dec 20 17:16:04
/// 2026`, split in words.
fn lstart_secs(words: &[&str]) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let [_, month, day, time, year] = words else {
        return None;
    };
    let month = i64::try_from(MONTHS.iter().position(|m| m == month)? + 1).ok()?;
    let day: i64 = day.parse().ok()?;
    let year: i64 = year.parse().ok()?;
    let mut hms = time.split(':').map(|n| n.parse::<i64>().ok());
    let (h, m, s) = (hms.next()??, hms.next()??, hms.next()??);
    // Days from 1970-01-01 to the date (Howard Hinnant's days_from_civil).
    let y = if month <= 2 { year - 1 } else { year };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (month + if month > 2 { -3 } else { 9 }) + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    Some(days * 86_400 + h * 3_600 + m * 60 + s)
}

/// Parses `lsof -F pcfan` output into what holds `mount` and every
/// process's working folder.
///
/// A working folder (`cwd`, or a thread's, `twd`) holds the volume least;
/// a file open for writing (`w`, or `u` for reading and writing) the most.
/// The program and mapped files (`txt`) are mapped; anything else under
/// `mount`, a kind of entry not known here too, counts as reading.
#[must_use]
pub fn parse_holders(output: &str, mount: &Path) -> Holders {
    let mut found = Holders::default();
    let mut pid = 0;
    let mut name = String::new();
    let mut fd = String::new();
    let mut access = String::new();
    for line in output.lines() {
        let mut chars = line.chars();
        match chars.next() {
            Some('p') => pid = chars.as_str().parse().unwrap_or(0),
            Some('c') => chars.as_str().clone_into(&mut name),
            Some('f') => {
                chars.as_str().clone_into(&mut fd);
                access.clear();
            }
            Some('a') => chars.as_str().trim().clone_into(&mut access),
            Some('n') => {
                let path = Path::new(chars.as_str());
                let cwd = matches!(fd.as_str(), "cwd" | "twd");
                if fd == "cwd" {
                    found.cwd.insert(pid, path.to_path_buf());
                }
                if !path.starts_with(mount) {
                    continue;
                }
                let hold = match access.as_str() {
                    "w" | "u" => Hold::Write,
                    _ if cwd => Hold::Cwd,
                    _ if fd == "txt" => Hold::Mapped,
                    _ => Hold::Read,
                };
                match found.list.iter_mut().find(|h| h.proc.pid == pid) {
                    Some(h) if hold > h.hold => {
                        h.hold = hold;
                        path.clone_into(&mut h.path);
                    }
                    Some(_) => {}
                    None => found.list.push(Holder {
                        proc: Proc {
                            pid,
                            name: name.clone(),
                        },
                        hold,
                        path: path.to_path_buf(),
                    }),
                }
            }
            _ => {}
        }
    }
    found.list.sort_by(|a, b| a.proc.cmp(&b.proc));
    found
}

/// Parses `lsof -F pcfan` output, keeping processes with a file under any
/// of `dirs`, or one open for writing under any of `written`, files under
/// any of `except` left out.
///
/// A file's access is `w` (writing) or `u` (reading and writing, as a lock
/// file is opened); a working folder, a program or a mapped file has none.
#[must_use]
pub fn parse_lsof(
    output: &str,
    dirs: &[PathBuf],
    except: &[PathBuf],
    written: &[PathBuf],
) -> Vec<Proc> {
    let mut found = Vec::new();
    let mut pid = 0;
    let mut name = String::new();
    let mut writing = false;
    let under = |list: &[PathBuf], path: &str| list.iter().any(|d| Path::new(path).starts_with(d));
    for line in output.lines() {
        let mut chars = line.chars();
        match chars.next() {
            Some('p') => {
                pid = chars.as_str().parse().unwrap_or(0);
                writing = false;
            }
            Some('c') => chars.as_str().clone_into(&mut name),
            Some('f') => writing = false,
            Some('a') => writing = matches!(chars.as_str(), "w" | "u"),
            Some('n')
                if !under(except, chars.as_str())
                    && (under(dirs, chars.as_str())
                        || (writing && under(written, chars.as_str()))) =>
            {
                let proc = Proc {
                    pid,
                    name: name.clone(),
                };
                if !found.contains(&proc) {
                    found.push(proc);
                }
            }
            _ => {}
        }
    }
    found.sort();
    found
}

/// Match complete status lines only. In particular, "unknown indexing
/// state" and errors on stdout are not evidence that indexing is off.
fn spotlight_state(text: &str) -> Result<bool> {
    match text.lines().next_back().map(str::trim) {
        Some("Indexing enabled.") => Ok(true),
        Some("Indexing disabled." | "Indexing and searching disabled.") => Ok(false),
        _ => Err(Error::new(format!(
            "unknown Spotlight status: {}",
            text.trim()
        ))),
    }
}

fn spotlight_command(
    mount: &Path,
    set: Option<bool>,
    sandbox: bool,
) -> Result<(&'static str, Vec<&str>)> {
    if sandbox || mount.parent() != Some(Path::new("/Volumes")) || mount.file_name().is_none() {
        return Err(Error::new(
            "Spotlight requires a real volume under /Volumes",
        ));
    }
    let path = path_arg(mount)?;
    let tool = "/usr/bin/mdutil";
    Ok(set.map_or_else(
        || (tool, vec!["-s", path]),
        |enabled| {
            let action = if enabled { "on" } else { "off" };
            ("/usr/bin/sudo", vec!["-n", tool, "-i", action, path])
        },
    ))
}

impl RealSys {
    fn mdutil(&self, mount: &Path, set: Option<bool>) -> Result<String> {
        let (program, args) = spotlight_command(mount, set, self.sandbox.is_some())?;
        let out = run_within_env(
            Path::new(program),
            &args,
            &[("LC_ALL", Some("C"))],
            Duration::from_secs(30),
        )?;
        if !out.status.success() {
            return Err(Error::new(format!(
                "Spotlight on {}: {} {}",
                mount.display(),
                String::from_utf8_lossy(&out.stderr).trim(),
                String::from_utf8_lossy(&out.stdout).trim(),
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    }
}

impl Sys for RealSys {
    fn volume_uuid(&self, mount: &Path) -> Result<String> {
        let info = run_ok("/usr/sbin/diskutil", &["info", path_arg(mount)?])?;
        parse_volume_uuid(&info)
            .ok_or_else(|| Error::new(format!("no volume UUID for {}", mount.display())))
    }

    fn program_version(&self, program: &str, dir: &Path) -> Result<String> {
        // rustup sets RUSTUP_TOOLCHAIN for everything a toolchain binary
        // starts, and it beats both the default and toolchain files.
        let out = Command::new(crate::programs::locate(program))
            .arg("--version")
            .current_dir(dir)
            .env_remove("RUSTUP_TOOLCHAIN")
            .output()
            .map_err(|e| Error::new(format!("cannot run {program}: {e}")))?;
        if !out.status.success() {
            return Err(Error::new(format!(
                "{program} --version failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned())
    }

    fn rustup_toolchains(&self) -> Result<Option<Vec<Toolchain>>> {
        // RUSTUP_TOOLCHAIN would only mark another toolchain active; drop
        // it like `program_version` does.
        let out = match Command::new(crate::programs::locate("rustup"))
            .args(["toolchain", "list", "-v"])
            .env_remove("RUSTUP_TOOLCHAIN")
            .output()
        {
            Ok(out) => out,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Error::new(format!("cannot run rustup: {e}"))),
        };
        if !out.status.success() {
            return Err(Error::new(format!(
                "rustup toolchain list failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        parse_toolchains(&String::from_utf8_lossy(&out.stdout)).map(Some)
    }

    fn go_env(&self, var: &str) -> Result<String> {
        Ok(run_ok(&go(), &["env", var])?
            .trim_end_matches('\n')
            .to_owned())
    }

    fn go_env_file_value(&self, var: &str) -> Result<Option<String>> {
        let file = self.go_env("GOENV")?;
        if file.is_empty() || file == "off" {
            return Err(Error::new(
                "Go's env file is turned off (GOENV=off); go env -w cannot work",
            ));
        }
        let file = PathBuf::from(file);
        match fs::read_to_string(&file) {
            Ok(text) => Ok(crate::goenv::env_file_value(&text, var)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read", &file, &e)),
        }
    }

    fn go_env_set(&self, var: &str, value: &str) -> Result<()> {
        run_ok(&go(), &["env", "-w", &format!("{var}={value}")]).map(drop)
    }

    fn go_env_unset(&self, var: &str) -> Result<()> {
        run_ok(&go(), &["env", "-u", var]).map(drop)
    }

    fn launchctl_getenv(&self, var: &str) -> Result<Option<String>> {
        let value = if let Some(file) = self.sandbox_env_file(var) {
            match fs::read_to_string(&file) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(Error::io("read", &file, &e)),
            }
        } else {
            self.launchctl_ok(&["getenv", var])?
        };
        let value = value.trim_end_matches('\n');
        Ok((!value.is_empty()).then(|| value.to_owned()))
    }

    fn launchctl_setenv(&self, var: &str, value: &str) -> Result<()> {
        if let Some(file) = self.sandbox_env_file(var) {
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir).map_err(sandbox_io("create", dir))?;
            }
            return fs::write(&file, value).map_err(sandbox_io("write", &file));
        }
        self.launchctl_ok(&["setenv", var, value]).map(drop)
    }

    fn launchctl_unsetenv(&self, var: &str) -> Result<()> {
        if let Some(file) = self.sandbox_env_file(var) {
            return match fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(Error::io("remove", &file, &e))
                }
                _ => Ok(()),
            };
        }
        self.launchctl_ok(&["unsetenv", var]).map(drop)
    }

    fn agent_load(&self, plist: &Path) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("launchctl/loaded");
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir).map_err(sandbox_io("create", dir))?;
            }
            return fs::write(&file, path_arg(plist)?).map_err(sandbox_io("write", &file));
        }
        match self.launchctl_ok(&["bootstrap", &format!("gui/{}", uid()?), path_arg(plist)?]) {
            // bootstrap fails with "5: Input/output error" when the job is
            // already loaded; that is the state we want.
            Err(_) if self.agent_loaded()? => Ok(()),
            other => other.map(drop),
        }
    }

    fn agent_unload(&self) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("launchctl/loaded");
            return match fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(Error::io("remove", &file, &e))
                }
                _ => Ok(()),
            };
        }
        if !self.agent_loaded()? {
            return Ok(());
        }
        let target = format!("gui/{}/{AGENT_LABEL}", uid()?);
        let args = ["bootout", target.as_str()];
        succeeded(
            "launchctl",
            &args,
            &self.launchctl_within(&args, AGENT_STOP_TIMEOUT)?,
        )?;
        // launchd finishes a bootout after the command returns; a bootstrap
        // issued before that fails, so wait (bounded) until the job is gone.
        for _ in 0..50 {
            if !self.agent_loaded()? {
                break;
            }
            self.sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn agent_loaded(&self) -> Result<bool> {
        if let Some(sandbox) = &self.sandbox {
            return Ok(sandbox.join("launchctl/loaded").exists());
        }
        let out = self.launchctl(&["print", &format!("gui/{}/{AGENT_LABEL}", uid()?)])?;
        Ok(out.status.success())
    }

    fn agent_program(&self) -> Option<PathBuf> {
        if self.sandbox.is_some() {
            return None;
        }
        let out = self
            .launchctl(&["print", &format!("gui/{}/{AGENT_LABEL}", uid().ok()?)])
            .ok()?;
        if !out.status.success() {
            return None;
        }
        String::from_utf8_lossy(&out.stdout)
            .lines()
            .filter_map(|line| line.strip_prefix("\tprogram = "))
            .find(|path| !path.is_empty())
            .map(PathBuf::from)
    }

    fn agent_run(&self) -> Result<Option<AgentRun>> {
        if self.sandbox.is_some() {
            return Ok(None);
        }
        let out = self.launchctl(&["print", &format!("gui/{}/{AGENT_LABEL}", uid()?)])?;
        let Some(pid) =
            parse_job_pid(&String::from_utf8_lossy(&out.stdout)).filter(|_| out.status.success())
        else {
            return Ok(None);
        };
        // A legacy job is the run itself. Never count the listener's uptime
        // as a stuck run: its only dev-cache child is the one-shot agent.
        let pid = if String::from_utf8_lossy(&out.stdout)
            .lines()
            .any(|l| l.trim() == "__listen")
        {
            let Some(run) = self
                .process_table()?
                .into_iter()
                .find(|p| p.ppid == pid && p.name() != "diskutil")
            else {
                return Ok(None);
            };
            run.pid
        } else {
            pid
        };
        Ok(self
            .process_elapsed(pid)?
            .map(|elapsed| AgentRun { pid, elapsed }))
    }

    fn agent_kickstart(&self) -> Result<bool> {
        if self.sandbox.is_some() {
            return Ok(false);
        }
        let out = self.launchctl(&["kickstart", &format!("gui/{}/{AGENT_LABEL}", uid()?)])?;
        if out.status.success() {
            // kickstart alone is a no-op on a running listener. Never use -k:
            // a child might be checking the volume.
            crate::listener::request()?;
        }
        Ok(out.status.success())
    }

    fn probe_volume(
        &self,
        mount: &Path,
        wait: &mut dyn FnMut(Duration) -> bool,
    ) -> Result<Option<Probe>> {
        let started = epoch_secs(SystemTime::now());
        let mut child = spawn_probe(PROBE_ARG, mount)?;
        let start = Instant::now();
        let probe = Probe {
            pid: child.id(),
            started,
        };
        // A sandbox records each probe, and can stand in for one that
        // survives its kill, as one blocked by macOS may.
        let survives = self.sandbox.as_ref().is_some_and(|sandbox| {
            let _ = OpenOptions::new()
                .create(true)
                .append(true)
                .open(sandbox.join("probes"))
                .and_then(|mut f| writeln!(f, "{}", probe.pid));
            sandbox.join("probe-survives").exists()
        });
        loop {
            if wait_up_to(&mut child, Duration::ZERO) {
                return Ok(None);
            }
            if !wait(start.elapsed()) {
                break;
            }
            std::thread::sleep(if start.elapsed() < PROBE_TIMEOUT {
                Duration::from_millis(20)
            } else {
                Duration::from_millis(200)
            });
        }
        // `wait` may have taken seconds.
        if wait_up_to(&mut child, Duration::ZERO) {
            return Ok(None);
        }
        if !survives {
            give_up(&mut child);
        }
        Ok(Some(probe))
    }

    fn probe_internal(&self, file: &Path, timeout: Duration) -> Result<bool> {
        let mut child = spawn_probe(INTERNAL_PROBE_ARG, file)?;
        let answered = wait_up_to(&mut child, timeout);
        if !answered {
            give_up(&mut child);
        }
        Ok(answered)
    }

    fn patience(&self) -> Patience {
        self.sandbox
            .as_ref()
            .and_then(|s| fs::read_to_string(s.join(PATIENCE_FILE)).ok())
            .and_then(|text| {
                let (answers, looks) = text.trim().split_once(' ')?;
                Some(Patience {
                    answers: answers.parse().ok()?,
                    looks: looks.parse().ok()?,
                })
            })
            .unwrap_or_default()
    }

    fn go_tmp_idle(&self) -> Duration {
        self.sandbox
            .as_ref()
            .and_then(|s| fs::read_to_string(s.join("go-tmp-idle")).ok())
            .and_then(|text| text.trim().parse().ok())
            .map_or(crate::gotmp::IDLE, Duration::from_secs)
    }

    fn probe_waiting(&self, probe: Probe) -> bool {
        let Ok(Some(text)) = self.ps_field("lstart=,command", probe.pid) else {
            return false;
        };
        let words: Vec<&str> = text.split_whitespace().collect();
        let Some((lstart, command)) = words.split_at_checked(5) else {
            return false;
        };
        // Recorded before the start, which a slow Mac delays.
        command.contains(&PROBE_ARG)
            && lstart_secs(lstart).is_some_and(|at| (-2..=30).contains(&(at - probe.started)))
    }

    fn process_age(&self, pid: u32) -> Option<Duration> {
        self.process_elapsed(pid).ok().flatten()
    }

    fn local_clock_within(&self, secs: i64, limit: Duration) -> Option<String> {
        // The standard library knows no time zone; date does.
        let out = run_within(
            Path::new("/bin/date"),
            &["-r", &secs.to_string(), "+%H:%M:%S"],
            limit,
        )
        .ok()?;
        let clock = String::from_utf8_lossy(&out.stdout).trim().to_owned();
        (out.status.success() && !clock.is_empty()).then_some(clock)
    }

    fn cancel_on(&self, mark: PathBuf) {
        // Named once, by the command at its start.
        let _ = self.cancel.set(std::sync::Arc::new(CancelMark::new(mark)));
    }

    fn cancelled(&self) -> bool {
        self.cancel.get().is_some_and(|mark| mark.seen())
    }

    fn start_of(&self, pid: u32) -> Result<Option<i64>> {
        let Some(text) = self.ps_field("lstart", pid)? else {
            return Ok(None);
        };
        lstart_secs(&text.split_whitespace().collect::<Vec<_>>())
            .map(Some)
            .ok_or_else(|| Error::new(format!("ps gave no start for pid {pid}: {}", text.trim())))
    }

    fn notify(&self, title: &str, text: &str) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("notifications");
            let mut f = OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .map_err(sandbox_io("open", &file))?;
            return writeln!(f, "{title}: {text}").map_err(sandbox_io("write", &file));
        }
        // A child of this program posts it and bounds osascript's time. In
        // its own process group, so that it outlives a run that exits at
        // once: launchd ends a job's group.
        let exe = std::env::current_exe()
            .map_err(|e| Error::new(format!("cannot find this program: {e}")))?;
        Command::new(exe)
            .args([NOTIFY_ARG, title, text])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map(drop)
            .map_err(|e| Error::new(format!("cannot post a notification: {e}")))
    }

    fn start_cleaning(&self) -> Result<()> {
        let exe = std::env::current_exe()
            .map_err(|e| Error::new(format!("cannot find this program: {e}")))?;
        // In its own process group: launchd ends a job's group with it.
        Command::new(exe)
            .arg(CLEAN_ARG)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0)
            .spawn()
            .map(drop)
            .map_err(|e| Error::new(format!("cannot start: {e}")))
    }

    fn free_bytes(&self, path: &Path) -> Result<u64> {
        let args = ["-Pk", path_arg(path)?];
        let out = run_within(Path::new("/bin/df"), &args, DF_TIMEOUT)?;
        parse_free(&succeeded("df", &args, &out)?).ok_or_else(|| {
            Error::new(format!(
                "df did not tell what is free on {}",
                path.display()
            ))
        })
    }

    fn test_pause(&self, point: &str) {
        let Some(sandbox) = &self.sandbox else {
            return;
        };
        if let Ok(secs) = fs::read_to_string(sandbox.join(format!("pause-{point}")))
            && let Ok(secs) = secs.trim().parse::<u64>()
        {
            let _ = fs::write(sandbox.join(format!("paused-{point}")), "");
            let start = Instant::now();
            // For a test that needs more than one step meanwhile, however
            // slow the Mac is.
            let release = sandbox.join(format!("release-{point}"));
            while start.elapsed() < Duration::from_secs(secs)
                && sandbox.exists()
                && !release.exists()
            {
                std::thread::sleep(Duration::from_millis(50));
            }
        }
    }

    fn signature(&self, program: &Path) -> Result<Signature> {
        let out = self.codesign(&["-dvv", path_arg(program)?])?;
        let text = String::from_utf8_lossy(&out.stderr);
        if out.status.success() {
            Ok(parse_signature(&text))
        } else if text.contains("code object is not signed at all") {
            Ok(Signature::Unsigned)
        } else {
            Err(Error::new(format!(
                "cannot read the signature of {}: {}",
                program.display(),
                text.trim()
            )))
        }
    }

    fn designated(&self, program: &Path) -> Result<Designated> {
        let out = self.codesign(&["-d", "-r-", path_arg(program)?])?;
        if out.status.success() {
            // A signed program has one; without it, what macOS keeps its
            // answer for cannot be told.
            return parse_designated(&String::from_utf8_lossy(&out.stdout)).ok_or_else(|| {
                Error::new(format!(
                    "codesign printed no designated requirement for {}",
                    program.display()
                ))
            });
        }
        let text = String::from_utf8_lossy(&out.stderr);
        if text.contains("code object is not signed at all") {
            Ok(Designated {
                requirement: None,
                certificate: None,
            })
        } else {
            Err(Error::new(format!(
                "cannot read the signature of {}: {}",
                program.display(),
                text.trim()
            )))
        }
    }

    fn job_start(&self, plist: &Path) -> Result<()> {
        if self.sandbox.is_some() {
            return Err(Error::new("a sandbox starts no launchd job"));
        }
        self.launchctl_ok(&["bootstrap", &format!("gui/{}", uid()?), path_arg(plist)?])
            .map(drop)
    }

    fn job_stop(&self, label: &str) -> Result<()> {
        if self.sandbox.is_some() {
            return Ok(());
        }
        let target = format!("gui/{}/{label}", uid()?);
        let loaded = || {
            self.launchctl(&["print", &target])
                .map(|o| o.status.success())
        };
        if !loaded()? {
            return Ok(());
        }
        // launchd may wait for the job's process to end, and one blocked
        // by macOS may not end until the question is answered.
        let mut child = Command::new(self.launchctl_path())
            .args(["bootout", &target])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Error::new(format!("cannot run launchctl: {e}")))?;
        if !wait_up_to(&mut child, JOB_STOP_TIMEOUT) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::new(format!(
                "launchctl bootout {target} did not end within {JOB_STOP_TIMEOUT:?}"
            )));
        }
        // As for the LaunchAgent: the job goes after the command returns,
        // and a bootstrap before that fails.
        for _ in 0..50 {
            if !loaded()? {
                return Ok(());
            }
            self.sleep(Duration::from_millis(100));
        }
        Err(Error::new(format!("launchd still has {target}")))
    }

    fn job_info(&self, label: &str) -> Result<Option<JobInfo>> {
        if self.sandbox.is_some() {
            return Ok(None);
        }
        let target = format!("gui/{}/{label}", uid()?);
        let out = self.launchctl(&["print", &target])?;
        Ok(out
            .status
            .success()
            .then(|| parse_job_info(&String::from_utf8_lossy(&out.stdout))))
    }

    fn processes_named(&self, names: &[&str]) -> Result<Vec<Proc>> {
        let listing = if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("processes");
            match fs::read_to_string(&file) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(Error::io("read", &file, &e)),
            }
        } else {
            let args = ["-axo", "pid=,comm="];
            succeeded("ps", &args, &self.ps(&args)?)?
        };
        Ok(parse_ps(&listing, names))
    }

    fn open_files_under(
        &self,
        dirs: &[&Path],
        except: &[&Path],
        written: &[&Path],
    ) -> Result<Vec<Proc>> {
        // Resolve symlinks (`/tmp` → `/private/tmp`): lsof prints real paths.
        let real = |list: &[&Path]| -> Vec<PathBuf> {
            list.iter()
                .map(|d| fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()))
                .collect()
        };
        open_files_from(&self.lsof()?, &real(dirs), &real(except), &real(written))
    }

    fn verify_volume(&self, mount: &Path) -> Result<()> {
        // verifyVolume unmounts the volume to check it and does not always
        // mount it back where it was (seen with custom mount points), so
        // remember the device and put it back ourselves.
        let info = run_ok("/usr/sbin/diskutil", &["info", path_arg(mount)?])?;
        let device = parse_info_field(&info, "Device Identifier")
            .ok_or_else(|| Error::new(format!("no device for {}", mount.display())))?;
        let verified = run_ok("/usr/sbin/diskutil", &["verifyVolume", &device]);
        if !is_mount_point(mount) {
            let _ = fs::create_dir_all(mount);
            let at_place = ["mount", "-mountPoint", path_arg(mount)?, &device];
            run_ok("/usr/sbin/diskutil", &at_place)
                .or_else(|_| run_ok("/usr/sbin/diskutil", &["mount", &device]))
                .map_err(|e| {
                    Error::new(format!(
                        "{} was not mounted back after verification: {e}",
                        mount.display()
                    ))
                })?;
            if !is_mount_point(mount) {
                return Err(Error::new(format!(
                    "the volume came back at another place than {}; run `dev-cache switch` again",
                    mount.display()
                )));
            }
        }
        verified.map(drop)
    }

    fn spotlight_enabled(&self, mount: &Path) -> Result<bool> {
        let text = self.mdutil(mount, None)?;
        spotlight_state(&text)
    }

    fn authorize_spotlight(&self) -> Result<()> {
        if self.sandbox.is_some() {
            return Err(Error::new("Spotlight changes are disabled in the sandbox"));
        }
        let status = Command::new("/usr/bin/sudo")
            .arg("-v")
            .status()
            .map_err(|e| Error::new(format!("cannot run sudo: {e}")))?;
        if !status.success() {
            return Err(Error::new("sudo did not authorize the Spotlight change"));
        }
        Ok(())
    }

    fn set_spotlight(&self, mount: &Path, enabled: bool) -> Result<()> {
        self.mdutil(mount, Some(enabled)).map(drop)
    }

    fn unmount_volume(&self, mount: &Path, force: bool) -> Result<()> {
        let mount = path_arg(mount)?;
        let args: &[&str] = if force {
            &["unmount", "force", mount]
        } else {
            &["unmount", mount]
        };
        run_ok("/usr/sbin/diskutil", args).map(drop)
    }

    fn holders(&self, mount: &Path) -> Result<Holders> {
        // lsof prints real paths (`/tmp` → `/private/tmp`).
        let real = fs::canonicalize(mount).unwrap_or_else(|_| mount.to_path_buf());
        holders_from(&self.lsof()?, &real)
    }

    fn process_table(&self) -> Result<Vec<ProcInfo>> {
        let out = self.ps(&["-axo", "pid=,ppid=,uid=,lstart=,comm="])?;
        if !out.status.success() {
            return Err(Error::new(format!(
                "ps failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(parse_process_table(&String::from_utf8_lossy(&out.stdout)))
    }

    fn command_lines(&self) -> Result<Vec<CommandLine>> {
        // The tests' own list, so that other Go commands on this Mac do not
        // decide what they see.
        if let Some(sandbox) = &self.sandbox
            && let Ok(text) = fs::read_to_string(sandbox.join("command-lines"))
        {
            return parse_command_lines(&text);
        }
        let args = ["-axww", "-o", "pid=,ppid=,lstart=,ucomm=,command="];
        parse_command_lines(&succeeded("ps", &args, &self.ps(&args)?)?)
    }

    fn open_entries(&self, folders: &[&Path]) -> Result<BTreeSet<OsString>> {
        // lsof prints real paths (`/tmp` → `/private/tmp`).
        let real: Vec<PathBuf> = folders
            .iter()
            .map(|d| fs::canonicalize(d).unwrap_or_else(|_| d.to_path_buf()))
            .collect();
        Ok(parse_open_entries(&lsof_listing(&self.lsof()?)?, &real))
    }

    fn signal(&self, pid: u32, signal: Signal) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("signals");
            return OpenOptions::new()
                .create(true)
                .append(true)
                .open(&file)
                .and_then(|mut f| writeln!(f, "{pid} {}", signal.as_str()))
                .map_err(|e| Error::io("write", &file, &e));
        }
        run_ok("/bin/kill", &["-s", signal.as_str(), &pid.to_string()]).map(drop)
    }

    fn attachment(&self, mount: &Path) -> Result<Attachment> {
        let info = run_ok("/usr/sbin/diskutil", &["info", path_arg(mount)?])?;
        let node = parse_info_field(&info, "Device Node")
            .ok_or_else(|| Error::new(format!("no device node for {}", mount.display())))?;
        let node = PathBuf::from(node);
        let meta = fs::metadata(&node).map_err(|e| Error::io("inspect", &node, &e))?;
        let since = u64::try_from(meta.ctime())
            .map_err(|_| Error::new(format!("{} is dated before 1970", node.display())))?;
        let boot = run_ok("/usr/sbin/sysctl", &["-n", "kern.bootsessionuuid"])?
            .trim()
            .to_owned();
        if boot.is_empty() {
            return Err(Error::new("sysctl printed no boot session"));
        }
        let device = node
            .file_name()
            .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
        Ok(Attachment {
            boot,
            device,
            since,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn free_space_is_read_whatever_the_names() {
        let head = "Filesystem 1024-blocks Used Available Capacity  Mounted on\n";
        let line = "/dev/disk5s1 1000 600 400 60%    /Volumes/dev cache\n";
        assert_eq!(parse_free(&format!("{head}{line}")), Some(400 * 1024));
        assert_eq!(parse_free(head), None);
        assert_eq!(parse_free(&format!("{head}garbage\n")), None);
        assert!(RealSys::default().free_bytes(Path::new("/")).unwrap() > 0);
        assert!(
            RealSys::default()
                .free_bytes(Path::new("/no/such"))
                .is_err()
        );
    }

    #[test]
    fn spotlight_matches_mdutil_status_not_the_volume_name() {
        for (line, enabled) in [
            ("Indexing enabled.", true),
            ("Indexing disabled.", false),
            ("Indexing and searching disabled.", false),
        ] {
            let text = format!("/System/Volumes/Data/Volumes/Indexing enabled.:\n\t{line} \n");
            assert_eq!(spotlight_state(&text), Ok(enabled));
        }
        assert!(spotlight_state("Error: unknown indexing state.").is_err());
        assert!(spotlight_state("").is_err());
    }

    #[test]
    fn spotlight_builds_commands_only_for_real_volume_paths() {
        let path = "/Volumes/Build Cache";
        let mount = Path::new(path);
        assert!(spotlight_command(mount, Some(false), true).is_err());
        for invalid in ["/", "/Volumes/..", "/Volumes/test/subdir"] {
            assert!(spotlight_command(Path::new(invalid), Some(false), false).is_err());
        }
        let tool = "/usr/bin/mdutil";
        assert_eq!(
            spotlight_command(mount, None, false),
            Ok((tool, vec!["-s", path]))
        );
        for (enabled, action) in [(true, "on"), (false, "off")] {
            assert_eq!(
                spotlight_command(mount, Some(enabled), false),
                Ok(("/usr/bin/sudo", vec!["-n", tool, "-i", action, path]))
            );
        }
    }

    #[test]
    fn parses_diskutil_info() {
        let info = "   Volume Name:               devcache\n   Volume UUID:               ABC-123\n   Disk / Partition UUID:     X\n";
        assert_eq!(parse_volume_uuid(info).as_deref(), Some("ABC-123"));
        assert_eq!(parse_volume_uuid("   Volume UUID:   \n"), None);
        assert_eq!(parse_volume_uuid("nothing"), None);
        let info = "   Device Identifier:         disk8s1\n";
        assert_eq!(
            parse_info_field(info, "Device Identifier").as_deref(),
            Some("disk8s1")
        );
        assert!(!is_mount_point(Path::new("/nonexistent/x")));
    }

    #[test]
    fn parses_launchctl_print() {
        // Trimmed from a real `launchctl print` of a running job.
        let running = "gui/501/x = {\n\tactive count = 1\n\tstate = running\n\tprogram = /x\n\truns = 3\n\tpid = 87637\n\tendpoints = {\n\t\t\"x\" = {\n\t\t\tstate = active\n\t\t}\n\t}\n}\n";
        assert_eq!(parse_job_pid(running), Some(87637));
        let idle = "gui/501/x = {\n\tstate = not running\n\truns = 1559\n\tlast exit code = 0\n}\n";
        assert_eq!(parse_job_pid(idle), None);
        // A nested block's state and pid are not the job's.
        let nested = "gui/501/x = {\n\tstate = not running\n\tsub = {\n\t\tstate = running\n\t\tpid = 5\n\t}\n}\n";
        assert_eq!(parse_job_pid(nested), None);
        assert_eq!(parse_job_pid("\tstate = running\n\tpid = x\n"), None);
    }

    #[test]
    fn parses_ps_elapsed_time() {
        let secs = |t: &str| parse_etime(t).map(|d| d.as_secs());
        assert_eq!(secs("      00:01\n"), Some(1));
        assert_eq!(secs("12:34"), Some(12 * 60 + 34));
        assert_eq!(secs("01:02:03"), Some(3600 + 2 * 60 + 3));
        assert_eq!(
            secs("16-18:56:35"),
            Some(16 * 86_400 + 18 * 3600 + 56 * 60 + 35)
        );
        for bad in ["", "5", "1:2:3:4", "a:01", "x-01:02"] {
            assert_eq!(secs(bad), None, "{bad}");
        }
    }

    #[test]
    fn reads_how_long_a_real_process_has_run() {
        let sys = RealSys::new(None);
        assert!(sys.process_elapsed(std::process::id()).unwrap().is_some());
        let mut child = Command::new("/usr/bin/true").spawn().unwrap();
        let gone = child.id();
        child.wait().unwrap();
        assert_eq!(sys.process_elapsed(gone).unwrap(), None);
        assert!(sys.start_of(std::process::id()).unwrap().is_some());
        assert_eq!(sys.start_of(gone).unwrap(), None);
        // The sandbox never asks launchd about the real agent.
        let dir = TempDir::new();
        let sandboxed = RealSys::new(Some(dir.path().to_path_buf()));
        assert_eq!(sandboxed.agent_run().unwrap(), None);
    }

    #[test]
    fn parses_codesign_output() {
        // Trimmed from real `codesign -dvv` output.
        let adhoc = "Executable=/x\nIdentifier=dev_cache-7e09a3bd78a48f33\nCodeDirectory v=20400 size=5080 flags=0x20002(adhoc,linker-signed)\nSignature=adhoc\nTeamIdentifier=not set\n";
        assert_eq!(parse_signature(adhoc), Signature::AdHoc);
        let signed = "Identifier=io.github.glockbender.dev-cache\nSignature size=1686\nAuthority=dev-cache local signing\nTeamIdentifier=not set\n";
        assert_eq!(
            parse_signature(signed),
            Signature::Signed {
                identifier: "io.github.glockbender.dev-cache".to_owned(),
                authority: "dev-cache local signing".to_owned(),
            }
        );
    }

    #[test]
    fn parses_the_designated_requirement_and_the_certificate_it_names() {
        // `codesign -d -r-` output as for `make install`'s self-signed
        // certificate (a made-up hash), and the linker's ad-hoc signature.
        let requirement = "identifier \"io.github.glockbender.dev-cache\" and certificate leaf = H\"0123456789abcdef0123456789abcdef01234567\"";
        let signed =
            parse_designated(&format!("Executable=/x\ndesignated => {requirement}\n")).unwrap();
        assert_eq!(signed.requirement.as_deref(), Some(requirement));
        assert_eq!(
            signed.certificate.as_deref(),
            Some("0123456789ABCDEF0123456789ABCDEF01234567")
        );
        let adhoc = parse_designated(
            "# designated => cdhash H\"35cf4c2676058398cf84f195b7ceb0fd2a63092e\"\n",
        )
        .unwrap();
        assert_eq!(
            adhoc.requirement.as_deref(),
            Some("cdhash H\"35cf4c2676058398cf84f195b7ceb0fd2a63092e\"")
        );
        assert_eq!(adhoc.certificate, None);
        // A Developer ID requirement names the team, not the certificate.
        let team = "identifier \"x\" and anchor apple generic and certificate leaf[subject.OU] = ABCDE12345";
        let developer_id = parse_designated(&format!("designated => {team}\n")).unwrap();
        assert_eq!(developer_id.requirement.as_deref(), Some(team));
        assert_eq!(developer_id.certificate, None);
        let short = parse_designated("designated => certificate leaf = H\"01234567\"\n").unwrap();
        assert_eq!(short.certificate, None);
        assert!(short.requirement.is_some());
        // No requirement at all: what macOS keys its answer on is unknown.
        assert_eq!(parse_designated(""), None);
        assert_eq!(parse_designated("Executable=/x\ndesignated => \n"), None);
    }

    #[test]
    fn parses_a_job_from_launchctl_print() {
        // As `launchctl print` shows a job; the deeper `state` lines belong
        // to its parts.
        let ended = "gui/501/x = {\n\tactive count = 0\n\tstate = not running\n\n\truns = 1\n\tlast exit code = 78: EX_CONFIG\n\tendpoints = {\n\t\tstate = active\n\t}\n}\n";
        assert_eq!(
            parse_job_info(ended),
            JobInfo {
                running: false,
                runs: 1,
                last_exit: "78: EX_CONFIG".to_owned(),
            }
        );
        assert!(parse_job_info(ended).ended());
        let running =
            "\tstate = running\n\truns = 1\n\tpid = 665\n\tlast exit code = (never exited)\n";
        let job = parse_job_info(running);
        assert!(job.running && !job.ended());
        assert_eq!(job.last_exit, "(never exited)");
        // launchd starting it: started once, neither running nor ended.
        let starting = "\tstate = spawn scheduled\n\truns = 1\n\tlast exit code = (never exited)\n";
        let job = parse_job_info(starting);
        assert!(!job.running && job.runs == 1 && !job.ended(), "{job:?}");
        // Ended by a signal, with no exit code.
        let killed = "\tstate = not running\n\truns = 1\n\tlast exit code = (never exited)\n\tlast terminating signal = Killed: 9\n";
        let job = parse_job_info(killed);
        assert_eq!(job.last_exit, "signal Killed: 9");
        assert!(job.ended());
        assert_eq!(
            parse_job_info(""),
            JobInfo {
                running: false,
                runs: 0,
                last_exit: String::new(),
            }
        );
    }

    #[test]
    fn reads_the_attachment_of_a_real_volume() {
        let sys = RealSys::new(None);
        let a = sys.attachment(Path::new("/")).unwrap();
        assert!(a.device.starts_with("disk"), "{a:?}");
        assert!(!a.boot.is_empty() && !a.boot.contains('/'), "{a:?}");
        assert!(a.time().unwrap() <= SystemTime::now());
        assert_eq!(a.id(), format!("{}/{}/{}", a.boot, a.device, a.since));
        assert_eq!(sys.attachment(Path::new("/")).unwrap(), a);
        let none = Attachment {
            since: u64::MAX,
            ..a
        };
        assert_eq!(none.time(), None);
        let missing = sys.attachment(Path::new("/nonexistent/x")).unwrap_err();
        assert!(missing.message().contains("diskutil"), "{missing:?}");
    }

    #[test]
    fn reads_real_signatures() {
        let sys = RealSys::new(None);
        // The linker signs a test binary ad hoc.
        let me = std::env::current_exe().unwrap();
        assert_eq!(sys.signature(&me).unwrap(), Signature::AdHoc);
        match sys.signature(Path::new("/bin/ls")).unwrap() {
            Signature::Signed {
                identifier,
                authority,
            } => {
                assert_eq!(identifier, "com.apple.ls");
                assert!(!authority.is_empty());
            }
            other => panic!("{other:?}"),
        }
        let dir = TempDir::new();
        let script = dir.path().join("script.sh");
        fs::write(&script, "#!/bin/sh\n").unwrap();
        assert_eq!(sys.signature(&script).unwrap(), Signature::Unsigned);
        let err = sys.signature(&dir.path().join("missing")).unwrap_err();
        assert!(
            err.message().contains("cannot read the signature"),
            "{err:?}"
        );
        // An ad-hoc signature's requirement is its hash; Apple's names no
        // certificate; a program not signed has none.
        let adhoc = sys.designated(&me).unwrap();
        assert!(adhoc.requirement.unwrap().starts_with("cdhash H\""));
        assert_eq!(adhoc.certificate, None);
        let apple = sys.designated(Path::new("/bin/ls")).unwrap();
        assert_eq!(
            apple.requirement.as_deref(),
            Some("identifier \"com.apple.ls\" and anchor apple")
        );
        assert_eq!(apple.certificate, None);
        let unsigned = sys.designated(&script).unwrap();
        assert_eq!((unsigned.requirement, unsigned.certificate), (None, None));
        let err = sys.designated(&dir.path().join("missing")).unwrap_err();
        assert!(
            err.message().contains("cannot read the signature"),
            "{err:?}"
        );
    }

    #[test]
    fn a_sandbox_starts_no_job_and_stops_none() {
        let dir = TempDir::new();
        let sys = RealSys::new(Some(dir.path().to_path_buf()));
        let err = sys.job_start(&dir.path().join("job.plist")).unwrap_err();
        assert!(err.message().contains("sandbox"), "{err:?}");
        sys.job_stop("io.github.glockbender.dev-cache.access-probe")
            .unwrap();
        // Nor does it look at the real one.
        assert_eq!(
            sys.job_info("io.github.glockbender.dev-cache.access-probe")
                .unwrap(),
            None
        );
    }

    #[test]
    fn stopping_a_job_that_is_not_loaded_succeeds() {
        RealSys::new(None)
            .job_stop("io.github.glockbender.dev-cache.no-such-job")
            .unwrap();
    }

    #[test]
    fn parses_ps_output() {
        let out = "  1 /sbin/launchd\n 42 /opt/homebrew/bin/go\n 43 go\n 44 gopls\n bad line\n 45 /x/tart\n 46 /Volumes/My Shared Files/go/bin/go\n";
        let procs = parse_ps(out, &["go", "tart"]);
        assert_eq!(
            procs,
            vec![
                Proc {
                    pid: 42,
                    name: "go".into()
                },
                Proc {
                    pid: 43,
                    name: "go".into()
                },
                Proc {
                    pid: 45,
                    name: "tart".into()
                },
                Proc {
                    pid: 46,
                    name: "go".into()
                },
            ]
        );
    }

    #[test]
    fn parses_command_lines() {
        // As `ps -axww -o pid=,ppid=,lstart=,ucomm=,command=` prints it.
        let out = "\
    1     0 Thu Dec  3 01:50:47 2026     launchd          /sbin/launchd
22270 21787 Sun Dec 27 01:23:18 2026     go               go test -race ./...
14613 44193 Sun Dec 27 01:44:35 2026     claude-sandbox   /h/go/bin/claude-sandbox exec
  300     1 Sun Dec 27 01:44:35 2026     Google Chrome He /Applications/Google Chrome.app/x --type=y
  301     1 Sun Dec 27 01:44:35 2026     zombie
";
        let found = parse_command_lines(out).unwrap();
        let e = parse_command_lines(&format!("{out}bad line\n")).unwrap_err();
        assert_eq!(e.message(), "ps printed a line that cannot be read");
        let names: Vec<(u32, u32, &str, &str)> = found
            .iter()
            .map(|c| (c.pid, c.ppid, c.name.as_str(), c.line.as_str()))
            .collect();
        assert_eq!(
            names,
            [
                (1, 0, "launchd", "/sbin/launchd"),
                (22270, 21787, "go", "go test -race ./..."),
                (
                    14613,
                    44193,
                    "claude-sandbox",
                    "/h/go/bin/claude-sandbox exec"
                ),
                (
                    300,
                    1,
                    "Google Chrome He",
                    "/Applications/Google Chrome.app/x --type=y"
                ),
                (301, 1, "zombie", ""),
            ]
        );
        assert_eq!(found[1].started_at, 1_798_334_598);
        // Its own, for real.
        let own = RealSys::new(None).command_lines().unwrap();
        let me = own.iter().find(|c| c.pid == std::process::id()).unwrap();
        assert!(!me.line.is_empty() && me.started_at > 1_700_000_000);
    }

    #[test]
    fn parses_what_is_open_directly_under_a_folder() {
        let out = "p1\ncgo\nfcwd\nn/v/go-tmp/go-build1/b001\nftxt\nn/l/go-tmp/go-build2/x.test\n\
                   f3\naw\nn/l/go-tmp/go-build2/log\nf4\nn/v/go-tmp\nf5\nn/v/other/go-build3\n";
        let folders = [PathBuf::from("/v/go-tmp"), PathBuf::from("/l/go-tmp")];
        let open: Vec<OsString> = parse_open_entries(out, &folders).into_iter().collect();
        assert_eq!(open, ["go-build1", "go-build2"]);
    }

    #[test]
    fn parses_lsof_output() {
        // As `lsof -F pcfan` prints it: a working folder and a program have
        // no access field, a file open for reading `r`, for writing `w`, for
        // both (a lock file) `u`.
        let out = "p10\ncgo\nfcwd\nn/v/dev-cache/go-build\nf3\nar\nn/v/dev-cache/go-build/a\n\
                   ftxt\nn/v/dev-cache/cargo-build/m.dylib\nf4\nar\nn/dev/null\n\
                   p11\nchf\nf4\naw\nn/v/dev-cache/huggingface/blob.incomplete\n\
                   p12\ncpython\nf5\nau\nn/v/dev-cache/huggingface/.locks/x.lock\n\
                   p13\nczsh\nf6\naw\nn/v/other.txt\nfcwd\nn/v/dev-cache\n\
                   p14\ncvim\nf7\nar\nn/l/file\n\
                   p15\nctart\nf8\naw\nn/elsewhere\n";
        let pids_but = |dirs: &[&str], except: &[&str], written: &[&str]| -> Vec<u32> {
            let list = |l: &[&str]| l.iter().map(PathBuf::from).collect::<Vec<_>>();
            parse_lsof(out, &list(dirs), &list(except), &list(written))
                .iter()
                .map(|p| p.pid)
                .collect()
        };
        let pids = |dirs: &[&str], written: &[&str]| pids_but(dirs, &[], written);
        // Anything open counts under `dirs`, as eject needs.
        assert_eq!(pids(&["/v"], &[]), [10, 11, 12, 13]);
        assert_eq!(pids(&["/v/dev-cache", "/l"], &[]), [10, 11, 12, 13, 14]);
        // Under `written` only files open for writing do: not the working
        // folders, the program, the reader or the writer outside it.
        assert_eq!(pids(&["/l"], &["/v/dev-cache"]), [11, 12, 14]);
        assert!(pids(&[], &[]).is_empty());
        // What lies under `except` does not count, the rest still does: go
        // still counts for its file in cargo-build.
        assert_eq!(
            pids_but(&["/v/dev-cache"], &["/v/dev-cache/go-build"], &[]),
            [10, 11, 12, 13]
        );
        assert_eq!(
            pids_but(
                &["/v/dev-cache"],
                &["/v/dev-cache/go-build", "/v/dev-cache/cargo-build"],
                &[]
            ),
            [11, 12, 13]
        );
        // Nor does what is open for writing there.
        assert!(pids_but(&[], &["/v/dev-cache/huggingface"], &["/v/dev-cache"]).is_empty());
        let named = parse_lsof(out, &[], &[], &[PathBuf::from("/v/dev-cache")]);
        assert_eq!(
            named[0],
            Proc {
                pid: 11,
                name: "hf".into()
            }
        );
    }

    #[test]
    fn sandbox_keeps_session_effects_in_a_folder() {
        let dir = TempDir::new();
        let sys = RealSys::new(Some(dir.path().to_path_buf()));
        assert_eq!(sys.launchctl_getenv("TART_HOME").unwrap(), None);
        sys.launchctl_setenv("TART_HOME", "/x").unwrap();
        assert_eq!(
            sys.launchctl_getenv("TART_HOME").unwrap().as_deref(),
            Some("/x")
        );
        sys.launchctl_unsetenv("TART_HOME").unwrap();
        sys.launchctl_unsetenv("TART_HOME").unwrap();
        assert_eq!(sys.launchctl_getenv("TART_HOME").unwrap(), None);

        assert!(!sys.agent_loaded().unwrap());
        sys.agent_load(Path::new("/p.plist")).unwrap();
        assert!(sys.agent_loaded().unwrap());
        sys.agent_unload().unwrap();
        sys.agent_unload().unwrap();
        assert!(!sys.agent_loaded().unwrap());

        assert!(sys.processes_named(&["go"]).unwrap().is_empty());
        fs::write(
            dir.path().join("processes"),
            "7 /usr/local/go/bin/go\n8 cargo\n",
        )
        .unwrap();
        assert_eq!(
            sys.processes_named(&["go"]).unwrap(),
            vec![Proc {
                pid: 7,
                name: "go".into()
            }]
        );
    }

    #[test]
    fn the_clock_tells_the_time_of_day() {
        let clock = RealSys::new(None).local_clock(1_797_874_746).unwrap();
        let parts: Vec<&str> = clock.split(':').collect();
        assert_eq!(parts.len(), 3, "{clock}");
        assert!(
            parts
                .iter()
                .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit())),
            "{clock}"
        );
        // Whatever the zone, the seconds are those of UTC (17:39:06).
        assert!(clock.ends_with(":06"), "{clock}");
    }

    #[test]
    fn a_waiting_probe_is_told_from_a_process_that_got_its_pid() {
        // A child of this test, not a probe: its arguments only look like
        // one's.
        let mut child = Command::new("/bin/sh")
            .args(["-c", "sleep 30; :", PROBE_ARG])
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let sys = RealSys::new(None);
        let started = epoch_secs(SystemTime::now());
        let pid = child.id();
        let probe = |started| Probe { pid, started };
        // Right after the start `ps` may not show the arguments yet.
        let deadline = Instant::now() + Duration::from_secs(10);
        while !sys.probe_waiting(probe(started)) {
            assert!(Instant::now() < deadline, "never seen waiting");
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(sys.probe_waiting(probe(started - 10)), "it started late");
        assert!(!sys.probe_waiting(probe(started - 100)), "a later process");
        let other = Probe {
            pid: std::process::id(),
            started,
        };
        assert!(!sys.probe_waiting(other), "not a probe");
        child.kill().unwrap();
        child.wait().unwrap();
        assert!(!sys.probe_waiting(probe(started)), "gone");
    }

    #[test]
    fn lsof_finds_a_file_this_process_holds() {
        let written = TempDir::new();
        let _writer = fs::File::create(written.path().join("held")).unwrap();
        let read = TempDir::new();
        let path = read.path().join("read");
        fs::write(&path, "x").unwrap();
        let _reader = fs::File::open(&path).unwrap();
        let locked = TempDir::new();
        let _lock = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(locked.path().join("x.lock"))
            .unwrap();
        let empty = TempDir::new();
        let sys = RealSys::new(None);
        let holds = |dirs: &[&Path], w: &[&Path]| {
            let procs = sys.open_files_under(dirs, &[], w).unwrap();
            procs.iter().any(|p| p.pid == std::process::id())
        };
        assert!(holds(&[empty.path(), written.path()], &[]));
        assert!(holds(&[read.path()], &[]));
        assert!(!holds(&[empty.path()], &[]));
        assert!(holds(&[], &[written.path()]));
        assert!(!holds(&[], &[read.path()]), "a reader is not a writer");
        assert!(holds(&[], &[locked.path()]), "a lock open for both is");
    }

    #[test]
    fn a_failed_lsof_is_an_error_not_a_shorter_list() {
        use std::os::unix::process::ExitStatusExt as _;
        let output = |status| Output {
            status: std::process::ExitStatus::from_raw(status),
            stdout: b"p200\nczsh\nfcwd\na \nn/Volumes/devcache/a\n".to_vec(),
            stderr: Vec::new(),
        };
        let mount = Path::new("/Volumes/devcache");
        let listed = holders_from(&output(0), mount).unwrap();
        assert_eq!(listed.list.len(), 1);
        let dirs = [mount.to_path_buf()];
        assert_eq!(
            open_files_from(&output(0), &dirs, &[], &[]).unwrap().len(),
            1
        );
        // Killed (SIGKILL) after printing a working folder alone, or ended
        // with status 1: the rest may be missing.
        for status in [9, 1 << 8] {
            let err = holders_from(&output(status), mount).unwrap_err();
            assert!(err.message().contains("lsof failed"), "{err}");
            let err = open_files_from(&output(status), &dirs, &[], &[]).unwrap_err();
            assert!(err.message().contains("lsof failed"), "{err}");
        }
    }

    #[test]
    fn an_lsof_that_fails_after_listing_is_an_error_for_every_caller() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let held = dir.path().join("held");
        fs::create_dir(&held).unwrap();
        let held = fs::canonicalize(&held).unwrap();
        let lsof = dir.path().join("lsof");
        fs::write(
            &lsof,
            format!(
                "#!/bin/sh\nprintf 'p200\\nczsh\\nf3\\naw\\nn{}/a\\n'\nexit 1\n",
                held.display()
            ),
        )
        .unwrap();
        fs::set_permissions(&lsof, fs::Permissions::from_mode(0o755)).unwrap();
        let sys = RealSys {
            sandbox: None,
            lsof: Some(lsof),
            codesign: None,
            launchctl: None,
            ps: None,
            timeout: None,
            cancel: std::sync::OnceLock::new(),
        };
        let err = sys.open_files_under(&[&held], &[], &[]).unwrap_err();
        assert!(err.message().contains("lsof failed"), "{err}");
        let err = sys.holders(&held).unwrap_err();
        assert!(err.message().contains("lsof failed"), "{err}");
    }

    #[test]
    fn an_lsof_that_does_not_end_is_given_up_for_every_caller() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let lsof = dir.path().join("lsof");
        fs::write(&lsof, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&lsof, fs::Permissions::from_mode(0o755)).unwrap();
        let sys = RealSys {
            sandbox: None,
            lsof: Some(lsof),
            codesign: None,
            launchctl: None,
            ps: None,
            timeout: Some(Duration::from_millis(300)),
            cancel: std::sync::OnceLock::new(),
        };
        let start = Instant::now();
        let held = dir.path();
        let err = sys.open_files_under(&[held], &[], &[]).unwrap_err();
        assert!(err.message().contains("did not end within 300ms"), "{err}");
        let err = sys.holders(held).unwrap_err();
        assert!(err.message().contains("did not end"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_codesign_that_does_not_end_is_given_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let codesign = dir.path().join("codesign");
        fs::write(&codesign, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&codesign, fs::Permissions::from_mode(0o755)).unwrap();
        let sys = RealSys {
            sandbox: None,
            lsof: None,
            codesign: Some(codesign.clone()),
            launchctl: None,
            ps: None,
            timeout: Some(Duration::from_millis(300)),
            cancel: std::sync::OnceLock::new(),
        };
        let start = Instant::now();
        let err = sys.designated(Path::new("/bin/ls")).unwrap_err();
        assert!(
            err.message().contains("codesign did not end within 300ms"),
            "{err}"
        );
        assert!(sys.signature(Path::new("/bin/ls")).is_err());
        assert!(start.elapsed() < Duration::from_secs(5));

        // One that ends well and prints no requirement tells nothing. With
        // the usual limit: under load a shell can take more than 300 ms to
        // start, and only the output is checked here.
        fs::write(&codesign, "#!/bin/sh\necho Executable=/bin/ls\n").unwrap();
        let sys = RealSys {
            timeout: None,
            ..sys
        };
        let err = sys.designated(Path::new("/bin/ls")).unwrap_err();
        assert!(
            err.message().contains("printed no designated requirement"),
            "{err}"
        );
    }

    #[test]
    fn a_launchctl_that_does_not_end_is_given_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let launchctl = dir.path().join("launchctl");
        fs::write(&launchctl, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&launchctl, fs::Permissions::from_mode(0o755)).unwrap();
        let sys = RealSys {
            sandbox: None,
            lsof: None,
            codesign: None,
            launchctl: Some(launchctl),
            ps: None,
            timeout: Some(Duration::from_millis(300)),
            cancel: std::sync::OnceLock::new(),
        };
        let start = Instant::now();
        let err = sys.job_info("x").unwrap_err();
        assert!(
            err.message().contains("launchctl did not end within 300ms"),
            "{err}"
        );
        assert!(sys.launchctl_getenv("X").is_err());
        assert!(sys.agent_loaded().is_err());
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn a_ps_that_fails_is_not_read_as_a_process_gone() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let ps = dir.path().join("ps");
        // As macOS `ps` fails: exit 1, as for no such process, but with a
        // message.
        fs::write(&ps, "#!/bin/sh\necho 'ps: sysctl failed' >&2\nexit 1\n").unwrap();
        fs::set_permissions(&ps, fs::Permissions::from_mode(0o755)).unwrap();
        let sys = RealSys {
            sandbox: None,
            lsof: None,
            codesign: None,
            launchctl: None,
            ps: Some(ps),
            timeout: None,
            cancel: std::sync::OnceLock::new(),
        };
        let err = sys.start_of(1).unwrap_err();
        assert!(err.message().contains("sysctl failed"), "{err}");
        assert!(sys.process_elapsed(1).is_err());
        assert_eq!(sys.started_at(1), None);
    }

    #[test]
    fn a_ps_that_does_not_end_is_given_up() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = TempDir::new();
        let ps = dir.path().join("ps");
        fs::write(&ps, "#!/bin/sh\nexec sleep 30\n").unwrap();
        fs::set_permissions(&ps, fs::Permissions::from_mode(0o755)).unwrap();
        let sys = RealSys {
            sandbox: None,
            lsof: None,
            codesign: None,
            launchctl: None,
            ps: Some(ps),
            timeout: Some(Duration::from_millis(300)),
            cancel: std::sync::OnceLock::new(),
        };
        let start = Instant::now();
        let err = sys.process_table().unwrap_err();
        assert!(
            err.message().contains("ps did not end within 300ms"),
            "{err}"
        );
        assert!(sys.processes_named(&["go"]).is_err());
        assert!(sys.process_elapsed(1).is_err());
        assert_eq!(sys.process_age(1), None);
        let probe = Probe { pid: 1, started: 0 };
        assert!(!sys.probe_waiting(probe));
        assert!(start.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn parses_holders_by_how_they_hold_the_volume() {
        // As `lsof -F pcfan` prints it (`t` lines are not asked for, and are
        // ignored all the same).
        let out = "p100\ncvim\nfcwd\na \ntDIR\nn/Volumes/devcache/dev-cache/proj\n\
                   ftxt\na \nn/usr/bin/vim\nf3\nar\nn/Volumes/devcache/x/read\n\
                   p200\nczsh\nfcwd\na \nn/Volumes/devcache/dev-cache/a\n\
                   p300\ncrustc\nfcwd\na \nn/Users/me/proj\n\
                   f5\naw\nn/Volumes/devcache/dev-cache/cargo-build/x\n\
                   f6\nar\nn/Volumes/devcache/dev-cache/cargo-build/y\n\
                   p400\ncgo\nftxt\na \nn/Volumes/devcache/dev-cache/go-mod/index\n\
                   p500\ncodd\nfNOFD\na \nn/Volumes/devcache/z\n\
                   p600\ncthreads\nftwd\na \nn/Volumes/devcache/t\n\
                   p700\ncother\nfcwd\na \nn/tmp\nf4\nau\nn/Volumes/devcache2/x\n";
        let found = parse_holders(out, Path::new("/Volumes/devcache"));
        let hold = |pid, name: &str, hold, path: &str| Holder {
            proc: Proc {
                pid,
                name: name.into(),
            },
            hold,
            path: PathBuf::from(path),
        };
        assert_eq!(
            found.list,
            vec![
                hold(100, "vim", Hold::Read, "/Volumes/devcache/x/read"),
                hold(200, "zsh", Hold::Cwd, "/Volumes/devcache/dev-cache/a"),
                hold(
                    300,
                    "rustc",
                    Hold::Write,
                    "/Volumes/devcache/dev-cache/cargo-build/x"
                ),
                hold(
                    400,
                    "go",
                    Hold::Mapped,
                    "/Volumes/devcache/dev-cache/go-mod/index"
                ),
                // A kind of entry not known here is no working folder.
                hold(500, "odd", Hold::Read, "/Volumes/devcache/z"),
                hold(600, "threads", Hold::Cwd, "/Volumes/devcache/t"),
            ]
        );
        assert_eq!(found.cwd[&300], PathBuf::from("/Users/me/proj"));
        assert_eq!(found.cwd[&700], PathBuf::from("/tmp"));
        assert!(!found.cwd.contains_key(&600));
    }

    #[test]
    fn parses_the_process_table() {
        let out = "    1     0     0 Thu Dec 17 09:00:01 2026     /sbin/launchd\n\
                   \x20 420     1   501 Sun Dec  6 17:16:04 2026     /Applications/Visual Studio Code.app/Contents/MacOS/Electron\n\
                   \x20 421   420   501 Sun Dec 20 17:16:04 2026     cargo\n\
                   \x20 423   421   501 Sun Dec 20 17:16:05 2026     <defunct>\n\
                   not a process\n\
                   \x20 422   421   501 Sun Dec 20 17:16\n";
        let table = parse_process_table(out);
        assert_eq!(table.len(), 3, "{table:?}");
        assert_eq!(table[0].name(), "launchd");
        assert_eq!(table[1].uid, 501);
        assert_eq!(
            table[0].started_at, 1_797_498_001,
            "2026-12-17 09:00:01 UTC"
        );
        assert_eq!(
            table[1].started_at, 1_796_577_364,
            "2026-12-06 17:16:04 UTC"
        );
        assert_eq!(
            lstart_secs(&["Thu", "Jan", "1", "00:00:00", "1970"]),
            Some(0)
        );
        assert_eq!(
            lstart_secs(&["Thu", "Feb", "29", "12:00:00", "2024"]),
            Some(1_709_208_000)
        );
        assert_eq!(lstart_secs(&["Thu", "Foo", "29", "12:00:00", "2024"]), None);
        assert_eq!(lstart_secs(&["Thu", "Feb", "29", "12:00", "2024"]), None);
        assert_eq!(table[1].name(), "Electron");
        assert!(
            table[1]
                .path
                .starts_with("/Applications/Visual Studio Code.app/")
        );
        assert_eq!((table[2].pid, table[2].ppid), (421, 420));
        assert_eq!(table[2].name(), "cargo");
    }

    #[test]
    fn reads_real_holders_and_processes() {
        let dir = TempDir::new();
        let _writer = fs::File::create(dir.path().join("held")).unwrap();
        let mut worker = Command::new("/bin/sleep")
            .arg("30")
            .current_dir(dir.path())
            .stdin(Stdio::null())
            .spawn()
            .unwrap();
        let sys = RealSys::new(None);
        let found = sys.holders(dir.path()).unwrap();
        let hold_of = |pid| {
            found
                .list
                .iter()
                .find(|h| h.proc.pid == pid)
                .map(|h| h.hold)
        };
        assert_eq!(hold_of(std::process::id()), Some(Hold::Write));
        assert_eq!(hold_of(worker.id()), Some(Hold::Cwd));
        assert_eq!(
            found.cwd.get(&worker.id()),
            Some(&fs::canonicalize(dir.path()).unwrap())
        );
        let table = sys.process_table().unwrap();
        let me = table.iter().find(|p| p.pid == std::process::id()).unwrap();
        assert_eq!(me.uid.to_string(), uid().unwrap());
        let child = table.iter().find(|p| p.pid == worker.id()).unwrap();
        assert_eq!((child.ppid, child.name()), (std::process::id(), "sleep"));
        let now = epoch_secs(SystemTime::now());
        assert!((now - child.started_at).abs() < 30, "{now} {child:?}");
        assert_eq!(sys.own_pid(), std::process::id());
        worker.kill().unwrap();
        worker.wait().unwrap();
    }

    #[test]
    fn a_sandbox_records_signals_instead_of_sending_them() {
        let dir = TempDir::new();
        let sys = RealSys::new(Some(dir.path().to_path_buf()));
        for signal in [Signal::Int, Signal::Term, Signal::Kill] {
            sys.signal(4_000_000, signal).unwrap();
        }
        assert_eq!(
            fs::read_to_string(dir.path().join("signals")).unwrap(),
            "4000000 INT\n4000000 TERM\n4000000 KILL\n"
        );
        let gone = RealSys::new(Some(dir.path().join("missing")));
        assert!(gone.signal(1, Signal::Int).is_err());
    }

    #[test]
    fn parses_version_lines() {
        let v = |major, minor, pre| Some(Version { major, minor, pre });
        assert_eq!(
            parse_version("cargo 1.98.1 (abc123 2026-10-01)"),
            v(1, 98, Pre::Release)
        );
        assert_eq!(
            parse_version("cargo 1.91.0-nightly (abc 2025-08-01)"),
            v(1, 91, Pre::Other)
        );
        assert_eq!(
            parse_version("cargo 1.91.0-beta.3 (abc 2025-09-20)"),
            v(1, 91, Pre::Beta)
        );
        assert_eq!(parse_version("rustc 1.91.0-dev"), v(1, 91, Pre::Other));
        assert_eq!(parse_version("tool 2.7"), v(2, 7, Pre::Release));
        assert_eq!(parse_version("cargo 1"), None);
        assert_eq!(parse_version("cargo"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn a_beta_of_the_minimum_meets_it_and_a_nightly_cannot_tell() {
        let meets = |line: &str| parse_version(line).unwrap().meets((1, 91));
        assert_eq!(meets("cargo 1.91.0 (ea2d97820 2025-10-10)"), Some(true));
        assert_eq!(meets("cargo 1.100.0-nightly (abc 2027-03-01)"), Some(true));
        assert_eq!(meets("cargo 1.92.0-nightly (abc 2025-10-01)"), Some(true));
        assert_eq!(meets("cargo 1.92.0-beta.2 (abc 2025-11-01)"), Some(true));
        // A 1.91 beta branched after `build.build-dir` was stable.
        assert_eq!(meets("cargo 1.91.0-beta.3 (abc 2025-09-20)"), Some(true));
        assert_eq!(meets("cargo 1.91.0-nightly (abc 2025-08-01)"), None);
        assert_eq!(meets("cargo 1.90.0 (840b83a10 2025-07-30)"), Some(false));
        assert_eq!(meets("cargo 1.90.0-beta.1 (abc 2025-07-01)"), Some(false));
    }

    #[test]
    fn parses_rustup_toolchain_lists() {
        let text = "stable-aarch64-apple-darwin (active, default) /u/.rustup/toolchains/stable-aarch64-apple-darwin\n\
                    1.90.0-aarch64-apple-darwin /u/.rustup/toolchains/1.90.0-aarch64-apple-darwin\n\
                    nightly-2025-08-01-aarch64-apple-darwin (active)\t/My Files/rustup/toolchains/nightly\n\
                    \n\
                    no installed toolchains\n";
        let list = parse_toolchains(text).unwrap();
        let names: Vec<(&str, &str, bool)> = list
            .iter()
            .map(|t| (t.name.as_str(), t.dir.to_str().unwrap(), t.default))
            .collect();
        assert_eq!(
            names,
            [
                (
                    "stable-aarch64-apple-darwin",
                    "/u/.rustup/toolchains/stable-aarch64-apple-darwin",
                    true
                ),
                (
                    "1.90.0-aarch64-apple-darwin",
                    "/u/.rustup/toolchains/1.90.0-aarch64-apple-darwin",
                    false
                ),
                (
                    "nightly-2025-08-01-aarch64-apple-darwin",
                    "/My Files/rustup/toolchains/nightly",
                    false
                ),
            ]
        );
        // A line in another format is not dropped: it could be a toolchain.
        let err =
            parse_toolchains(&format!("{text}stable (default) ~/rustup/stable\n")).unwrap_err();
        assert_eq!(
            err.message(),
            "cannot read this line of `rustup toolchain list -v`: stable (default) ~/rustup/stable"
        );
        assert!(
            parse_toolchains("no installed toolchains\n")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn lists_the_installed_rustup_toolchains() {
        // Without rustup there is nothing to list.
        let Some(list) = RealSys::new(None).rustup_toolchains().unwrap() else {
            return;
        };
        assert!(list.iter().all(|t| t.dir.is_dir()), "{list:?}");
        // The toolchain that built this test is among them, if rustup's.
        let cargo = Path::new(env!("CARGO"));
        if cargo.components().any(|c| c.as_os_str() == ".rustup") {
            assert!(
                list.iter().any(|t| cargo.starts_with(&t.dir)),
                "{} not in {list:?}",
                cargo.display()
            );
        }
    }

    #[test]
    fn reads_a_program_version_in_a_folder() {
        let dir = TempDir::new();
        let sys = RealSys::new(None);
        let line = sys.program_version(env!("CARGO"), dir.path()).unwrap();
        assert!(line.starts_with("cargo "), "{line}");
        assert!(!line.contains('\n'));
        assert!(parse_version(&line).is_some_and(|v| v.meets((1, 91)) == Some(true)));
        // ls has no --version on macOS: the failure names the program.
        assert!(
            sys.program_version("/bin/ls", dir.path())
                .is_err_and(|e| e.message().contains("/bin/ls --version failed"))
        );
        assert!(
            sys.program_version("/nonexistent/prog", dir.path())
                .is_err_and(|e| e.message().contains("cannot run /nonexistent/prog"))
        );
    }

    #[test]
    fn a_program_version_is_read_without_rustup_toolchain() {
        use std::os::unix::fs::PermissionsExt as _;
        // Under rustup's cargo the tests inherit the variable; without
        // rustup there is nothing to drop and nothing to show.
        if std::env::var_os("RUSTUP_TOOLCHAIN").is_none() {
            return;
        }
        let dir = TempDir::new();
        let probe = dir.path().join("probe");
        fs::write(
            &probe,
            "#!/bin/sh\nif [ -z \"$RUSTUP_TOOLCHAIN\" ]; then echo 'probe unset'; else echo \"probe $RUSTUP_TOOLCHAIN\"; fi\necho second\n",
        )
        .unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
        let line = RealSys::new(None)
            .program_version(probe.to_str().unwrap(), dir.path())
            .unwrap();
        assert_eq!(line, "probe unset");
    }
}
