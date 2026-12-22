use super::*;
use crate::fs::RealFs;
use crate::prune::{Prune, prune_swiftpm};
use crate::state::{Previous, ToolRecord};
use crate::testutil::{FailFs, FakeSys, Steps, TempDir, test_paths};
use std::fs::{self, File, FileTimes};
use std::process::Command as Process;
use std::time::{Duration, SystemTime};

struct World {
    dir: TempDir,
    sys: FakeSys,
    paths: Paths,
}

impl World {
    /// Set up, with `~/dev-cache` pointing at the local folder.
    fn new() -> Self {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        sys.now.set(SystemTime::now());
        fs::create_dir_all(paths.local_target()).unwrap();
        std::os::unix::fs::symlink(paths.local_target(), paths.link()).unwrap();
        Self { dir, sys, paths }
    }
    fn ctx_with<'a>(&'a self, fs: &'a dyn Fs) -> Ctx<'a> {
        Ctx {
            paths: self.paths.clone(),
            fs,
            sys: &self.sys,
            exe: PathBuf::from("/x"),
        }
    }
    fn ctx(&self) -> Ctx<'_> {
        self.ctx_with(&RealFs)
    }
    fn package(&self, name: &str) -> PathBuf {
        let p = self.dir.path().join(name);
        fs::create_dir_all(&p).unwrap();
        fs::write(p.join("Package.swift"), "// swift-tools-version:5.9\n").unwrap();
        p
    }
    fn folder(&self, package: &Path) -> PathBuf {
        self.paths
            .local_target()
            .join(TOOL)
            .join(folder_name(package))
    }
    fn registry(&self) -> Registry {
        Registry::load(&RealFs, &self.paths).unwrap()
    }
}

fn state(on: bool) -> State {
    let mut s = State::new("devcache".into());
    s.tools.insert(
        TOOL.into(),
        ToolRecord {
            status: if on {
                Status::Enabled
            } else {
                Status::Applying
            },
            var: LINKED.into(),
            previous: Previous::Links,
            enabled_at: None,
        },
    );
    s
}

/// git for the test's own repositories. A git hook (the pre-push gate runs
/// these tests) sets `GIT_DIR` and its kin to the repository being pushed:
/// left in, `git init` here reinitialises that repository, and once made
/// it bare.
fn git_process() -> Process {
    let mut p = Process::new("git");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
        "GIT_PREFIX",
    ] {
        p.env_remove(key);
    }
    p
}

fn git(dir: &Path, args: &[&str]) {
    let out = git_process()
        .args([
            "-c",
            "user.name=t",
            "-c",
            "user.email=t@example.com",
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
            "-C",
        ])
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
}

/// A repository holding a package, with one commit and `.build/` ignored
/// as Agent Watch ignores it.
fn repo(w: &World, name: &str) -> PathBuf {
    let repo = w.package(name);
    fs::write(repo.join(".gitignore"), ".build/\n").unwrap();
    git(&repo, &["init", "-q", "-b", "main"]);
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "init"]);
    repo
}

fn untracked(dir: &Path) -> String {
    let out = git_process()
        .arg("-C")
        .arg(dir)
        .args(["status", "--porcelain", "--untracked-files=all"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn folder_names_are_stable_and_recognised() {
    // FNV-1a, 64 bits: the same on every Rust release.
    assert_eq!(folder_name(Path::new("/Users/a/pkg")), "b02206e03f187ef3");
    assert_ne!(
        folder_name(Path::new("/Users/a/pkg")),
        folder_name(Path::new("/Users/a/pkh"))
    );
    assert!(is_folder_name("b02206e03f187ef3"));
    assert!(!is_folder_name("B02206E03F187EF3"));
    assert!(!is_folder_name("b02206e03f187ef"));
    assert!(!is_folder_name("ab"));
}

#[test]
fn worktree_lists_leave_out_bare_and_prunable_entries() {
    let text = "worktree /r\nHEAD 1\nbranch refs/heads/main\n\n\
                worktree /r/.claude/worktrees/a\nHEAD 2\ndetached\nlocked\n\n\
                worktree /gone\nHEAD 3\nprunable gitdir file points to non-existent location\n\n\
                worktree /bare.git\nbare\n";
    assert_eq!(
        parse_worktrees(text),
        vec![PathBuf::from("/r"), PathBuf::from("/r/.claude/worktrees/a")]
    );
}

#[test]
fn a_missing_build_folder_becomes_the_link_and_its_folder_exists() {
    let w = World::new();
    let pkg = w.package("p");
    assert_eq!(link_one(&w.ctx(), &pkg).unwrap(), Outcome::Linked);
    let build = pkg.join(LINKED);
    assert_eq!(fs::read_link(&build).unwrap(), link_value(&w.paths, &pkg));
    assert!(w.folder(&pkg).is_dir());
    // Followed through ~/dev-cache, it is that folder.
    assert!(fs::metadata(&build).unwrap().is_dir());
    assert_eq!(link_one(&w.ctx(), &pkg).unwrap(), Outcome::Already);
    assert_eq!(look(&w.ctx(), &pkg).unwrap(), Found::Linked);
}

#[test]
fn an_empty_build_folder_is_replaced() {
    let w = World::new();
    let pkg = w.package("p");
    fs::create_dir(pkg.join(LINKED)).unwrap();
    assert_eq!(look(&w.ctx(), &pkg).unwrap(), Found::Free);
    assert_eq!(link_one(&w.ctx(), &pkg).unwrap(), Outcome::Linked);
    assert!(fs::symlink_metadata(pkg.join(LINKED)).unwrap().is_symlink());
}

#[test]
fn a_build_folder_with_files_another_link_or_a_file_is_left_alone() {
    let w = World::new();
    let held = w.package("held");
    fs::create_dir_all(pkg_build(&held).join("debug")).unwrap();
    fs::write(pkg_build(&held).join("build.db"), "x").unwrap();
    assert_eq!(
        link_one(&w.ctx(), &held).unwrap(),
        Outcome::Left(HOLDS_A_BUILD.to_owned())
    );
    assert!(pkg_build(&held).join("build.db").is_file());
    // No folder is made for a package that is not linked.
    assert!(!w.folder(&held).exists());

    let other = w.package("other");
    std::os::unix::fs::symlink("/elsewhere", pkg_build(&other)).unwrap();
    assert!(
        matches!(link_one(&w.ctx(), &other).unwrap(), Outcome::Left(why) if why.contains("/elsewhere"))
    );
    assert_eq!(
        fs::read_link(pkg_build(&other)).unwrap(),
        PathBuf::from("/elsewhere")
    );

    let file = w.package("file");
    fs::write(pkg_build(&file), "x").unwrap();
    assert!(matches!(
        link_one(&w.ctx(), &file).unwrap(),
        Outcome::Left(_)
    ));
    assert_eq!(fs::read_to_string(pkg_build(&file)).unwrap(), "x");
}

fn pkg_build(pkg: &Path) -> PathBuf {
    pkg.join(LINKED)
}

#[test]
fn a_link_that_fails_leaves_no_build_entry_and_a_rerun_links() {
    let w = World::new();
    let pkg = w.package("p");
    fs::create_dir(pkg_build(&pkg)).unwrap();
    // Steps: mkdir local, mkdir current, symlink.
    for n in 0..3 {
        let steps = Steps::failing_at(n);
        let failing = FailFs(steps);
        assert!(link_one(&w.ctx_with(&failing), &pkg).is_err(), "step {n}");
        let meta = fs::symlink_metadata(pkg_build(&pkg));
        // Never a link that leads nowhere.
        if let Ok(m) = &meta
            && m.is_symlink()
        {
            assert!(fs::metadata(pkg_build(&pkg)).is_ok(), "step {n}");
        }
        assert_eq!(
            link_one(&w.ctx(), &pkg).unwrap(),
            Outcome::Linked,
            "step {n}"
        );
        fs::remove_file(pkg_build(&pkg)).unwrap();
    }
}

#[test]
fn folders_of_recorded_packages_are_made_in_any_target() {
    let w = World::new();
    let target = w.dir.path().join("vol/dev-cache");
    let a = w.package("a");
    let reg = Registry {
        repos: Vec::new(),
        packages: vec![a.clone()],
    };
    reg.save(&RealFs, &w.paths).unwrap();
    ensure_folders(&w.ctx(), &target, &state(true)).unwrap();
    assert!(target.join(TOOL).join(folder_name(&a)).is_dir());
    // Not set up: nothing.
    let other = w.dir.path().join("other");
    ensure_folders(&w.ctx(), &other, &State::new("devcache".into())).unwrap();
    assert!(!other.exists());
    // A record that cannot be read holds up no switch.
    fs::write(w.paths.swiftpm_file(), "{").unwrap();
    ensure_folders(&w.ctx(), &other, &state(true)).unwrap();
}

#[test]
fn the_record_round_trips_and_an_empty_one_is_removed() {
    let w = World::new();
    assert_eq!(w.registry(), Registry::default());
    let reg = Registry {
        repos: vec![PathBuf::from("/r")],
        packages: vec![PathBuf::from("/r"), PathBuf::from("/w")],
    };
    reg.save(&RealFs, &w.paths).unwrap();
    assert_eq!(w.registry(), reg);
    Registry::default().save(&RealFs, &w.paths).unwrap();
    assert!(!w.paths.swiftpm_file().exists());
    fs::write(
        w.paths.swiftpm_file(),
        r#"{"version": 2, "repos": [], "packages": []}"#,
    )
    .unwrap();
    assert!(Registry::load(&RealFs, &w.paths).is_err());
}

#[test]
fn a_sweep_links_every_free_worktree_of_an_added_repository() {
    let w = World::new();
    let repo = repo(&w, "repo");
    let wt = w.dir.path().join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    let held = w.dir.path().join("held");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", held.to_str().unwrap()],
    );
    fs::create_dir_all(pkg_build(&held)).unwrap();
    fs::write(pkg_build(&held).join("build.db"), "x").unwrap();
    Registry {
        repos: vec![repo.clone()],
        packages: Vec::new(),
    }
    .save(&RealFs, &w.paths)
    .unwrap();

    // Not enabled yet: nothing.
    assert_eq!(sweep(&w.ctx(), &state(false)), Sweep::default());
    assert!(!pkg_build(&wt).exists());

    let done = sweep(&w.ctx(), &state(true));
    assert_eq!(done.linked, vec![repo.clone(), wt.clone()]);
    assert_eq!(done.left, vec![(held, HOLDS_A_BUILD.to_owned())]);
    assert!(done.failed.is_empty(), "{done:?}");
    assert_eq!(w.registry().packages, vec![repo.clone(), wt.clone()]);
    // Again: nothing new.
    let again = sweep(&w.ctx(), &state(true));
    assert!(again.linked.is_empty());

    // `swift package reset` removes the link; the next sweep puts it back.
    fs::remove_file(pkg_build(&wt)).unwrap();
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![wt.clone()]);

    let s = survey(&w.ctx()).unwrap();
    assert_eq!(s.linked, vec![repo.clone(), wt.clone()]);
    assert_eq!(s.left.len(), 1);
    // A folder missing where ~/dev-cache points.
    fs::remove_dir(w.folder(&wt)).unwrap();
    assert_eq!(survey(&w.ctx()).unwrap().dangling, vec![wt.clone()]);
    // A repository git cannot read is reported, the rest goes on.
    Registry {
        repos: vec![repo, w.dir.path().join("nothing")],
        packages: w.registry().packages,
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    let done = sweep(&w.ctx(), &state(true));
    assert_eq!(done.failed.len(), 1);
    assert!(w.folder(&wt).is_dir(), "the sweep makes a missing folder");
}

#[test]
fn the_link_is_kept_out_of_git_status_and_the_line_goes_with_it() {
    let w = World::new();
    let repo = repo(&w, "repo");
    let sub = repo.join("swift");
    fs::create_dir_all(&sub).unwrap();
    link_one(&w.ctx(), &repo).unwrap();
    link_one(&w.ctx(), &sub).unwrap();
    // `.build/` in .gitignore matches only a folder.
    assert!(untracked(&repo).contains(".build"));
    let file = exclude(&w.ctx(), &repo).unwrap().unwrap();
    assert!(file.ends_with(".git/info/exclude"));
    assert!(exclude(&w.ctx(), &sub).unwrap().is_some());
    assert_eq!(exclude(&w.ctx(), &repo).unwrap(), None, "added once");
    assert_eq!(untracked(&repo), "");
    let text = fs::read_to_string(&file).unwrap();
    assert!(
        text.contains(&format!("{EXCLUDE_MARK}\n/.build\n")),
        "{text}"
    );
    assert!(
        text.contains(&format!("{EXCLUDE_MARK}\n/swift/.build\n")),
        "{text}"
    );
    // Outside a repository: nothing to do.
    let lone = w.package("lone");
    assert_eq!(exclude(&w.ctx(), &lone).unwrap(), None);

    unexclude(&w.ctx(), &repo).unwrap();
    unexclude(&w.ctx(), &sub).unwrap();
    let after = fs::read_to_string(&file).unwrap();
    assert!(!after.contains(EXCLUDE_MARK), "{after}");
    // git's own comments stay.
    assert!(after.contains("# git ls-files"), "{after}");
}

#[test]
fn unlinking_all_removes_only_dev_caches_links_and_keeps_the_builds() {
    let w = World::new();
    let a = w.package("a");
    let b = w.package("b");
    link_one(&w.ctx(), &a).unwrap();
    fs::write(pkg_build(&a).join("build.db"), "x").unwrap();
    // b's link was replaced by a build folder since.
    fs::create_dir_all(pkg_build(&b)).unwrap();
    let gone = w.dir.path().join("gone");
    Registry {
        repos: vec![a.clone()],
        packages: vec![a.clone(), b.clone(), gone],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    assert_eq!(unlink_all(&w.ctx()).unwrap(), vec![a.clone()]);
    assert!(!pkg_build(&a).exists());
    assert!(pkg_build(&b).is_dir());
    assert!(w.folder(&a).join("build.db").is_file(), "data stays");
    assert!(!w.paths.swiftpm_file().exists());
    // Again: nothing to do.
    assert!(unlink_all(&w.ctx()).unwrap().is_empty());
}

#[test]
fn the_agent_watches_the_worktree_records_of_each_added_repository() {
    let w = World::new();
    assert!(watched(&RealFs, &w.paths).is_empty());
    Registry {
        repos: vec![PathBuf::from("/r")],
        packages: Vec::new(),
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    assert_eq!(
        watched(&RealFs, &w.paths),
        vec![PathBuf::from("/r/.git/worktrees")]
    );
}

/// Dates every file and folder under `dir`, and `dir`, `age` ago.
fn age(dir: &Path, age: Duration, now: SystemTime) {
    for entry in fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            self::age(&path, age, now);
        } else {
            File::open(&path)
                .unwrap()
                .set_times(FileTimes::new().set_modified(now - age))
                .unwrap();
        }
    }
    File::open(dir)
        .unwrap()
        .set_times(FileTimes::new().set_modified(now - age))
        .unwrap();
}

#[test]
fn prune_removes_folders_of_packages_gone_and_empties_idle_ones() {
    let w = World::new();
    let now = w.sys.now.get();
    let day = Duration::from_hours(24);
    let live_old = w.package("live-old");
    let live_new = w.package("live-new");
    let gone = w.dir.path().join("gone");
    let replaced = w.package("replaced");
    for p in [&live_old, &live_new, &replaced] {
        link_one(&w.ctx(), p).unwrap();
    }
    for (p, days) in [(&live_old, 40), (&live_new, 1), (&replaced, 1)] {
        fs::write(w.folder(p).join("build.db"), "0123456789").unwrap();
        age(&w.folder(p), day * days, now);
    }
    // The package was moved to the Trash; its folder is young.
    fs::create_dir_all(w.folder(&gone).join("out")).unwrap();
    fs::write(w.folder(&gone).join("out/x.o"), "x").unwrap();
    // A build folder took the link's place.
    fs::remove_file(pkg_build(&replaced)).unwrap();
    fs::create_dir(pkg_build(&replaced)).unwrap();
    fs::write(pkg_build(&replaced).join("build.db"), "x").unwrap();
    // Unrecorded and old: age alone decides.
    let stray = w.paths.local_target().join(TOOL).join("0123456789abcdef");
    fs::create_dir_all(&stray).unwrap();
    fs::write(stray.join("f"), "x").unwrap();
    age(&stray, day * 40, now);
    // Other names are never touched.
    let other = w.paths.local_target().join(TOOL).join("notes");
    fs::create_dir_all(&other).unwrap();
    age(&other, day * 400, now);
    Registry {
        repos: Vec::new(),
        packages: vec![
            live_old.clone(),
            live_new.clone(),
            gone.clone(),
            replaced.clone(),
        ],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    let roots = [w.paths.local_target().join(TOOL)];

    let mut dry = Prune::new(30, true);
    prune_swiftpm(&w.ctx(), &roots, &mut dry);
    assert_eq!(dry.removed.len(), 4, "{dry:?}");
    assert_eq!(w.registry().packages.len(), 4, "a dry run forgets nothing");
    assert!(w.folder(&gone).is_dir());

    let mut p = Prune::new(30, false);
    prune_swiftpm(&w.ctx(), &roots, &mut p);
    assert!(p.complete(), "{p:?}");
    let mut removed: Vec<(PathBuf, bool)> = p
        .removed
        .iter()
        .map(|f| (f.path.clone(), f.package_gone))
        .collect();
    removed.sort();
    let mut expected = vec![
        (w.folder(&live_old), false),
        (w.folder(&gone), true),
        (w.folder(&replaced), true),
        (stray.clone(), false),
    ];
    expected.sort();
    assert_eq!(removed, expected);
    assert_eq!(p.kept, 1);
    // Still linked: there again, empty, and the link leads to it.
    assert!(w.folder(&live_old).is_dir());
    assert_eq!(fs::read_dir(w.folder(&live_old)).unwrap().count(), 0);
    assert!(fs::metadata(pkg_build(&live_old)).is_ok());
    assert!(!w.folder(&gone).exists());
    assert!(!w.folder(&replaced).exists());
    assert!(!stray.exists());
    assert!(other.is_dir());
    assert!(w.folder(&live_new).join("build.db").is_file());
    assert_eq!(w.registry().packages, vec![live_old, live_new]);
    assert!(pkg_build(&replaced).join("build.db").is_file());
}

#[test]
fn prune_stops_while_a_swift_build_runs() {
    let w = World::new();
    let gone = w.dir.path().join("gone");
    fs::create_dir_all(w.folder(&gone)).unwrap();
    Registry {
        repos: Vec::new(),
        packages: vec![gone.clone()],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    w.sys.procs.borrow_mut().push(crate::sys::Proc {
        pid: 7,
        name: "swift-build".into(),
    });
    let mut p = Prune::new(30, false);
    prune_swiftpm(&w.ctx(), &[w.paths.local_target().join(TOOL)], &mut p);
    assert!(
        p.stopped
            .as_deref()
            .is_some_and(|s| s.contains("swift-build")),
        "{p:?}"
    );
    assert!(w.folder(&gone).is_dir());
}

/// The real file system, with a build that starts between a look at
/// `.build` and the step that replaces it.
struct Racing {
    /// Before `rmdir`: a file lands in the empty `.build`.
    fill: bool,
    /// Before `symlink`: `.build` is made again.
    remake: bool,
}

impl Fs for Racing {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn remove_dir(&self, path: &Path) -> std::io::Result<()> {
        if self.fill {
            fs::write(path.join("build.db"), "x")?;
        }
        fs::remove_dir(path)
    }
    fn create_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        if self.remake {
            fs::create_dir(link)?;
            fs::write(link.join("build.db"), "x")?;
        }
        std::os::unix::fs::symlink(target, link)
    }
}

#[test]
fn a_build_that_starts_while_it_is_linked_keeps_its_folder() {
    let w = World::new();
    let pkg = w.package("p");
    fs::create_dir(pkg_build(&pkg)).unwrap();
    for racing in [
        Racing {
            fill: true,
            remake: false,
        },
        Racing {
            fill: false,
            remake: true,
        },
    ] {
        let out = link_one(&w.ctx_with(&racing), &pkg).unwrap();
        assert!(matches!(out, Outcome::Left(_)), "{out:?}");
        assert!(
            fs::symlink_metadata(pkg_build(&pkg)).unwrap().is_dir(),
            "the build's folder stays"
        );
        assert!(pkg_build(&pkg).join("build.db").is_file());
        fs::remove_dir_all(pkg_build(&pkg)).unwrap();
        fs::create_dir(pkg_build(&pkg)).unwrap();
    }
}

#[test]
fn unlinking_one_worktree_keeps_the_line_the_others_need() {
    let w = World::new();
    let repo = repo(&w, "repo");
    let wt = w.dir.path().join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    Registry {
        repos: vec![repo.clone()],
        packages: Vec::new(),
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    exclude(&w.ctx(), &repo).unwrap();
    assert_eq!(sweep(&w.ctx(), &state(true)).linked.len(), 2);
    let mut registry = w.registry();
    assert_eq!(registry.packages, vec![repo.clone(), wt.clone()]);

    // A worktree of an added repository: the sweep links it again.
    unlink(&w.ctx(), &mut registry, &wt).unwrap();
    assert_eq!(untracked(&repo), "");
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![wt.clone()]);
    assert_eq!(untracked(&wt), "");

    // The repository no longer added: the main checkout still needs it.
    let mut registry = Registry {
        repos: Vec::new(),
        packages: vec![repo.clone(), wt.clone()],
    };
    unlink(&w.ctx(), &mut registry, &wt).unwrap();
    assert_eq!(untracked(&repo), "");
    // The last one takes the line with it.
    unlink(&w.ctx(), &mut registry, &repo).unwrap();
    let text = fs::read_to_string(repo.join(".git/info/exclude")).unwrap();
    assert!(!text.contains(EXCLUDE_MARK), "{text}");
}

#[test]
fn add_takes_the_top_folder_and_records_the_main_checkout() {
    let w = World::new();
    let repo = repo(&w, "repo");
    let wt = w.dir.path().join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    assert_eq!(repository(&w.ctx(), &repo).unwrap(), repo);
    assert_eq!(repository(&w.ctx(), &wt).unwrap(), repo);
    let sub = repo.join("swift");
    fs::create_dir_all(&sub).unwrap();
    let e = repository(&w.ctx(), &sub).unwrap_err();
    assert!(e.message().contains("top folder"), "{e:?}");
    let lone = w.package("lone");
    let e = repository(&w.ctx(), &lone).unwrap_err();
    assert!(e.message().contains("not in a git repository"), "{e:?}");
}

#[test]
fn a_sweep_leaves_a_worktree_without_a_manifest_alone() {
    let w = World::new();
    let repo = repo(&w, "repo");
    let old = w.dir.path().join("old");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", old.to_str().unwrap()],
    );
    fs::remove_file(old.join("Package.swift")).unwrap();
    Registry {
        repos: vec![repo.clone()],
        packages: Vec::new(),
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![repo]);
    assert!(!pkg_build(&old).exists());
    assert!(survey(&w.ctx()).unwrap().free.is_empty(), "nor counts it");
}

#[test]
fn unlinking_all_keeps_the_record_of_a_package_it_cannot_read() {
    let w = World::new();
    let shut = w.dir.path().join("shut");
    fs::create_dir(&shut).unwrap();
    let hidden = shut.join("p");
    fs::create_dir(&hidden).unwrap();
    let a = w.package("a");
    link_one(&w.ctx(), &a).unwrap();
    Registry {
        repos: Vec::new(),
        packages: vec![hidden.clone(), a.clone()],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    let mode = |m| fs::set_permissions(&shut, std::os::unix::fs::PermissionsExt::from_mode(m));
    mode(0o000).unwrap();
    let r = unlink_all(&w.ctx());
    mode(0o755).unwrap();
    assert!(r.is_err(), "{r:?}");
    assert!(!pkg_build(&a).exists(), "the rest is done");
    assert_eq!(w.registry().packages, vec![hidden]);
}

#[test]
fn prune_keeps_a_package_whose_disk_is_away() {
    let w = World::new();
    let away = w.dir.path().join("Volumes/away/p");
    fs::create_dir_all(w.folder(&away)).unwrap();
    Registry {
        repos: Vec::new(),
        packages: vec![away.clone()],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    let mut p = Prune::new(30, false);
    prune_swiftpm(&w.ctx(), &[w.paths.local_target().join(TOOL)], &mut p);
    assert!(p.removed.is_empty(), "{p:?}");
    assert!(w.folder(&away).is_dir());
    assert_eq!(w.registry().packages, vec![away]);
}

#[test]
fn status_reads_nothing_behind_a_link_to_the_volume() {
    let w = World::new();
    let pkg = w.package("p");
    link_one(&w.ctx(), &pkg).unwrap();
    Registry {
        repos: Vec::new(),
        packages: vec![pkg.clone()],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    // ~/dev-cache to a volume folder without the package's folder: survey
    // does not go there, so a volume that stops answering cannot hold it.
    let vol = w.dir.path().join("vol");
    fs::create_dir_all(&vol).unwrap();
    fs::remove_file(w.paths.link()).unwrap();
    std::os::unix::fs::symlink(&vol, w.paths.link()).unwrap();
    let s = survey(&w.ctx()).unwrap();
    assert_eq!(s.linked, vec![pkg]);
    assert!(s.dangling.is_empty());
}

/// A repository holding a package, with one worktree, `wt`, and the
/// repository added.
fn added(w: &World) -> (PathBuf, PathBuf) {
    let repo = repo(w, "repo");
    let wt = w.dir.path().join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    Registry {
        repos: vec![repo.clone()],
        packages: Vec::new(),
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    (repo, wt)
}

/// The real file system, running `step` on `.build`'s path while the link
/// is made: what `git worktree remove` does meanwhile. With `before`, as
/// `.build` is cleared for the link (after the first check), else right
/// after `create_symlink` makes it.
struct Meanwhile<F: Fn(&Path)> {
    step: F,
    before: bool,
}

impl<F: Fn(&Path)> Fs for Meanwhile<F> {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn remove_dir(&self, path: &Path) -> std::io::Result<()> {
        if self.before {
            (self.step)(path);
        }
        fs::remove_dir(path)
    }
    fn create_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        std::os::unix::fs::symlink(target, link)?;
        if !self.before {
            (self.step)(link);
        }
        Ok(())
    }
}

#[test]
fn a_worktree_git_is_removing_is_not_linked_again() {
    let w = World::new();
    let (repo, wt) = added(&w);
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![repo, wt.clone()]);
    // git deletes a worktree's files in directory order: on APFS `.build`
    // first, then tracked files, long before Package.swift and `.git`.
    fs::remove_file(pkg_build(&wt)).unwrap();
    fs::remove_file(wt.join(".gitignore")).unwrap();
    let done = sweep(&w.ctx(), &state(true));
    assert!(done.linked.is_empty(), "{done:?}");
    assert!(
        matches!(&done.left[..], [(p, why)] if *p == wt && why.contains("1 tracked files")),
        "{done:?}"
    );
    assert!(!pkg_build(&wt).exists());
    let s = survey(&w.ctx()).unwrap();
    assert!(s.free.is_empty(), "{s:?}");
    assert_eq!(s.left.len(), 1, "{s:?}");
    // A file deleted on purpose holds the link back until git knows.
    git(&wt, &["rm", "-q", ".gitignore"]);
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![wt]);
}

#[test]
fn a_link_made_while_git_removes_the_worktree_is_taken_back() {
    type Step = fn(&Path, &Path);
    let steps: [(&str, Step); 4] = [
        (".git", |_, wt| fs::remove_file(wt.join(".git")).unwrap()),
        ("record", |repo, _| {
            fs::remove_dir_all(repo.join(".git/worktrees/wt")).unwrap();
        }),
        ("manifest", |_, wt| {
            fs::remove_file(wt.join("Package.swift")).unwrap();
        }),
        ("tracked", |_, wt| {
            fs::remove_file(wt.join(".gitignore")).unwrap();
        }),
    ];
    for ((name, step), before) in steps.into_iter().flat_map(|s| [(s, true), (s, false)]) {
        let name = format!("{name}, before the link: {before}");
        let w = World::new();
        let (repo, wt) = added(&w);
        let build = pkg_build(&wt);
        let meanwhile = Meanwhile {
            step: |at: &Path| {
                if at == build {
                    step(&repo, &wt);
                }
            },
            before,
        };
        let done = sweep(&w.ctx_with(&meanwhile), &state(true));
        assert_eq!(done.linked, vec![repo.clone()], "{name}");
        assert!(done.left.iter().any(|(p, _)| *p == wt), "{name}: {done:?}");
        assert!(
            fs::symlink_metadata(&build).is_err(),
            "{name}: the link went"
        );
        assert_eq!(w.registry().packages, vec![repo.clone()], "{name}");
        // Its folder was made before the link; unrecorded, it goes by age.
        let mut p = Prune::new(30, false);
        prune_swiftpm(&w.ctx(), &[w.paths.local_target().join(TOOL)], &mut p);
        assert!(w.folder(&wt).is_dir(), "{name}: {p:?}");
    }
}

#[test]
fn only_the_link_made_is_taken_back() {
    let w = World::new();
    let (_, wt) = added(&w);
    let build = pkg_build(&wt);
    // A build replaced the link before the check that fails.
    let meanwhile = Meanwhile {
        step: |link: &Path| {
            if link == build {
                fs::remove_file(link).unwrap();
                fs::create_dir(link).unwrap();
                fs::write(link.join("build.db"), "x").unwrap();
                fs::remove_file(wt.join(".gitignore")).unwrap();
            }
        },
        before: false,
    };
    let done = sweep(&w.ctx_with(&meanwhile), &state(true));
    assert!(done.left.iter().any(|(p, _)| *p == wt), "{done:?}");
    assert!(build.join("build.db").is_file(), "the build's folder stays");
}

#[test]
fn a_check_that_fails_after_the_link_takes_it_back() {
    let w = World::new();
    let (_, wt) = added(&w);
    let build = pkg_build(&wt);
    let dotgit = wt.join(".git");
    let mode = |m| {
        fs::set_permissions(&dotgit, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    };
    let meanwhile = Meanwhile {
        step: |link: &Path| {
            if link == build {
                mode(0o000);
            }
        },
        before: false,
    };
    let done = sweep(&w.ctx_with(&meanwhile), &state(true));
    mode(0o644);
    assert!(done.failed.iter().any(|(p, _)| *p == wt), "{done:?}");
    assert!(fs::symlink_metadata(&build).is_err());
}

#[test]
fn a_recorded_worktree_without_its_git_file_is_not_linked_again() {
    let w = World::new();
    let (_, wt) = added(&w);
    assert_eq!(sweep(&w.ctx(), &state(true)).linked.len(), 2);
    // Later in a removal, or where `.git` comes before Package.swift: git
    // lists the worktree as prunable, and its record stays.
    fs::remove_file(pkg_build(&wt)).unwrap();
    fs::rename(wt.join(".git"), w.dir.path().join("dotgit")).unwrap();
    let done = sweep(&w.ctx(), &state(true));
    assert!(done.linked.is_empty(), "{done:?}");
    assert_eq!(done.left, vec![(wt.clone(), UNREGISTERED.to_owned())]);
    assert!(!pkg_build(&wt).exists());
}

#[test]
fn a_worktree_in_the_quarantine_is_left_alone() {
    let w = World::new();
    let repo = repo(&w, "repo");
    let held = w.dir.path().join(QUARANTINE).join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", held.to_str().unwrap()],
    );
    // Recorded too: linked before worktree-cleanup moved it there.
    Registry {
        repos: vec![repo.clone()],
        packages: vec![held.clone()],
    }
    .save(&RealFs, &w.paths)
    .unwrap();
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![repo.clone()]);
    assert!(!pkg_build(&held).exists());
    let s = survey(&w.ctx()).unwrap();
    assert_eq!(s.linked, vec![repo]);
    assert!(s.free.is_empty() && s.left.is_empty(), "{s:?}");
}

#[test]
fn a_git_file_must_lead_to_its_record_and_back() {
    let w = World::new();
    let (repo, wt) = added(&w);
    let rel = w.dir.path().join("rel");
    git(
        &repo,
        &[
            "-c",
            "worktree.useRelativePaths=true",
            "worktree",
            "add",
            "-q",
            "--detach",
            rel.to_str().unwrap(),
        ],
    );
    // git before 2.48 ignores the setting and writes absolute paths.
    let pointer = fs::read_to_string(rel.join(".git")).unwrap();
    assert!(
        !pointer.trim_start_matches("gitdir: ").starts_with('/'),
        "{pointer}"
    );
    let ctx = w.ctx();
    let place = |p: &Path, listed: &[PathBuf]| enclosing(&ctx, p, listed).unwrap();
    let check = |p: &Path, listed: &[PathBuf]| place(p, listed) == Place::Removing;
    assert_eq!(place(&repo, &[]), Place::Other, "the main checkout");
    assert_eq!(place(&wt, &[]), Place::Linked(wt.clone()));
    assert_eq!(
        place(&rel, &[]),
        Place::Linked(rel.clone()),
        "relative paths"
    );
    let lone = w.package("lone");
    assert!(!check(&lone, &[]), "no worktree");
    assert!(
        check(&lone, std::slice::from_ref(&lone)),
        "its .git is gone"
    );
    // A `.git` file that leads elsewhere than `worktrees/`: no record.
    let sep = w.dir.path().join("sep");
    let sep_git = w.dir.path().join("sep.git");
    git(
        w.dir.path(),
        &[
            "init",
            "-q",
            "--separate-git-dir",
            sep_git.to_str().unwrap(),
            sep.to_str().unwrap(),
        ],
    );
    assert!(!check(&sep, &[]), "a separate git folder");
    // One in a folder named `worktrees` has no `gitdir` to lead back.
    let held = w.dir.path().join("held");
    let held_git = w.dir.path().join("worktrees").join("held.git");
    fs::create_dir(w.dir.path().join("worktrees")).unwrap();
    git(
        w.dir.path(),
        &[
            "init",
            "-q",
            "--separate-git-dir",
            held_git.to_str().unwrap(),
            held.to_str().unwrap(),
        ],
    );
    assert_eq!(
        place(&held, &[]),
        Place::Other,
        "a separate git folder in worktrees/"
    );
    let source = self::repo(&w, "source");
    git(
        &repo,
        &[
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            source.to_str().unwrap(),
            "sub",
        ],
    );
    assert!(!check(&repo.join("sub"), &[]), "a submodule");
    // `wt` claims `rel`'s record, which leads back to `rel`.
    fs::write(
        wt.join(".git"),
        fs::read_to_string(rel.join(".git")).unwrap(),
    )
    .unwrap();
    assert!(check(&wt, &[]));
    fs::write(wt.join(".git"), "not a pointer\n").unwrap();
    assert!(check(&wt, &[]));
    fs::remove_dir_all(repo.join(".git/worktrees/rel")).unwrap();
    assert!(check(&rel, &[]), "the record is gone");
}

/// A repository whose package sits in `App`, committed.
fn repo_with_app(w: &World) -> PathBuf {
    let repo = repo(w, "repo");
    let app = repo.join("App");
    fs::create_dir(&app).unwrap();
    fs::write(app.join("Package.swift"), "// swift-tools-version:5.9\n").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "app"]);
    repo
}

fn record(w: &World, repos: Vec<PathBuf>, packages: Vec<PathBuf>) {
    Registry { repos, packages }
        .save(&RealFs, &w.paths)
        .unwrap();
}

#[test]
fn a_package_in_a_subfolder_is_checked_by_its_worktree() {
    let w = World::new();
    let repo = repo_with_app(&w);
    let wt = w.dir.path().join("wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    let app = wt.join("App");
    // `swiftpm link` on the subfolder; the repository is not added.
    record(&w, Vec::new(), vec![app.clone()]);
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![app.clone()]);
    // git deleted the link and a tracked file outside `App`.
    fs::remove_file(pkg_build(&app)).unwrap();
    fs::remove_file(wt.join(".gitignore")).unwrap();
    let done = sweep(&w.ctx(), &state(true));
    assert!(
        matches!(&done.left[..], [(p, why)] if *p == app && why.contains("1 tracked files")),
        "{done:?}"
    );
    git(&wt, &["checkout", "--", ".gitignore"]);
    // Then its `.git`: the added repository lists the worktree.
    fs::remove_file(wt.join(".git")).unwrap();
    record(&w, vec![repo.clone()], vec![app.clone()]);
    let done = sweep(&w.ctx(), &state(true));
    assert_eq!(done.linked, vec![repo], "{done:?}");
    assert!(
        done.left.contains(&(app.clone(), UNREGISTERED.to_owned())),
        "{done:?}"
    );
    assert!(!pkg_build(&app).exists());
}

#[test]
fn a_worktree_inside_its_main_checkout_is_found_without_its_git() {
    let w = World::new();
    let repo = repo_with_app(&w);
    let wt = repo.join(".claude/worktrees/wt");
    git(
        &repo,
        &["worktree", "add", "-q", "--detach", wt.to_str().unwrap()],
    );
    let app = wt.join("App");
    // Linked one by one; the repository is not added.
    record(&w, Vec::new(), vec![wt.clone(), app.clone()]);
    assert_eq!(sweep(&w.ctx(), &state(true)).linked.len(), 2);
    fs::remove_file(pkg_build(&wt)).unwrap();
    fs::remove_file(pkg_build(&app)).unwrap();
    // Without its `.git`, git run there finds the main checkout, which
    // tracks nothing under the worktree, but lists it as prunable.
    fs::remove_file(wt.join(".git")).unwrap();
    let done = sweep(&w.ctx(), &state(true));
    assert!(done.linked.is_empty(), "{done:?}");
    assert_eq!(
        done.left,
        vec![
            (wt.clone(), UNREGISTERED.to_owned()),
            (app.clone(), UNREGISTERED.to_owned())
        ]
    );
    assert!(!pkg_build(&wt).exists() && !pkg_build(&app).exists());
}

#[test]
fn a_package_in_a_main_checkout_ignores_deletions_beside_it() {
    let w = World::new();
    let repo = repo_with_app(&w);
    let app = repo.join("App");
    fs::write(app.join("Sources.swift"), "x").unwrap();
    git(&repo, &["add", "."]);
    git(&repo, &["commit", "-q", "-m", "sources"]);
    record(&w, Vec::new(), vec![app.clone()]);
    // git never deletes a main checkout, which may hold other work.
    fs::remove_file(repo.join(".gitignore")).unwrap();
    assert_eq!(sweep(&w.ctx(), &state(true)).linked, vec![app.clone()]);
    fs::remove_file(pkg_build(&app)).unwrap();
    fs::remove_file(app.join("Sources.swift")).unwrap();
    let done = sweep(&w.ctx(), &state(true));
    assert!(
        matches!(&done.left[..], [(p, why)] if *p == app && why.contains("1 tracked files")),
        "a deletion in the package counts: {done:?}"
    );
}

#[test]
fn a_check_that_cannot_run_leaves_the_build_alone() {
    let w = World::new();
    let (repo, wt) = added(&w);
    let dotgit = wt.join(".git");
    let mode = |m| {
        fs::set_permissions(&dotgit, std::os::unix::fs::PermissionsExt::from_mode(m)).unwrap();
    };
    mode(0o000);
    let done = sweep(&w.ctx(), &state(true));
    let s = survey(&w.ctx()).unwrap();
    mode(0o644);
    assert_eq!(done.linked, vec![repo]);
    // Left, which the agent does not log each minute, and not failed.
    assert!(done.failed.is_empty(), "{done:?}");
    assert!(
        matches!(&done.left[..], [(p, why)] if *p == wt && why.starts_with("could not check")),
        "{done:?}"
    );
    assert_eq!(s.left, done.left);
    assert!(!pkg_build(&wt).exists());
}

/// The real file system, failing to remove `.build`.
struct Stuck(PathBuf);

impl Fs for Stuck {
    fn create_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.create_dir_all(path)
    }
    fn write_atomic(&self, path: &Path, data: &[u8]) -> std::io::Result<()> {
        RealFs.write_atomic(path, data)
    }
    fn replace_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.replace_symlink(target, link)
    }
    fn remove_file(&self, path: &Path) -> std::io::Result<()> {
        if path == self.0 {
            return Err(std::io::Error::from(ErrorKind::PermissionDenied));
        }
        RealFs.remove_file(path)
    }
    fn remove_dir_all(&self, path: &Path) -> std::io::Result<()> {
        RealFs.remove_dir_all(path)
    }
    fn create_symlink(&self, target: &Path, link: &Path) -> std::io::Result<()> {
        RealFs.create_symlink(target, link)
    }
}

#[test]
fn a_link_that_cannot_be_taken_back_reports_both_reasons() {
    let w = World::new();
    let package = w.package("pkg");
    let stuck = Stuck(pkg_build(&package));
    let ctx = w.ctx_with(&stuck);
    let asked = std::cell::Cell::new(0);
    // Yes before the link, no after it.
    let refuse = || {
        asked.set(asked.get() + 1);
        Ok((asked.get() > 1).then(|| "gone meanwhile".to_owned()))
    };
    let e = link_with(&ctx, &package, &refuse).unwrap_err();
    assert!(e.message().starts_with("remove "), "{e}");
    assert!(e.message().contains("gone meanwhile"), "{e}");
    fs::remove_file(pkg_build(&package)).unwrap();
    asked.set(0);
    let fail = || {
        asked.set(asked.get() + 1);
        if asked.get() > 1 {
            Err(Error::usage("git ran too long"))
        } else {
            Ok(None)
        }
    };
    let e = link_with(&ctx, &package, &fail).unwrap_err();
    assert!(e.message().starts_with("git ran too long"), "{e}");
    assert!(
        e.message().contains("the link just made stays: remove "),
        "{e}"
    );
    assert_eq!(e.exit_code(), 2, "the check's error stays first");
    assert!(fs::symlink_metadata(pkg_build(&package)).is_ok());
}
