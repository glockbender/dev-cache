use super::*;
use crate::events::{Hang, Unclean};
use crate::sys::{Probe, ProcInfo, Sys as _};
use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
use std::cell::RefCell;
use std::fs;
use std::io;
use std::sync::{Arc, Barrier};
use std::time::SystemTime;

/// A home with dev-cache set up, and a clock.
struct World {
    _dir: TempDir,
    paths: Paths,
    sys: FakeSys,
}

impl World {
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        State::new("devcache".to_owned())
            .save(&RealFs, &paths)
            .unwrap();
        let sys = FakeSys::new(paths.home(), Steps::none());
        // The real clock: record ages are told by file times.
        sys.now.set(SystemTime::now());
        Self {
            _dir: dir,
            paths,
            sys,
        }
    }

    fn now(&self) -> i64 {
        events::secs(self.sys.now.get())
    }

    fn later(&self, secs: u64) {
        self.sys
            .now
            .set(self.sys.now.get() + Duration::from_secs(secs));
    }

    fn ctx<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
        Ctx {
            paths: self.paths.clone(),
            fs,
            sys: &self.sys,
            exe: PathBuf::new(),
        }
    }

    /// Changes the event file.
    fn events(&self, change: impl FnOnce(&mut Events)) {
        let mut ev = Events::load(&RealFs, &self.paths);
        change(&mut ev);
        ev.save(&RealFs, &self.paths).unwrap();
    }

    /// A detach without eject `ago` seconds back, as the switch records it.
    fn detached(&self, ago: i64) -> i64 {
        let at = self.now() - ago;
        self.events(|ev| ev.record(at, Kind::Detached, "devcache was detached without eject."));
        at
    }

    fn say(&self, input: &str) -> Option<String> {
        respond(&self.ctx(&RealFs), input.as_bytes())
    }

    fn records(&self) -> PathBuf {
        self.paths.state_dir().join("hook")
    }
}

/// The hook's input, as both agents give it.
fn input(event: &str, session: &str) -> String {
    format!(
        r#"{{"session_id": "{session}", "transcript_path": "/t/{session}.jsonl", "cwd": "/src/app",
            "hook_event_name": "{event}", "tool_name": "Bash"}}"#
    )
}

/// The note in a line the hook printed, after checking the line's shape.
fn note_of(line: &str, event: &str) -> String {
    let json = Json::parse(line).unwrap();
    let out = json.get("hookSpecificOutput").unwrap();
    assert_eq!(out.get("hookEventName").and_then(Json::as_str), Some(event));
    assert_eq!(json.as_object().unwrap().len(), 1, "{line}");
    out.get("additionalContext")
        .and_then(Json::as_str)
        .unwrap()
        .to_owned()
}

#[test]
fn each_agent_event_gets_its_own_name_back() {
    for event in ["PostToolUseFailure", "UserPromptSubmit", "PostToolUse"] {
        let w = World::new();
        w.detached(30);
        let line = w.say(&input(event, "s1")).unwrap();
        let note = note_of(&line, event);
        assert!(
            note.starts_with(
                "dev-cache: the cache disk devcache was detached without eject; dev-cache noticed it at "
            )
        );
        assert!(
            note.contains("that is the cause: rerun it, fix nothing."),
            "{note}"
        );
        assert!(!line.contains('\n'));
    }
}

#[test]
fn events_that_take_no_context_are_left_alone() {
    let w = World::new();
    w.detached(30);
    for event in ["Stop", "PreToolUse", "SessionStart", "postToolUse", ""] {
        assert_eq!(w.say(&input(event, "s1")), None, "{event}");
    }
    // Told nothing, so the next answered event still tells.
    assert!(w.say(&input("UserPromptSubmit", "s1")).is_some());
}

#[test]
fn malformed_input_is_silence() {
    let w = World::new();
    w.detached(30);
    let ctx = w.ctx(&RealFs);
    for bad in [
        &b""[..],
        b"not json",
        b"[1, 2]",
        b"{\"hook_event_name\": \"PostToolUse\"}",
        b"{\"hook_event_name\": \"PostToolUse\", \"session_id\": 7}",
        b"{\"hook_event_name\": \"PostToolUse\", \"session_id\": \"\"}",
        b"{\"session_id\": \"s1\"}",
        b"{\"session_id\": \"s1\", \"hook_event_name\": \"PostToolUse\"",
        b"\xff\xfe{}",
    ] {
        assert_eq!(respond(&ctx, bad), None, "{}", String::from_utf8_lossy(bad));
    }
    // Nothing was recorded for any of them.
    assert!(!w.records().exists());
}

#[test]
fn an_event_is_told_once_in_each_context() {
    let w = World::new();
    w.detached(30);
    let first = input("PostToolUseFailure", "s1");
    assert!(w.say(&first).is_some());
    assert_eq!(w.say(&first), None);
    assert_eq!(w.say(&input("UserPromptSubmit", "s1")), None);
    // Another session hears of it once too.
    assert!(w.say(&input("UserPromptSubmit", "s2")).is_some());
    assert_eq!(w.say(&input("UserPromptSubmit", "s2")), None);
    // So does a subagent of the first: it keeps a context of its own.
    let sub = r#"{"session_id": "s1", "agent_id": "a7", "hook_event_name": "PostToolUseFailure"}"#;
    assert!(w.say(sub).is_some());
    assert_eq!(w.say(sub), None);
    // A new event is news again, alone.
    w.later(600);
    w.detached(5);
    let note = note_of(&w.say(&first).unwrap(), "PostToolUseFailure");
    assert_eq!(note.matches("dev-cache:").count(), 1, "{note}");
}

#[test]
fn a_successful_codex_command_with_nothing_new_is_silence() {
    let w = World::new();
    let ok = r#"{"session_id": "c1", "hook_event_name": "PostToolUse", "tool_name": "Bash",
        "tool_input": {"command": "go build ./..."},
        "tool_response": {"exit_code": 0, "output": "ok"}}"#;
    // No event at all.
    assert_eq!(w.say(ok), None);
    // An event told already.
    w.detached(10);
    assert!(w.say(ok).is_some());
    assert_eq!(w.say(ok), None);
    // Events it does not tell of.
    w.events(|ev| {
        let at = events::secs(w.sys.now.get());
        ev.record(at, Kind::Attached, "devcache is back");
        ev.record(at, Kind::Ejected, "devcache was ejected");
    });
    assert_eq!(w.say(ok), None);
}

#[test]
fn a_new_context_hears_only_of_the_last_hour() {
    let w = World::new();
    w.detached(GRACE + 60);
    let s = input("UserPromptSubmit", "s1");
    assert_eq!(w.say(&s), None, "last week's detach is old news");
    // The record stays anchored at its first call: an hour later, a detach
    // two hours old still is.
    w.later(3600);
    assert_eq!(w.say(&s), None);
    // A detach of the last hour is told, also to a context that only now
    // calls for the first time, and the first one hears of one after it
    // began whatever its age.
    let w = World::new();
    w.detached(GRACE - 60);
    assert!(w.say(&input("UserPromptSubmit", "s2")).is_some());
    w.say(&input("UserPromptSubmit", "s3"));
    w.later(3 * 86_400);
    w.detached(2 * 86_400);
    let note = note_of(
        &w.say(&input("UserPromptSubmit", "s3")).unwrap(),
        "UserPromptSubmit",
    );
    assert!(note.contains("(2 days ago)"), "{note}");
}

#[test]
fn the_latest_detach_is_told_after_its_event_rolled_over() {
    let w = World::new();
    w.say(&input("UserPromptSubmit", "s1"));
    let at = w.now() - 5;
    w.events(|ev| {
        ev.unclean = Some(Unclean {
            seen_at: Some(at - 60),
            noticed_at: at,
            recovered_at: None,
        });
    });
    let note = note_of(
        &w.say(&input("UserPromptSubmit", "s1")).unwrap(),
        "UserPromptSubmit",
    );
    assert!(note.contains("detached without eject"), "{note}");
    // The event of the same detach is the same news.
    w.events(|ev| ev.record(at, Kind::Detached, "gone"));
    assert_eq!(w.say(&input("UserPromptSubmit", "s1")), None);
}

#[test]
fn a_detach_noticed_late_is_told_with_the_time_it_was_last_seen() {
    let said = |gap: i64| {
        let w = World::new();
        let at = w.now() - 60;
        w.events(|ev| {
            ev.seen_in_use = Some(at - gap);
            ev.record(at, Kind::Detached, "gone");
        });
        let event = "PostToolUseFailure";
        note_of(&w.say(&input(event, "s1")).unwrap(), event)
    };
    // The service was stopped: hours between the two looks.
    let note = said(3 * 3600);
    assert!(note.contains("last found it in use at "), "{note}");
    assert!(
        note.contains("(3 h ago) and noticed the detach at "),
        "{note}"
    );
    assert!(
        note.contains("(1 min ago). If a command of yours failed in between"),
        "{note}"
    );
    // The LaunchAgent's runs, a minute apart: one time says it.
    assert!(said(60).contains("failed around then"));
}

#[test]
fn a_hang_is_told_only_when_the_link_left_the_volume() {
    let hang = |w: &World, left_volume: bool| {
        let since = w.now() - 20;
        w.events(|ev| {
            ev.hang = Some(Hang {
                since,
                mount: w.paths.volumes_dir().join("devcache"),
                probe: Probe { pid: 9, started: 1 },
                left_volume,
            });
            ev.record(since, Kind::Hung, "devcache does not answer");
            // Over by the time anyone asks.
            ev.hang = None;
        });
    };
    let w = World::new();
    hang(&w, false);
    assert_eq!(w.say(&input("PostToolUseFailure", "s1")), None);
    let w = World::new();
    hang(&w, true);
    let note = note_of(
        &w.say(&input("PostToolUseFailure", "s1")).unwrap(),
        "PostToolUseFailure",
    );
    assert!(
        note.starts_with("dev-cache: the cache disk devcache did not answer in time at "),
        "{note}"
    );
    assert!(note.contains("fix nothing"));
}

/// The `stopped` record of a forced eject, as eject writes it.
fn stopped(w: &World, procs: &[(&str, i64, &str)]) {
    let at = w.now() - 15;
    w.events(|ev| {
        ev.stopped = Some(Json::obj([
            ("at", Json::Int(at)),
            (
                "processes",
                Json::Arr(
                    procs
                        .iter()
                        .map(|(name, pid, folder)| {
                            Json::obj([
                                ("pid", Json::Int(*pid)),
                                ("started_at", Json::Int(1)),
                                ("name", Json::str(*name)),
                                ("folder", Json::str(*folder)),
                                ("wrote", Json::Bool(true)),
                            ])
                        })
                        .collect(),
                ),
            ),
        ]));
    });
}

#[test]
fn a_forced_eject_names_what_it_stopped_and_whose_folder_it_was() {
    let w = World::new();
    let home = w.paths.home().display().to_string();
    stopped(
        &w,
        &[
            ("go", 4242, "/src/app/cmd"),
            ("cargo", 4250, &format!("{home}/other")),
        ],
    );
    // The session works in /src/app: one ran there.
    let note = note_of(
        &w.say(&input("PostToolUseFailure", "s1")).unwrap(),
        "PostToolUseFailure",
    );
    assert!(
        note.starts_with(
            "dev-cache: a forced eject of the cache disk devcache or a forced switch onto it, \
             recorded at "
        ),
        "{note}"
    );
    assert!(
        note.contains("go (4242) in /src/app/cmd, cargo (4250) in ~/other."),
        "{note}"
    );
    assert!(note.contains("One ran in this session's folder"), "{note}");
    // Another session's folder: maybe not its command, said so.
    let elsewhere =
        r#"{"session_id": "s2", "cwd": "/src/web", "hook_event_name": "UserPromptSubmit"}"#;
    let note = note_of(&w.say(elsewhere).unwrap(), "UserPromptSubmit");
    assert!(
        note.contains("If a command of yours was among them"),
        "{note}"
    );
    // Recorded again at the end of the same stop, later: no news.
    w.later(20);
    stopped(
        &w,
        &[
            ("go", 4242, "/src/app/cmd"),
            ("cargo", 4250, &format!("{home}/other")),
        ],
    );
    assert_eq!(w.say(&input("PostToolUseFailure", "s1")), None);
    // A second round of the same stop named one more: told.
    stopped(
        &w,
        &[
            ("go", 4242, "/src/app/cmd"),
            ("cargo", 4250, &format!("{home}/other")),
            ("tail", 4260, "/src/app"),
        ],
    );
    let note = note_of(
        &w.say(&input("PostToolUseFailure", "s1")).unwrap(),
        "PostToolUseFailure",
    );
    assert!(note.contains("tail (4260) in /src/app"), "{note}");
    // A record that names nobody tells nothing.
    let w = World::new();
    stopped(&w, &[]);
    assert_eq!(w.say(&input("PostToolUseFailure", "s1")), None);
}

#[test]
fn go_commands_a_flip_crossed_are_named_and_a_flip_that_crossed_none_is_not() {
    let w = World::new();
    let crossed = |ran: Vec<ProcInfo>, unknown: Option<&str>| {
        let at = w.now() - 2;
        let c = Crossed {
            at,
            left_at: None,
            ran,
            unknown: unknown.map(str::to_owned),
            clock: None,
        };
        w.events(|ev| ev.crossed = Some(c.to_json()));
        w.later(1);
    };
    let go = |pid| ProcInfo {
        pid,
        ppid: 1,
        uid: 501,
        started_at: 100,
        path: "/opt/homebrew/bin/go".to_owned(),
    };
    crossed(Vec::new(), None);
    assert_eq!(w.say(&input("PostToolUse", "s1")), None);
    crossed((1..=7).map(go).collect(), None);
    let note = note_of(&w.say(&input("PostToolUse", "s1")).unwrap(), "PostToolUse");
    assert!(
        note.contains(
            "while these Go commands ran: go (1), go (2), go (3), go (4), go (5), and 2 more."
        ),
        "{note}"
    );
    assert!(note.contains("moved onto the cache disk"), "{note}");
    crossed(Vec::new(), Some("ps failed"));
    let note = note_of(&w.say(&input("PostToolUse", "s1")).unwrap(), "PostToolUse");
    assert!(note.contains("could not list the Go commands"), "{note}");
    // Off the volume and back in one run, as after an eject that did not
    // unmount: a command may have failed at either move.
    let at = w.now() - 1;
    let c = Crossed {
        at,
        left_at: Some(at - 40),
        ran: vec![go(9)],
        unknown: None,
        clock: None,
    };
    w.events(|ev| ev.crossed = Some(c.to_json()));
    let note = note_of(&w.say(&input("PostToolUse", "s1")).unwrap(), "PostToolUse");
    assert!(
        note.contains("left the cache disk devcache and moved back onto it at "),
        "{note}"
    );
    assert!(note.contains("failed while the link moved"), "{note}");
}

#[test]
fn several_events_come_in_one_note_oldest_first() {
    let w = World::new();
    stopped(&w, &[("go", 1, "/src/app")]);
    w.detached(60);
    let note = note_of(
        &w.say(&input("UserPromptSubmit", "s1")).unwrap(),
        "UserPromptSubmit",
    );
    let lines: Vec<&str> = note.lines().collect();
    assert_eq!(lines.len(), 2, "{note}");
    assert!(lines[0].contains("detached"));
    assert!(lines[1].contains("forced eject"));
}

#[test]
fn a_long_note_is_cut() {
    let w = World::new();
    let long = format!("/src/{}", "x".repeat(3000));
    stopped(&w, &[("go", 1, long.as_str()), ("go", 2, long.as_str())]);
    let note = note_of(
        &w.say(&input("UserPromptSubmit", "s1")).unwrap(),
        "UserPromptSubmit",
    );
    assert!(note.len() <= MAX_NOTE + '…'.len_utf8(), "{}", note.len());
    assert!(note.ends_with('…'));
}

#[test]
fn without_an_event_file_or_with_a_broken_one_it_is_silent() {
    let w = World::new();
    assert_eq!(w.say(&input("UserPromptSubmit", "s1")), None);
    fs::write(w.paths.events_file(), "{ not json").unwrap();
    assert_eq!(w.say(&input("UserPromptSubmit", "s2")), None);
    let unreadable = w.paths.events_file();
    fs::write(&unreadable, "{}").unwrap();
    fs::set_permissions(
        &unreadable,
        std::os::unix::fs::PermissionsExt::from_mode(0o000),
    )
    .unwrap();
    assert_eq!(w.say(&input("UserPromptSubmit", "s3")), None);
    // The hook never moves a broken file aside: that is the switch's.
    assert!(!w.paths.state_dir().join("events.json.bad").exists());
}

#[test]
fn before_setup_it_is_silent_and_makes_nothing() {
    let dir = TempDir::new();
    let paths = test_paths(&dir);
    let sys = FakeSys::new(paths.home(), Steps::none());
    let ctx = Ctx {
        paths: paths.clone(),
        fs: &RealFs,
        sys: &sys,
        exe: PathBuf::new(),
    };
    assert_eq!(
        respond(&ctx, input("UserPromptSubmit", "s1").as_bytes()),
        None
    );
    assert!(!paths.state_dir().exists());
}

#[test]
fn a_record_it_cannot_write_keeps_it_silent() {
    let w = World::new();
    w.detached(10);
    // The first change (0) is the folder of records, the second the record.
    let fs = FailFs(Steps::failing_at(1));
    assert_eq!(
        respond(&w.ctx(&fs), input("UserPromptSubmit", "s1").as_bytes()),
        None
    );
    // Written, it tells.
    assert!(w.say(&input("UserPromptSubmit", "s1")).is_some());
}

#[test]
fn a_broken_record_starts_again() {
    let w = World::new();
    w.detached(10);
    assert!(w.say(&input("UserPromptSubmit", "s1")).is_some());
    for file in fs::read_dir(w.records()).unwrap() {
        let file = file.unwrap().path();
        if file.extension().is_some_and(|e| e == "json") {
            fs::write(&file, "{\"version\": 99}").unwrap();
        }
    }
    // Told again once, then recorded.
    assert!(w.say(&input("UserPromptSubmit", "s1")).is_some());
    assert_eq!(w.say(&input("UserPromptSubmit", "s1")), None);
}

#[test]
fn records_of_contexts_gone_for_two_weeks_are_removed() {
    let w = World::new();
    w.say(&input("UserPromptSubmit", "old"));
    w.say(&input("UserPromptSubmit", "recent"));
    let named = |s: &str| w.records().join(record_name(s, None));
    let old = File::options().write(true).open(named("old")).unwrap();
    old.set_modified(SystemTime::now() - KEEP - Duration::from_secs(60))
        .unwrap();
    // A call that makes no record removes nothing.
    w.say(&input("UserPromptSubmit", "recent"));
    assert!(named("old").exists());
    w.say(&input("UserPromptSubmit", "new"));
    assert!(!named("old").exists());
    assert!(named("recent").exists());
    assert!(named("new").exists());
    assert!(w.records().join(".lock").exists());
}

#[test]
fn record_names_are_stable_and_keep_contexts_apart() {
    // Fixed: a record named otherwise after an update would tell again.
    assert_eq!(record_name("s1", None), "08d8ff07b578d149.json");
    let names = [
        record_name("s1", None),
        record_name("s1", Some("a")),
        record_name("s1a", None),
        record_name("../../etc", None),
    ];
    for (i, a) in names.iter().enumerate() {
        assert!(a.len() == 21 && !a.contains('/'), "{a}");
        assert!(names[i + 1..].iter().all(|b| a != b));
    }
}

#[test]
fn concurrent_calls_of_one_context_tell_once() {
    let w = World::new();
    w.detached(10);
    let paths = w.paths.clone();
    let now = w.sys.now.get();
    let start = Arc::new(Barrier::new(8));
    let said: Vec<bool> = (0..8)
        .map(|_| {
            let (paths, start) = (paths.clone(), Arc::clone(&start));
            thread::spawn(move || {
                let sys = FakeSys::new(paths.home(), Steps::none());
                sys.now.set(now);
                let ctx = Ctx {
                    paths,
                    fs: &RealFs,
                    sys: &sys,
                    exe: PathBuf::new(),
                };
                start.wait();
                respond(&ctx, input("PostToolUseFailure", "s1").as_bytes()).is_some()
            })
        })
        .collect::<Vec<_>>()
        .into_iter()
        .map(|t| t.join().unwrap())
        .collect();
    assert_eq!(said.iter().filter(|s| **s).count(), 1, "{said:?}");
}

/// The real file system, which records every path the hook looks at or
/// changes.
struct Watched(RefCell<Vec<PathBuf>>);

impl Watched {
    fn saw(&self, path: &Path) {
        self.0.borrow_mut().push(path.to_owned());
    }
}

impl Fs for Watched {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        self.saw(path);
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        self.saw(path);
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        self.saw(link);
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.saw(path);
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.saw(path);
        RealFs.remove_dir_all(path)
    }
    fn read_to_string(&self, path: &Path) -> io::Result<String> {
        self.saw(path);
        RealFs.read_to_string(path)
    }
    fn read_link(&self, path: &Path) -> io::Result<PathBuf> {
        self.saw(path);
        RealFs.read_link(path)
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        self.saw(path);
        RealFs.symlink_metadata(path)
    }
    fn metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        self.saw(path);
        RealFs.metadata(path)
    }
    fn read_dir(&self, path: &Path) -> io::Result<Vec<PathBuf>> {
        self.saw(path);
        RealFs.read_dir(path)
    }
}

#[test]
fn it_never_looks_at_the_volume_or_behind_the_link() {
    let w = World::new();
    // The link points to a mounted volume that holds the caches.
    let mount = w.paths.volumes_dir().join("devcache");
    fs::create_dir_all(mount.join("dev-cache")).unwrap();
    std::os::unix::fs::symlink(mount.join("dev-cache"), w.paths.link()).unwrap();
    stopped(&w, &[("go", 1, "/src/app")]);
    w.detached(10);
    let fs = Watched(RefCell::new(Vec::new()));
    let ctx = w.ctx(&fs);
    for session in ["s1", "s1", "s2"] {
        let _ = respond(&ctx, input("PostToolUseFailure", session).as_bytes());
    }
    let state_dir = w.paths.state_dir();
    let seen = fs.0.borrow();
    assert!(!seen.is_empty());
    // Only the state folder, and in it no lock of dev-cache's.
    for path in seen.iter() {
        assert!(path.starts_with(&state_dir), "touched {}", path.display());
    }
    assert!(seen.iter().all(|p| *p != w.paths.lock_file()));
}

#[test]
fn it_answers_while_dev_cache_holds_its_lock() {
    let w = World::new();
    w.detached(10);
    // An eject holds the command lock for minutes.
    let lock = File::create(w.paths.lock_file()).unwrap();
    lock.lock().unwrap();
    let start = Instant::now();
    assert!(w.say(&input("PostToolUseFailure", "s1")).is_some());
    assert!(start.elapsed() < Duration::from_secs(1));
    lock.unlock().unwrap();
}

#[test]
fn a_call_that_waits_too_long_for_another_stays_silent() {
    let w = World::new();
    w.detached(10);
    fs::create_dir_all(w.records()).unwrap();
    let held = File::create(w.records().join(".lock")).unwrap();
    held.lock().unwrap();
    let start = Instant::now();
    assert_eq!(w.say(&input("PostToolUseFailure", "s1")), None);
    let waited = start.elapsed();
    assert!(waited >= LOCK_WAIT && waited < LOCK_WAIT * 2, "{waited:?}");
    held.unlock().unwrap();
    // Nothing was recorded as told.
    assert!(w.say(&input("PostToolUseFailure", "s1")).is_some());
}

/// Input that never ends, as from an agent that never closes the pipe.
struct Endless;

impl Read for Endless {
    fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
        thread::sleep(Duration::from_secs(30));
        Ok(0)
    }
}

#[test]
fn the_hook_gives_up_silent_within_its_deadline() {
    // Leaves room for the process's start and end within Agent Watch's 5 s.
    assert!(DEADLINE <= Duration::from_millis(4500));
    let start = Instant::now();
    let said = within(Duration::from_millis(200), || {
        read_input(&mut Endless)?;
        Some("late".to_owned())
    });
    assert_eq!(said, None);
    assert!(start.elapsed() < Duration::from_secs(2));
    // In time, the answer comes through; a panic is silence.
    assert_eq!(
        within(Duration::from_secs(2), || Some("on time".to_owned())).as_deref(),
        Some("on time")
    );
    assert_eq!(within(Duration::from_secs(2), || panic!("boom")), None);
}

#[test]
fn input_is_read_whole_up_to_its_limit() {
    let big = vec![b' '; 1 << 20];
    assert_eq!(
        read_input(&mut big.as_slice()).map(|d| d.len()),
        Some(1 << 20)
    );
    let mut over = io::repeat(b' ').take(MAX_INPUT + 1);
    assert_eq!(read_input(&mut over), None);
}

#[test]
fn a_large_codex_output_still_gets_its_answer() {
    let w = World::new();
    w.detached(10);
    let output = "x".repeat(4 << 20);
    let call = format!(
        r#"{{"session_id": "c1", "hook_event_name": "PostToolUse", "tool_response": {{"output": "{output}"}}}}"#
    );
    let start = Instant::now();
    assert!(w.say(&call).is_some());
    assert!(start.elapsed() < DEADLINE, "{:?}", start.elapsed());
}

#[test]
fn times_read_as_clock_and_age() {
    let w = World::new();
    let ctx = w.ctx(&RealFs);
    let now = w.now();
    // The fake clock is UTC.
    assert_eq!(
        when(&ctx, now - 5, now),
        format!("at {} (just now)", w.sys.local_clock(now - 5).unwrap())
    );
    assert!(when(&ctx, now - 600, now).ends_with("(10 min ago)"));
    assert!(when(&ctx, now - 3 * 3600, now).ends_with("(3 h ago)"));
    assert!(when(&ctx, now - 5 * 86_400, now).ends_with("(5 days ago)"));
    assert!(when(&ctx, now + 30, now).ends_with("(just now)"));
    assert_eq!(tilde(Path::new("/h/src"), Path::new("/h")), "~/src");
    assert_eq!(tilde(Path::new("/h"), Path::new("/h")), "~");
    assert_eq!(tilde(Path::new("/src"), Path::new("/h")), "/src");
}
