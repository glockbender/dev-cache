use std::cell::Cell;
use std::fs;
use std::os::unix::fs::symlink;
use std::time::{Duration, UNIX_EPOCH};

use super::*;
use crate::fs::RealFs;
use crate::state::{Previous, Status, ToolRecord};
use crate::sys::ProcInfo;
use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

struct World {
    dir: TempDir,
    sys: FakeSys,
    paths: Paths,
    state: State,
}

impl World {
    /// Go and Cargo set up, the link on the volume, files in the local
    /// folder: one in each tool folder, a link inside one to a folder
    /// outside, a tool folder that is a link, and a file of no tool.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let mut state = State::new("devcache".into());
        for id in ["go-build", "cargo-build"] {
            state.tools.insert(
                id.into(),
                ToolRecord {
                    status: Status::Enabled,
                    var: String::new(),
                    previous: Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
        }
        let w = Self {
            dir,
            sys,
            paths,
            state,
        };
        fs::create_dir_all(w.mount()).unwrap();
        switch::apply(&w.ctx(), &w.state, w.ready(), Duration::ZERO).unwrap();
        let local = w.paths.local_target();
        fs::create_dir_all(local.join("go-build/00")).unwrap();
        fs::write(local.join("go-build/00/a"), vec![1; 10_000]).unwrap();
        fs::create_dir_all(local.join("cargo-build/ab/cdef")).unwrap();
        fs::write(local.join("cargo-build/ab/cdef/lib.rlib"), vec![2; 50_000]).unwrap();
        fs::create_dir_all(w.outside()).unwrap();
        fs::write(w.outside().join("keep"), "x").unwrap();
        symlink(w.outside(), local.join("go-build/out")).unwrap();
        symlink(w.outside(), local.join("tart")).unwrap();
        fs::write(local.join("notes.txt"), "x").unwrap();
        w
    }
    fn ctx(&self) -> Ctx<'_> {
        Ctx {
            paths: self.paths.clone(),
            fs: &RealFs,
            sys: &self.sys,
            exe: PathBuf::from("/x"),
        }
    }
    fn mount(&self) -> PathBuf {
        self.dir.path().join("vol")
    }
    fn outside(&self) -> PathBuf {
        self.dir.path().join("outside")
    }
    fn ready(&self) -> Volume {
        Volume::Ready {
            mount: self.mount(),
            uuid: "U".into(),
        }
    }
    fn prune(&self, dry_run: bool, ask: Ask<'_>) -> Result<Local> {
        prune(&self.ctx(), &self.state, &|| self.ready(), dry_run, ask)
    }
    /// The last flip's time, in whole seconds rounded up.
    fn flipped(&self) -> i64 {
        let at = fs::symlink_metadata(self.paths.link())
            .unwrap()
            .modified()
            .unwrap()
            .duration_since(UNIX_EPOCH)
            .unwrap();
        i64::try_from(at.as_secs()).unwrap() + i64::from(at.subsec_nanos() > 0)
    }
    fn go_started_at(&self, pid: u32, started_at: i64) {
        self.sys.table.borrow_mut().push(ProcInfo {
            pid,
            ppid: 1,
            uid: 501,
            started_at,
            path: "/usr/local/go/bin/go".into(),
        });
    }
    fn untouched(&self) -> bool {
        self.paths.local_target().join("go-build/00/a").exists()
            && self
                .paths
                .local_target()
                .join("cargo-build/ab/cdef/lib.rlib")
                .exists()
    }
}

fn answering(answer: bool, asked: &Cell<usize>) -> impl Fn(&[Size]) -> Result<bool> + '_ {
    move |_| {
        asked.set(asked.get() + 1);
        Ok(answer)
    }
}

fn never(_: &[Size]) -> Result<bool> {
    panic!("asked")
}

fn outcome(l: &Local) -> String {
    l.to_json()
        .get("outcome")
        .and_then(Json::as_str)
        .unwrap()
        .to_owned()
}

#[test]
fn it_empties_the_tool_folders_without_following_links_and_keeps_them() {
    use std::os::unix::fs::PermissionsExt as _;
    let w = World::new();
    // As Go leaves an extracted module: read-only folders.
    let module = w.paths.local_target().join("go-build/mod@v1");
    fs::create_dir_all(module.join("sub")).unwrap();
    fs::write(module.join("sub/x.go"), "x").unwrap();
    for dir in [module.join("sub"), module.clone()] {
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    }
    let asked = Cell::new(0);
    let l = w.prune(false, &answering(true, &asked)).unwrap();
    assert_eq!(asked.get(), 1);
    assert!(l.complete(), "{l:?}");
    assert_eq!(outcome(&l), "pruned");
    let local = w.paths.local_target();
    for tool in ["go-build", "cargo-build"] {
        let dir = local.join(tool);
        assert!(dir.is_dir(), "{tool} stays");
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 0, "{tool} is empty");
    }
    assert!(w.outside().join("keep").exists(), "links are not followed");
    assert!(
        fs::symlink_metadata(local.join("tart"))
            .unwrap()
            .is_symlink()
    );
    assert!(local.join("notes.txt").exists());
    let cargo = l.sizes.iter().find(|s| s.tool == "cargo-build").unwrap();
    assert!(cargo.bytes >= 50_000, "{cargo:?}");
    assert!(cargo.freed.unwrap() >= 50_000, "{cargo:?}");
    let lines = l.lines();
    assert!(
        lines
            .iter()
            .any(|x| x.starts_with("cargo-build: ") && x.ends_with(" freed")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|x| x.contains("tart: a link or a file, not followed")),
        "{lines:?}"
    );
    assert!(
        lines
            .iter()
            .any(|x| x.contains("notes.txt: not a tool's folder")),
        "{lines:?}"
    );
    assert!(lines.last().unwrap().ends_with("the tool folders stay"));
}

#[test]
fn a_dry_run_asks_nothing_and_deletes_nothing() {
    let w = World::new();
    let l = w.prune(true, &never).unwrap();
    assert_eq!(outcome(&l), "dry_run");
    assert!(w.untouched());
    assert!(l.sizes.iter().all(|s| s.freed.is_none()));
    assert!(l.lines().last().unwrap().starts_with("would delete "));
}

#[test]
fn a_no_deletes_nothing() {
    let w = World::new();
    let asked = Cell::new(0);
    let l = w.prune(false, &answering(false, &asked)).unwrap();
    assert_eq!(outcome(&l), "declined");
    assert_eq!(l.lines().last().unwrap(), "nothing deleted");
    assert!(w.untouched());
}

#[test]
fn it_refuses_while_files_are_open_there_or_cannot_be_listed() {
    let w = World::new();
    w.sys.open.borrow_mut().push((
        w.paths.local_target().join("go-build/00/a"),
        Proc {
            pid: 3,
            name: "go".into(),
        },
    ));
    let l = w.prune(false, &never).unwrap();
    assert_eq!(outcome(&l), "refused");
    assert_eq!(l.open_by.len(), 1);
    assert!(!l.complete());
    assert!(l.lines().last().unwrap().contains("go (3) have files open"));
    w.sys.open.borrow_mut().clear();
    *w.sys.open_error.borrow_mut() = Some("lsof timed out".into());
    let l = w.prune(false, &never).unwrap();
    assert_eq!(l.lsof_failed.as_deref(), Some("lsof timed out"));
    assert!(
        l.lines()
            .last()
            .unwrap()
            .contains("cannot be listed (lsof timed out)")
    );
    assert!(w.untouched());
}

#[test]
fn it_refuses_while_a_tool_process_started_before_the_flip_runs() {
    let w = World::new();
    let flipped = w.flipped();
    // Started in the second the flip rounds up to: it may have resolved
    // the old link.
    w.go_started_at(3, flipped);
    let l = w.prune(false, &never).unwrap();
    assert_eq!(outcome(&l), "refused");
    assert_eq!(l.before_flip.len(), 1);
    assert!(
        l.lines()
            .last()
            .unwrap()
            .contains("go (3) started before ~/dev-cache last moved")
    );
    assert!(w.untouched());
    w.sys.table.borrow_mut().retain(|p| p.pid != 3);
    w.go_started_at(4, flipped + 1);
    let asked = Cell::new(0);
    let l = w.prune(false, &answering(true, &asked)).unwrap();
    assert!(l.complete(), "{l:?}");
}

#[test]
fn what_starts_while_the_person_reads_the_list_is_looked_for_again() {
    let w = World::new();
    let ask = |_: &[Size]| {
        w.go_started_at(3, 1);
        Ok(true)
    };
    let l = w.prune(false, &ask).unwrap();
    assert_eq!(outcome(&l), "refused");
    assert!(w.untouched());
}

#[test]
fn it_runs_only_while_the_link_points_to_the_volume() {
    let w = World::new();
    let e = prune(&w.ctx(), &w.state, &|| Volume::Absent, false, &never).unwrap_err();
    assert!(e.message().starts_with("not pruned: "), "{e}");
    switch::flip(&w.ctx(), &w.paths.local_target()).unwrap();
    let e = w.prune(true, &never).unwrap_err();
    assert!(
        e.message().contains("`dev-cache switch --force` moves it"),
        "{e}"
    );
    assert!(w.untouched());
}

#[test]
fn a_local_folder_that_is_a_link_is_not_followed() {
    let w = World::new();
    let local = w.paths.local_target();
    fs::rename(&local, w.dir.path().join("moved")).unwrap();
    symlink(w.dir.path().join("moved"), &local).unwrap();
    let e = w.prune(false, &never).unwrap_err();
    assert!(e.message().contains("is not a folder"), "{e}");
}

#[test]
fn a_volume_gone_while_the_person_reads_the_list_deletes_nothing() {
    let w = World::new();
    let looks = Cell::new(0);
    let probe = || {
        looks.set(looks.get() + 1);
        if looks.get() == 1 {
            w.ready()
        } else {
            Volume::Absent
        }
    };
    let asked = Cell::new(0);
    let e = prune(&w.ctx(), &w.state, &probe, false, &answering(true, &asked)).unwrap_err();
    assert_eq!((asked.get(), looks.get()), (1, 2));
    assert!(e.message().starts_with("not pruned"), "{e}");
    assert!(w.untouched());
}

#[test]
fn a_tool_folder_swapped_for_a_link_while_asked_is_not_followed() {
    let w = World::new();
    let local = w.paths.local_target();
    let swap = |_: &[Size]| {
        fs::rename(local.join("go-build"), w.dir.path().join("moved")).unwrap();
        symlink(w.outside(), local.join("go-build")).unwrap();
        Ok(true)
    };
    let l = w.prune(false, &swap).unwrap();
    assert!(
        w.outside().join("keep").exists(),
        "the link is not followed"
    );
    assert!(
        fs::symlink_metadata(local.join("go-build"))
            .unwrap()
            .is_symlink()
    );
    assert!(l.sizes.iter().all(|s| s.tool != "go-build"), "{l:?}");
    assert!(
        l.skipped
            .iter()
            .any(|x| x.contains("go-build: a link or a file, not followed")),
        "{l:?}"
    );
    assert_eq!(
        fs::read_dir(local.join("cargo-build")).unwrap().count(),
        0,
        "the others are emptied"
    );
}

#[test]
fn a_tool_folder_that_appears_while_asked_is_left_alone() {
    let w = World::new();
    let local = w.paths.local_target();
    let add = |_: &[Size]| {
        fs::create_dir_all(local.join("go-mod/x")).unwrap();
        Ok(true)
    };
    let l = w.prune(false, &add).unwrap();
    assert!(local.join("go-mod/x").exists());
    assert!(
        l.skipped
            .iter()
            .any(|x| x.contains("go-mod: not on the list agreed to")),
        "{l:?}"
    );
}

#[test]
fn it_asks_before_it_takes_the_lock_and_looks_again_under_it() {
    let w = World::new();
    let held = || lock::acquire(&w.paths, &w.sys, Duration::ZERO).is_err();
    let looks = Cell::new(0);
    let probe = || {
        looks.set(looks.get() + 1);
        assert_eq!(held(), looks.get() == 2, "look {}", looks.get());
        w.ready()
    };
    let ask = |_: &[Size]| {
        assert!(!held(), "a question left open holds up no switch");
        Ok(true)
    };
    let l = prune(&w.ctx(), &w.state, &probe, false, &ask).unwrap();
    assert_eq!(looks.get(), 2);
    assert_eq!(outcome(&l), "pruned");
    assert!(!held(), "released at the end");
}

#[test]
fn an_install_of_uv_started_before_the_flip_refuses_it() {
    let mut w = World::new();
    w.state.tools.insert(
        "uv".into(),
        ToolRecord {
            status: Status::Enabled,
            var: String::new(),
            previous: Previous::GoEnv { value: None },
            enabled_at: None,
        },
    );
    w.sys.table.borrow_mut().push(ProcInfo {
        pid: 5,
        ppid: 1,
        uid: 501,
        started_at: w.flipped() - 1,
        path: "/Users/me/.local/bin/uv".into(),
    });
    let l = w.prune(false, &never).unwrap();
    assert_eq!(outcome(&l), "refused");
    assert_eq!(l.before_flip[0].name, "uv");
    assert!(w.untouched());
}

/// Once the watcher took the process over (the volume stopped answering,
/// and the link points to the local folder again), nothing more is deleted:
/// the deleting thread waits for the end of the process.
#[test]
fn once_taken_over_nothing_more_is_deleted() {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let w = World::new();
        tx.send(Some((w.dir.path().to_path_buf(), w.paths.local_target())))
            .unwrap();
        let looks = Cell::new(0);
        // The second look, under the lock: the watcher takes over then.
        let probe = || {
            looks.set(looks.get() + 1);
            if looks.get() == 2 {
                let mount = w.mount();
                let taken = std::thread::spawn(move || watch::WATCH.take_over(&mount));
                assert!(taken.join().unwrap());
            }
            w.ready()
        };
        let yes = |_: &[Size]| Ok(true);
        let _ = prune(&w.ctx(), &w.state, &probe, false, &yes);
        tx.send(None).unwrap();
    });
    let (dir, local) = rx.recv().unwrap().unwrap();
    assert_eq!(
        rx.recv_timeout(Duration::from_millis(500)),
        Err(std::sync::mpsc::RecvTimeoutError::Timeout),
        "it waits for the end of the process"
    );
    assert!(local.join("go-build/00/a").exists());
    assert!(local.join("cargo-build/ab/cdef/lib.rlib").exists());
    // The waiting thread never drops its world.
    let _ = fs::remove_dir_all(dir);
}
