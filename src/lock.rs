//! The `~/.dev-cache.lock` lock: `flock(2)` through `File::lock`, so shell
//! scripts using `flock(1)` on the same file interoperate.
//!
//! Whoever takes it writes who it is beside it, in `~/.dev-cache.lock.holder`
//! ([`Holder`]), so that one waiting can say whom it waits for. A script
//! using `flock(1)` writes nothing there: the record is believed only while
//! the lock is taken and `ps` shows its process, started when it says.

use std::fs::{File, OpenOptions, TryLockError};
use std::os::fd::AsFd as _;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result};
use crate::events;
use crate::json::Json;
use crate::paths::Paths;
use crate::sys::Sys;

/// What a wait asks while the lock is taken: given how long it waited and
/// a way to ask who holds it, a reason to give up, or `None` to go on.
pub type Look<'a, T> = dyn FnMut(Duration, &dyn Fn() -> Option<Holder>) -> Option<T> + 'a;

/// How often a wait tries the lock again.
const RETRY: Duration = Duration::from_millis(100);

/// Held lock; released when dropped. While it is held, the watcher may
/// take the process over (see [`crate::watch`]).
#[derive(Debug)]
pub struct Lock {
    file: File,
    record: Option<HolderRecord>,
}

impl Drop for Lock {
    fn drop(&mut self) {
        crate::watch::WATCH.release();
        release(&self.file, self.record.as_ref());
    }
}

/// Who holds the lock, as it wrote, and `ps` confirmed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Holder {
    /// Its process.
    pub pid: u32,
    /// When that process started, in seconds since 1970 (`ps`'s `lstart`).
    pub started_at: i64,
    /// Its arguments after the program's name.
    pub args: Vec<String>,
    /// Since when it holds the lock, in seconds since 1970.
    pub since: i64,
}

impl Holder {
    /// The LaunchAgent's run.
    #[must_use]
    pub fn is_service(&self) -> bool {
        self.words().first() == Some(&"agent")
    }

    /// Its arguments without `--json`, which may come before the command.
    fn words(&self) -> Vec<&str> {
        self.args
            .iter()
            .map(String::as_str)
            .filter(|a| *a != "--json")
            .collect()
    }

    /// A command Agent Watch runs.
    #[must_use]
    pub fn is_adapter(&self) -> bool {
        self.words().first() == Some(&"adapter")
    }

    /// An eject, from a terminal or from Agent Watch, forced or not. Agent
    /// Watch's `eject-force` without `--confirm` only asks: it ejects nothing.
    #[must_use]
    pub fn is_eject(&self) -> bool {
        match self.words()[..] {
            ["eject", ..] | ["adapter", "run", "eject", ..] => true,
            ["adapter", "run", "eject-force", ref rest @ ..] => rest.contains(&"--confirm"),
            _ => false,
        }
    }

    /// The command as typed, without what it was given: `dev-cache prune`.
    #[must_use]
    pub fn command(&self) -> String {
        let mut words = self.words();
        words.truncate(if self.is_adapter() { 3 } else { 1 });
        words.insert(0, "dev-cache");
        words.join(" ")
    }

    /// For people: `the service`, `a terminal command, pid 4242`.
    #[must_use]
    pub fn describe(&self) -> String {
        if self.is_service() {
            "the service".to_owned()
        } else if self.is_adapter() {
            format!("another Agent Watch action, pid {}", self.pid)
        } else {
            let words = self.words();
            let command = words.first().copied().unwrap_or("dev-cache");
            format!("a terminal command ({command}), pid {}", self.pid)
        }
    }

    fn to_json(&self) -> Json {
        Json::obj([
            ("pid", Json::Int(i64::from(self.pid))),
            ("started_at", Json::Int(self.started_at)),
            (
                "command",
                Json::Arr(self.args.iter().map(Json::str).collect()),
            ),
            ("since", Json::Int(self.since)),
        ])
    }

    fn from_json(json: &Json) -> Option<Self> {
        Some(Self {
            pid: u32::try_from(json.get("pid")?.as_i64()?).ok()?,
            started_at: json.get("started_at")?.as_i64()?,
            args: json
                .get("command")?
                .as_array()?
                .iter()
                .map(|a| a.as_str().map(str::to_owned))
                .collect::<Option<_>>()?,
            since: json.get("since")?.as_i64()?,
        })
    }
}

/// Who holds the lock now, if its record says so and its process, started
/// when the record says, still runs. Called only while the lock is taken.
#[must_use]
pub fn holder(paths: &Paths, sys: &dyn Sys) -> Option<Holder> {
    let holder = recorded(paths)?;
    (sys.started_at(holder.pid) == Some(holder.started_at)).then_some(holder)
}

// The listener already owns an unreaped Child and can match its PID directly.
pub(crate) fn recorded(paths: &Paths) -> Option<Holder> {
    let text = std::fs::read_to_string(paths.lock_holder_file()).ok()?;
    Holder::from_json(&Json::parse(&text).ok()?)
}

/// Takes the lock, waiting up to `timeout`.
///
/// # Errors
/// When the file cannot be opened or another holder keeps it past `timeout`.
pub fn acquire(paths: &Paths, sys: &dyn Sys, timeout: Duration) -> Result<Lock> {
    let waited = acquire_while(paths, sys, &mut |waited, holder| {
        (waited >= timeout).then(holder)
    })?;
    waited.map_err(|holder| {
        let path = paths.lock_file();
        Error::new(holder.map_or_else(
            || {
                format!(
                    "{} is held by another process (another dev-cache or a cleanup script)",
                    path.display()
                )
            },
            |h| {
                format!(
                    "{} is held by dev-cache {} (pid {}, for {} s)",
                    path.display(),
                    h.args.join(" "),
                    h.pid,
                    events::secs(sys.now()).saturating_sub(h.since)
                )
            },
        ))
    })
}

pub(crate) fn open(paths: &Paths) -> std::io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(paths.lock_file())
}

// Only the listener shares the file description through the agent's unused
// stdin. A manual run or an older listener must still lock the actual file.
fn shared(file: &File) -> std::io::Result<Option<File>> {
    let inherited = File::from(std::io::stdin().as_fd().try_clone_to_owned()?);
    let a = inherited.metadata()?;
    let b = file.metadata()?;
    Ok((a.dev() == b.dev() && a.ino() == b.ino()).then_some(inherited))
}

/// Takes the lock, or gives up waiting for it once `look` gives a reason.
///
/// `look` is called while the lock is taken, with how long this call has
/// waited and a way to ask who holds it (which reads the record and runs
/// `ps`, so it is for `look` to say how often).
///
/// # Errors
/// When the file cannot be opened or locked.
pub fn acquire_while<T>(
    paths: &Paths,
    sys: &dyn Sys,
    look: &mut Look<'_, T>,
) -> Result<std::result::Result<Lock, T>> {
    let path = paths.lock_file();
    let mut file = open(paths).map_err(|e| Error::io("open", &path, &e))?;
    // Asked before the lock is taken: `ps` may take its time.
    let own = Holder {
        pid: sys.own_pid(),
        started_at: sys.started_at(sys.own_pid()).unwrap_or(0),
        args: sys.own_args(),
        since: 0,
    };
    if own.is_service()
        && std::env::var_os("DEV_CACHE_LISTENER").is_some()
        && let Some(inherited) = shared(&file).map_err(|e| Error::io("share", &path, &e))?
    {
        file = inherited;
    }
    let start = sys.now();
    loop {
        match file.try_lock() {
            Ok(()) => {
                // The old updater releases this lock for the new copy's
                // repair and service run. An unrelated change here could
                // otherwise be silently undone on automatic rollback.
                if !own.is_service()
                    && !own.words().starts_with(&["adapter", "repair"])
                    && !own.words().starts_with(&["update"])
                    && let Ok(request) = File::open(paths.state_dir().join("update-request"))
                    && request.try_lock().is_err()
                {
                    return Err(Error::new(
                        "update in progress; wait for it to finish and retry",
                    ));
                }
                crate::detach::begin(paths)?;
                let record = record(paths, &own, sys.now());
                crate::watch::WATCH.hold(file.try_clone().ok().map(|f| (f, record.clone())));
                return Ok(Ok(Lock { file, record }));
            }
            Err(TryLockError::WouldBlock) => {
                let waited = sys.now().duration_since(start).unwrap_or_default();
                if let Some(stop) = look(waited, &|| holder(paths, sys)) {
                    return Ok(Err(stop));
                }
                sys.sleep(RETRY);
            }
            Err(TryLockError::Error(e)) => return Err(Error::io("lock", &path, &e)),
        }
    }
}

/// The published record this lock acquisition may remove before unlocking.
#[derive(Debug, Clone)]
pub(crate) struct HolderRecord {
    service: Option<Paths>,
    path: PathBuf,
    text: String,
}

// A script can acquire the lock as soon as we release it. If the service
// cannot retire its record safely, let the listener unlock after reaping.
pub(crate) fn release(file: &File, record: Option<&HolderRecord>) {
    if let Some(record) = record {
        let Ok(_guard) = record
            .service
            .as_ref()
            .map(crate::detach::serialize)
            .transpose()
        else {
            return;
        };
        let removed = std::fs::read_to_string(&record.path).is_ok_and(|text| text == record.text)
            && std::fs::remove_file(&record.path).is_ok();
        if !removed && record.service.is_some() {
            return;
        }
    }
    // A child being launched can still have a copy of the descriptor.
    let _ = file.unlock();
}

/// Writes who took the lock, atomically.
fn record(paths: &Paths, own: &Holder, now: SystemTime) -> Option<HolderRecord> {
    let file = paths.lock_holder_file();
    let temp = file.with_extension(format!("holder.{}", own.pid));
    let text = Holder {
        since: events::secs(now),
        ..own.clone()
    }
    .to_json()
    .to_line();
    if std::fs::write(&temp, &text)
        .and_then(|()| std::fs::rename(&temp, &file))
        .is_err()
    {
        let _ = std::fs::remove_file(&temp);
        return None;
    }
    Some(HolderRecord {
        service: own.is_service().then(|| paths.clone()),
        path: file,
        text,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sys::RealSys;
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

    #[test]
    fn dropping_the_lock_releases_it_even_if_a_descriptor_survives() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let lock = acquire(&paths, &sys, Duration::ZERO).unwrap();
        let inherited = lock.file.try_clone().unwrap();
        drop(lock);
        let next = acquire(&paths, &sys, Duration::ZERO);
        drop(inherited);
        assert!(next.is_ok(), "{next:?}");
    }

    #[test]
    fn agent_keeps_the_command_lock_while_the_listener_borrows_it() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.own_args.replace(vec!["agent".into()]);
        let agent = acquire(&paths, &sys, Duration::ZERO).unwrap();
        let gate = crate::detach::serialize(&paths).unwrap();
        let (send, receive) = std::sync::mpsc::channel();
        let join = std::thread::spawn(move || {
            send.send(()).unwrap();
            drop(agent);
            send.send(()).unwrap();
        });
        receive.recv().unwrap();
        let released = receive.recv_timeout(Duration::from_millis(250)).is_ok();
        let script = File::open(paths.lock_file()).unwrap();
        let busy = matches!(script.try_lock(), Err(TryLockError::WouldBlock));
        drop(gate);
        join.join().unwrap();
        assert!(!released && busy);
        script.try_lock().unwrap();
    }

    #[test]
    fn failed_agent_retirement_leaves_the_lock_to_the_listener() {
        for gate_failure in [true, false] {
            let dir = TempDir::new();
            let paths = test_paths(&dir);
            let sys = FakeSys::new(paths.home(), Steps::none());
            sys.own_args.replace(vec!["agent".into()]);
            let agent = acquire(&paths, &sys, Duration::ZERO).unwrap();
            let listener = agent.file.try_clone().unwrap();
            let damaged = if gate_failure {
                paths.home().join(".dev-cache.link-lock")
            } else {
                paths.lock_holder_file()
            };
            std::fs::rename(&damaged, dir.path().join("aside")).unwrap();
            std::fs::create_dir(damaged).unwrap();
            drop(agent);
            let script = File::open(paths.lock_file()).unwrap();
            assert!(matches!(script.try_lock(), Err(TryLockError::WouldBlock)));
            listener.unlock().unwrap();
            script.try_lock().unwrap();
        }
    }

    #[test]
    fn second_holder_times_out_and_release_frees_it() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = RealSys::new(None);
        let first = acquire(&paths, &sys, Duration::ZERO).unwrap();
        let err = acquire(&paths, &sys, Duration::from_millis(150)).unwrap_err();
        // This test process, named by its record: `ps` shows it started
        // when the record says.
        assert!(
            err.message()
                .contains(&format!("pid {}", std::process::id())),
            "{err}"
        );
        drop(first);
        assert!(!paths.lock_holder_file().exists());
        acquire(&paths, &sys, Duration::ZERO).unwrap();
    }

    #[test]
    fn early_unlock_removes_its_record_and_cannot_remove_the_next_one() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let file = File::create(paths.lock_file()).unwrap();
        file.lock().unwrap();
        let record = HolderRecord {
            service: None,
            path: paths.lock_holder_file(),
            text: "own record".to_owned(),
        };
        std::fs::write(&record.path, &record.text).unwrap();
        let watcher = crate::watch::Watch::new();
        watcher.hold(Some((file.try_clone().unwrap(), Some(record))));
        assert!(watcher.take_over(paths.home()));
        watcher.unlock_early();
        assert!(!paths.lock_holder_file().exists());

        let sys = FakeSys::new(paths.home(), Steps::none());
        let next = acquire(&paths, &sys, Duration::ZERO).unwrap();
        watcher.unlock_early();
        assert!(holder(&paths, &sys).is_some());
        std::fs::write(paths.lock_holder_file(), "someone else's record").unwrap();
        drop(next);
        assert_eq!(
            std::fs::read_to_string(paths.lock_holder_file()).unwrap(),
            "someone else's record"
        );
    }

    #[test]
    fn reports_unopenable_lock_file() {
        let dir = TempDir::new();
        let paths = Paths::new(dir.path().join("missing"), dir.path().into(), "d".into());
        assert!(acquire(&paths, &RealSys::new(None), Duration::ZERO).is_err());
    }

    #[test]
    fn its_record_is_believed_only_for_a_process_started_when_it_says() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        *sys.own_args.borrow_mut() = vec!["eject".to_owned(), "--force".to_owned()];
        let lock = acquire(&paths, &sys, Duration::ZERO).unwrap();
        let held = holder(&paths, &sys).unwrap();
        let started_at = sys.started_at(10).unwrap();
        assert_eq!(
            held,
            Holder {
                pid: 10,
                started_at,
                args: vec!["eject".to_owned(), "--force".to_owned()],
                since: events::secs(sys.now.get()),
            }
        );
        assert!(held.is_eject() && !held.is_service() && !held.is_adapter());
        assert_eq!(held.describe(), "a terminal command (eject), pid 10");
        // Waited for, it is named.
        let err = acquire(&paths, &sys, Duration::from_secs(1)).unwrap_err();
        assert!(
            err.message()
                .contains("held by dev-cache eject --force (pid 10, for 1 s)"),
            "{err}"
        );
        // A pid used again since is another process; a gone one, none.
        sys.table.borrow_mut()[0].started_at = started_at + 1;
        assert_eq!(holder(&paths, &sys), None);
        sys.table.borrow_mut().clear();
        assert_eq!(holder(&paths, &sys), None);
        let err = acquire(&paths, &sys, Duration::ZERO).unwrap_err();
        assert!(err.message().contains("held by another process"), "{err}");
        drop(lock);
        // A record that does not read is no holder.
        std::fs::write(paths.lock_holder_file(), "{\"pid\": -1}").unwrap();
        assert_eq!(holder(&paths, &sys), None);
    }

    #[test]
    fn who_holds_it_is_told_apart() {
        let as_args = |args: &[&str]| Holder {
            pid: 42,
            started_at: 1,
            args: args.iter().map(|&a| a.to_owned()).collect(),
            since: 1,
        };
        let service = as_args(&["agent"]);
        assert!(service.is_service() && !service.is_eject());
        assert_eq!(service.describe(), "the service");
        for (args, eject) in [
            (&["adapter", "run", "eject", "--json"][..], true),
            (
                &["adapter", "run", "eject-force", "--confirm", "0a1b"],
                true,
            ),
            (&["adapter", "run", "eject-force", "--json"], false),
            (&["adapter", "run", "doctor"], false),
            (&["adapter", "grant-access"], false),
        ] {
            let h = as_args(args);
            assert!(h.is_adapter(), "{args:?}");
            assert_eq!(h.is_eject(), eject, "{args:?}");
            assert_eq!(h.describe(), "another Agent Watch action, pid 42");
        }
        assert!(!as_args(&["switch", "--force"]).is_eject());
        // `--json` may come first.
        let terminal = as_args(&["--json", "eject", "--force"]);
        assert!(terminal.is_eject());
        assert_eq!(terminal.describe(), "a terminal command (eject), pid 42");
        assert!(as_args(&["--json", "agent"]).is_service());
        assert_eq!(
            as_args(&[]).describe(),
            "a terminal command (dev-cache), pid 42"
        );
    }
}
