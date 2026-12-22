//! `dev-cache hook` as the agents run it: the real binary, its own `HOME`,
//! the hook's JSON on stdin.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    missing_docs,
    reason = "test code"
)]

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread::sleep;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use dev_cache::json::Json;

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// A home of its own, removed at the end.
struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let base = fs::canonicalize(std::env::temp_dir()).unwrap();
        let home = base.join(format!("dev-cache-hook-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let state_dir = home.join("Library/Application Support/dev-cache");
        fs::create_dir_all(&state_dir).unwrap();
        let state =
            r#"{"version": 1, "volume_name": "devcache", "volume_uuid": null, "tools": {}}"#;
        fs::write(state_dir.join("state.json"), state).unwrap();
        Self(home)
    }

    /// An event file with a detach without eject `ago` seconds back.
    fn detached(&self, ago: u64) {
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_secs();
        let at = now - ago;
        let file = format!(
            r#"{{"version": 1, "next_id": 2, "notified": 1, "situation": "absent", "hang": null,
                "access_asked": null, "access_answered": null,
                "events": [{{"id": 1, "at": {at}, "kind": "detached", "text": "gone"}}]}}"#
        );
        fs::write(
            self.0
                .join("Library/Application Support/dev-cache/events.json"),
            file,
        )
        .unwrap();
    }

    fn hook(&self) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_dev-cache"));
        cmd.arg("hook")
            .env_clear()
            .env("HOME", &self.0)
            .env("PATH", "/usr/bin:/bin")
            .current_dir(&self.0)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // Keep coverage of the binary when run under cargo-llvm-cov.
        cmd.envs(
            std::env::vars()
                .filter(|(k, _)| k.starts_with("LLVM_PROFILE") || k.starts_with("CARGO_LLVM_COV")),
        );
        cmd
    }

    /// Runs the hook on `input` and gives its exit status and output.
    fn run(&self, input: &[u8]) -> (ExitStatus, String, String) {
        let mut child = self.hook().spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        (
            out.status,
            String::from_utf8(out.stdout).unwrap(),
            String::from_utf8(out.stderr).unwrap(),
        )
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn input(event: &str) -> Vec<u8> {
    input_of("s1", event)
}

fn input_of(session: &str, event: &str) -> Vec<u8> {
    format!(r#"{{"session_id": "{session}", "hook_event_name": "{event}", "cwd": "/"}}"#)
        .into_bytes()
}

/// Waits for `child` at most `limit`, killing it after that.
fn wait_at_most(child: &mut Child, limit: Duration) -> Option<ExitStatus> {
    let start = Instant::now();
    while start.elapsed() < limit {
        if let Some(status) = child.try_wait().unwrap() {
            return Some(status);
        }
        sleep(Duration::from_millis(20));
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

#[test]
fn a_detach_reaches_the_agent_as_one_json_line_and_once() {
    let home = Home::new();
    home.detached(20);
    let (status, out, err) = home.run(&input("PostToolUseFailure"));
    assert!(status.success());
    assert_eq!(err, "");
    assert!(out.ends_with('\n') && out.lines().count() == 1, "{out:?}");
    let json = Json::parse(out.trim_end()).unwrap();
    let hso = json.get("hookSpecificOutput").unwrap();
    assert_eq!(
        hso.get("hookEventName").and_then(Json::as_str),
        Some("PostToolUseFailure")
    );
    let note = hso.get("additionalContext").and_then(Json::as_str).unwrap();
    assert!(note.contains("detached without eject"), "{note}");
    // Once: the next call of the session prints nothing at all.
    let (status, out, err) = home.run(&input("UserPromptSubmit"));
    assert!(status.success());
    assert_eq!((out.as_str(), err.as_str()), ("", ""));
}

#[test]
fn anything_wrong_is_exit_0_and_no_output() {
    let home = Home::new();
    home.detached(20);
    for bad in [
        &b"not json"[..],
        b"",
        b"{\"hook_event_name\": \"Stop\", \"session_id\": \"s\"}",
    ] {
        let (status, out, err) = home.run(bad);
        assert!(status.success(), "{bad:?}");
        assert_eq!((out.as_str(), err.as_str()), ("", ""), "{bad:?}");
    }
    // Without a home, or with words after its own.
    let mut cmd = home.hook();
    cmd.env_remove("HOME").arg("--json");
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&input("PostToolUse"))
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(out.stdout.is_empty() && out.stderr.is_empty());
}

#[test]
fn an_input_that_never_ends_is_given_up_within_5_s() {
    let home = Home::new();
    home.detached(20);
    let mut child = home.hook().spawn().unwrap();
    // Some input, and the pipe left open, as by an agent that hangs.
    let mut stdin = child.stdin.take().unwrap();
    stdin.write_all(b"{\"session_id\": ").unwrap();
    let start = Instant::now();
    let status = wait_at_most(&mut child, Duration::from_secs(8)).expect("the hook did not end");
    let took = start.elapsed();
    assert!(status.success());
    assert!(took < Duration::from_secs(5), "{took:?}");
    let mut out = String::new();
    std::io::Read::read_to_string(&mut child.stdout.take().unwrap(), &mut out).unwrap();
    assert_eq!(out, "");
    drop(stdin);
}

#[test]
fn a_closed_output_still_exits_0() {
    let home = Home::new();
    home.detached(20);
    let mut cmd = home.hook();
    cmd.stdout(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&input("PostToolUseFailure"))
        .unwrap();
    // A pipe closed before the hook writes its note: its reader is gone.
    let mut cmd = home.hook();
    let mut closed = cmd.spawn().unwrap();
    drop(closed.stdout.take());
    closed
        .stdin
        .take()
        .unwrap()
        .write_all(&input_of("s2", "UserPromptSubmit"))
        .unwrap();
    assert!(child.wait().unwrap().success());
    assert!(closed.wait().unwrap().success());
    assert!(Path::new(&home.0).exists());
}
