//! Test helpers: temporary folders and doubles for `Fs` and `Sys` that share
//! one step counter, so a test can fail "the N-th change" across both.

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result};
use crate::fs::{Fs, RealFs};
use crate::paths::Paths;
use crate::sys::{AgentRun, Attachment, Probe, Proc, Signature, Sys, Toolchain};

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
            Err(format!("injected failure at step {n}: {what}"))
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
    fn changed(&self, _: &std::fs::Metadata) -> Option<SystemTime> {
        None
    }
}

/// A scripted operating system.
#[derive(Debug)]
pub struct FakeSys {
    steps: Rc<Steps>,
    /// Volume UUID per mount point.
    pub uuids: RefCell<BTreeMap<PathBuf, String>>,
    /// Go's env file.
    pub go_file: RefCell<BTreeMap<String, String>>,
    /// Values `go env` prints when the env file has none.
    pub go_defaults: BTreeMap<String, String>,
    /// `launchctl` environment.
    pub launchctl: RefCell<BTreeMap<String, String>>,
    /// Whether the agent is loaded.
    pub loaded: Cell<bool>,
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
    /// Result of `verify_volume`.
    pub verify_error: RefCell<Option<String>>,
    /// Result of `unmount_volume`.
    pub unmount_error: RefCell<Option<String>>,
    /// Mount points unmounted.
    pub unmounted: RefCell<Vec<PathBuf>>,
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
    /// Result of `attachment`, for every mount; `None` cannot be read. The
    /// default is attached at the start of 1970, before any write a test
    /// makes, so it bounds no recovery window.
    pub attachment: RefCell<Option<Attachment>>,
    /// Mounts whose probe hangs; its pid is 4242.
    pub hung: RefCell<Vec<PathBuf>>,
    /// Whether the last hung probe is still waiting.
    pub probe_still_waiting: Cell<bool>,
    /// How many probes were started.
    pub probes: Cell<usize>,
    /// How long every process has run, as `ps` tells.
    pub age: Cell<Option<Duration>>,
    /// Notifications posted: (title, text).
    pub notifications: RefCell<Vec<(String, String)>>,
    /// What `agent_kickstart` returns.
    pub kickstart: Cell<bool>,
    /// How often the agent was kickstarted.
    pub kickstarts: Cell<usize>,
}

impl FakeSys {
    /// The probe a hung mount leaves, started now.
    pub fn hung_probe(&self) -> Probe {
        Probe {
            pid: 4242,
            started: crate::events::secs(self.now.get()),
        }
    }

    /// A fake with Go defaults under `home`.
    pub fn new(home: &Path, steps: Rc<Steps>) -> Self {
        let mut go_defaults = BTreeMap::new();
        go_defaults.insert(
            "GOCACHE".to_owned(),
            home.join("Library/Caches/go-build").display().to_string(),
        );
        go_defaults.insert(
            "GOMODCACHE".to_owned(),
            home.join("go/pkg/mod").display().to_string(),
        );
        go_defaults.insert("GOPATH".to_owned(), home.join("go").display().to_string());
        Self {
            steps,
            uuids: RefCell::default(),
            go_file: RefCell::default(),
            go_defaults,
            launchctl: RefCell::default(),
            loaded: Cell::new(false),
            procs: RefCell::default(),
            open: RefCell::default(),
            open_reading: RefCell::default(),
            open_for_calls: Cell::new(usize::MAX),
            open_error: RefCell::default(),
            procs_for_calls: Cell::new(usize::MAX),
            procs_start_after: Cell::new(0),
            procs_error: RefCell::default(),
            verify_error: RefCell::default(),
            unmount_error: RefCell::default(),
            unmounted: RefCell::default(),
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
            attachment: RefCell::new(Some(Attachment {
                boot: "boot-1".to_owned(),
                device: "disk9s1".to_owned(),
                since: 1,
            })),
            hung: RefCell::default(),
            probe_still_waiting: Cell::new(false),
            probes: Cell::new(0),
            age: Cell::new(None),
            notifications: RefCell::default(),
            kickstart: Cell::new(false),
            kickstarts: Cell::new(0),
        }
    }

    fn step(&self, what: &str) -> Result<()> {
        self.steps.step(what).map_err(Error::new)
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
    fn agent_load(&self, _plist: &Path) -> Result<()> {
        self.step("agent load")?;
        self.loaded.set(true);
        Ok(())
    }
    fn agent_unload(&self) -> Result<()> {
        self.step("agent unload")?;
        self.loaded.set(false);
        Ok(())
    }
    fn agent_loaded(&self) -> Result<bool> {
        Ok(self.loaded.get())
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
    fn open_files_under(&self, dirs: &[&Path], written: &[&Path]) -> Result<Vec<Proc>> {
        if let Some(e) = self.open_error.borrow().clone() {
            return Err(Error::new(e));
        }
        let left = self.open_for_calls.get();
        if left == 0 {
            return Ok(Vec::new());
        }
        self.open_for_calls.set(left.saturating_sub(1));
        let under = |p: &Path, list: &[&Path]| list.iter().any(|d| p.starts_with(d));
        let writing = self.open.borrow();
        let reading = self.open_reading.borrow();
        let mut found: Vec<Proc> = writing
            .iter()
            .filter(|(p, _)| under(p, dirs) || under(p, written))
            .chain(reading.iter().filter(|(p, _)| under(p, dirs)))
            .map(|(_, p)| p.clone())
            .collect();
        found.dedup();
        Ok(found)
    }
    fn verify_volume(&self, _mount: &Path) -> Result<()> {
        self.verify_error
            .borrow()
            .clone()
            .map_or(Ok(()), |e| Err(Error::new(e)))
    }
    fn test_pause(&self, point: &str) {
        assert_ne!(
            *self.panic_at.borrow(),
            Some(point),
            "the process ends here"
        );
    }
    fn unmount_volume(&self, mount: &Path) -> Result<()> {
        self.step("unmount")?;
        if let Some(e) = self.unmount_error.borrow().clone() {
            return Err(Error::new(e));
        }
        self.unmounted.borrow_mut().push(mount.to_path_buf());
        Ok(())
    }
    fn attachment(&self, _mount: &Path) -> Result<Attachment> {
        self.attachment
            .borrow()
            .clone()
            .ok_or_else(|| Error::new("diskutil info failed"))
    }
    fn probe_volume(&self, mount: &Path, _timeout: Duration) -> Result<Option<Probe>> {
        self.probes.set(self.probes.get() + 1);
        Ok(self
            .hung
            .borrow()
            .iter()
            .any(|m| m == mount)
            .then(|| self.hung_probe()))
    }
    fn probe_waiting(&self, probe: Probe) -> bool {
        probe.pid == 4242 && self.probe_still_waiting.get()
    }
    fn process_age(&self, _pid: u32) -> Option<Duration> {
        self.age.get()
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
    }
}
