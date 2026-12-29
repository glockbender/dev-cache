//! Disk Arbitration via the system's diskutil. Only a child ever touches the
//! cache. A second event during a run asks for one more look, never two runs
//! at once. All processes stay in launchd's group for bootout.

use std::collections::HashSet;
use std::fs::{self, File};
use std::io::{self, BufRead as _, BufReader};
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

fn request_file(paths: &Paths) -> PathBuf {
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
fn relevant(line: &str, name: &str, devices: &mut HashSet<String>) -> bool {
    let Some((kind, fields)) = line.split_once(" ('") else {
        return false;
    };
    let Some((device, _)) = fields.split_once('\'') else {
        return false;
    };
    let named = fields.contains(&format!("DAVolumeName = '{name}'"));
    if kind == "***DiskDisappeared" {
        return devices.remove(device) || named;
    }
    if named {
        devices.insert(device.to_owned());
    }
    match kind {
        "***DiskAppeared" => named && !fields.contains("DAVolumePath = '<null>'"),
        "***DiskDescriptionChanged" => {
            fields.contains("DAVolumePath =") && devices.contains(device)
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
    let mut devices = HashSet::new();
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
        } else {
            let _ = wake.try_send(());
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

fn run(exe: &Path, log: &Path) -> io::Result<Child> {
    let mut cmd = Command::new(exe);
    cmd.arg("agent");
    // Open for each run: logs::cap can rename this file while it is open.
    // Even a broken log must not prevent a switch.
    if let Ok(file) = File::options()
        .create(true)
        .append(true)
        .custom_flags(O_NOFOLLOW)
        .open(log)
        && let Ok(copy) = file.try_clone()
    {
        cmd.stdout(file).stderr(copy);
    }
    cmd.spawn()
}

fn serve(paths: &Paths, exe: &Path, wake: &mpsc::Receiver<()>) -> io::Result<()> {
    let installed = stamp(exe);
    let request = request_file(paths);
    let mut child: Option<Child> = None;
    let mut wanted = true;
    let mut last = Instant::now();
    let mut wall = SystemTime::now();
    loop {
        let now = SystemTime::now();
        // Instant can pause during sleep. On a wall-clock jump reconcile
        // even when a disk changed while the machine slept.
        wanted |= !now.duration_since(wall).is_ok_and(|d| d < 3 * SECOND)
            || last.elapsed() >= Duration::from_secs(crate::agent::INTERVAL_SECS.into())
            || fs::remove_file(&request).is_ok();
        wall = now;
        if let Some(active) = &mut child
            && active.try_wait()?.is_some()
        {
            child = None;
        }
        if child.is_none() {
            if stamp(exe) != installed {
                // A signed install replaced us. KeepAlive starts that copy.
                return Ok(());
            }
            if wanted {
                child = Some(run(exe, &paths.agent_log_file())?);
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
            Ok(()) => wanted = true,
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
    fn path_change_without_a_name_and_a_reused_device() {
        let mut devices = HashSet::new();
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
    fn events_coalesce_and_each_child_reopens_its_log() {
        let dir = TempDir::new();
        let paths = Paths::new(dir.path().into(), "/V".into(), "cache".into());
        let (send, receive) = mpsc::sync_channel(1);
        let mut source = Command::new("/bin/echo");
        source
            .arg("header\n***DiskAppeared ('d', DAVolumeName = 'cache')\n***DiskDisappeared ('d')");
        read_events(&paths, &send, &mut source).unwrap();
        receive.try_recv().unwrap();
        assert!(receive.try_recv().is_err());
        let exe = Path::new("/bin/echo");
        let log = paths.agent_log_file();
        fs::create_dir_all(log.parent().unwrap()).unwrap();
        run(exe, &log).unwrap().wait().unwrap();
        fs::rename(&log, log.with_extension("1")).unwrap();
        run(exe, &log).unwrap().wait().unwrap();
        assert_eq!(fs::read_to_string(log).unwrap(), "agent\n");
    }
}
