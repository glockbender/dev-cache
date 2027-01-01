use std::cell::{Cell, RefCell};
use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::time::{Duration, UNIX_EPOCH};

use super::*;
use crate::fs::{Fs, RealFs};
use crate::state::{Previous, Status, ToolRecord};
use crate::sys::ProcInfo;
use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

/// Asks whether to delete what the listed folders hold.
type Ask<'a> = &'a dyn Fn(&[Size]) -> Result<bool>;

/// The whole of a prune of the local folder: what [`super::super::all`] does
/// for it.
fn prune(
    ctx: &Ctx<'_>,
    state: &State,
    probe: &dyn Fn() -> Volume,
    dry_run: bool,
    ask: Ask<'_>,
) -> Result<Cleared> {
    let on = on_volume(ctx, &probe())?;
    let mut local = measured(ctx, state, dry_run)?;
    if local.refused() || dry_run {
        return Ok(local);
    }
    if !ask(&local.sizes)? {
        local.declined = true;
        return Ok(local);
    }
    let agreed: Vec<&str> = local.sizes.iter().map(|s| s.tool).collect();
    agreed_to(ctx, state, probe, &on, &agreed)
}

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
        self.ctx_with(&RealFs)
    }
    fn ctx_with<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
        Ctx {
            paths: self.paths.clone(),
            fs,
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
    fn prune(&self, dry_run: bool, ask: Ask<'_>) -> Result<Cleared> {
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

/// The real file system, recording each change with the guarded section it
/// ran in (0 for none), and calling `after` once each change or look at a
/// path is done.
struct Recording<'a> {
    changes: RefCell<Vec<(&'static str, PathBuf, usize)>>,
    after: Box<After<'a>>,
}

/// What [`Recording`] calls after each change or look: its kind and path.
type After<'a> = dyn Fn(&'static str, &Path) + 'a;

impl<'a> Recording<'a> {
    fn new(after: impl Fn(&'static str, &Path) + 'a) -> Self {
        Self {
            changes: RefCell::default(),
            after: Box::new(after),
        }
    }
    fn note<T>(&self, what: &'static str, path: &Path, done: T) -> T {
        if what != "look" {
            let section = watch::SECTION.with(Cell::get);
            self.changes
                .borrow_mut()
                .push((what, path.to_path_buf(), section));
        }
        (self.after)(what, path);
        done
    }
    fn paths(&self, what: &str) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = self
            .changes
            .borrow()
            .iter()
            .filter(|c| c.0 == what)
            .map(|c| c.1.clone())
            .collect();
        paths.sort();
        paths
    }
}

impl Fs for Recording<'_> {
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
        self.note("file", path, RealFs.remove_file(path))
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        self.note("tree", path, RealFs.remove_dir_all(path))
    }
    fn remove_dir(&self, path: &Path) -> io::Result<()> {
        self.note("dir", path, RealFs.remove_dir(path))
    }
    fn make_writable(&self, path: &Path) -> io::Result<()> {
        self.note("writable", path, RealFs.make_writable(path))
    }
    fn symlink_metadata(&self, path: &Path) -> io::Result<fs::Metadata> {
        self.note("look", path, RealFs.symlink_metadata(path))
    }
}

/// Swaps the folder `dir` for a link to `to`, keeping it aside.
fn swap_for_link(dir: &Path, to: &Path) {
    let mut aside = dir.as_os_str().to_owned();
    aside.push(".aside");
    fs::rename(dir, aside).unwrap();
    symlink(to, dir).unwrap();
}

/// A folder of `tree`'s files, relative paths each, under `root`.
fn lay_out(root: &Path, tree: &[&str]) {
    for file in tree {
        let path = root.join(file);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, "x").unwrap();
    }
}

fn outcome(l: &Cleared) -> String {
    l.to_json()
        .get("outcome")
        .and_then(Json::as_str)
        .unwrap()
        .to_owned()
}

#[test]
fn go_work_folders_go_one_package_at_a_time_and_their_folder_stays() {
    let w = World::new();
    let tmp = w.paths.local_target().join("go-tmp");
    for package in ["b001", "b002"] {
        fs::create_dir_all(tmp.join("go-build1").join(package).join("exe")).unwrap();
    }
    let seen = Recording::new(|_, _| {});
    let ctx = w.ctx_with(&seen);
    let l = prune(&ctx, &w.state, &|| w.ready(), false, &|_| Ok(true)).unwrap();
    assert!(l.complete(), "{l:?}");
    let removed = seen.paths("tree");
    let packages = ["b001", "b002"].map(|p| tmp.join("go-build1").join(p));
    assert!(packages.iter().all(|p| removed.contains(p)), "{removed:?}");
    assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0);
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
    for (id, name) in [("uv", "uv"), ("uv-isolated", "uv"), ("uv-isolated", "uvx")] {
        let mut w = World::new();
        w.state.tools.insert(
            id.into(),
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
            path: format!("/Users/me/.local/bin/{name}"),
        });
        let l = w.prune(false, &|_| Ok(false)).unwrap();
        assert_eq!(outcome(&l), "refused");
        assert_eq!(l.before_flip[0].name, name);
        assert!(w.untouched());
    }
}

/// Once the watcher took the process over (the volume stopped answering,
/// and the link points to the local folder again), nothing more is deleted:
/// the deleting thread waits for the end of the process.
/// Set in the child process `once_taken_over_nothing_more_is_deleted`
/// starts.
const CHILD: &str = "DEV_CACHE_TEST_TAKEN_OVER";

#[test]
fn once_taken_over_nothing_more_is_deleted() {
    // A takeover parks every thread of its process that enters a guarded
    // section after it, and plain `cargo test` runs tests as threads of one
    // process: it happens in a child, which ends with the test.
    let child = "prune::local::tests::taken_over_in_a_child";
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args([child, "--exact", "--include-ignored", "--nocapture"])
        .env(CHILD, "1")
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success() && text.contains("1 passed"), "{text}");
}

#[test]
#[ignore = "runs in a child process of once_taken_over_nothing_more_is_deleted"]
fn taken_over_in_a_child() {
    if std::env::var_os(CHILD).is_none() {
        return;
    }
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

#[test]
fn each_unit_goes_in_a_guarded_step_of_its_own() {
    let w = World::new();
    let local = w.paths.local_target();
    let build = "cargo-build/ab/cdef/debug";
    let module = "go-mod/example.com/m@v1.0.0";
    lay_out(
        &local,
        &[
            "go-build/00/b",
            &format!("{build}/deps/x.rlib"),
            &format!("{build}/deps/y.rlib"),
            &format!("{build}/incremental/m-1/s-1/q.bin"),
            // Built with --target: a level deeper.
            "cargo-build/ab/cdef/aarch64-apple-darwin/debug/deps/z.rlib",
            &format!("{module}/go.mod"),
            &format!("{module}/sub/f.go"),
            "go-mod/cache/download/example.com/m/@v/v1.0.0.zip",
            "go-mod/cache/download/example.com/n/@v/v1.0.0.zip",
            // A module path of five parts: its downloads are eight levels down.
            "go-mod/cache/download/github.com/aws/sdk/service/s3/@v/v1.0.0.zip",
            // Three levels down for the other tools.
            "huggingface/models--a--b/blobs/x",
            "huggingface/models--a--b/snapshots/r/f",
        ],
    );
    // Go leaves an extracted module read-only.
    for dir in [format!("{module}/sub"), module.to_owned()] {
        fs::set_permissions(local.join(dir), fs::Permissions::from_mode(0o555)).unwrap();
    }
    let rec = Recording::new(|_, _| {});
    let yes = |_: &[Size]| Ok(true);
    let done = prune(&w.ctx_with(&rec), &w.state, &|| w.ready(), false, &yes).unwrap();
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    let changes = rec.changes.borrow().clone();
    // Each change ran in a guarded section, one of its own.
    assert!(changes.iter().all(|c| c.2 > 0), "{changes:?}");
    let mut sections: Vec<usize> = changes.iter().map(|c| c.2).collect();
    sections.dedup();
    assert_eq!(sections.len(), changes.len(), "{changes:?}");
    // Removed whole: one cached thing each, never what holds several.
    assert_eq!(
        rec.paths("tree"),
        [
            &format!("{build}/incremental/m-1/s-1"),
            "go-mod/cache/download/example.com/m/@v",
            "go-mod/cache/download/example.com/n/@v",
            "go-mod/cache/download/github.com/aws/sdk/service/s3/@v",
            module,
            "huggingface/models--a--b/snapshots/r",
        ]
        .map(|p| local.join(p))
    );
    let files = rec.paths("file");
    for file in [
        "go-build/00/a",
        "go-build/00/b",
        "go-build/out",
        "huggingface/models--a--b/blobs/x",
    ] {
        assert!(files.contains(&local.join(file)), "{file}: {files:?}");
    }
    for file in [
        format!("{build}/deps/x.rlib"),
        "cargo-build/ab/cdef/aarch64-apple-darwin/debug/deps/z.rlib".to_owned(),
    ] {
        assert!(files.contains(&local.join(&file)), "{file}: {files:?}");
    }
    assert!(fs::read_dir(local.join("go-mod")).unwrap().next().is_none());
    assert!(w.outside().join("keep").exists());
}

#[test]
fn swiftpm_folders_go_a_module_at_a_time_and_a_recorded_one_comes_back_empty() {
    let mut w = World::new();
    w.state.tools.insert(
        crate::swiftpm::TOOL.into(),
        ToolRecord {
            status: Status::Enabled,
            var: crate::swiftpm::LINKED.into(),
            previous: Previous::Links,
            enabled_at: None,
        },
    );
    let package = w.dir.path().join("pkg");
    crate::swiftpm::Registry {
        repos: Vec::new(),
        packages: vec![package.clone()],
        ..Default::default()
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    let local = w.paths.local_target();
    let recorded = format!("swiftpm/{}", crate::swiftpm::folder_name(&package));
    // As Swift Build 6.4.2 lays out one module's intermediates.
    let module = format!("{recorded}/out/Intermediates.noindex/P.build/debug/T.build");
    let other = "swiftpm/0123456789abcdef";
    let other_module = format!("{other}/out/Intermediates.noindex/Q.build/release/U.build");
    lay_out(
        &local,
        &[
            &format!("{module}/a.o"),
            &format!("{module}/sub/b.o"),
            &format!("{recorded}/debug.yaml"),
            &format!("{recorded}/out/Products/debug/T"),
            &format!("{other_module}/c.o"),
        ],
    );
    let rec = Recording::new(|_, _| {});
    let yes = |_: &[Size]| Ok(true);
    let done = prune(&w.ctx_with(&rec), &w.state, &|| w.ready(), false, &yes).unwrap();
    assert!(done.failed.is_empty(), "{:?}", done.failed);
    // A module goes whole; nothing in it goes one by one.
    let mut modules = vec![local.join(&module), local.join(&other_module)];
    modules.sort();
    assert_eq!(rec.paths("tree"), modules);
    let files = rec.paths("file");
    for file in [
        format!("{recorded}/debug.yaml"),
        format!("{recorded}/out/Products/debug/T"),
    ] {
        assert!(files.contains(&local.join(&file)), "{file}: {files:?}");
    }
    assert!(!files.iter().any(|f| f.starts_with(local.join(&module))));
    // The recorded package's folder is made again, empty, so that its link
    // leads somewhere after a flip back; one of no package's stays gone.
    assert!(local.join(&recorded).is_dir());
    assert_eq!(fs::read_dir(local.join(&recorded)).unwrap().count(), 0);
    assert!(!local.join(other).exists());
}

#[test]
fn a_folder_swapped_for_a_link_while_emptied_leads_nowhere_outside() {
    let w = World::new();
    let local = w.paths.local_target();
    let cache = local.join("go-mod/cache");
    lay_out(
        &local,
        &["go-mod/cache/download/example.com/m/@v/v1.0.0.zip"],
    );
    let elsewhere = w.dir.path().join("elsewhere");
    lay_out(&elsewhere, &["download/example.com/m/@v/v1.0.0.zip"]);
    // Swapped once the folder is listed and made writable.
    let rec = Recording::new(|what, path| {
        if what == "writable" && path == cache {
            swap_for_link(&cache, &elsewhere);
        }
    });
    let yes = |_: &[Size]| Ok(true);
    let done = prune(&w.ctx_with(&rec), &w.state, &|| w.ready(), false, &yes).unwrap();
    assert!(
        elsewhere
            .join("download/example.com/m/@v/v1.0.0.zip")
            .exists()
    );
    assert_eq!(
        done.failed,
        [(
            cache.join("download"),
            "a link or a file, not followed".to_owned()
        )]
    );
}

#[test]
fn a_folder_swapped_for_another_while_emptied_is_left_alone() {
    let w = World::new();
    let local = w.paths.local_target();
    let cache = local.join("go-mod/cache");
    lay_out(&local, &["go-mod/cache/download/a.zip"]);
    // Swapped, once listed and made writable, for a folder of the same
    // shape: what it holds was never listed.
    let rec = Recording::new(|what, path| {
        if what == "writable" && path == cache {
            swap_for_link(&cache, Path::new("unused"));
            fs::remove_file(&cache).unwrap();
            lay_out(&cache, &["download/new.zip"]);
        }
    });
    let yes = |_: &[Size]| Ok(true);
    let done = prune(&w.ctx_with(&rec), &w.state, &|| w.ready(), false, &yes).unwrap();
    assert!(cache.join("download/new.zip").exists());
    assert_eq!(done.failed.len(), 1, "{:?}", done.failed);
    assert_eq!(done.failed[0].0, cache.join("download"));
    assert!(
        done.failed[0].1.contains("changed while it was emptied"),
        "{:?}",
        done.failed
    );
}

#[test]
fn a_folder_swapped_for_a_link_just_before_it_is_listed_is_not_followed() {
    let w = World::new();
    let local = w.paths.local_target();
    let cache = local.join("go-mod/cache");
    lay_out(&local, &["go-mod/cache/download/a.zip"]);
    let elsewhere = w.dir.path().join("elsewhere");
    lay_out(&elsewhere, &["download/a.zip"]);
    // Swapped right after the walk looked at it, before it is listed.
    let armed = Cell::new(false);
    let rec = Recording::new(|what, path| {
        if what == "writable" && path == local.join("go-mod") {
            armed.set(true);
        } else if what == "look" && path == cache && armed.replace(false) {
            swap_for_link(&cache, &elsewhere);
        }
    });
    let yes = |_: &[Size]| Ok(true);
    let done = prune(&w.ctx_with(&rec), &w.state, &|| w.ready(), false, &yes).unwrap();
    assert!(elsewhere.join("download/a.zip").exists());
    assert_eq!(
        done.failed,
        [(cache.clone(), "a link or a file, not followed".to_owned())]
    );
}

#[test]
fn a_local_folder_swapped_for_a_link_while_asked_is_not_followed() {
    let w = World::new();
    let local = w.paths.local_target();
    let elsewhere = w.dir.path().join("elsewhere");
    lay_out(&elsewhere, &["go-build/00/z"]);
    let ask = |_: &[Size]| {
        swap_for_link(&local, &elsewhere);
        Ok(true)
    };
    let err = w.prune(false, &ask).unwrap_err();
    assert!(err.message().contains("is not a folder"), "{err}");
    assert!(elsewhere.join("go-build/00/z").exists());
}

/// Keeps each version of Agent Watch's state file as it is written, and,
/// with `sys`, cancels once it removed its first file.
struct Watched<'a> {
    file: PathBuf,
    seen: &'a RefCell<Vec<Json>>,
    sys: Option<&'a FakeSys>,
}

impl Watched<'_> {
    fn removed(&self) {
        if let Some(sys) = self.sys
            && sys.cancel_from.get().is_none()
        {
            sys.cancel_from.set(Some(sys.cancel_looks.get() + 1));
        }
    }
}

impl Fs for Watched<'_> {
    fn create_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> io::Result<()> {
        if path == self.file {
            let text = String::from_utf8_lossy(data);
            self.seen.borrow_mut().push(Json::parse(&text).unwrap());
        }
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_file(path)?;
        self.removed();
        Ok(())
    }
    fn remove_dir_all(&self, path: &Path) -> io::Result<()> {
        RealFs.remove_dir_all(path)?;
        self.removed();
        Ok(())
    }
}

/// The `last_action` of each version written.
fn actions(seen: &RefCell<Vec<Json>>) -> Vec<Json> {
    seen.borrow()
        .iter()
        .map(|doc| doc.get("last_action").unwrap().clone())
        .collect()
}

#[test]
fn agent_watch_records_a_prune_whoever_runs_it_at_its_start_and_end() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    let seen = RefCell::new(Vec::new());
    let fs = Watched {
        file: w.paths.adapter_state_file(),
        seen: &seen,
        sys: None,
    };
    let ctx = w.ctx_with(&fs);
    // Neither a dry run nor a no is an action.
    for (dry_run, answer) in [(true, true), (false, false)] {
        let asked = Cell::new(0);
        prune(
            &ctx,
            &w.state,
            &|| w.ready(),
            dry_run,
            &answering(answer, &asked),
        )
        .unwrap();
    }
    assert!(seen.borrow().is_empty(), "{:?}", seen.borrow());
    let asked = Cell::new(0);
    let l = prune(
        &ctx,
        &w.state,
        &|| w.ready(),
        false,
        &answering(true, &asked),
    )
    .unwrap();
    assert!(l.complete(), "{l:?}");
    let written = actions(&seen);
    assert_eq!(written.len(), 2, "{written:?}");
    assert_eq!(written[0].get("id").and_then(Json::as_str), Some(ACTION));
    assert_eq!(written[0].get("ended_at"), None);
    let end = &written[1];
    assert_eq!(end.get("outcome").and_then(Json::as_str), Some("done"));
    assert_eq!(end.get("started_at"), written[0].get("started_at"));
    let text = end.get("text").and_then(Json::as_str).unwrap();
    assert!(text.ends_with("the tool folders stay"), "{text}");
    // What starts while the person reads the list ends it refused.
    let starting = |_: &[Size]| -> Result<bool> {
        w.go_started_at(9, w.flipped() - 1);
        Ok(true)
    };
    prune(&ctx, &w.state, &|| w.ready(), false, &starting).unwrap();
    let written = actions(&seen);
    let end = written.last().unwrap();
    assert_eq!(end.get("outcome").and_then(Json::as_str), Some("refused"));
}

#[test]
fn a_cancel_keeps_what_was_deleted_and_removes_nothing_after_it() {
    let w = World::new();
    w.state.save(&RealFs, &w.paths).unwrap();
    let local = w.paths.local_target();
    // A second file beside each tool's first: one unit is left in each.
    fs::write(local.join("cargo-build/ab/cdef/lib2.rlib"), "x").unwrap();
    fs::write(local.join("go-build/00/b"), "x").unwrap();
    let seen = RefCell::new(Vec::new());
    let fs = Watched {
        file: w.paths.adapter_state_file(),
        seen: &seen,
        sys: Some(&w.sys),
    };
    let ctx = w.ctx_with(&fs);
    let l = locked(&ctx, &w.state, &["go-build", "cargo-build"]).unwrap();
    assert!(l.cancelled, "{l:?}");
    assert!(!l.complete());
    assert_eq!(outcome(&l), "cancelled");
    // Cargo's folder comes first: its first file went, and only that.
    assert!(!local.join("cargo-build/ab/cdef/lib.rlib").exists());
    assert!(local.join("cargo-build/ab/cdef/lib2.rlib").exists());
    assert!(local.join("go-build/00/a").exists());
    assert!(local.join("go-build/00/b").exists());
    // Folders it stopped in are not removed, and are no failure.
    assert!(l.failed.is_empty(), "{:?}", l.failed);
    // What was freed is not measured once cancelled.
    assert!(l.sizes.iter().all(|s| s.freed.is_none()), "{:?}", l.sizes);
    let lines = l.lines();
    assert_eq!(
        lines.last().map(String::as_str),
        Some(
            format!(
                "cancelled: 0 B freed in {}; what was not deleted stays",
                local.display()
            )
            .as_str()
        ),
        "{lines:?}"
    );
    let end = actions(&seen).pop().unwrap();
    assert_eq!(end.get("outcome").and_then(Json::as_str), Some("cancelled"));
}

#[test]
fn a_cancel_during_the_size_walk_reads_no_more_folders_and_deletes_nothing() {
    let w = World::new();
    w.sys.cancel_from.set(Some(1));
    let l = locked(&w.ctx(), &w.state, &["go-build", "cargo-build"]).unwrap();
    assert!(l.cancelled, "{l:?}");
    assert!(w.untouched());
    // Only the tool folders themselves were looked at.
    let cargo = l.sizes.iter().find(|s| s.tool == "cargo-build").unwrap();
    assert!(cargo.bytes < 50_000, "{cargo:?}");
    // No `lsof` to wait for.
    assert_eq!(w.sys.lsof_runs.get(), 0);
    assert!(
        !l.lines().iter().any(|x| x.starts_with("cargo-build")),
        "{:?}",
        l.lines()
    );
}

#[test]
fn a_cancel_during_the_look_for_a_vm_keeps_the_part_not_read_to_its_end() {
    let w = World::new();
    // Below what is removed whole, and there only since the survey.
    let vm = w.paths.local_target().join("go-build/00/unit/vm");
    let disk = vm.join("disk.img");
    let to = disk.clone();
    let hook = move |_: &FakeSys| {
        fs::create_dir_all(to.parent().unwrap()).unwrap();
        fs::write(&to, "x").unwrap();
    };
    *w.sys.on_lsof.borrow_mut() = Some(crate::testutil::OnSleep(Box::new(hook)));
    let fs = Recording::new(|what, path| {
        if what == "look" && path == vm {
            w.sys.cancel_from.set(Some(w.sys.cancel_looks.get() + 1));
        }
    });
    let l = locked(&w.ctx_with(&fs), &w.state, &["go-build", "cargo-build"]).unwrap();
    assert!(w.sys.cancel_from.get().is_some(), "looked into the part");
    assert!(l.cancelled && l.failed.is_empty(), "{l:?}");
    assert!(disk.exists());
}
