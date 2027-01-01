//! Host integration tests: the real binary, real APFS disk images made with
//! `hdiutil`, a real `go` — all contained. Each test has its own `HOME`,
//! volumes folder (images mount there, never in `/Volumes`) and sandbox for
//! `launchctl` and the process probe. Nothing reaches the real `~/dev-cache`,
//! Go env file, `~/.zshenv` or LaunchAgents.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    missing_docs,
    reason = "test code"
)]

use std::ffi::OsString;
use std::fs;
use std::io::{BufRead as _, BufReader};
use std::os::unix::ffi::OsStringExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dev_cache::json::Json;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A disposable world: home, volumes folder, sandbox, a Go module.
struct World {
    root: PathBuf,
    home: PathBuf,
    volumes: PathBuf,
    sandbox: PathBuf,
    module: PathBuf,
    go_dir: PathBuf,
    images: Vec<Image>,
}

/// An APFS sparse image, detached on drop.
struct Image {
    file: PathBuf,
    device: Option<String>,
}

fn run(cmd: &mut Command) -> Output {
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "{cmd:?} failed: {}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

impl Image {
    fn create(dir: &Path, name: &str) -> Self {
        let base = dir.join(format!(
            "{name}-{}",
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        run(Command::new("/usr/bin/hdiutil")
            .args([
                "create", "-quiet", "-size", "300m", "-fs", "APFS", "-type", "SPARSE", "-volname",
                name,
            ])
            .arg(&base));
        Self {
            file: base.with_extension("sparseimage"),
            device: None,
        }
    }

    /// Attaches under `mountroot`; returns the mount point.
    fn attach(&mut self, mountroot: &Path) -> PathBuf {
        let out = run(Command::new("/usr/bin/hdiutil")
            .args(["attach", "-nobrowse", "-mountroot"])
            .arg(mountroot)
            .arg(&self.file));
        let text = String::from_utf8_lossy(&out.stdout).into_owned();
        let device = text.split_whitespace().next().unwrap().to_owned();
        let mount = text
            .lines()
            .filter_map(|l| l.rsplit('\t').next().map(str::trim))
            .find(|f| f.starts_with('/') && Path::new(f).starts_with(mountroot))
            .unwrap()
            .to_owned();
        self.device = Some(device);
        PathBuf::from(mount)
    }

    fn detach(&mut self, force: bool) {
        if let Some(device) = self.device.take() {
            let mut cmd = Command::new("/usr/bin/hdiutil");
            cmd.arg("detach");
            if force {
                cmd.arg("-force");
            }
            run(cmd.arg(&device));
        }
    }
}

impl Drop for Image {
    fn drop(&mut self) {
        if let Some(device) = self.device.take() {
            let _ = Command::new("/usr/bin/hdiutil")
                .args(["detach", "-force", &device])
                .output();
        }
        let _ = fs::remove_file(&self.file);
    }
}

impl World {
    fn new() -> Self {
        let base = fs::canonicalize(std::env::temp_dir()).unwrap();
        let root = base.join(format!(
            "dev-cache-host-{}-{}",
            std::process::id(),
            COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        let (home, volumes, sandbox, module) = (
            root.join("home"),
            root.join("volumes"),
            root.join("sandbox"),
            root.join("module"),
        );
        for d in [
            &home,
            &volumes,
            &sandbox,
            &module,
            &root.join("tmp"),
            &root.join("images"),
        ] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(
            module.join("go.mod"),
            "module example.com/hello\n\ngo 1.21\n",
        )
        .unwrap();
        fs::write(
            module.join("main.go"),
            "package main\n\nimport \"fmt\"\n\nfunc main() { fmt.Println(\"hello\") }\n",
        )
        .unwrap();
        let go = run(Command::new("/bin/sh").args(["-c", "command -v go"]));
        let go_dir = PathBuf::from(String::from_utf8_lossy(&go.stdout).trim())
            .parent()
            .unwrap()
            .to_path_buf();
        let world = Self {
            root,
            home,
            volumes,
            sandbox,
            module,
            go_dir,
            images: Vec::new(),
        };
        // Short, so that each hang does not cost its full 19 s.
        fs::write(world.sandbox.join("patience"), "1 2").unwrap();
        // Containment check before anything can write a Go setting.
        let goenv = world.go(&["env", "GOENV"]);
        assert!(
            goenv.trim().starts_with(world.home.to_str().unwrap()),
            "GOENV escapes the test home: {goenv}"
        );
        world
    }

    fn command(&self, program: impl AsRef<std::ffi::OsStr>) -> Command {
        let mut cmd = Command::new(program);
        cmd.env_clear()
            .env("HOME", &self.home)
            .env(
                "PATH",
                format!("{}:/usr/bin:/bin:/usr/sbin:/sbin", self.go_dir.display()),
            )
            .env("TMPDIR", self.root.join("tmp"))
            .env("DEV_CACHE_VOLUMES_DIR", &self.volumes)
            .env("DEV_CACHE_SANDBOX", &self.sandbox)
            .env("GOTOOLCHAIN", "local")
            .env("GOPROXY", "off")
            .env("GOFLAGS", "");
        // Keep coverage of the binary when run under cargo-llvm-cov.
        for (k, v) in std::env::vars() {
            if k.starts_with("LLVM_PROFILE") || k.starts_with("CARGO_LLVM_COV") {
                cmd.env(k, v);
            }
        }
        cmd
    }

    fn go(&self, args: &[&str]) -> String {
        let out = run(self.command("go").args(args).current_dir(&self.module));
        String::from_utf8_lossy(&out.stdout).into_owned()
    }

    fn build(&self) {
        run(self
            .command("go")
            .args(["build", "-o", "/dev/null", "."])
            .current_dir(&self.module));
    }

    /// Runs `dev-cache --json <args>`; returns the exit code and JSON.
    fn dc(&self, args: &[&str]) -> (i32, Json) {
        let out = self
            .command(env!("CARGO_BIN_EXE_dev-cache"))
            .arg("--json")
            .args(args)
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let json = Json::parse(&text).unwrap_or_else(|e| {
            panic!(
                "{args:?}: {e}: {text} {}",
                String::from_utf8_lossy(&out.stderr)
            )
        });
        (out.status.code().unwrap(), json)
    }

    fn ok(&self, args: &[&str]) -> Json {
        let (code, json) = self.dc(args);
        assert_eq!(code, 0, "{args:?}: {}", json.to_pretty());
        json
    }

    fn image(&mut self, name: &str) -> usize {
        self.images
            .push(Image::create(&self.root.join("images"), name));
        self.images.len() - 1
    }

    fn attach(&mut self, i: usize) -> PathBuf {
        let mountroot = self.volumes.clone();
        self.images[i].attach(&mountroot)
    }

    fn link(&self) -> PathBuf {
        fs::read_link(self.home.join("dev-cache")).unwrap()
    }

    fn local(&self) -> PathBuf {
        self.home.join(".dev-cache-local")
    }

    fn go_env_file(&self) -> String {
        fs::read_to_string(self.home.join("Library/Application Support/go/env")).unwrap_or_default()
    }

    fn set_busy(&self, procs: &str) {
        fs::write(self.sandbox.join("processes"), procs).unwrap();
    }
}

impl Drop for World {
    fn drop(&mut self) {
        self.images.clear();
        // Go marks module files read-only.
        let _ = Command::new("/bin/chmod")
            .args(["-R", "u+w"])
            .arg(&self.root)
            .output();
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn s<'a>(j: &'a Json, path: &[&str]) -> &'a str {
    path.iter()
        .fold(j, |j, k| j.get(k).unwrap())
        .as_str()
        .unwrap()
}

/// The files called `name` under `dir`.
fn find_named(dir: &Path, name: &str) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for entry in fs::read_dir(dir).unwrap().flatten() {
        if entry.file_type().unwrap().is_dir() {
            found.extend(find_named(&entry.path(), name));
        } else if entry.file_name() == name {
            found.push(entry.path());
        }
    }
    found
}

fn files_under(dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(dir) else {
        return 0;
    };
    entries
        .map(|e| {
            let p = e.unwrap().path();
            if p.is_dir() { files_under(&p) } else { 1 }
        })
        .sum()
}

/// A writer that keeps creating files through `~/dev-cache` until killed.
fn writer(world: &World) -> Child {
    world
        .command("/bin/sh")
        .args(["-c", "i=0; while :; do i=$((i+1)); echo $i > \"$HOME/dev-cache/go-build/w-$i\" 2>/dev/null; done"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap()
}

#[test]
fn full_cycle_on_a_real_image() {
    let mut w = World::new();
    let before_zshenv = w.home.join(".zshenv").exists();
    let img = w.image("devcache");
    let mount = w.attach(img);
    let external = mount.join("dev-cache");

    // First setup adopts the volume and points everything at it.
    let init = w.ok(&["init", "--enable", "go-build,go-mod,tart", "--yes"]);
    assert_eq!(init.get("marked").unwrap().as_bool(), Some(true));
    assert_eq!(s(&init, &["switch", "to"]), external.to_str().unwrap());
    assert!(mount.join(".dev-cache-volume").exists());
    assert!(mount.join(".dev-cache-dirty").exists());
    assert_eq!(w.link(), external);
    assert_eq!(
        w.go(&["env", "GOCACHE"]).trim(),
        w.home.join("dev-cache/go-build").to_str().unwrap()
    );
    assert!(
        fs::read_to_string(w.home.join(".zshenv"))
            .unwrap()
            .contains("TART_HOME")
    );
    assert_eq!(
        fs::read_to_string(w.sandbox.join("launchctl/env/TART_HOME")).unwrap(),
        w.home.join("dev-cache/tart").to_str().unwrap()
    );
    assert!(w.sandbox.join("launchctl/loaded").exists());
    assert!(
        fs::read_to_string(
            w.home
                .join("Library/LaunchAgents/io.github.glockbender.dev-cache.plist")
        )
        .unwrap()
        .contains("<string>__listen</string>")
    );

    // A Go build fills the cache on the volume.
    w.build();
    assert!(files_under(&external.join("go-build")) > 10);
    assert_eq!(files_under(&w.local().join("go-build")), 0);
    let doctor = w.ok(&["doctor"]);
    assert_eq!(
        doctor.get("healthy").unwrap().as_bool(),
        Some(true),
        "{}",
        doctor.to_pretty()
    );
    assert_eq!(s(&w.ok(&["status"]), &["volume", "state"]), "ready");

    eject_and_reattach(&mut w, img);
    let mount = pulled_out_and_recovered(&mut w, img);
    rolled_back(&w, &mount, before_zshenv);
}

fn eject_and_reattach(w: &mut World, img: usize) {
    // Planned eject: link local, flag cleared, volume unmounted.
    let eject = w.ok(&["eject", "--timeout", "10"]);
    assert_eq!(s(&eject, &["outcome"]), "ejected");
    assert_eq!(w.link(), w.local());
    let shown = fs::read_to_string(w.sandbox.join("notifications")).unwrap();
    assert!(shown.contains("eject the disk in Finder"), "{shown}");
    w.images[img].detach(false);
    assert_eq!(s(&w.ok(&["switch"]), &["outcome"]), "unchanged");
    w.build(); // works locally
    assert!(files_under(&w.local().join("go-build")) > 10);

    // Reattach after a clean eject: no recovery needed.
    let mount = w.attach(img);
    assert!(!mount.join(".dev-cache-dirty").exists());
    let back = w.ok(&["switch"]);
    assert_eq!(s(&back, &["outcome"]), "flipped");
    assert_eq!(back.get("recovery"), Some(&Json::Null));
    assert_eq!(w.link(), mount.join("dev-cache"));
}

fn pulled_out_and_recovered(w: &mut World, img: usize) -> PathBuf {
    // Pulled out mid-write: a writer runs while the image is force-detached.
    let mut child = writer(w);
    sleep(Duration::from_millis(500));
    w.images[img].detach(true);
    sleep(Duration::from_millis(200));
    child.kill().unwrap();
    child.wait().unwrap();
    let gone = w.ok(&["switch"]);
    assert_eq!(s(&gone, &["outcome"]), "flipped");
    assert_eq!(w.link(), w.local());
    w.build();

    // Reattached dirty: verified, recent files cleaned, then flipped back.
    let mount = w.attach(img);
    assert!(mount.join(".dev-cache-dirty").exists());
    let recovered = w.ok(&["switch"]);
    assert_eq!(
        s(&recovered, &["outcome"]),
        "flipped",
        "{}",
        recovered.to_pretty()
    );
    let deleted = recovered
        .get("recovery")
        .unwrap()
        .get("recent_files_deleted")
        .unwrap()
        .as_i64()
        .unwrap();
    assert!(deleted > 0, "{}", recovered.to_pretty());
    assert_eq!(w.link(), mount.join("dev-cache"));
    w.build(); // the next build succeeds on the cleaned cache
    let shown = fs::read_to_string(w.sandbox.join("notifications")).unwrap();
    assert!(shown.contains("detached without eject"), "{shown}");
    assert!(shown.contains("recently written files deleted"), "{shown}");
    let status = w.ok(&["status"]);
    assert_eq!(
        s(&status, &["last_unclean_detach", "kind"]),
        "detached",
        "{}",
        status.to_pretty()
    );
    mount
}

fn rolled_back(w: &World, mount: &Path, before_zshenv: bool) {
    // Full rollback: unset stays unset, created files go, data stays.
    let un = w.ok(&["uninstall", "--yes"]);
    assert_eq!(un.get("applied").unwrap().as_bool(), Some(true));
    assert!(!w.go_env_file().contains("GOCACHE"), "{}", w.go_env_file());
    assert!(!w.go_env_file().contains("GOMODCACHE"));
    assert_eq!(w.home.join(".zshenv").exists(), before_zshenv);
    assert!(!w.sandbox.join("launchctl/env/TART_HOME").exists());
    assert!(!w.sandbox.join("launchctl/loaded").exists());
    assert!(
        !w.home
            .join("Library/LaunchAgents/io.github.glockbender.dev-cache.plist")
            .exists()
    );
    assert!(fs::symlink_metadata(w.home.join("dev-cache")).is_err());
    assert!(files_under(&mount.join("dev-cache/go-build")) > 0);
    assert_eq!(
        w.go(&["env", "GOCACHE"]).trim(),
        w.home.join("Library/Caches/go-build").to_str().unwrap()
    );
}

#[test]
fn cargo_defers_the_switch_back_and_go_does_not() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build,cargo-build", "--yes"]);
    w.images[img].detach(true);
    w.ok(&["switch"]);
    assert_eq!(w.link(), w.local());

    w.set_busy("4242 /usr/local/go/bin/go\n4243 /Users/me/.cargo/bin/cargo\n");
    let mount = {
        let m = w.attach(img);
        assert_eq!(m, mount);
        m
    };
    let deferred = w.ok(&["switch"]);
    assert_eq!(s(&deferred, &["outcome"]), "deferred");
    let busy = deferred.get("busy").unwrap().as_array().unwrap();
    assert_eq!(busy.len(), 1, "{}", deferred.to_pretty());
    assert_eq!(s(&busy[0], &["name"]), "cargo");
    assert_eq!(w.link(), w.local());
    let status = w.ok(&["status"]);
    assert_eq!(status.get("switch_pending").unwrap().as_bool(), Some(true));
    assert_eq!(status.get("crossed"), Some(&Json::Null));

    // The build ends; go runs on, and the link moves under it. Which Go
    // commands ran across the move comes from the real `ps`: only its form
    // is checked here.
    w.set_busy("4242 /usr/local/go/bin/go\n");
    let flipped = w.ok(&["agent"]);
    assert_eq!(s(&flipped, &["switch", "outcome"]), "flipped");
    assert_eq!(w.link(), mount.join("dev-cache"));
    let crossed = flipped.get("switch").unwrap().get("crossed").unwrap();
    let at = crossed.get("at").unwrap().as_i64().unwrap();
    let procs = crossed.get("processes").unwrap();
    assert!(
        procs.as_array().is_some() || *procs == Json::Null,
        "{}",
        flipped.to_pretty()
    );
    let status = w.ok(&["status"]);
    assert_eq!(
        status.get("crossed").unwrap().get("at").unwrap().as_i64(),
        Some(at),
        "status names the flip that put the link where it is"
    );
}

#[test]
fn a_volume_that_does_not_answer_is_left_and_taken_back_without_recovery() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    let init = w.ok(&["init", "--enable", "go-build", "--yes"]);
    // Sandboxed, no LaunchAgent runs, so init does not wait for it.
    assert!(
        s(&init, &["agent_access"]).contains("did not start"),
        "{}",
        init.to_pretty()
    );
    w.build();
    let cache = mount.join("dev-cache/go-build");
    let built = files_under(&cache);
    assert!(built > 10);

    // Every probe hangs, as while macOS waits for an answer to a prompt.
    let hangs = w.sandbox.join("volume-hangs");
    fs::write(&hangs, "").unwrap();
    let left = w.ok(&["agent"]);
    assert_eq!(s(&left, &["switch", "volume", "state"]), "hung");
    assert_eq!(s(&left, &["switch", "outcome"]), "flipped");
    assert_eq!(w.link(), w.local());
    let status = w.ok(&["status"]);
    assert_eq!(s(&status, &["volume", "state"]), "hung");
    assert!(status.get("hung_since").unwrap().as_i64().is_some());
    let (code, eject) = w.dc(&["eject"]);
    assert_eq!(code, 1);
    assert!(
        eject.to_pretty().contains("nothing to eject"),
        "{}",
        eject.to_pretty()
    );

    // Answered: back on the volume, and the fresh cache stays.
    fs::remove_file(&hangs).unwrap();
    let back = w.ok(&["agent"]);
    assert_eq!(s(&back, &["switch", "outcome"]), "flipped");
    assert!(matches!(
        back.get("switch").unwrap().get("recovery"),
        Some(Json::Null)
    ));
    assert_eq!(w.link(), mount.join("dev-cache"));
    assert_eq!(files_under(&cache), built);
    let shown = fs::read_to_string(w.sandbox.join("notifications")).unwrap();
    assert!(shown.contains("does not answer"), "{shown}");
    assert!(shown.contains("answers again"), "{shown}");
}

/// launchd appends what the agent prints to a log: settings that cannot be
/// read fail each run, and are told once.
#[test]
fn the_agent_prints_a_failure_to_read_its_settings_once() {
    let w = World::new();
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let state = w
        .home
        .join("Library/Application Support/dev-cache/state.json");
    fs::write(&state, "{").unwrap();
    let run = || {
        let out = w
            .command(env!("CARGO_BIN_EXE_dev-cache"))
            .arg("agent")
            .output()
            .unwrap();
        (out.status.code(), out.stdout.len() + out.stderr.len())
    };
    let (code, printed) = run();
    assert!(code == Some(1) && printed > 0, "{code:?}, {printed}");
    assert_eq!(run(), (Some(1), 0));
}

#[test]
fn a_killed_agent_leaves_its_lock_with_the_listener_until_the_rename() {
    let mut w = World::new();
    let img = w.image("devcache");
    w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let path = w.home.join(".dev-cache.lock");
    let listener = fs::File::open(&path).unwrap();
    let script = fs::File::open(&path).unwrap();
    fs::write(w.sandbox.join("pause-after-probe"), "60").unwrap();
    let mut agent = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .arg("agent")
        .env("DEV_CACHE_LISTENER", "1")
        .stdin(listener.try_clone().unwrap())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !w.sandbox.join("paused-after-probe").exists() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "agent never paused"
        );
        sleep(Duration::from_millis(50));
    }
    assert!(matches!(
        script.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    agent.kill().unwrap();
    agent.wait().unwrap();
    assert!(matches!(
        script.try_lock(),
        Err(fs::TryLockError::WouldBlock)
    ));
    listener.unlock().unwrap();
    script.try_lock().unwrap();
}

#[test]
fn while_the_whole_mac_is_slow_the_link_stays_on_the_volume() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let there = mount.join("dev-cache");

    // Every probe hangs, the internal disk's too. More than one answer in a
    // row: once it is over, either probe may be the first to end.
    fs::write(w.sandbox.join("patience"), "3 15").unwrap();
    let slow = w.sandbox.join("mac-is-slow");
    fs::write(&slow, "").unwrap();
    let over = slow.clone();
    let recovers = std::thread::spawn(move || {
        sleep(Duration::from_secs(8));
        fs::remove_file(over).unwrap();
    });
    let run = w.ok(&["agent"]);
    recovers.join().unwrap();
    assert_eq!(s(&run, &["switch", "volume", "state"]), "ready");
    assert_eq!(s(&run, &["switch", "outcome"]), "unchanged");
    assert_eq!(w.link(), there);
    assert_eq!(events(&w).get("hang"), Some(&Json::Null));

    // Lasting past the limit, it is left all the same.
    fs::write(w.sandbox.join("patience"), "1 2").unwrap();
    fs::write(&slow, "").unwrap();
    let run = w.ok(&["agent"]);
    assert_eq!(s(&run, &["switch", "volume", "state"]), "hung");
    assert_eq!(w.link(), w.local());
}

/// Pauses the next run once its probe found the volume, and makes the
/// volume stop answering then; returns the time it did.
fn hang_mid_run(w: &World) -> std::thread::JoinHandle<Instant> {
    hang_at(w, "after-probe")
}

/// Pauses the next run at its test point `point`, and makes the volume stop
/// answering then; returns the time it did.
fn hang_at(w: &World, point: &str) -> std::thread::JoinHandle<Instant> {
    let sandbox = w.sandbox.clone();
    let (pause, paused) = (
        sandbox.join(format!("pause-{point}")),
        sandbox.join(format!("paused-{point}")),
    );
    let _ = fs::remove_file(&paused);
    fs::write(&pause, "30").unwrap();
    std::thread::spawn(move || {
        while !paused.exists() {
            sleep(Duration::from_millis(50));
        }
        fs::remove_file(&pause).unwrap();
        fs::write(sandbox.join("volume-hangs"), "").unwrap();
        Instant::now()
    })
}

#[test]
fn an_eject_taken_over_before_its_unmount_owes_a_recovery_only_once_the_disk_left() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let flag = mount.join(".dev-cache-dirty");
    assert!(flag.exists());
    let eject_cut_off = |w: &World| {
        let hung = hang_at(w, "before-unmount");
        let (code, out) = w.dc(&["eject"]);
        hung.join().unwrap();
        assert_eq!(code, 1, "{}", out.to_pretty());
        assert!(s(&out, &["error"]).contains("stopped answering"));
        assert!(!flag.exists());
        assert!(mount.join(".dev-cache-volume").exists(), "still attached");
        assert!(w.home.join(CLEARED_FLAG).exists());
        // Eject had pointed the link to the local folder first.
        assert_eq!(
            events(w).get("hang").unwrap().get("left_volume"),
            Some(&Json::Bool(true))
        );
        fs::remove_file(w.sandbox.join("volume-hangs")).unwrap();
    };

    // Answered, and the disk stayed: nothing was cut, and the flag is back
    // with the link.
    eject_cut_off(&w);
    let kept = mount.join("dev-cache/go-build/00/kept-d");
    fs::create_dir_all(kept.parent().unwrap()).unwrap();
    fs::write(&kept, "written while no flag was set").unwrap();
    let back = w.ok(&["agent"]);
    assert_eq!(s(&back, &["switch", "outcome"]), "flipped");
    assert_eq!(
        back.get("switch").unwrap().get("recovery"),
        Some(&Json::Null)
    );
    assert!(kept.exists());
    assert!(flag.exists());
    assert!(!w.home.join(CLEARED_FLAG).exists());

    // Cut off again, then pulled out and back before any run: the flag
    // comes back, and the recovery runs.
    eject_cut_off(&w);
    let cut = mount.join("dev-cache/go-build/00/cut-d");
    fs::write(&cut, "partial").unwrap();
    w.images[img].detach(true);
    sleep(Duration::from_millis(1100));
    assert_eq!(w.attach(img), mount, "back at the same place");
    let back = w.ok(&["agent"]);
    assert_eq!(s(&back, &["switch", "outcome"]), "flipped");
    assert!(
        matches!(
            back.get("switch").unwrap().get("recovery"),
            Some(Json::Obj(_))
        ),
        "{}",
        back.to_pretty()
    );
    assert!(!cut.exists());
    assert!(!w.home.join(CLEARED_FLAG).exists());
}

/// An eject while the LaunchAgent's run recovers the volume: the run makes
/// way, the volume is unmounted, and the next attach recovers it.
#[test]
fn an_eject_during_a_recovery_unmounts_the_volume_and_leaves_the_recovery_owed() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    w.build();
    w.images[img].detach(true);
    w.ok(&["agent"]);
    assert_eq!(w.attach(img), mount);

    let (pause, paused) = (
        w.sandbox.join("pause-in-recovery"),
        w.sandbox.join("paused-in-recovery"),
    );
    fs::write(&pause, "300").unwrap();
    let agent = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .args(["--json", "agent"])
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !paused.exists() {
        assert!(start.elapsed() < Duration::from_secs(120), "no recovery");
        sleep(Duration::from_millis(50));
    }
    let status = w.ok(&["status"]);
    assert_eq!(s(&status, &["recovering", "step"]), "clean");

    let mut eject = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .arg("eject")
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The recovery goes on once the eject told whom it waits for.
    let mut lines = BufReader::new(eject.stderr.take().unwrap()).lines();
    let told = lines
        .by_ref()
        .map(Result::unwrap)
        .any(|line| line.contains("Eject stops that"));
    fs::write(w.sandbox.join("release-in-recovery"), "").unwrap();
    let rest: Vec<String> = lines.map(Result::unwrap).collect();
    assert!(told, "{rest:?}");
    assert!(eject.wait().unwrap().success(), "{rest:?}");
    let agent = agent.wait_with_output().unwrap();
    assert!(agent.status.success());
    let ran = Json::parse(&String::from_utf8_lossy(&agent.stdout)).unwrap();
    assert_eq!(ran.get("stopped_for_eject"), Some(&Json::Bool(true)));
    assert!(!mount.join(".dev-cache-volume").exists(), "unmounted");
    assert_eq!(w.link(), w.local());

    // Attached again, it is recovered from the start.
    fs::remove_file(&pause).unwrap();
    // Maybe beside the folder the check made for the mount, which stays.
    w.images[img].detach(true);
    let mount = w.attach(img);
    assert!(mount.join(".dev-cache-dirty").exists());
    let back = w.ok(&["agent"]);
    assert_eq!(s(&back, &["switch", "outcome"]), "flipped");
    assert!(matches!(
        back.get("switch").unwrap().get("recovery"),
        Some(Json::Obj(_))
    ));
    assert_eq!(w.link(), mount.join("dev-cache"));
}

const CLEARED_FLAG: &str = "Library/Application Support/dev-cache/cleared-flag";

#[test]
fn every_command_holding_the_lock_stops_when_the_volume_stops_answering() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    for args in [&["switch"][..], &["prune"], &["doctor", "--fix"]] {
        let hung = hang_mid_run(&w);
        let (code, out) = w.dc(args);
        hung.join().unwrap();
        assert_eq!(code, 1, "{args:?}: {}", out.to_pretty());
        assert!(
            s(&out, &["error"]).contains("stopped answering"),
            "{args:?}: {}",
            out.to_pretty()
        );
        assert_eq!(w.link(), w.local(), "{args:?}");
        fs::remove_file(w.sandbox.join("volume-hangs")).unwrap();
        w.ok(&["agent"]);
        assert_eq!(w.link(), mount.join("dev-cache"), "{args:?}");
    }
}

fn events(w: &World) -> Json {
    let file = w
        .home
        .join("Library/Application Support/dev-cache/events.json");
    Json::parse(&fs::read_to_string(file).unwrap()).unwrap()
}

#[test]
fn a_volume_that_stops_answering_during_a_run_is_left_by_the_watcher() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    w.build();
    let cache = mount.join("dev-cache/go-build");
    let built = files_under(&cache);
    let shown = || fs::read_to_string(w.sandbox.join("notifications")).unwrap_or_default();
    let before = shown();

    // The LaunchAgent: the watcher points the link to the local folder,
    // records that and ends the run quietly.
    let hung = hang_mid_run(&w);
    let run = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .arg("agent")
        .output()
        .unwrap();
    let hung = hung.join().unwrap();
    assert_eq!(run.status.code(), Some(0));
    assert!(run.stdout.is_empty());
    assert!(
        hung.elapsed() < Duration::from_secs(15),
        "taken over {:?} after the volume stopped answering",
        hung.elapsed()
    );
    assert_eq!(w.link(), w.local());
    let record = events(&w).get("hang").unwrap().clone();
    assert_eq!(record.get("left_volume"), Some(&Json::Bool(true)));
    assert_eq!(s(&record, &["mount"]), mount.to_str().unwrap());
    let new = shown()[before.len()..].to_owned();
    assert_eq!(new.lines().count(), 1, "{new}");
    assert!(new.contains("does not answer"), "{new}");
    let log = fs::read_to_string(w.home.join("Library/Logs/dev-cache.log")).unwrap();
    assert!(log.contains("while a command held the lock"), "{log}");

    // Answered: back without a recovery, and the cache stays.
    fs::remove_file(w.sandbox.join("volume-hangs")).unwrap();
    let back = w.ok(&["agent"]);
    assert_eq!(s(&back, &["switch", "outcome"]), "flipped");
    assert_eq!(
        back.get("switch").unwrap().get("recovery"),
        Some(&Json::Null)
    );
    assert_eq!(files_under(&cache), built);

    // Any other command that holds the lock fails, in its output format.
    let hung = hang_mid_run(&w);
    let before = shown();
    let (code, out) = w.dc(&["eject"]);
    hung.join().unwrap();
    assert_eq!(code, 1);
    assert!(
        s(&out, &["error"]).contains("stopped answering"),
        "{}",
        out.to_pretty()
    );
    // Nothing tells the user to unplug a disk that is still attached.
    assert!(
        !shown()[before.len()..].contains("is ejected"),
        "{}",
        shown()
    );
    assert!(mount.join(".dev-cache-volume").exists());
    assert_eq!(w.link(), w.local());
    // The lock is free again.
    fs::remove_file(w.sandbox.join("volume-hangs")).unwrap();
    w.ok(&["agent"]);
    assert_eq!(w.link(), mount.join("dev-cache"));
}

#[test]
fn a_probe_that_outlives_its_kill_is_not_joined_by_another() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let probes = || {
        fs::read_to_string(w.sandbox.join("probes"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    fs::write(w.sandbox.join("probe-survives"), "").unwrap();
    fs::write(w.sandbox.join("volume-hangs"), "").unwrap();
    let left = w.ok(&["agent"]);
    assert_eq!(s(&left, &["switch", "volume", "state"]), "hung");
    let pid = events(&w)
        .get("hang")
        .unwrap()
        .get("probe")
        .unwrap()
        .as_i64()
        .unwrap()
        .to_string();
    let alive = || {
        Command::new("/bin/ps")
            .args(["-p", &pid])
            .output()
            .unwrap()
            .status
            .success()
    };
    assert!(alive());

    // The next runs find it waiting and start none. Exact however long
    // they take: with the link local, their watcher has no volume to probe.
    let count = probes();
    for _ in 0..2 {
        let again = w.ok(&["agent"]);
        assert_eq!(s(&again, &["switch", "volume", "state"]), "hung");
    }
    assert_eq!(probes(), count);

    // Answered: it ends, and the next run probes afresh.
    fs::remove_file(w.sandbox.join("volume-hangs")).unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive() && Instant::now() < deadline {
        sleep(Duration::from_millis(50));
    }
    assert!(!alive());
    let back = w.ok(&["agent"]);
    assert_eq!(s(&back, &["switch", "outcome"]), "flipped");
    // At least the run's own: a run slower than 5 s, on a loaded machine,
    // also has its watcher probe the volume it reached.
    assert!(probes() > count, "{} probes, {count} before", probes());
    assert_eq!(w.link(), mount.join("dev-cache"));
}

#[test]
fn a_disk_attached_again_unnoticed_is_recovered() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    assert_eq!(w.link(), mount.join("dev-cache"));
    let flag = || fs::read_to_string(mount.join(".dev-cache-dirty")).unwrap();
    let attachment = |text: &str| {
        text.split("; ")
            .find_map(|p| p.strip_prefix("attach "))
            .map(str::to_owned)
    };
    w.ok(&["switch"]);
    let first = attachment(&flag()).expect("the flag names the attachment");
    let cut = mount.join("dev-cache/go-build/00/cut-d");
    fs::create_dir_all(cut.parent().unwrap()).unwrap();
    fs::write(&cut, "partial").unwrap();

    // Pulled out and back before any switch runs. The device node's time
    // has whole seconds.
    w.images[img].detach(true);
    sleep(Duration::from_millis(1100));
    let secs = || {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs()
    };
    let before = secs();
    assert_eq!(w.attach(img), mount, "back at the same place");
    let after = secs();
    assert_eq!(w.link(), mount.join("dev-cache"));
    // Written through the link before a run noticed: recovered too.
    let since = mount.join("dev-cache/go-build/01/since-d");
    fs::create_dir_all(since.parent().unwrap()).unwrap();
    fs::write(&since, "built from the cut file").unwrap();
    let status = w.ok(&["status"]);
    assert_eq!(
        status.get("reattached_unnoticed"),
        Some(&Json::Bool(true)),
        "{}",
        status.to_pretty()
    );
    let doctor = w.ok(&["doctor"]);
    let owed = doctor
        .get("checks")
        .and_then(Json::as_array)
        .unwrap()
        .iter()
        .find(|c| s(c, &["name"]) == "recovery")
        .cloned()
        .unwrap_or_else(|| panic!("{}", doctor.to_pretty()));
    assert_eq!(s(&owed, &["level"]), "warn");

    let recovered = w.ok(&["switch"]);
    assert_eq!(s(&recovered, &["outcome"]), "flipped");
    assert_eq!(
        recovered.get("reattached_unnoticed"),
        Some(&Json::Bool(true))
    );
    let deleted = recovered
        .get("recovery")
        .and_then(|r| r.get("recent_files_deleted"))
        .and_then(Json::as_i64)
        .unwrap();
    assert!(deleted >= 2, "{}", recovered.to_pretty());
    assert!(!cut.exists() && !since.exists());
    assert_eq!(w.link(), mount.join("dev-cache"));
    let second = attachment(&flag()).unwrap();
    assert_ne!(first, second);
    // The attachment's time is when the disk was attached again. A file
    // written before the cut one and kept is checked in the VM, which can
    // wait past the window: a host test cannot date a change time back.
    let attached: u64 = second.rsplit('/').next().unwrap().parse().unwrap();
    assert!(
        (before..=after).contains(&attached),
        "{before} <= {attached} <= {after}"
    );

    // Without a remount a run only records the sighting.
    let again = w.ok(&["switch"]);
    assert_eq!(s(&again, &["outcome"]), "unchanged");
    assert_eq!(again.get("recovery"), Some(&Json::Null));
    assert_eq!(attachment(&flag()), Some(second));
    w.build();
}

#[test]
fn unmarked_and_foreign_volumes_are_ignored() {
    let mut w = World::new();
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    assert_eq!(w.link(), w.local());

    // Another disk with the same name and no marker.
    let other = w.image("devcache");
    let mount = w.attach(other);
    let st = w.ok(&["switch"]);
    assert_eq!(s(&st, &["outcome"]), "unchanged");
    assert_eq!(s(&st, &["volume", "state"]), "unmarked");
    assert_eq!(w.link(), w.local());

    // A marker copied from another volume does not count either.
    fs::write(
        mount.join(".dev-cache-volume"),
        "uuid=00000000-0000-0000-0000-000000000000\n",
    )
    .unwrap();
    let st = w.ok(&["switch"]);
    assert_eq!(s(&st, &["volume", "state"]), "foreign");
    assert_eq!(w.link(), w.local());
    let doctor = w.ok(&["doctor"]);
    let volume_check = doctor
        .get("checks")
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .find(|c| s(c, &["name"]) == "volume")
        .unwrap()
        .clone();
    assert_eq!(s(&volume_check, &["level"]), "warn");
}

#[test]
fn eject_is_refused_while_a_file_is_open() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let held = fs::File::create(mount.join("dev-cache/go-build/held")).unwrap();
    let (code, refused) = w.dc(&["eject", "--timeout", "1"]);
    assert_eq!(code, 1);
    assert_eq!(s(&refused, &["outcome"]), "refused");
    let me = i64::from(std::process::id());
    let open_by = refused.get("open_by").unwrap().as_array().unwrap();
    assert!(
        open_by
            .iter()
            .any(|p| p.get("pid").unwrap().as_i64() == Some(me)),
        "{}",
        refused.to_pretty()
    );
    assert_eq!(w.link(), mount.join("dev-cache"));
    assert!(mount.join(".dev-cache-dirty").exists());
    drop(held);
    assert_eq!(s(&w.ok(&["eject"]), &["outcome"]), "ejected");
}

#[test]
fn eject_force_unmounts_under_a_working_folder_and_never_stops_its_caller() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    // This test started the dev-cache below: a file it holds is never
    // stopped for.
    let held = fs::File::create(mount.join("dev-cache/go-build/held")).unwrap();
    let (code, held_back) = w.dc(&["eject", "--timeout", "1", "--force", "--yes"]);
    assert_eq!(code, 1, "{}", held_back.to_pretty());
    let me = i64::from(std::process::id());
    // Only a forced eject names what it does not stop: a plain one here
    // means the command lost --force on the way to the eject.
    let kept = held_back.get("not_stopped").unwrap().as_array().unwrap();
    assert!(
        kept.iter()
            .any(|p| p.get("pid").unwrap().as_i64() == Some(me)),
        "eject --force ran as a plain eject: {}",
        held_back.to_pretty()
    );
    // In the form of Agent Watch's adapter contract.
    assert_eq!(s(&held_back, &["code"]), "held");
    let holders = held_back.get("holders").unwrap().as_array().unwrap();
    let mine = holders
        .iter()
        .find(|h| h.get("pid").unwrap().as_i64() == Some(me))
        .unwrap();
    assert_eq!(s(mine, &["mode"]), "write");
    assert_eq!(mine.get("stoppable").unwrap().as_bool(), Some(false));
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed();
    let started = mine.get("started_at").unwrap().as_i64().unwrap();
    assert!(now - 3_600 < started && started <= now, "{started} {now}");
    assert_eq!(w.link(), mount.join("dev-cache"));
    drop(held);
    // A process working in the volume, with nothing open there, is left
    // running; the volume is unmounted under it.
    let mut worker = Command::new("/bin/sleep")
        .arg("60")
        .current_dir(mount.join("dev-cache/go-build"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let ejected = w.ok(&["eject", "--timeout", "1", "--force", "--yes"]);
    assert_eq!(s(&ejected, &["outcome"]), "ejected");
    assert_eq!(
        ejected.get("forced_unmount").unwrap().as_bool(),
        Some(true),
        "{}",
        ejected.to_pretty()
    );
    assert!(!mount.join(".dev-cache-volume").exists(), "unmounted");
    assert!(worker.try_wait().unwrap().is_none(), "still running");
    assert!(!w.sandbox.join("signals").exists(), "nothing signalled");
    worker.kill().unwrap();
    worker.wait().unwrap();
}

#[test]
fn errors_are_json_and_usage_has_its_own_exit_code() {
    let w = World::new();
    let (code, j) = w.dc(&["status", "--fix"]);
    assert_eq!(code, 2);
    assert!(s(&j, &["error"]).contains("--fix"));
    let (code, j) = w.dc(&["enable", "go-build"]);
    assert_eq!(code, 1);
    assert!(s(&j, &["error"]).contains("init"));
    let (code, _) = w.dc(&["init", "--enable", "go-build"]);
    assert_eq!(
        code, 2,
        "non-interactive init without --yes must not prompt"
    );
    let out = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .arg("status")
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("not set up"));
}

impl World {
    /// Runs `dev-cache adapter <args>` as Agent Watch does; returns the exit
    /// code and the JSON lines.
    fn adapter(&self, args: &[&str], sandbox: Option<&Path>) -> (i32, Vec<Json>) {
        let mut cmd = self.command(env!("CARGO_BIN_EXE_dev-cache"));
        if let Some(dir) = sandbox {
            cmd.env("AGENT_WATCH_ADAPTER_SANDBOX", dir);
        }
        let out = cmd.arg("adapter").args(args).output().unwrap();
        let lines = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(|l| Json::parse(l).unwrap_or_else(|e| panic!("{args:?}: {e}: {l}")))
            .collect();
        (out.status.code().unwrap(), lines)
    }
}

#[test]
fn adapter_commands_answer_in_json_lines_with_the_contracts_exit_codes() {
    let w = World::new();
    let (code, lines) = w.adapter(&["describe", "--json", "--contract", "1"], None);
    assert_eq!(code, 0);
    assert_eq!(s(&lines[0], &["type"]), "describe");
    let go = lines[0].get("requirements").unwrap().as_array().unwrap()[0]
        .get("found")
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(Path::new(&go), w.go_dir.join("go"));
    assert_eq!(s(&lines[1], &["outcome"]), "done");
    let (code, lines) = w.adapter(&["describe", "--json", "--contract", "2"], None);
    assert_eq!((code, s(&lines[0], &["code"])), (64, "contract"));
    let (code, lines) = w.adapter(&["describe"], None);
    assert_eq!((code, s(&lines[0], &["code"])), (2, "arguments"));
    let (code, lines) = w.adapter(&["status", "--json", "--contract", "1"], None);
    assert_eq!((code, s(&lines[0], &["code"])), (1, "not_set_up"));
    let (code, lines) = w.adapter(
        &["status", "--json", "--contract", "1"],
        Some(Path::new("relative")),
    );
    assert_eq!((code, s(&lines[0], &["code"])), (1, "sandbox"));
}

#[test]
fn go_tmp_goes_into_codexs_settings_of_this_home_and_out_of_them() {
    let w = World::new();
    let codex = w.home.join(".codex");
    let outside = w.root.join("outside");
    fs::create_dir(&codex).unwrap();
    fs::create_dir(&outside).unwrap();
    let (config, other) = (codex.join("config.toml"), outside.join("config.toml"));
    let own = "# mine\nmodel = \"x\"\n";
    fs::write(&config, own).unwrap();
    fs::write(&other, own).unwrap();
    w.ok(&["init", "--yes"]);
    assert_eq!(fs::read_to_string(&config).unwrap(), own);

    // A sandbox whose name is not UTF-8 is one all the same. It
    // comes first, while nothing is recorded yet.
    let mut bytes = w.sandbox.clone().into_os_string().into_vec();
    bytes.push(0xff);
    for sandbox in [
        OsString::from_vec(bytes),
        w.sandbox.clone().into_os_string(),
    ] {
        let mut enable = w.command(env!("CARGO_BIN_EXE_dev-cache"));
        let out = enable
            .env("DEV_CACHE_SANDBOX", sandbox)
            .env("CODEX_HOME", &outside)
            .args(["enable", "go-tmp"])
            .output()
            .unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(fs::read_to_string(&other).unwrap(), own);
        let text = fs::read_to_string(&config).unwrap();
        assert!(text.contains("GOTMPDIR = \"/tmp\""), "{text}");
    }

    let done = w.ok(&["disable", "go-tmp"]);
    let Some(Json::Arr(notes)) = done.get("sandbox") else {
        panic!("{}", done.to_pretty());
    };
    assert_eq!(notes.len(), 1);
    assert_eq!(fs::read_to_string(&config).unwrap(), own);
    w.ok(&["enable", "go-tmp"]);
    w.ok(&["uninstall", "--yes"]);
    assert_eq!(fs::read_to_string(&config).unwrap(), own);
}

#[test]
fn agent_watchs_sandbox_takes_the_session_and_the_volumes_away_from_any_other() {
    let mut w = World::new();
    let aw = w.root.join("aw");
    fs::create_dir_all(aw.join("Volumes")).unwrap();
    let img = w.image("devcache");
    let mount = w.images[img].attach(&aw.join("Volumes"));
    let mut init = w.command(env!("CARGO_BIN_EXE_dev-cache"));
    // Over the test's own sandbox, which keeps this test contained even if
    // the variable were ignored.
    init.env("AGENT_WATCH_ADAPTER_SANDBOX", &aw)
        .args(["--json", "init", "--enable", "tart", "--yes"]);
    let out = init.output().unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stdout)
    );
    assert!(aw.join("launchctl/loaded").exists());
    assert!(aw.join("launchctl/env/TART_HOME").exists());
    assert!(!w.sandbox.join("launchctl/loaded").exists());
    let json = Json::parse(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(
        s(&json, &["switch", "to"]),
        mount.join("dev-cache").to_str().unwrap(),
        "the volume in the sandbox's volumes folder"
    );
    let mut status = w.command(env!("CARGO_BIN_EXE_dev-cache"));
    status.env("AGENT_WATCH_ADAPTER_SANDBOX", "");
    let out = status.args(["--json", "status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "an empty sandbox is refused");
    // One that is not UTF-8 is refused too, never read as not set.
    let mut bytes = aw.clone().into_os_string().into_vec();
    bytes.push(0xff);
    let mut status = w.command(env!("CARGO_BIN_EXE_dev-cache"));
    status.env("AGENT_WATCH_ADAPTER_SANDBOX", OsString::from_vec(bytes));
    let out = status.args(["--json", "status"]).output().unwrap();
    assert_eq!(out.status.code(), Some(1), "a sandbox not in UTF-8");
    assert!(String::from_utf8_lossy(&out.stdout).contains("UTF-8"));
}

#[test]
fn agent_watch_sets_up_stops_starts_and_removes_dev_cache_in_its_sandbox() {
    let mut w = World::new();
    let aw = w.root.join("aw");
    fs::create_dir_all(aw.join("Volumes")).unwrap();
    let img = w.image("devcache");
    let mount = w.images[img].attach(&aw.join("Volumes"));
    let answers = w.root.join("answers.json");
    fs::write(&answers, r#"{"tools": ["go-build"], "volume": "devcache"}"#).unwrap();
    let answers = answers.to_str().unwrap();
    let adapter = |args: &[&str]| {
        let mut all = args.to_vec();
        all.extend(["--json", "--contract", "1"]);
        let (code, lines) = w.adapter(&all, Some(&aw));
        let last = lines.last().unwrap().clone();
        (code, last)
    };
    let loaded = aw.join("launchctl/loaded");
    let plist = w
        .home
        .join("Library/LaunchAgents/io.github.glockbender.dev-cache.plist");
    let doctor = || {
        let mut cmd = w.command(env!("CARGO_BIN_EXE_dev-cache"));
        let out = cmd
            .env("AGENT_WATCH_ADAPTER_SANDBOX", &aw)
            .args(["--json", "doctor"])
            .output()
            .unwrap();
        (
            out.status.code().unwrap(),
            Json::parse(&String::from_utf8_lossy(&out.stdout)).unwrap(),
        )
    };

    // The disk is attached and nothing allows it yet.
    let (code, r) = adapter(&["setup", "--answers", answers]);
    assert_eq!(
        (code, s(&r, &["code"])),
        (1, "no_access"),
        "{}",
        r.to_line()
    );
    let (code, r) = adapter(&["grant-access", "--answers", answers]);
    assert_eq!(code, 0, "{}", r.to_line());
    // The volume is not dev-cache's yet: asked first.
    let (code, r) = adapter(&["setup", "--answers", answers]);
    assert_eq!(
        (code, s(&r, &["outcome"])),
        (0, "needs_confirmation"),
        "{}",
        r.to_line()
    );
    let token = s(&r, &["token"]).to_owned();
    let (code, r) = adapter(&["setup", "--answers", answers, "--confirm", &token]);
    assert_eq!((code, s(&r, &["outcome"])), (0, "done"), "{}", r.to_line());
    assert_eq!(w.link(), mount.join("dev-cache"));
    assert!(loaded.exists() && plist.exists());
    assert!(!w.sandbox.join("launchctl/loaded").exists());

    // Stopped: no job and no property list, and it stays so.
    let (code, r) = adapter(&["stop"]);
    assert_eq!(code, 0, "{}", r.to_line());
    assert!(!loaded.exists() && !plist.exists());
    assert_eq!(w.link(), mount.join("dev-cache"), "stop moves nothing");
    let (code, json) = doctor();
    assert_eq!(code, 0, "a warning only: {}", json.to_pretty());
    let agent = json
        .get("checks")
        .and_then(Json::as_array)
        .unwrap()
        .iter()
        .find(|c| s(c, &["name"]) == "LaunchAgent")
        .cloned()
        .unwrap_or_else(|| panic!("{}", json.to_pretty()));
    assert_eq!(s(&agent, &["level"]), "warn", "{}", json.to_pretty());
    assert!(
        s(&agent, &["detail"]).starts_with("stopped by `dev-cache adapter stop`"),
        "{}",
        json.to_pretty()
    );
    let (code, r) = adapter(&["repair"]);
    assert_eq!(code, 0, "{}", r.to_line());
    assert!(
        s(&r, &["text"]).contains("dev-cache eject"),
        "{}",
        r.to_line()
    );
    let (code, r) = adapter(&["setup", "--answers", answers]);
    assert_eq!((code, s(&r, &["outcome"])), (0, "done"), "{}", r.to_line());
    assert!(!loaded.exists() && !plist.exists());

    let (code, r) = adapter(&["start"]);
    assert_eq!(code, 0, "{}", r.to_line());
    assert!(loaded.exists() && plist.exists());

    let (code, r) = adapter(&["uninstall"]);
    assert_eq!(code, 0, "{}", r.to_line());
    assert!(!loaded.exists() && !plist.exists());
    assert!(fs::symlink_metadata(w.home.join("dev-cache")).is_err());
    assert!(
        mount.join("dev-cache").exists(),
        "the data stays on the disk"
    );
}

#[test]
fn agent_watchs_state_file_follows_runs_ejects_and_uninstall() {
    let mut w = World::new();
    let img = w.image("devcache");
    w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let file = w
        .home
        .join("Library/Application Support/dev-cache/agentwatch-state.json");
    let read = || Json::parse(&fs::read_to_string(&file).unwrap()).unwrap();
    w.ok(&["agent"]);
    let doc = read();
    assert_eq!(s(&doc, &["status", "line"]), "Caches: devcache");
    assert_eq!(s(&doc, &["service", "state"]), "enabled");
    assert_eq!(
        doc.get("service")
            .unwrap()
            .get("last_run")
            .unwrap()
            .get("exit"),
        Some(&Json::Int(0))
    );
    assert_eq!(doc.get("held_by"), Some(&Json::Null));
    let (code, lines) = w.adapter(&["status", "--json", "--contract", "1"], None);
    assert_eq!(code, 0);
    assert_eq!(
        s(&lines[0], &["state", "status", "line"]),
        "Caches: devcache"
    );

    // Seen by `ps` alone: this test's own process, named as Go.
    w.set_busy(&format!("{} /usr/local/go/bin/go\n", std::process::id()));
    w.ok(&["agent"]);
    let doc = read();
    assert_eq!(s(&doc, &["held_by", "reason"]), "in_use");
    assert_eq!(
        s(
            &doc.get("held_by")
                .unwrap()
                .get("list")
                .unwrap()
                .as_array()
                .unwrap()[0],
            &["name"]
        ),
        "go"
    );
    w.set_busy("");
    w.ok(&["eject", "--timeout", "10"]);
    let doc = read();
    assert_eq!(
        doc.get("held_by"),
        Some(&Json::Null),
        "cleared by the eject"
    );
    assert_eq!(s(&doc, &["last_action", "id"]), "eject");
    assert_eq!(s(&doc, &["last_action", "outcome"]), "done");
    assert_eq!(
        s(&doc, &["status", "line"]),
        "Caches: local — disk not attached"
    );
    w.images[img].detach(false);

    // A file that cannot be written fails neither a run nor an eject.
    fs::remove_file(&file).unwrap();
    fs::create_dir(&file).unwrap();
    let mount = w.attach(img);
    w.ok(&["agent"]);
    assert_eq!(w.link(), mount.join("dev-cache"));
    w.ok(&["eject", "--timeout", "10"]);
    w.images[img].detach(false);
    fs::remove_dir(&file).unwrap();

    w.ok(&["agent"]);
    assert!(file.exists());
    w.ok(&["uninstall", "--yes"]);
    assert!(!file.exists());
    w.ok(&["agent"]);
    assert!(!file.exists(), "not written again once uninstalled");
}

#[test]
fn concurrent_inits_keep_the_original_previous_values() {
    // Two inits at once must not record each other's settings as the
    // "previous" ones; otherwise uninstall restores dev-cache's own paths.
    let w = World::new();
    let init = || {
        w.command(env!("CARGO_BIN_EXE_dev-cache"))
            .args(["init", "--enable", "go-build,go-mod,tart,uv", "--yes"])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap()
    };
    // The second run starts at different points of the first one.
    for (round, delay_ms) in [5, 20, 40, 60, 90, 130].into_iter().enumerate() {
        let first = init();
        sleep(Duration::from_millis(delay_ms));
        let runs = [first, init()];
        for mut run in runs {
            assert!(run.wait().unwrap().success(), "round {round}");
        }
        w.ok(&["uninstall", "--yes"]);
        assert_eq!(w.go_env_file().trim(), "", "round {round}");
        assert!(!w.home.join(".zshenv").exists(), "round {round}");
        assert!(!w.sandbox.join("launchctl/env/TART_HOME").exists());
        assert!(!w.sandbox.join("launchctl/env/UV_CACHE_DIR").exists());
    }
}

#[test]
fn cargo_builds_into_the_volume_through_zshenv() {
    // A real cargo, started from zsh so it reads the dev-cache block in
    // ~/.zshenv, puts intermediate artifacts on the volume and only the final
    // library in the workspace's target/.
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "cargo-build", "--yes"]);
    assert_eq!(
        fs::read_to_string(w.sandbox.join("launchctl/env/CARGO_BUILD_BUILD_DIR")).unwrap(),
        format!(
            "{}/{{workspace-path-hash}}",
            w.home.join("dev-cache/cargo-build").display()
        )
    );

    // The toolchain the tests run with, without rustup or the real CARGO_HOME.
    let cargo = PathBuf::from(std::env::var("CARGO").unwrap());
    let bin = cargo.parent().unwrap();
    let krate = w.root.join("krate");
    fs::create_dir_all(krate.join("src")).unwrap();
    fs::write(
        krate.join("Cargo.toml"),
        "[package]\nname = \"krate\"\nversion = \"0.1.0\"\nedition = \"2024\"\n",
    )
    .unwrap();
    fs::write(krate.join("src/lib.rs"), "pub fn answer() -> u32 { 42 }\n").unwrap();
    let out = run(w
        .command("/bin/zsh")
        .args(["-c", "cargo build"])
        .env("PATH", format!("{}:/usr/bin:/bin", bin.display()))
        .env("CARGO_HOME", w.root.join("cargo-home"))
        .current_dir(&krate));
    assert!(out.status.success());
    let on_volume = mount.join("dev-cache/cargo-build");
    assert!(files_under(&on_volume) > 3, "nothing under {on_volume:?}");
    // Cargo expanded the template: no folder carries its literal name.
    assert!(!on_volume.join("{workspace-path-hash}").exists());
    assert!(krate.join("target/debug/libkrate.rlib").exists());
    assert!(!krate.join("target/debug/deps").exists());
    let doctor = w.ok(&["doctor"]);
    assert_eq!(
        doctor.get("healthy").unwrap().as_bool(),
        Some(true),
        "{}",
        doctor.to_pretty()
    );

    // prune finds the workspace folder on the volume; a dry run keeps it.
    let dry = w.ok(&["prune", "--older-than", "0", "--dry-run"]);
    let listed = dry.get("removed").unwrap().to_pretty();
    assert!(listed.contains("dev-cache/cargo-build/"), "{listed}");
    assert!(files_under(&on_volume) > 3);
    // Built a moment ago: not stale. A build that holds its lock keeps it
    // whatever its age.
    w.ok(&["prune"]);
    assert!(files_under(&on_volume) > 3);
    let locks = find_named(&on_volume, ".cargo-build-lock");
    assert!(!locks.is_empty(), "Cargo keeps its lock elsewhere now");
    let held = fs::File::open(&locks[0]).unwrap();
    held.lock().unwrap();
    let kept = w.ok(&["prune", "--older-than", "0"]);
    let by = kept.get("in_use").unwrap().to_pretty();
    assert!(by.contains("a Cargo build runs in it"), "{by}");
    assert!(files_under(&on_volume) > 3);
    drop(held);
    w.ok(&["prune", "--older-than", "0"]);
    assert_eq!(files_under(&on_volume), 0);
    assert!(fs::read_dir(&on_volume).unwrap().next().is_none());

    // prune --all empties the disk in use once nothing uses it.
    let folder = on_volume.join("ab/00000000000001");
    fs::create_dir_all(&folder).unwrap();
    fs::write(folder.join("f"), "x").unwrap();
    let all = w.ok(&["prune", "--external", "--all", "--yes"]);
    assert_eq!(files_under(&on_volume), 0, "{}", all.to_pretty());
    assert!(on_volume.is_dir());
}

#[test]
fn without_access_for_its_signature_the_agent_leaves_the_volume_alone() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    assert_eq!(w.link(), mount.join("dev-cache"));
    let dir = w.home.join("Library/Application Support/dev-cache");
    let read = |name: &str| Json::parse(&fs::read_to_string(dir.join(name)).unwrap()).unwrap();
    let grant = ["grant-access", "--json", "--contract", "1"];

    // A test copy starts no job and raises no question: granted at once,
    // for the signature it has, ad hoc here.
    let (code, lines) = w.adapter(&grant, None);
    assert_eq!(code, 0, "{lines:?}");
    let doc = read("agentwatch-state.json");
    assert_eq!(s(&doc, &["access", "state"]), "granted");
    assert_eq!(
        doc.get("access").unwrap().get("certificate_sha1"),
        Some(&Json::Null)
    );
    // The record names the requirement macOS keeps its answer for: an
    // ad-hoc build's hash.
    assert!(s(&read("access.json"), &["requirement"]).starts_with("cdhash H\""));
    w.ok(&["agent"]);
    assert_eq!(w.link(), mount.join("dev-cache"));

    // Granted to a program signed otherwise: nothing of the volume is
    // touched, not even probed. A switch from a terminal refuses, leaving
    // the link on the volume ...
    fs::write(
        dir.join("access.json"),
        r#"{"version": 1, "state": "granted", "requirement": "identifier \"io.github.glockbender.dev-cache\" and certificate leaf = H\"0123456789abcdef0123456789abcdef01234567\"", "certificate_sha1": "0123456789ABCDEF0123456789ABCDEF01234567", "changed_at": 1}"#,
    )
    .unwrap();
    let probes = || {
        fs::read_to_string(w.sandbox.join("probes"))
            .unwrap_or_default()
            .lines()
            .count()
    };
    let before = probes();
    let (code, refused) = w.dc(&["switch"]);
    assert_eq!(code, 1, "{}", refused.to_pretty());
    assert!(
        refused.to_line().contains("signed otherwise"),
        "{}",
        refused.to_pretty()
    );
    assert_eq!(w.link(), mount.join("dev-cache"));
    // ... and the LaunchAgent's moves it to the local folder.
    let left = w.ok(&["agent"]);
    assert_eq!(probes(), before);
    assert_eq!(s(&left, &["switch", "volume", "state"]), "no-access");
    assert_eq!(w.link(), w.local());
    assert_eq!(
        s(&read("agentwatch-state.json"), &["status", "line"]),
        "Caches: local — disk access needed"
    );

    // Granted again: back on the volume. What was written there is
    // recovered as after a detach: nothing tells that the disk stayed.
    let (code, _) = w.adapter(&grant, None);
    assert_eq!(code, 0);
    let back = w.ok(&["agent"]);
    assert_eq!(w.link(), mount.join("dev-cache"));
    assert!(
        matches!(
            back.get("switch").unwrap().get("recovery"),
            Some(Json::Obj(_))
        ),
        "{}",
        back.to_pretty()
    );
}

/// A module `example.com/dep` v1.0.0 in a file proxy under `dir`; returns
/// the proxy's URL.
fn module_proxy(dir: &Path) -> String {
    let staging = dir.join("staging");
    let source = staging.join("example.com/dep@v1.0.0");
    fs::create_dir_all(&source).unwrap();
    let go_mod = "module example.com/dep\n\ngo 1.21\n";
    fs::write(source.join("go.mod"), go_mod).unwrap();
    fs::write(
        source.join("dep.go"),
        "package dep\n\n// Answer is the answer.\nfunc Answer() int { return 42 }\n",
    )
    .unwrap();
    let versions = dir.join("proxy/example.com/dep/@v");
    fs::create_dir_all(&versions).unwrap();
    fs::write(versions.join("list"), "v1.0.0\n").unwrap();
    fs::write(
        versions.join("v1.0.0.info"),
        r#"{"Version":"v1.0.0","Time":"2026-01-01T00:00:00Z"}"#,
    )
    .unwrap();
    fs::write(versions.join("v1.0.0.mod"), go_mod).unwrap();
    run(Command::new("/usr/bin/zip")
        .args(["-qrDX"])
        .arg(versions.join("v1.0.0.zip"))
        .arg("example.com/dep@v1.0.0")
        .current_dir(&staging));
    format!("file://{}", dir.join("proxy").display())
}

/// Points `link` to `target` as dev-cache flips its link: a new link beside
/// it, renamed over it.
fn flip_link(link: &Path, target: &Path) {
    let tmp = link.with_extension("new");
    let _ = fs::remove_file(&tmp);
    std::os::unix::fs::symlink(target, &tmp).unwrap();
    fs::rename(&tmp, link).unwrap();
}

/// Waits for `child` for at most 10 minutes, or kills it and fails: a hang.
fn finish_within(mut child: Child, what: &str) -> (std::process::ExitStatus, String) {
    const LIMIT: Duration = Duration::from_secs(600);
    let start = Instant::now();
    loop {
        if child.try_wait().unwrap().is_some() {
            let out = child.wait_with_output().unwrap();
            return (
                out.status,
                String::from_utf8_lossy(&out.stderr).into_owned(),
            );
        }
        if start.elapsed() > LIMIT {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} did not end within {LIMIT:?}");
        }
        sleep(Duration::from_millis(50));
    }
}

/// Flips `link` between `sides` as `flips` says, during the build that the
/// `go` command `pid` runs with the build cache `cache` on the first side,
/// until `ended`; `count` counts the flips made while it ran.
fn flip_during(
    flips: Flips,
    pid: u32,
    cache: PathBuf,
    link: &Path,
    sides: [PathBuf; 2],
    ended: &Arc<AtomicBool>,
    count: &Arc<AtomicUsize>,
) -> std::thread::JoinHandle<()> {
    let (ended, count, link) = (Arc::clone(ended), Arc::clone(count), link.to_path_buf());
    std::thread::spawn(move || {
        while !ended.load(Ordering::SeqCst) {
            sleep(Duration::from_millis(5));
            let due = match flips {
                Flips::Every(every) => {
                    sleep(every);
                    true
                }
                Flips::OnceCompiling => {
                    count.load(Ordering::SeqCst) == 0 && compiling(pid) && cached(&cache) > 0
                }
            };
            // Counted only while the build runs: one that ended meanwhile
            // saw no flip.
            if due && !ended.load(Ordering::SeqCst) {
                let n = count.load(Ordering::SeqCst) + 1;
                flip_link(&link, &sides[n % 2]);
                count.store(n, Ordering::SeqCst);
            }
        }
    })
}

/// Entries in the Go build cache `dir`: files in its folders named by two
/// hex digits, which Go makes when it opens the cache, empty; `trim.txt`
/// and `README` are left out.
fn cached(dir: &Path) -> usize {
    fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .filter(|e| e.file_name().len() == 2 && e.path().is_dir())
            .map(|e| fs::read_dir(e.path()).map_or(0, Iterator::count))
            .sum()
    })
}

/// Whether the `go` command `pid` runs a compiler now.
fn compiling(pid: u32) -> bool {
    Command::new("/usr/bin/pgrep")
        .args(["-P", &pid.to_string(), "compile"])
        .stdout(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// How a link flips during a build: every so often, or once, as soon as it
/// compiles with an entry cached on the first side (whatever the load,
/// never while it loads packages).
#[derive(Clone, Copy)]
enum Flips {
    Every(Duration),
    OnceCompiling,
}

/// What `switch --force` relies on: a Go command caught across flips of
/// the link its caches resolve through may fail once, cleanly, never hangs,
/// and the next run passes. One `go build` with empty caches; `go test` and
/// commands running side by side are not tried. The link flips between a folder on the test's disk
/// and one on an APFS image (a rename between them fails, as between the
/// local folder and the volume), while `go build` downloads a module from a
/// file proxy and compiles `net/http` and what it imports into a fresh
/// cache: every 15 ms, which catches it while it loads packages (a single
/// flip then fails it too), then once, as soon as it runs a compiler (it
/// then fails if it has yet to compile the module it downloaded to the
/// other side).
#[test]
fn a_go_build_across_flips_of_its_cache_link_may_fail_once_and_never_hangs() {
    let mut w = World::new();
    let i = w.image("flipvol");
    let on_image = w.attach(i).join("dev-cache");
    let on_disk = w.root.join("local");
    let link = w.root.join("link");
    let proxy = module_proxy(&w.root);
    fs::write(
        w.module.join("go.mod"),
        "module example.com/hello\n\ngo 1.21\n\nrequire example.com/dep v1.0.0\n",
    )
    .unwrap();
    fs::write(
        w.module.join("main.go"),
        "package main\n\nimport (\n\t\"fmt\"\n\t\"net/http\"\n\n\t\"example.com/dep\"\n)\n\n\
         func main() { fmt.Println(dep.Answer(), http.StatusOK) }\n",
    )
    .unwrap();
    // A build with fresh caches named `round`, starting on the disk side.
    // Each side's build cache is laid out as Go leaves one it opened: Go
    // makes its folders only when it opens a cache, and ignores a failed
    // write, so one flipped to an empty side caches nothing there.
    let build = |round: &str| {
        for side in [&on_disk, &on_image] {
            for i in 0..=255 {
                fs::create_dir_all(side.join(round).join(format!("go-build/{i:02x}"))).unwrap();
            }
            fs::create_dir_all(side.join(round).join("go-mod")).unwrap();
        }
        w.command("go")
            .args(["build", "-o"])
            .arg(w.root.join("hello"))
            .arg(".")
            .current_dir(&w.module)
            .env("GOCACHE", link.join(round).join("go-build"))
            .env("GOMODCACHE", link.join(round).join("go-mod"))
            .env("GOPROXY", &proxy)
            .env("GOSUMDB", "off")
            .env("GOFLAGS", "-mod=mod")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    };
    for (round, flips) in [
        ("fast", Flips::Every(Duration::from_millis(15))),
        ("once", Flips::OnceCompiling),
    ] {
        flip_link(&link, &on_disk);
        let ended = Arc::new(AtomicBool::new(false));
        let count = Arc::new(AtomicUsize::new(0));
        let started = Instant::now();
        let child = build(round);
        let flipper = flip_during(
            flips,
            child.id(),
            on_disk.join(round).join("go-build"),
            &link,
            [on_disk.clone(), on_image.clone()],
            &ended,
            &count,
        );
        let (first, stderr) = finish_within(child, "the build across flips");
        ended.store(true, Ordering::SeqCst);
        flipper.join().unwrap();
        let took = started.elapsed();
        let seen = count.load(Ordering::SeqCst);
        eprintln!(
            "{round}: go build across {seen} flips in {took:?}: {}",
            if first.success() { "passed" } else { "failed" }
        );
        if !first.success() {
            eprintln!("{}", stderr.lines().take(5).collect::<Vec<_>>().join("\n"));
        }
        assert!(seen >= 1, "{round}: no flip landed mid-build");
        // It passed, or failed as a command fails: exit code 1, saying why.
        assert!(
            first.success() || (first.code() == Some(1) && !stderr.trim().is_empty()),
            "{round}: not a clean failure: {first:?}: {stderr}"
        );
        if matches!(flips, Flips::OnceCompiling) {
            let cache = |side: &Path| cached(&side.join(round).join("go-build"));
            assert!(
                cache(&on_disk) > 0,
                "{round}: nothing cached before the flip"
            );
            // Passed: it went on caching on the other side.
            if first.success() {
                assert!(
                    cache(&on_image) > 0,
                    "{round}: nothing cached after the flip"
                );
            }
        }
        // As after `switch --force`: the link stays on the volume.
        flip_link(&link, &on_image);
        let (again, stderr) = finish_within(build(round), "the build after the flips");
        assert!(
            again.success(),
            "{round}: the build after the flips failed: {stderr}"
        );
        let out = run(&mut Command::new(w.root.join("hello")));
        assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "42 200");
    }
}

/// A test that says that it runs, then waits until it is let go; without
/// `READY` it does nothing.
const WAITING_TEST: &str = r#"package main

import (
	"os"
	"testing"
	"time"
)

func TestWaits(t *testing.T) {
	ready := os.Getenv("READY")
	if ready == "" {
		return
	}
	if err := os.WriteFile(ready, nil, 0o600); err != nil {
		t.Fatal(err)
	}
	for {
		if _, err := os.Stat(os.Getenv("RELEASE")); err == nil {
			return
		}
		time.Sleep(20 * time.Millisecond)
	}
}
"#;

/// A `go test` of [`WAITING_TEST`].
struct GoTest {
    child: Child,
    release: PathBuf,
}

impl GoTest {
    fn command(w: &World) -> Command {
        let mut cmd = w.command("go");
        cmd.args(["test", "-count=1", "./..."])
            .current_dir(&w.module)
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        cmd
    }

    /// Starts it and waits until the test runs.
    fn start(w: &World, name: &str) -> Self {
        let ready = w.root.join(format!("{name}-ready"));
        let release = w.root.join(format!("{name}-release"));
        let mut child = Self::command(w)
            .envs([("READY", &ready), ("RELEASE", &release)])
            .spawn()
            .unwrap();
        let start = Instant::now();
        while !ready.exists() {
            if child.try_wait().unwrap().is_some() {
                let (_, stderr) = finish_within(child, name);
                panic!("{name}: go test ended before its test ran: {stderr}");
            }
            assert!(start.elapsed() < Duration::from_secs(300), "{name}: slow");
            sleep(Duration::from_millis(50));
        }
        Self { child, release }
    }

    /// Runs `during` while the signals dev-cache sends to this `go` and its
    /// test are delivered: the sandbox only writes them down.
    fn while_signalled<T>(&self, w: &World, during: impl FnOnce() -> T) -> T {
        let go = self.child.id().to_string();
        let children = run(Command::new("/usr/bin/pgrep").args(["-P", &go]));
        let children = String::from_utf8(children.stdout).unwrap();
        let own: Vec<&str> = children.lines().chain([go.as_str()]).collect();
        let done = AtomicBool::new(false);
        let ordering = Ordering::SeqCst;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let mut sent = 0;
                while !done.load(ordering) {
                    let all = fs::read_to_string(w.sandbox.join("signals")).unwrap_or_default();
                    for line in all.lines().skip(sent) {
                        let (pid, signal) = line.split_once(' ').unwrap();
                        assert!(own.contains(&pid), "a stranger is signalled: {line}");
                        let _ = Command::new("/bin/kill").args(["-s", signal, pid]).status();
                        sent += 1;
                    }
                    sleep(Duration::from_millis(50));
                }
            });
            let out = std::panic::catch_unwind(std::panic::AssertUnwindSafe(during));
            done.store(true, ordering);
            out.unwrap_or_else(|e| std::panic::resume_unwind(e))
        })
    }

    fn finish(self) -> (std::process::ExitStatus, String) {
        fs::write(&self.release, "").unwrap();
        finish_within(self.child, "go test")
    }
}

fn names_in(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect()
}

/// A LaunchAgent run that clears `go-tmp` of whatever no live run uses, of
/// any age; how many entries and bridges it removed.
fn clear_go_tmp(w: &World) -> (i64, i64) {
    fs::write(w.sandbox.join("go-tmp-idle"), "0").unwrap();
    let run = w.ok(&["agent"]);
    let cleared = run.get("go_tmp").unwrap();
    let count = |k: &str| cleared.get(k).unwrap().as_i64().unwrap();
    (count("removed"), count("bridges"))
}

/// A `go test` running while the link moves onto the volume finishes in the
/// work folder it has, through the bridge; the next one runs from the
/// volume and holds a plain eject. What the first left is cleared once
/// nothing uses it, and not before.
#[test]
fn a_go_test_runs_on_across_the_move_onto_the_volume_and_holds_an_eject() {
    let mut w = World::new();
    fs::write(w.module.join("main_test.go"), WAITING_TEST).unwrap();
    w.ok(&["init", "--enable", "go-tmp", "--yes"]);
    assert_eq!(
        w.go(&["env", "GOTMPDIR"]).trim(),
        w.home.join("dev-cache/go-tmp").to_str().unwrap()
    );
    let local = w.local().join("go-tmp");
    let run = GoTest::start(&w, "local");
    let [folder] = &names_in(&local)[..] else {
        panic!("{:?}", names_in(&local))
    };
    let img = w.image("devcache");
    let mount = w.attach(img);
    // Marks the volume and moves the link onto it.
    let moved = w.ok(&["init", "--yes"]);
    assert_eq!(w.link(), mount.join("dev-cache"), "{}", moved.to_pretty());
    let external = mount.join("dev-cache/go-tmp");
    assert_eq!(
        fs::read_link(external.join(folder)).unwrap(),
        local.join(folder)
    );
    assert_eq!(clear_go_tmp(&w), (0, 0), "the run is live");
    let (status, stderr) = run.finish();
    assert!(status.success(), "{stderr}");
    assert!(fs::symlink_metadata(external.join(folder)).is_err());
    assert!(local.join(folder).is_dir(), "Go removed the bridge only");
    // Without this Mac's other Go commands, which may be older than it.
    fs::write(w.sandbox.join("command-lines"), "").unwrap();
    assert_eq!(clear_go_tmp(&w), (1, 0));
    assert!(names_in(&local).is_empty());

    let run = GoTest::start(&w, "volume");
    let (code, refused) = w.dc(&["eject", "--timeout", "1"]);
    assert_eq!(code, 1);
    let holders = refused.get("holders").unwrap().as_array().unwrap();
    let test = holders
        .iter()
        .find(|h| s(h, &["name"]) == "hello.test")
        .unwrap_or_else(|| panic!("{}", refused.to_pretty()));
    assert_eq!(test.get("stoppable").unwrap().as_bool(), Some(true));
    assert_eq!(s(test, &["started_by", "name"]), "go");
    // The link is back, so the run still finds its folder.
    assert_eq!(w.link(), mount.join("dev-cache"));
    let (status, stderr) = run.finish();
    assert!(status.success(), "{stderr}");
    assert!(names_in(&external).is_empty(), "Go cleaned up after itself");

    // By force the test is stopped, and its `go` fails.
    let run = GoTest::start(&w, "forced");
    let ejected = run.while_signalled(&w, || {
        w.ok(&["eject", "--timeout", "1", "--force", "--yes"])
    });
    assert_eq!(s(&ejected, &["outcome"]), "ejected");
    assert!(!mount.join(".dev-cache-volume").exists(), "unmounted");
    let (status, _) = run.finish();
    assert!(!status.success());
}

/// Go fails every build while its temporary folder is missing: `doctor`
/// says so and repairs it. A disk pulled during a `go test` fails that run,
/// and the next build passes on the local folder.
#[test]
fn go_tmp_missing_is_repaired_and_a_pulled_disk_fails_one_run() {
    let mut w = World::new();
    fs::write(w.module.join("main_test.go"), WAITING_TEST).unwrap();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-tmp", "--yes"]);
    let external = mount.join("dev-cache/go-tmp");
    fs::remove_dir(&external).unwrap();
    let test = GoTest::command(&w).spawn().unwrap();
    let (status, stderr) = finish_within(test, "go test");
    assert!(!status.success());
    assert!(stderr.contains("creating work dir"), "{stderr}");
    let failing = |w: &World| {
        let (_, doctor) = w.dc(&["doctor"]);
        let checks = doctor.get("checks").unwrap().as_array().unwrap();
        checks
            .iter()
            .any(|c| s(c, &["name"]) == "go-tmp" && s(c, &["level"]) == "fail")
    };
    assert!(failing(&w));
    w.dc(&["doctor", "--fix"]);
    assert!(external.is_dir() && !failing(&w));

    let run = GoTest::start(&w, "pulled");
    w.images[img].detach(true);
    w.ok(&["switch"]);
    assert_eq!(w.link(), w.local());
    // Its program's pages went with the disk: it spins on the fault, and
    // `go test` kills it only a minute after its own timeout.
    let _ = Command::new("/usr/bin/pkill")
        .args(["-KILL", "-P", &run.child.id().to_string()])
        .status();
    let (status, _) = run.finish();
    assert!(!status.success(), "its work folder went with the disk");
    w.build();
    // Attached again: the leftover holds nothing up, and goes.
    w.attach(img);
    let back = w.ok(&["switch"]);
    assert_eq!(s(&back, &["outcome"]), "flipped", "{}", back.to_pretty());
    assert_eq!(names_in(&external).len(), 1);
    fs::write(w.sandbox.join("command-lines"), "").unwrap();
    assert_eq!(clear_go_tmp(&w), (1, 0));
    w.build();
}

const RUN_EJECT: [&str; 5] = ["run", "eject", "--json", "--contract", "1"];

/// The contract's state file, `agentwatch-state.json`.
fn agentwatch_state(w: &World) -> Json {
    let file = w
        .home
        .join("Library/Application Support/dev-cache/agentwatch-state.json");
    Json::parse(&fs::read_to_string(file).unwrap()).unwrap()
}

#[test]
fn adapter_run_eject_names_who_holds_the_volume_and_ends_with_a_closed_output() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    // Held: a holders line, then the refusal with them, after its wait.
    let held = fs::File::create(mount.join("dev-cache/go-build/held")).unwrap();
    let (code, lines) = w.adapter(&RUN_EJECT, None);
    assert_eq!(code, 1, "{lines:?}");
    let [holders, result] = &lines[..] else {
        panic!("{lines:?}")
    };
    assert_eq!(s(holders, &["type"]), "holders");
    assert_eq!(s(result, &["code"]), "held");
    assert_eq!(result.get("holders"), holders.get("holders"));
    let me = i64::from(std::process::id());
    assert!(
        holders
            .get("holders")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|h| {
                h.get("pid").and_then(Json::as_i64) == Some(me)
                    && h.get("mode").and_then(Json::as_str) == Some("write")
            }),
        "{lines:?}"
    );
    assert_eq!(w.link(), mount.join("dev-cache"));
    drop(held);

    // Nobody reads its output: it ejects all the same, and records how.
    let mut child = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .arg("adapter")
        .args(RUN_EJECT)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    drop(child.stderr.take());
    assert_eq!(child.wait().unwrap().code(), Some(0));
    assert_eq!(w.link(), w.local());
    assert!(!mount.join("dev-cache").exists(), "unmounted");
    let last = agentwatch_state(&w);
    let last = last.get("last_action").unwrap();
    assert_eq!(s(last, &["id"]), "eject");
    assert_eq!(s(last, &["outcome"]), "done");
}

#[test]
fn adapter_run_taken_over_by_the_watcher_ends_with_a_result_line() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let hung = hang_mid_run(&w);
    let (code, lines) = w.adapter(&RUN_EJECT, None);
    hung.join().unwrap();
    assert_eq!(code, 1, "{lines:?}");
    let result = lines.last().unwrap();
    assert_eq!(s(result, &["type"]), "result");
    assert_eq!(s(result, &["outcome"]), "failed");
    assert!(s(result, &["text"]).contains("stopped answering"));
    assert_eq!(w.link(), w.local());
    fs::remove_file(w.sandbox.join("volume-hangs")).unwrap();
    w.ok(&["agent"]);
    assert_eq!(w.link(), mount.join("dev-cache"));
}

fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_secs()
        .cast_signed()
}

#[test]
fn adapter_eject_force_asks_first_and_stops_only_what_its_token_covers() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let ask = ["run", "eject-force", "--json", "--contract", "1"];
    // This test started it: never stopped, so there is nothing to confirm.
    let held = fs::File::create(mount.join("dev-cache/go-build/held")).unwrap();
    let (code, lines) = w.adapter(&ask, None);
    assert_eq!(code, 1, "{lines:?}");
    let result = lines.last().unwrap();
    assert_eq!(s(result, &["code"]), "held");
    let me = i64::from(std::process::id());
    let mine = result.get("holders").unwrap().as_array().unwrap();
    assert!(mine.iter().any(|h| {
        h.get("pid").and_then(Json::as_i64) == Some(me)
            && h.get("stoppable").and_then(Json::as_bool) == Some(false)
    }));
    drop(held);

    // A process only working in the volume is shown, and left running.
    let mut worker = Command::new("/bin/sleep")
        .arg("120")
        .current_dir(mount.join("dev-cache/go-build"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let (code, lines) = w.adapter(&ask, None);
    assert_eq!(code, 0, "{lines:?}");
    let [result] = &lines[..] else {
        panic!("{lines:?}")
    };
    assert_eq!(s(result, &["outcome"]), "needs_confirmation");
    let token = s(result, &["token"]).to_owned();
    assert!(token.len() <= 256 && token.is_ascii(), "{token}");
    let expires_at = result.get("expires_at").unwrap().as_i64().unwrap();
    assert!(
        (now_secs()..=now_secs() + 120).contains(&expires_at),
        "{expires_at}"
    );
    let worker_pid = i64::from(worker.id());
    let shown = result.get("holders").unwrap().as_array().unwrap();
    assert!(
        shown.iter().any(|h| {
            h.get("pid").and_then(Json::as_i64) == Some(worker_pid)
                && h.get("mode").and_then(Json::as_str) == Some("cwd")
        }),
        "{lines:?}"
    );
    // Asking changed nothing.
    assert_eq!(w.link(), mount.join("dev-cache"));

    // A token it did not hand out asks again.
    let mut wrong = ask.to_vec();
    wrong.extend(["--confirm", "00000000000000000000000000000000"]);
    let (code, lines) = w.adapter(&wrong, None);
    assert_eq!(code, 0);
    assert_eq!(s(&lines[0], &["outcome"]), "needs_confirmation");
    assert_ne!(s(&lines[0], &["token"]), token);

    let mut confirmed = ask.to_vec();
    confirmed.extend(["--confirm", &token]);
    let (code, lines) = w.adapter(&confirmed, None);
    assert_eq!(code, 0, "{lines:?}");
    assert_eq!(s(lines.last().unwrap(), &["outcome"]), "done");
    assert!(!mount.join(".dev-cache-volume").exists(), "unmounted");
    assert!(worker.try_wait().unwrap().is_none(), "still running");
    assert!(!w.sandbox.join("signals").exists(), "nothing signalled");
    let state = agentwatch_state(&w);
    assert_eq!(s(&state, &["last_action", "id"]), "eject-force");
    assert_eq!(s(&state, &["last_action", "outcome"]), "done");
    worker.kill().unwrap();
    worker.wait().unwrap();
}

#[test]
fn adapter_cancel_stops_an_eject_waiting_for_open_files_and_points_the_link_back() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let held = fs::File::create(mount.join("dev-cache/go-build/held")).unwrap();
    let mut eject = w
        .command(env!("CARGO_BIN_EXE_dev-cache"))
        .arg("adapter")
        .args(RUN_EJECT)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    // Off the volume, it waits for the open file.
    let start = Instant::now();
    while w.link() != w.local() {
        assert!(
            start.elapsed() < Duration::from_secs(20),
            "never moved the link"
        );
        sleep(Duration::from_millis(100));
    }
    let pid = eject.id().to_string();
    let (code, lines) = w.adapter(
        &["cancel", "--pid", &pid, "--json", "--contract", "1"],
        None,
    );
    assert_eq!((code, s(&lines[0], &["outcome"])), (0, "done"), "{lines:?}");
    let asked = Instant::now();
    let status = eject.wait().unwrap();
    // The contract's limit, from `done`.
    assert!(
        asked.elapsed() < Duration::from_secs(10),
        "{:?}",
        asked.elapsed()
    );
    assert_eq!(status.code(), Some(130));
    let mut out = String::new();
    std::io::Read::read_to_string(&mut eject.stdout.take().unwrap(), &mut out).unwrap();
    let last = Json::parse(out.lines().last().unwrap()).unwrap();
    assert_eq!(s(&last, &["outcome"]), "cancelled", "{out}");
    assert_eq!(w.link(), mount.join("dev-cache"), "pointed back");
    let state = agentwatch_state(&w);
    assert_eq!(s(&state, &["last_action", "outcome"]), "cancelled");
    let marks = w.home.join("Library/Application Support/dev-cache/cancel");
    assert_eq!(fs::read_dir(marks).unwrap().count(), 0, "its mark is gone");
    // Nothing runs with that pid now.
    let (code, lines) = w.adapter(
        &["cancel", "--pid", &pid, "--json", "--contract", "1"],
        None,
    );
    assert_eq!((code, s(&lines[0], &["code"])), (1, "not_running"));
    drop(held);
}

#[test]
fn adapter_eject_force_asks_again_for_a_holder_its_token_does_not_cover() {
    let mut w = World::new();
    let img = w.image("devcache");
    let mount = w.attach(img);
    w.ok(&["init", "--enable", "go-build", "--yes"]);
    let ask = ["run", "eject-force", "--json", "--contract", "1"];
    // Shown: a process only working in the volume.
    let mut worker = Command::new("/bin/sleep")
        .arg("120")
        .current_dir(mount.join("dev-cache/go-build"))
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let (code, lines) = w.adapter(&ask, None);
    assert_eq!(code, 0, "{lines:?}");
    let token = s(&lines[0], &["token"]).to_owned();
    // Not shown: a writer that starts after the answer, which the token
    // does not let it stop.
    let file = mount.join("dev-cache/go-build/late");
    let mut writer = Command::new("/bin/sh")
        .args(["-c", "exec 3>\"$0\"; exec /bin/sleep 120"])
        .arg(&file)
        .stdin(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while !file.exists() {
        assert!(start.elapsed() < Duration::from_secs(5));
        sleep(Duration::from_millis(50));
    }
    let mut confirmed = ask.to_vec();
    confirmed.extend(["--confirm", &token]);
    let (code, lines) = w.adapter(&confirmed, None);
    assert_eq!(code, 0, "{lines:?}");
    let result = lines.last().unwrap();
    assert_eq!(s(result, &["outcome"]), "needs_confirmation", "{lines:?}");
    assert_ne!(s(result, &["token"]), token);
    let writer_pid = i64::from(writer.id());
    assert!(
        result
            .get("holders")
            .unwrap()
            .as_array()
            .unwrap()
            .iter()
            .any(|h| {
                h.get("pid").and_then(Json::as_i64) == Some(writer_pid)
                    && h.get("stoppable").and_then(Json::as_bool) == Some(true)
            }),
        "{lines:?}"
    );
    assert!(!w.sandbox.join("signals").exists(), "nothing signalled");
    assert!(writer.try_wait().unwrap().is_none(), "the writer runs");
    assert_eq!(w.link(), mount.join("dev-cache"), "pointed back");
    for child in [&mut worker, &mut writer] {
        child.kill().unwrap();
        child.wait().unwrap();
    }
}

#[test]
fn uv_isolated_doctor_needs_a_real_uv_beyond_all_shims() {
    use std::os::unix::fs::symlink;
    let w = World::new();
    w.ok(&["init", "--enable", "uv-isolated", "--yes"]);
    let old = w.root.join("old");
    fs::create_dir(&old).unwrap();
    fs::copy("/usr/bin/true", old.join("dev-cache")).unwrap();
    symlink("dev-cache", old.join("uv")).unwrap();
    let path = std::env::join_paths([
        w.home.join(".local/bin"),
        old.clone(),
        PathBuf::from("/bin"),
        PathBuf::from("/usr/bin"),
    ])
    .unwrap();
    let doctor = || {
        let out = w
            .command(env!("CARGO_BIN_EXE_dev-cache"))
            .env("PATH", &path)
            .args(["--json", "doctor"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let report = doctor();
    assert!(report.contains("no other uv on PATH"), "{report}");
    fs::remove_file(old.join("uv")).unwrap();
    symlink("/usr/bin/true", old.join("uv")).unwrap();
    let report = doctor();
    assert!(
        !report.contains("no other uv on PATH") && report.contains("uv links to dev-cache"),
        "{report}"
    );
}
