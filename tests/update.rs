//! The public update interface without a network or an installed service.
#![allow(
    clippy::unwrap_used,
    reason = "a failed test fixture must fail the test"
)]
use std::process::Command;

#[test]
fn build_identity_and_update_usage() {
    let binary = env!("CARGO_BIN_EXE_dev-cache");
    let help = Command::new(binary).arg("help").output().unwrap();
    assert!(String::from_utf8_lossy(&help.stdout).contains("update"));
    let out = Command::new(binary)
        .args(["--version", "--json"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.contains("\"commit\"") && text.contains("\"release\""),
        "{text}"
    );
    for flags in [
        ["--rollback", "--check"],
        ["--check", "--force"],
        ["--from", ""],
    ] {
        let out = Command::new(binary)
            .arg("update")
            .args(flags)
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(2));
    }
}

use std::fs;
use std::os::unix::fs::MetadataExt as _;
use std::path::PathBuf;
use std::process::Output;
use std::time::{Duration, Instant};

struct World(PathBuf);
impl World {
    fn new(name: &str) -> Self {
        let home = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("dc-update-{name}-{}", std::process::id()));
        fs::create_dir(&home).unwrap();
        let w = Self(home);
        for dir in ["Volumes", "sandbox", "bin"] {
            fs::create_dir(w.0.join(dir)).unwrap();
        }
        fs::copy(env!("CARGO_BIN_EXE_dev-cache"), w.exe()).unwrap();
        w.ok(&["init", "--enable", "tart", "--yes"]);
        w
    }
    fn exe(&self) -> PathBuf {
        self.0.join("bin/dev-cache")
    }
    fn state(&self) -> PathBuf {
        self.0.join("Library/Application Support/dev-cache")
    }
    fn cmd(&self) -> Command {
        let mut c = Command::new(self.exe());
        c.env_clear()
            .env("HOME", &self.0)
            .env("DEV_CACHE_VOLUMES_DIR", self.0.join("Volumes"))
            .env("DEV_CACHE_SANDBOX", self.0.join("sandbox"))
            .env("PATH", "/usr/bin:/bin:/usr/sbin:/sbin");
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            c.env("LLVM_PROFILE_FILE", profile);
        }
        c
    }
    fn ok(&self, args: &[&str]) -> String {
        success(self.cmd().args(args).output().unwrap())
    }
    fn backup(&self, state: &[u8]) {
        let folder = self.state().join("update-test");
        fs::create_dir_all(&folder).unwrap();
        fs::copy(self.exe(), folder.join("dev-cache.previous")).unwrap();
        fs::write(folder.join("state.json"), state).unwrap();
        fs::write(folder.join("build.json"), self.ok(&["--version", "--json"])).unwrap();
        fs::write(self.state().join("previous"), "update-test").unwrap();
    }
}

fn success(out: Output) -> String {
    assert!(out.status.success(), "{out:?}");
    String::from_utf8(out.stdout).unwrap()
}

impl Drop for World {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

#[test]
fn failed_repair_restores_the_installed_pair() {
    let w = World::new("repair");
    let file = w.state().join("state.json");
    let before = fs::read(&file).unwrap();
    let binary = fs::metadata(w.exe()).unwrap().ino();
    w.backup(br#"{"version":999}"#);
    let fail = w.cmd().args(["update", "--rollback"]).output().unwrap();
    assert!(!fail.status.success());
    assert!(
        String::from_utf8_lossy(&fail.stderr).contains("restored the previous program"),
        "{fail:?}"
    );
    assert_eq!(fs::read(file).unwrap(), before);
    assert_eq!(fs::metadata(w.exe()).unwrap().ino(), binary);
    assert_eq!(
        fs::read_to_string(w.state().join("previous")).unwrap(),
        "update-test"
    );
    assert!(w.0.join("sandbox/launchctl/loaded").exists());
}

#[test]
fn stopped_rollback_restores_both_or_neither() {
    let w = World::new("stopped");
    let file = w.state().join("state.json");
    let old = fs::read(&file).unwrap();
    w.ok(&["adapter", "stop", "--json", "--contract", "1"]);
    w.ok(&["enable", "uv-isolated"]);
    w.backup(&old);
    let refused = w.cmd().args(["update", "--rollback"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&refused.stderr).contains("disable uv-isolated"),
        "{refused:?}"
    );
    w.backup(&fs::read(&file).unwrap());
    w.ok(&["disable", "uv-isolated"]);
    w.ok(&["enable", "uv"]);
    let reverse = w.cmd().args(["update", "--rollback"]).output().unwrap();
    assert!(
        String::from_utf8_lossy(&reverse.stderr).contains("enable uv-isolated"),
        "{reverse:?}"
    );
    let now = fs::read(&file).unwrap();
    w.backup(&old);
    fs::remove_file(w.state().join("update-test/state.json")).unwrap();
    assert!(
        !w.cmd()
            .args(["update", "--rollback"])
            .output()
            .unwrap()
            .status
            .success()
    );
    assert_eq!(fs::read(&file).unwrap(), now);
    w.backup(&old);
    let before = fs::metadata(w.exe()).unwrap().ino();
    let line = w.ok(&["update", "--rollback"]);
    assert_ne!(before, fs::metadata(w.exe()).unwrap().ino());
    assert!(line.contains("previous settings restored"), "{line}");
    assert_eq!(fs::read(&file).unwrap(), old);
    assert!(!w.0.join("sandbox/launchctl/loaded").exists());
    assert!(w.state().join("service-stopped").exists());
    let saved = fs::read_to_string(w.state().join("previous")).unwrap();
    assert_eq!(
        fs::read(w.state().join(saved).join("state.json")).unwrap(),
        now
    );
}

#[test]
fn a_running_service_must_acknowledge_this_update() {
    let w = World::new("running");
    w.backup(&fs::read(w.state().join("state.json")).unwrap());
    fs::write(w.state().join("update-receipt"), "stale").unwrap();
    let child = w
        .cmd()
        .args(["update", "--rollback"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    let from = Instant::now();
    while !w.state().join("update-request").exists()
        || !w.0.join("sandbox/launchctl/loaded").exists()
    {
        assert!(from.elapsed() < Duration::from_secs(30));
        std::thread::sleep(Duration::from_millis(100));
    }
    let stop = w
        .cmd()
        .args(["adapter", "stop", "--json", "--contract", "1"])
        .output()
        .unwrap();
    success(
        w.cmd()
            .env("DEV_CACHE_LISTENER", "1")
            .arg("agent")
            .output()
            .unwrap(),
    );
    let line = success(child.wait_with_output().unwrap());
    assert!(
        String::from_utf8_lossy(&stop.stdout).contains("update in progress"),
        "{stop:?}"
    );
    assert!(line.contains("settings unchanged"), "{line}");
    assert!(!w.state().join("update-request").exists());
}

impl World {
    fn stub(&self, name: &str, body: &str) {
        use std::os::unix::fs::PermissionsExt as _;
        let script = self.0.join("bin").join(name);
        fs::write(&script, format!("#!/bin/sh\nset -eu\n{body}\n")).unwrap();
        fs::set_permissions(script, fs::Permissions::from_mode(0o755)).unwrap();
    }
    fn with_tools(&self) -> Command {
        let mut cmd = self.cmd();
        cmd.env(
            "PATH",
            format!("{}/bin:/usr/bin:/bin:/usr/sbin:/sbin", self.0.display()),
        );
        cmd
    }
    fn tools(&self) {
        self.stub(
            "cargo",
            r#"
[ "$1" != --version ] || exit 0
for path in "$CARGO_HOME" "$CARGO_TARGET_DIR" "$CARGO_BUILD_BUILD_DIR" "$TMPDIR" "$TEMP" "$TMP"; do
    case "$path" in "$HOME"/Library/Caches/dev-cache/update-*) ;; *) exit 99;; esac
done
mkdir -p "$CARGO_TARGET_DIR/release"
cp "$HOME/bin/dev-cache" "$CARGO_TARGET_DIR/release/dev-cache"
"#,
        );
        self.stub(
            "security",
            r#"echo '1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "dev-cache local signing"'"#,
        );
        self.stub("codesign", "exit 0");
    }
}

#[test]
fn explicit_local_build_uses_private_folders_and_keeps_stopped() {
    let w = World::new("local");
    w.ok(&["adapter", "stop", "--json", "--contract", "1"]);
    w.tools();
    let json = dev_cache::json::Json::parse(&w.ok(&["--version", "--json"])).unwrap();
    let commit = json.get("commit").unwrap().as_str().unwrap();
    w.stub(
        "git",
        &format!("case $1 in rev-parse) echo {commit};; esac"),
    );
    fs::write(w.0.join("Cargo.toml"), include_str!("../Cargo.toml")).unwrap();
    let result = w
        .with_tools()
        .current_dir(&w.0)
        .env("CARGO_HOME", w.0.join("dev-cache/cargo"))
        .env("TMPDIR", w.0.join("dev-cache/tmp"))
        .args(["update", "--from", "."])
        .output()
        .unwrap();
    let line = success(result);
    assert!(line.contains("local build, not a release"), "{line}");
    assert!(!w.0.join("sandbox/launchctl/loaded").exists());
    assert_eq!(
        fs::read_dir(w.0.join("Library/Caches/dev-cache"))
            .unwrap()
            .count(),
        0
    );
}

#[test]
fn check_is_read_only_and_refuses_a_moved_release() {
    let w = World::new("check");
    w.stub("git",r#"if [ "$1" = ls-remote ]; then printf 'aaa\trefs/tags/v1.9.9\nbbb\trefs/tags/v1.10.0\n'; fi"#);
    let check = || w.with_tools().args(["update", "--check"]).output().unwrap();
    assert!(success(check()).contains("latest release v1.10.0"));
    assert!(!w.0.join("Library/Caches/dev-cache").exists());
    let pins = w.state().join("release-commits");
    fs::create_dir(&pins).unwrap();
    fs::write(pins.join("1.10.0"), "ccc").unwrap();
    let out = check();
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("moved"));
    w.stub("git", "[ \"$1\" = --version ]");
    assert!(String::from_utf8_lossy(&check().stderr).contains("network"));
}

#[test]
fn preflight_errors_leave_the_install_untouched() {
    let w = World::new("refused");
    let file = w.state().join("state.json");
    let before = fs::read(&file).unwrap();
    w.tools();
    w.stub("git", "exit 0");
    let refused = |word: &str| {
        let out = w
            .with_tools()
            .args(["update", "--from", "."])
            .output()
            .unwrap();
        assert!(!out.status.success());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains(word),
            "{out:?}"
        );
        assert_eq!(fs::read(&file).unwrap(), before);
        assert!(!w.state().join("previous").exists());
        assert!(w.0.join("sandbox/launchctl/loaded").exists());
    };
    w.stub(
        "cargo",
        r#"
[ "$1" != --version ] || exit 0
echo '   Compiling dev-cache' >&2
echo 'error[E1234]: missing item' >&2
echo 'error: could not compile dev-cache' >&2
exit 1"#,
    );
    refused("missing item");
    w.tools();
    w.stub("security", "exit 0");
    refused("no code-signing identity");
    w.stub(
        "security",
        r#"echo '1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "dev-cache local signing"'
echo '2) BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB "dev-cache local signing"'"#,
    );
    refused("more than one");
    w.stub("cargo", "exit 1");
    refused("install cargo");
    w.stub("git", "exit 1");
    refused("install git");
}

#[test]
fn a_tag_is_fetched_in_isolation_and_unknown_hotfix_needs_force() {
    let w = World::new("source");
    w.tools();
    let fixture = w.0.join("fixture");
    fs::create_dir(&fixture).unwrap();
    let git = |args: &[&str]| {
        success(
            Command::new("/usr/bin/git")
                .current_dir(&fixture)
                .env_clear()
                .env("HOME", &w.0)
                .args([
                    "-c",
                    "user.name=fixture",
                    "-c",
                    "user.email=test@example.invalid",
                    "-c",
                    "core.hooksPath=/dev/null",
                ])
                .args(args)
                .output()
                .unwrap(),
        )
    };
    git(&["init", "-b", "fixture"]);
    fs::write(
        fixture.join("Cargo.toml"),
        "[package]\nname = \"dev-cache\"\nversion = \"1.0.0\"\n",
    )
    .unwrap();
    git(&["add", "Cargo.toml"]);
    git(&["commit", "-m", "fixture"]);
    let head = git(&["rev-parse", "HEAD"]);
    // Stand in for ls-remote and the remote tag only. Fetch, history,
    // tree extraction and pinning use the real git, without creating tags.
    w.stub(
        "git",
        r#"case "$1" in
ls-remote)
  printf '%s\trefs/tags/v1.0.0\n' "$(/usr/bin/git -C "$HOME/fixture" rev-parse HEAD)" ;;
fetch)
  test "$3" = https://github.com/glockbender/dev-cache.git
  test "$4" = refs/tags/v1.0.0
  exec /usr/bin/git fetch --no-tags "$HOME/fixture" refs/heads/fixture ;;
*) exec /usr/bin/git "$@" ;;
esac"#,
    );
    let out = w.with_tools().arg("update").output().unwrap();
    assert!(!out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("--force"),
        "{out:?}"
    );
    assert_eq!(
        fs::read_to_string(w.state().join("release-commits/1.0.0")).unwrap(),
        head.trim()
    );
    assert_eq!(git(&["status", "--porcelain"]), "");
    let out = w.with_tools().args(["update", "--force"]).output().unwrap();
    // Our dummy cargo copies the original local binary, not the advertised
    // release: verification must refuse before bootout.
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("unexpected build identity"),
        "{out:?}"
    );
    assert!(!w.state().join("previous").exists());
    assert!(w.0.join("sandbox/launchctl/loaded").exists());
}

#[test]
fn first_install_renews_a_loaded_legacy_job_but_never_enables_a_stopped_one() {
    let w = World::new("renew");
    let file =
        w.0.join("Library/LaunchAgents/io.github.glockbender.dev-cache.plist");
    let current = fs::read_to_string(&file).unwrap();
    let old = current
        .replace("__listen", "agent")
        .replace("KeepAlive", "StartInterval");
    fs::write(&file, old).unwrap();
    w.ok(&["__renew-service"]);
    assert_eq!(fs::read_to_string(&file).unwrap(), current);
    w.ok(&["adapter", "stop", "--json", "--contract", "1"]);
    w.ok(&["__renew-service"]);
    assert!(!file.exists());
    assert!(!w.0.join("sandbox/launchctl/loaded").exists());
}
