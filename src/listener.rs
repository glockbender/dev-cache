//! Disk Arbitration via the system's diskutil. Only a child ever probes the
//! cache. A second event during a run asks for one more look, never two runs
//! at once. All processes stay in launchd's group for bootout.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitCode, Stdio};
use std::sync::mpsc::{self, SyncSender};
use std::thread;
use std::time::{Duration, Instant, SystemTime};

use crate::error::{Error, Result};
use crate::fs::{O_NOFOLLOW, RealFs};
use crate::paths::{self, Paths};
use crate::state::State;

const SECOND: Duration = Duration::from_secs(1);

pub fn request_file(paths: &Paths) -> PathBuf {
    paths.state_dir().join("run-now")
}

pub fn request() -> Result<()> {
    let path = request_file(&Paths::from_env(paths::env_var)?);
    match File::create_new(&path) {
        Ok(_) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(Error::io("request a run", &path, &e)),
    }
}

// A path change on unmount names only the device, not the volume. Remember
// it from the initial inventory or mount approval, including a mount at
// "name 1". Approval alone is too early to decide that a disk has gone.
fn relevant(line: &str, name: &str, devices: &mut HashMap<String, String>) -> bool {
    let Some((kind, fields)) = line.split_once(" ('") else {
        return false;
    };
    let Some((device, _)) = fields.split_once('\'') else {
        return false;
    };
    // Setup can select another already-mounted volume without reloading
    // this job. Keep the names of all devices, not just today's selection.
    let reported = fields
        .split_once("DAVolumeName = '")
        .and_then(|(_, rest)| rest.rsplit_once("')"))
        .map(|(volume, _)| volume);
    let known = devices.get(device).is_some_and(|v| v == name);
    let named = reported == Some(name);
    if kind == "***DiskDisappeared" {
        devices.remove(device);
        return named || known;
    }
    if let Some(volume) = reported {
        devices.insert(device.to_owned(), volume.to_owned());
    }
    match kind {
        "***DiskAppeared" => named && !fields.contains("DAVolumePath = '<null>'"),
        "***DiskDescriptionChanged" => {
            let path_or_name = fields.contains("DAVolumePath =") || reported.is_some();
            path_or_name && (known || named)
        }
        // A forced pull can finish while this run is starting. The actual
        // change above queues another look even if the first was early.
        "***DiskUnmountApproval" => named,
        _ => false,
    }
}

fn read_events(paths: &Paths, wake: &SyncSender<()>, source: &mut Command) -> io::Result<()> {
    let mut child = source
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()?;
    let mut devices = HashMap::new();
    if let Some(pipe) = child.stdout.take() {
        for line in BufReader::new(pipe)
            .split(b'\n')
            .map_while(std::result::Result::ok)
        {
            let line = String::from_utf8_lossy(&line);
            if line.starts_with("***Begin monitoring") {
                // A pull before registration leaves no disk to enumerate.
                let _ = wake.try_send(());
            }
            if !line.starts_with("***Disk") {
                continue;
            }
            let state = State::load(&RealFs, paths).ok().flatten();
            let name = state
                .as_ref()
                .map_or_else(|| paths.volume_name(), |s| s.volume_name.as_str());
            if relevant(&line, name, &mut devices) {
                let _ = wake.try_send(());
            }
        }
    }
    let _ = wake.try_send(());
    let _ = child.kill();
    child.wait().map(drop)
}

fn monitor(paths: &Paths, wake: &SyncSender<()>) {
    loop {
        let start = Instant::now();
        let _ = read_events(
            paths,
            wake,
            Command::new("/usr/sbin/diskutil").arg("activity"),
        );
        // Cover the gap even if the disk is absent from the new inventory.
        // Back off a broken command without losing the minute timer.
        if start.elapsed() < SECOND {
            thread::sleep(Duration::from_secs(10));
        }
    }
}

fn stamp(path: &Path) -> Option<(u64, SystemTime)> {
    let meta = fs::metadata(path).ok()?;
    Some((meta.ino(), meta.modified().ok()?))
}

fn worktrees(watch: &[String], wake: &SyncSender<()>) {
    // A repository or its .git can itself be on a silent volume. Never
    // let that stat block the disk reader or the periodic run.
    let sample = || {
        watch
            .iter()
            .map(|p| stamp(Path::new(p)))
            .collect::<Vec<_>>()
    };
    let mut before = sample();
    loop {
        thread::sleep(SECOND);
        let now = sample();
        if now != before {
            before = now;
            let _ = wake.try_send(());
        }
    }
}

fn open_log(log: &Path) -> Option<File> {
    // macOS <sys/fcntl.h>: do not wait for a reader of a misplaced FIFO.
    const O_NONBLOCK: i32 = 0x0000_0004;
    let file = File::options()
        .create(true)
        .append(true)
        .custom_flags(O_NOFOLLOW | O_NONBLOCK)
        .open(log)
        .ok()?;
    let meta = file.metadata().ok()?;
    (meta.is_file() && meta.nlink() == 1).then_some(file)
}

pub fn log(paths: &Paths, message: &str) {
    if let Some(mut file) = open_log(&paths.agent_log_file()) {
        let _ = writeln!(file, "listener: {message}");
    }
}

struct Check {
    process: Child,
    lock: File,
    launched: i64,
}

fn run(exe: &Path, paths: &Paths) -> io::Result<Check> {
    let log = paths.agent_log_file();
    // A killed agent must not free its flock mid-rename. A normal release
    // still unlocks explicitly, as does a watcher taking over a hung check.
    let lock = crate::lock::open(paths)?;
    let mut cmd = Command::new(exe);
    cmd.arg("agent")
        .env("DEV_CACHE_LISTENER", "1")
        .stdin(lock.try_clone()?);
    // Open for each run: logs::cap can rename this file while it is open.
    // Even a broken log must not prevent a switch.
    if let Some(file) = open_log(&log)
        && let Ok(copy) = file.try_clone()
    {
        cmd.stdout(file).stderr(copy);
    }
    Ok(Check {
        launched: crate::events::secs(SystemTime::now()),
        process: cmd.spawn()?,
        lock,
    })
}

fn serve(paths: &Paths, exe: &Path, wake: &mpsc::Receiver<()>) -> io::Result<()> {
    let installed = stamp(exe);
    let request = request_file(paths);
    let mut child: Option<Check> = None;
    let mut wanted = true;
    let mut inspected = None;
    let mut last = Instant::now();
    let mut wall = SystemTime::now();
    loop {
        let now = SystemTime::now();
        // Instant can pause during sleep. On a wall-clock jump reconcile
        // even when a disk changed while the machine slept.
        wanted |= fs::remove_file(&request).is_ok();
        wanted |= !now.duration_since(wall).is_ok_and(|d| d < 3 * SECOND)
            || last.elapsed() >= Duration::from_secs(crate::agent::INTERVAL_SECS.into());
        wall = now;
        if let Some(active) = &mut child
            && active.process.try_wait()?.is_some()
        {
            let _ = active.lock.unlock();
            child = None;
        }
        // An approval can arrive before the mount actually disappears.
        if let Some(active) = &child
            && inspected.is_none_or(|t: Instant| t.elapsed() >= SECOND)
        {
            match crate::detach::fallback(paths, active.process.id(), active.launched) {
                Ok(true) => {
                    log(paths, "mount gone; switched to local during a check");
                    wanted = true;
                }
                Ok(false) => {}
                Err(e) => log(paths, &format!("cannot switch to local: {e}")),
            }
            inspected = Some(Instant::now());
        }
        if child.is_none() {
            if stamp(exe) != installed {
                // A signed install replaced us. KeepAlive starts that copy.
                return Ok(());
            }
            if wanted {
                child = Some(run(exe, paths)?);
                last = Instant::now();
                wanted = false;
            }
        }
        let poll = if child.is_some() {
            Duration::from_millis(100)
        } else {
            SECOND
        };
        match wake.recv_timeout(poll) {
            Ok(()) => {
                wanted = true;
                inspected = None;
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
}

pub fn main(watch: &[String]) -> ExitCode {
    let Ok(paths) = Paths::from_env(paths::env_var) else {
        return ExitCode::FAILURE;
    };
    let exe = crate::cli::own_exe();
    let (wake, requests) = mpsc::sync_channel(1);
    if !watch.is_empty() {
        let watch = watch.to_vec();
        let send = wake.clone();
        thread::spawn(move || worktrees(&watch, &send));
    }
    let base = paths.clone();
    thread::spawn(move || monitor(&base, &wake));
    match serve(&paths, &exe, &requests) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn reconfigured_to_an_already_mounted_volume() {
        let mut devices = HashMap::new();
        assert!(!relevant(
            "***DiskAppeared ('d', DAVolumeName = 'new')",
            "old",
            &mut devices
        ));
        assert!(relevant(
            "***DiskDescriptionChanged ('d', DAVolumePath = '<null>')",
            "new",
            &mut devices
        ));
        assert!(relevant("***DiskDisappeared ('d')", "new", &mut devices));
    }

    #[test]
    fn an_early_eof_requests_a_run() {
        let dir = TempDir::new();
        let paths = Paths::new(dir.path().into(), "/V".into(), "cache".into());
        let (send, receive) = mpsc::sync_channel(1);
        read_events(&paths, &send, Command::new("/usr/bin/true").arg("")).unwrap();
        receive.try_recv().unwrap();
    }

    #[test]
    fn a_fifo_does_not_hold_up_a_run() {
        let dir = TempDir::new();
        let paths = crate::testutil::test_paths(&dir);
        let fifo = paths.agent_log_file();
        fs::create_dir_all(fifo.parent().unwrap()).unwrap();
        assert!(
            Command::new("/usr/bin/mkfifo")
                .arg(&fifo)
                .status()
                .unwrap()
                .success()
        );
        let (send, receive) = mpsc::channel();
        thread::spawn(move || {
            send.send(
                run(Path::new("/usr/bin/true"), &paths)
                    .unwrap()
                    .process
                    .wait()
                    .unwrap(),
            )
            .unwrap();
        });
        assert!(receive.recv_timeout(3 * SECOND).unwrap().success());
    }

    #[test]
    fn path_change_without_a_name_and_a_reused_device() {
        let mut devices = HashMap::new();
        let mut event = |line| relevant(line, "cache", &mut devices);
        assert!(!event("***DAIdle"));
        assert!(!event("***DiskAppeared ('incomplete"));
        assert!(!event("***DiskAppeared ('d', DAVolumeName = 'cache2')"));
        assert!(!event("***DiskMountApproval ('d', DAVolumeName = 'cache')"));
        assert!(event(
            "***DiskDescriptionChanged ('d', DAVolumePath = 'file:///Volumes/cache%201/')"
        ));
        assert!(event(
            "***DiskUnmountApproval ('d', DAVolumeName = 'cache')"
        ));
        assert!(event(
            "***DiskDescriptionChanged ('d', DAVolumePath = '<null>')"
        ));
        assert!(event("***DiskDisappeared ('d')"));
        assert!(!event(
            "***DiskDescriptionChanged ('d', DAVolumePath = '<null>')"
        ));
    }

    #[test]
    fn checks_at_start_and_on_request_and_exits_after_replacement() {
        let dir = TempDir::new();
        let paths = Paths::new(dir.path().into(), "/V".into(), "cache".into());
        let exe = dir.path().join("echo");
        std::os::unix::fs::symlink("/bin/echo", &exe).unwrap();
        fs::create_dir_all(paths.state_dir()).unwrap();
        let log = paths.agent_log_file();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        let (send, receive) = mpsc::sync_channel(1);
        let file = request_file(&paths);
        let worker = exe.clone();
        let listener = thread::spawn(move || serve(&paths, &worker, &receive));
        for count in 1..=2 {
            let from = Instant::now();
            while fs::read_to_string(&log).unwrap_or_default().lines().count() < count {
                assert!(from.elapsed() < 10 * SECOND);
                thread::sleep(Duration::from_millis(50));
            }
            if count == 1 {
                File::create_new(&file).unwrap();
            }
        }
        fs::rename(&exe, exe.with_extension("old")).unwrap();
        let _ = send.try_send(());
        listener.join().unwrap().unwrap();
        assert_eq!(fs::read_to_string(log).unwrap(), "agent\nagent\n");
    }

    #[test]
    fn detach_while_a_child_is_stuck_before_taking_the_lock() {
        use std::os::unix::fs::{PermissionsExt as _, symlink};

        let dir = TempDir::new();
        let paths = crate::testutil::test_paths(&dir);
        State::new("devcache".into()).save(&RealFs, &paths).unwrap();
        File::create_new(paths.lock_file()).unwrap();
        fs::create_dir_all(paths.local_target()).unwrap();
        let mount = paths.volumes_dir().join("devcache");
        symlink(Paths::external_target(&mount), paths.link()).unwrap();
        let exe = paths.home().join("check");
        // Keep the child alive until the test observes the switch and retires it.
        fs::write(
            &exe,
            r#"#!/bin/sh
while [ -f "$0" ]; do /bin/sleep 0.1; done
"#,
        )
        .unwrap();
        fs::set_permissions(&exe, fs::Permissions::from_mode(0o700)).unwrap();
        let (send, receive) = mpsc::sync_channel(1);
        let link = paths.link();
        let local = paths.local_target();
        let worker = exe.clone();
        let listener = thread::spawn(move || serve(&paths, &worker, &receive));
        let from = Instant::now();
        while fs::read_link(&link).unwrap() != local {
            assert!(from.elapsed() < 10 * SECOND);
            thread::sleep(Duration::from_millis(50));
        }
        fs::rename(&exe, exe.with_extension("old")).unwrap();
        let _ = send.try_send(());
        listener.join().unwrap().unwrap();
    }

    #[test]
    fn events_coalesce_and_each_child_reopens_its_log() {
        let dir = TempDir::new();
        let paths = Paths::new(dir.path().into(), "/V".into(), "cache".into());
        let (send, receive) = mpsc::sync_channel(1);
        let mut source = Command::new("/bin/echo");
        source
            .arg("header\n***DiskAppeared ('d', DAVolumeName = 'cache')\n***DiskDisappeared ('d')");
        let (all, events) = mpsc::sync_channel(4);
        read_events(&paths, &all, &mut source).unwrap();
        assert_eq!(
            events.try_iter().count(),
            3,
            "appearance, disappearance and EOF"
        );
        read_events(&paths, &send, &mut source).unwrap();
        receive.try_recv().unwrap();
        assert!(receive.try_recv().is_err());
        let exe = Path::new("/bin/echo");
        let log = paths.agent_log_file();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        run(exe, &paths).unwrap().process.wait().unwrap();
        fs::rename(&log, log.with_extension("1")).unwrap();
        run(exe, &paths).unwrap().process.wait().unwrap();
        assert_eq!(fs::read_to_string(log).unwrap(), "agent\n");
    }
}
