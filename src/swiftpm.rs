//! SwiftPM: a package's `.build` folder as a symlink to
//! `~/dev-cache/swiftpm/<hash of the package path>`.
//!
//! SwiftPM has no setting that moves one package's build folder:
//! `SWIFTPM_BUILD_DIR` names one folder for every package. A link keeps the
//! `.build/...` paths that projects hard-code (Agent Watch points Cargo's
//! `CARGO_TARGET_DIR` there), and since it leads through `~/dev-cache`, it
//! follows the volume and the local folder. Measured on Swift 6.4.2: `swift
//! build`, `swift test`, `swift package clean` and `swift package reset`
//! work through such a link (`reset` removes the link itself and keeps the
//! folder behind it), and a link to a folder that does not exist fails the
//! build ("couldn't be saved in the folder"). So every target holds the
//! folder of every package recorded here before the link points there
//! ([`ensure_folders`], run before each flip).
//!
//! Only a `.build` that is missing or empty is replaced: a build in it is
//! never moved or deleted, and no build can be running in an empty one.
//! Packages and repositories are recorded in a file of their own beside the
//! state file, so that an older dev-cache, which reads only the state file,
//! is not handed fields it does not know.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::json::Json;
use crate::paths::Paths;
use crate::state::{State, Status};
use crate::switch;

/// The tool's id and its folder under `~/dev-cache`.
pub const TOOL: &str = "swiftpm";

/// The folder each package links.
pub const LINKED: &str = ".build";

/// Version of the record's layout.
const VERSION: i64 = 1;

/// The comment above each line dev-cache adds to a repository's
/// `info/exclude`, so that it removes only its own.
pub const EXCLUDE_MARK: &str = "# dev-cache swiftpm: .build is a link";

/// Why a `.build` holding files is left alone, and what frees it.
pub const HOLDS_A_BUILD: &str = ".build holds a build, which dev-cache neither moves nor deletes; \
     `swift package reset` in the package deletes it through SwiftPM, and the link follows \
     (within a minute for a worktree of an added repository, else with `dev-cache swiftpm link`)";

/// The folder name of `package`: FNV-1a over its path, 16 hex digits.
/// Hand-written because the standard library's hasher may change between
/// Rust releases, which would move every package's folder.
#[must_use]
pub fn folder_name(package: &Path) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in package.as_os_str().as_encoded_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Whether `name` is shaped like a [`folder_name`].
#[must_use]
pub fn is_folder_name(name: &str) -> bool {
    name.len() == 16
        && name
            .chars()
            .all(|c| c.is_ascii_digit() || ('a'..='f').contains(&c))
}

/// What a package's `.build` must point to: `~/dev-cache/swiftpm/<hash>`.
#[must_use]
pub fn link_value(paths: &Paths, package: &Path) -> PathBuf {
    paths.tool_path(TOOL).join(folder_name(package))
}

/// Whether the tool is enabled (not half applied or being restored).
#[must_use]
pub fn enabled(state: &State) -> bool {
    state
        .tools
        .get(TOOL)
        .is_some_and(|r| r.status == Status::Enabled)
}

/// The repositories whose worktrees are linked, and every package linked.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Registry {
    /// Repositories added with `swiftpm add`.
    pub repos: Vec<PathBuf>,
    /// Packages whose `.build` was linked, by path.
    pub packages: Vec<PathBuf>,
    /// Recorded packages a prune found missing along with the folder they
    /// were in, as on a disk that is not mounted, and since when (seconds
    /// since 1970): once that is longer ago than prune's age limit, prune
    /// takes them for deleted. Only recorded packages' entries are kept.
    pub missing: Vec<(PathBuf, i64)>,
}

impl Registry {
    /// Reads the record; none yet reads as empty.
    ///
    /// # Errors
    /// When it cannot be read or is not a record this dev-cache reads.
    pub fn load(fs: &dyn Fs, paths: &Paths) -> Result<Self> {
        let file = paths.swiftpm_file();
        let text = match fs.read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(Error::io("read", &file, &e)),
        };
        Self::parse(&text).ok_or_else(|| {
            Error::new(format!(
                "{} is not a record this dev-cache reads",
                file.display()
            ))
        })
    }

    fn parse(text: &str) -> Option<Self> {
        let json = Json::parse(text).ok()?;
        if json.get("version").and_then(Json::as_i64) != Some(VERSION) {
            return None;
        }
        let list = |key: &str| -> Option<Vec<PathBuf>> {
            json.get(key)?
                .as_array()?
                .iter()
                .map(|p| p.as_str().map(PathBuf::from))
                .collect()
        };
        // Optional: dev-cache wrote none before it, and an entry that
        // cannot be read only starts its package's time again.
        let missing = json
            .get("missing")
            .and_then(Json::as_array)
            .map(|entries| {
                entries
                    .iter()
                    .filter_map(|e| {
                        let path = e.get("path")?.as_str()?;
                        Some((PathBuf::from(path), e.get("since")?.as_i64()?))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            repos: list("repos")?,
            packages: list("packages")?,
            missing,
        })
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let list = |l: &[PathBuf]| {
            Json::Arr(
                l.iter()
                    .map(|p| Json::str(p.display().to_string()))
                    .collect(),
            )
        };
        let mut json = Json::obj([
            ("version", Json::Int(VERSION)),
            ("repos", list(&self.repos)),
            ("packages", list(&self.packages)),
        ]);
        let missing: Vec<Json> = self
            .missing
            .iter()
            .filter(|(p, _)| self.packages.contains(p))
            .map(|(p, since)| {
                Json::obj([
                    ("path", Json::str(p.display().to_string())),
                    ("since", Json::Int(*since)),
                ])
            })
            .collect();
        if !missing.is_empty()
            && let Json::Obj(pairs) = &mut json
        {
            pairs.push(("missing".to_owned(), Json::Arr(missing)));
        }
        json
    }

    /// Since when `package` has been missing, as a prune found it.
    #[must_use]
    pub fn missing_since(&self, package: &Path) -> Option<i64> {
        self.missing
            .iter()
            .find_map(|(p, since)| (p == package).then_some(*since))
    }

    /// Forgets that `package` was missing; returns whether it was.
    pub fn found(&mut self, package: &Path) -> bool {
        let before = self.missing.len();
        self.missing.retain(|(p, _)| p != package);
        self.missing.len() != before
    }

    /// Writes the record atomically; an empty one removes the file.
    ///
    /// # Errors
    /// When writing or removing fails.
    pub fn save(&self, fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let file = paths.swiftpm_file();
        if self.repos.is_empty() && self.packages.is_empty() {
            return match fs.remove_file(&file) {
                Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &file, &e)),
                _ => Ok(()),
            };
        }
        if let Some(dir) = file.parent() {
            fs.create_dir_all(dir)
                .map_err(|e| Error::io("create", dir, &e))?;
        }
        fs.write_atomic(&file, self.to_json().to_pretty().as_bytes())
            .map_err(|e| Error::io("write", &file, &e))
    }

    fn remember(&mut self, package: &Path) -> bool {
        if self.packages.iter().any(|p| p == package) {
            return false;
        }
        self.packages.push(package.to_path_buf());
        true
    }
}

/// Creates the folder of every recorded package in `target`.
///
/// So no link leads nowhere once `~/dev-cache` points there. A record that cannot
/// be read is logged and skipped: it must not hold up a switch.
///
/// # Errors
/// When a folder cannot be created.
pub fn ensure_folders(ctx: &Ctx<'_>, target: &Path, state: &State) -> Result<()> {
    if !state.tools.contains_key(TOOL) {
        return Ok(());
    }
    let registry = match Registry::load(ctx.fs, &ctx.paths) {
        Ok(r) => r,
        Err(e) => {
            ctx.log(&format!("swiftpm: {}", e.message()));
            return Ok(());
        }
    };
    // Logged, not returned: one folder that cannot be made must not keep
    // `~/dev-cache` from following the volume. Its builds fail until it is
    // made, and doctor names it.
    for package in &registry.packages {
        if let Err(e) = ctx.mkdir(&target.join(TOOL).join(folder_name(package))) {
            ctx.log(&format!("swiftpm: {}", e.message()));
        }
    }
    Ok(())
}

/// What became of one package's `.build`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// Linked now.
    Linked,
    /// Already the link.
    Already,
    /// Left as it is, for this reason.
    Left(String),
}

/// What a `.build` is now, read without changing anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Found {
    /// The link dev-cache makes.
    Linked,
    /// Missing or an empty folder: the next sweep links it.
    Free,
    /// Something dev-cache leaves alone, and why.
    Left(String),
}

/// Looks at `package`'s `.build`.
///
/// # Errors
/// When it cannot be looked at.
pub fn look(ctx: &Ctx<'_>, package: &Path) -> Result<Found> {
    let build = package.join(LINKED);
    let meta = match ctx.fs.symlink_metadata(&build) {
        Ok(m) => m,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(Found::Free),
        Err(e) => return Err(Error::io("inspect", &build, &e)),
    };
    if meta.file_type().is_symlink() {
        let to = ctx
            .fs
            .read_link(&build)
            .map_err(|e| Error::io("read", &build, &e))?;
        return Ok(if to == link_value(&ctx.paths, package) {
            Found::Linked
        } else {
            Found::Left(format!(
                ".build is a link to {}, not dev-cache's; left alone",
                to.display()
            ))
        });
    }
    if !meta.is_dir() {
        return Ok(Found::Left(".build is a file; left alone".to_owned()));
    }
    let entries = ctx
        .fs
        .read_dir(&build)
        .map_err(|e| Error::io("read", &build, &e))?;
    Ok(if entries.is_empty() {
        Found::Free
    } else {
        Found::Left(HOLDS_A_BUILD.to_owned())
    })
}

/// Creates `package`'s folder in the local folder and where `~/dev-cache`
/// points now.
fn make_folders(ctx: &Ctx<'_>, package: &Path) -> Result<()> {
    let name = folder_name(package);
    ctx.mkdir(&ctx.paths.local_target().join(TOOL).join(&name))?;
    if let Some(target) = switch::current_link(ctx)?.filter(|t| t.is_dir()) {
        ctx.mkdir(&target.join(TOOL).join(&name))?;
    }
    Ok(())
}

/// Links `package`'s `.build` when it is missing or an empty folder.
///
/// The folders come first, so that the link never leads nowhere. An empty
/// `.build` goes with `rmdir`, which refuses one a build has just written
/// to, and the link is created where nothing is, never renamed over
/// anything: a build that recreated `.build` in between keeps it.
///
/// # Errors
/// When a step fails for another reason.
pub fn link_one(ctx: &Ctx<'_>, package: &Path) -> Result<Outcome> {
    let build = package.join(LINKED);
    let found = look(ctx, package)?;
    match found {
        Found::Left(why) => return Ok(Outcome::Left(why)),
        Found::Linked => {
            make_folders(ctx, package)?;
            return Ok(Outcome::Already);
        }
        Found::Free => {}
    }
    make_folders(ctx, package)?;
    match ctx.fs.remove_dir(&build) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => {
            return Ok(Outcome::Left(HOLDS_A_BUILD.to_owned()));
        }
        // A file or link that appeared since the look.
        Err(e) if e.kind() == ErrorKind::NotADirectory => {
            return Ok(Outcome::Left(
                ".build changed while it was linked; left alone".to_owned(),
            ));
        }
        Err(e) => return Err(Error::io("remove", &build, &e)),
    }
    let value = link_value(&ctx.paths, package);
    match ctx.fs.create_symlink(&value, &build) {
        Ok(()) => {
            ctx.log(&format!(
                "swiftpm: linked {} to {}",
                build.display(),
                value.display()
            ));
            Ok(Outcome::Linked)
        }
        Err(e) if e.kind() == ErrorKind::AlreadyExists => Ok(Outcome::Left(
            ".build appeared while it was linked (a build started); linked once it is free"
                .to_owned(),
        )),
        Err(e) => Err(Error::io("link", &build, &e)),
    }
}

/// Removes `package`'s `.build` if it is dev-cache's link; returns whether
/// it was. The folder behind it stays.
///
/// # Errors
/// When it cannot be looked at or removed.
pub fn unlink_one(ctx: &Ctx<'_>, package: &Path) -> Result<bool> {
    if look(ctx, package)? != Found::Linked {
        return Ok(false);
    }
    let build = package.join(LINKED);
    ctx.fs
        .remove_file(&build)
        .map_err(|e| Error::io("remove", &build, &e))?;
    ctx.log(&format!("swiftpm: removed the link {}", build.display()));
    Ok(true)
}

/// The paths of a repository's worktrees, the main one included, from
/// `git worktree list --porcelain`; a bare entry and one git marks
/// prunable (its folder is gone) are left out.
///
/// # Errors
/// When git fails.
pub fn worktrees(ctx: &Ctx<'_>, repo: &Path) -> Result<Vec<PathBuf>> {
    let text = ctx.sys.git(repo, &["worktree", "list", "--porcelain"])?;
    Ok(parse_worktrees(&text))
}

/// See [`worktrees`].
#[must_use]
pub fn parse_worktrees(text: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for block in text.split("\n\n") {
        let mut path = None;
        let mut skip = false;
        for line in block.lines() {
            if let Some(p) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(p));
            } else if line == "bare" || line.starts_with("prunable") {
                skip = true;
            }
        }
        if let (Some(p), false) = (path, skip) {
            out.push(p);
        }
    }
    out
}

/// What a sweep did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Sweep {
    /// Packages linked now.
    pub linked: Vec<PathBuf>,
    /// Packages left alone, with the reason.
    pub left: Vec<(PathBuf, String)>,
    /// What failed, with the reason.
    pub failed: Vec<(PathBuf, String)>,
}

impl Sweep {
    /// Lines for people and the log.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines: Vec<String> = self
            .linked
            .iter()
            .map(|p| format!("swiftpm: linked {}", p.join(LINKED).display()))
            .collect();
        lines.extend(
            self.left
                .iter()
                .map(|(p, why)| format!("swiftpm: not linked {}: {why}", p.display())),
        );
        lines.extend(
            self.failed
                .iter()
                .map(|(p, why)| format!("swiftpm: failed for {}: {why}", p.display())),
        );
        lines
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let paths = |l: &[PathBuf]| {
            Json::Arr(
                l.iter()
                    .map(|p| Json::str(p.display().to_string()))
                    .collect(),
            )
        };
        let pairs = |l: &[(PathBuf, String)]| {
            Json::Arr(
                l.iter()
                    .map(|(p, why)| {
                        Json::obj([
                            ("path", Json::str(p.display().to_string())),
                            ("reason", Json::str(why.clone())),
                        ])
                    })
                    .collect(),
            )
        };
        Json::obj([
            ("linked", paths(&self.linked)),
            ("left", pairs(&self.left)),
            ("failed", pairs(&self.failed)),
        ])
    }
}

/// The packages a sweep looks at: every recorded package, then each
/// worktree of each added repository. A repository git cannot list goes
/// to `failed`.
fn candidates(
    ctx: &Ctx<'_>,
    registry: &Registry,
    failed: &mut Vec<(PathBuf, String)>,
) -> Vec<PathBuf> {
    let mut all = registry.packages.clone();
    for repo in &registry.repos {
        match worktrees(ctx, repo) {
            Ok(list) => {
                for w in list {
                    if !all.contains(&w) {
                        all.push(w);
                    }
                }
            }
            Err(e) => failed.push((repo.clone(), e.message().to_owned())),
        }
    }
    all
}

/// Links every free `.build` of the recorded packages and of the added
/// repositories' worktrees, and records what it linked.
///
/// Run by the
/// LaunchAgent each minute, so that a worktree made by any program is
/// linked before long. Nothing here fails the run: what goes wrong is in
/// `failed`. A package whose folder is gone is skipped; `prune` removes
/// its build folder.
#[must_use]
pub fn sweep(ctx: &Ctx<'_>, state: &State) -> Sweep {
    let mut done = Sweep::default();
    if !enabled(state) {
        return done;
    }
    let mut registry = match Registry::load(ctx.fs, &ctx.paths) {
        Ok(r) => r,
        Err(e) => {
            done.failed
                .push((ctx.paths.swiftpm_file(), e.message().to_owned()));
            return done;
        }
    };
    let mut changed = false;
    for package in candidates(ctx, &registry.clone(), &mut done.failed) {
        if !ctx.fs.symlink_metadata(&package).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        changed |= registry.found(&package);
        // A worktree of an older branch may hold no package; its `.build`
        // is none of SwiftPM's.
        if !registry.packages.contains(&package) && !has_manifest(ctx, &package) {
            continue;
        }
        match link_one(ctx, &package) {
            Ok(Outcome::Linked) => {
                changed |= registry.remember(&package);
                done.linked.push(package);
            }
            Ok(Outcome::Already) => changed |= registry.remember(&package),
            Ok(Outcome::Left(why)) => done.left.push((package, why)),
            Err(e) => done.failed.push((package, e.message().to_owned())),
        }
    }
    if changed && let Err(e) = registry.save(ctx.fs, &ctx.paths) {
        done.failed
            .push((ctx.paths.swiftpm_file(), e.message().to_owned()));
    }
    done
}

/// The lines a LaunchAgent run logs of its sweep, and prints.
///
/// Runs come a minute apart, and a failure or a `.build` left alone stays
/// the same from one to the next. So the lines are what was linked, and the
/// failures only when they differ from those the last run logged, kept in
/// [`Paths::swiftpm_failed_file`]; once none fail, a line says so once. A
/// `.build` left alone is never logged: `status` and `doctor` name it.
pub fn log_lines(ctx: &Ctx<'_>, swept: &Sweep) -> Vec<String> {
    let mut lines = Sweep {
        linked: swept.linked.clone(),
        ..Sweep::default()
    }
    .lines();
    let failed = Sweep {
        failed: swept.failed.clone(),
        ..Sweep::default()
    }
    .lines();
    let file = ctx.paths.swiftpm_failed_file();
    // A record that cannot be read reads as none: the failures are then
    // logged once more.
    let logged: Vec<String> = ctx
        .fs
        .read_to_string(&file)
        .ok()
        .and_then(|t| Json::parse(&t).ok())
        .and_then(|j| {
            j.as_array()?
                .iter()
                .map(|l| l.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if failed == logged {
        return lines;
    }
    let saved = if failed.is_empty() {
        lines.push("swiftpm: nothing fails any more".to_owned());
        match ctx.fs.remove_file(&file) {
            Err(e) if e.kind() != ErrorKind::NotFound => Err(Error::io("remove", &file, &e)),
            _ => Ok(()),
        }
    } else {
        lines.extend(failed.iter().cloned());
        let json = Json::Arr(failed.into_iter().map(Json::Str).collect());
        ctx.fs
            .write_atomic(&file, json.to_pretty().as_bytes())
            .map_err(|e| Error::io("write", &file, &e))
    };
    if let Err(e) = saved {
        lines.push(format!(
            "swiftpm: {}; what fails is logged again next run",
            e.message()
        ));
    }
    lines
}

fn has_manifest(ctx: &Ctx<'_>, package: &Path) -> bool {
    ctx.fs
        .symlink_metadata(&package.join("Package.swift"))
        .is_ok_and(|m| m.is_file())
}

/// What `status` and `doctor` show, read without changing anything.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Survey {
    /// Added repositories.
    pub repos: Vec<PathBuf>,
    /// Packages whose `.build` is the link.
    pub linked: Vec<PathBuf>,
    /// Packages the next sweep links.
    pub free: Vec<PathBuf>,
    /// Packages left alone, with the reason.
    pub left: Vec<(PathBuf, String)>,
    /// Linked packages whose folder is missing in the local folder while
    /// `~/dev-cache` points there: their builds fail until it is made. The
    /// volume is not looked at, so that `status` cannot hang on one that
    /// stops answering; every switch to it makes the folders.
    pub dangling: Vec<PathBuf>,
    /// Recorded packages whose folder is gone.
    pub gone: Vec<PathBuf>,
    /// What could not be read, with the reason.
    pub failed: Vec<(PathBuf, String)>,
}

/// Surveys every package a sweep would look at.
///
/// # Errors
/// When the record cannot be read.
pub fn survey(ctx: &Ctx<'_>) -> Result<Survey> {
    let registry = Registry::load(ctx.fs, &ctx.paths)?;
    let mut s = Survey {
        repos: registry.repos.clone(),
        ..Survey::default()
    };
    let local = ctx.paths.local_target();
    let on_local = switch::current_link(ctx).is_ok_and(|t| t.as_ref() == Some(&local));
    for package in candidates(ctx, &registry, &mut s.failed) {
        match ctx.fs.symlink_metadata(&package) {
            Ok(m) if m.is_dir() => {}
            _ => {
                if registry.packages.contains(&package) {
                    s.gone.push(package);
                }
                continue;
            }
        }
        // As the sweep: a worktree that holds no package is none of ours.
        if !registry.packages.contains(&package) && !has_manifest(ctx, &package) {
            continue;
        }
        match look(ctx, &package) {
            Ok(Found::Linked) => {
                let folder = local.join(TOOL).join(folder_name(&package));
                if on_local && !ctx.fs.symlink_metadata(&folder).is_ok_and(|m| m.is_dir()) {
                    s.dangling.push(package);
                } else {
                    s.linked.push(package);
                }
            }
            Ok(Found::Free) => s.free.push(package),
            Ok(Found::Left(why)) => s.left.push((package, why)),
            Err(e) => s.failed.push((package, e.message().to_owned())),
        }
    }
    Ok(s)
}

/// Where a package's link is excluded from git: the repository's
/// `info/exclude` and the package's folder within the worktree.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ExcludeEntry {
    file: PathBuf,
    /// `git rev-parse --show-prefix`: empty, or ending in `/`.
    prefix: String,
}

impl ExcludeEntry {
    /// The line that ignores exactly the link.
    fn line(&self) -> String {
        format!("/{}{LINKED}", glob_literal(&self.prefix))
    }

    /// The line an earlier dev-cache wrote, unescaped; `None` when the
    /// folder's path holds a `\\`: that line may then be another package's
    /// escaped one (the folder `a\\*b` wrote what `a*b` now writes), so it
    /// stays. Without a `\\` it is no other package's line.
    fn unescaped(&self) -> Option<String> {
        (!self.prefix.contains('\\')).then(|| format!("/{}{LINKED}", self.prefix))
    }
}

/// `text` as a literal part of a gitignore pattern. Checked with git 2.50:
/// unescaped, `/a*b/.build` also ignores `axb/.build`, and `/a[x]/.build`
/// misses `a[x]/.build`. A space needs no escape: git drops only the spaces
/// that end a line, and the line ends in `.build`.
fn glob_literal(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if matches!(c, '\\' | '*' | '?' | '[') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

/// Where `package`'s link is excluded; `None` outside a git repository.
/// `.gitignore`'s `.build/` matches only a folder, so git shows the link as
/// an untracked file (checked with git 2.50), which a commit gate that
/// wants a clean tree refuses. `info/exclude` is the repository's own and
/// shared by its worktrees.
///
/// # Errors
/// When git fails for another reason than "not a git repository".
fn exclude_entry(ctx: &Ctx<'_>, package: &Path) -> Result<Option<ExcludeEntry>> {
    let args = [
        "rev-parse",
        "--path-format=absolute",
        "--git-common-dir",
        "--show-prefix",
    ];
    // git runs with `LC_ALL=C` (see `Sys::git`), so its words are English.
    let text = match ctx.sys.git(package, &args) {
        Ok(t) => t,
        Err(e) if e.message().contains("not a git repository") => return Ok(None),
        Err(e) => return Err(e),
    };
    let mut lines = text.lines();
    let Some(common) = lines.next().filter(|l| !l.is_empty()) else {
        return Err(Error::new(format!(
            "git named no repository folder for {}",
            package.display()
        )));
    };
    let prefix = lines.next().unwrap_or("").to_owned();
    Ok(Some(ExcludeEntry {
        file: Path::new(common).join("info/exclude"),
        prefix,
    }))
}

/// The file a write to `path` replaces: `path`, or the file its link leads
/// to. `write_atomic` renames over what it writes, which would put a plain
/// file in place of a link (an `info/exclude` linked to a shared one).
///
/// # Errors
/// When a link cannot be read, or leads through more than 40 links.
fn through_links(fs: &dyn Fs, path: &Path) -> Result<PathBuf> {
    let mut at = path.to_path_buf();
    for _ in 0..40 {
        if !fs
            .symlink_metadata(&at)
            .is_ok_and(|m| m.file_type().is_symlink())
        {
            return Ok(at);
        }
        let to = fs.read_link(&at).map_err(|e| Error::io("read", &at, &e))?;
        // A relative link is read from its folder; `join` keeps an absolute one.
        at = at.parent().map_or_else(|| to.clone(), |dir| dir.join(&to));
    }
    Err(Error::new(format!(
        "{} leads through too many links",
        path.display()
    )))
}

/// The line ending `text` uses: that of its first line, `\n` for none.
fn line_ending(text: &str) -> &'static str {
    match text.find('\n') {
        Some(i) if text[..i].ends_with('\r') => "\r\n",
        _ => "\n",
    }
}

/// `piece` of [`str::split_inclusive`] without its line ending.
fn bare(piece: &str) -> &str {
    let piece = piece.strip_suffix('\n').unwrap_or(piece);
    piece.strip_suffix('\r').unwrap_or(piece)
}

/// `text` without each of `lines` that sits under [`EXCLUDE_MARK`], the
/// mark with it, every other byte kept; `None` when there is none.
fn without(text: &str, lines: &[&str]) -> Option<String> {
    let pieces: Vec<&str> = text.split_inclusive('\n').collect();
    let mut kept = Vec::with_capacity(pieces.len());
    let mut i = 0;
    while let Some(piece) = pieces.get(i) {
        let ours = pieces
            .get(i + 1)
            .is_some_and(|next| lines.contains(&bare(next)));
        if bare(piece) == EXCLUDE_MARK && ours {
            i += 2;
            continue;
        }
        kept.push(*piece);
        i += 1;
    }
    (kept.len() != pieces.len()).then(|| kept.concat())
}

/// Adds `package`'s line to its repository's `info/exclude`.
///
/// Under [`EXCLUDE_MARK`], unless the line is there, and without the line
/// an earlier dev-cache wrote unescaped. Returns the file when it added the
/// line. The file keeps its line endings, and a link stays a link.
///
/// # Errors
/// When git fails or the file cannot be written.
pub fn exclude(ctx: &Ctx<'_>, package: &Path) -> Result<Option<PathBuf>> {
    let Some(entry) = exclude_entry(ctx, package)? else {
        return Ok(None);
    };
    let line = entry.line();
    let file = through_links(ctx.fs, &entry.file)?;
    let text = match ctx.fs.read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => String::new(),
        Err(e) => return Err(Error::io("read", &file, &e)),
    };
    // The line an earlier dev-cache wrote unescaped is a pattern: it goes.
    let unescaped = entry.unescaped().filter(|u| *u != line);
    let legacy = unescaped.as_deref().and_then(|u| without(&text, &[u]));
    let present = text.lines().any(|l| l.trim() == line);
    if present && legacy.is_none() {
        return Ok(None);
    }
    let eol = line_ending(&text);
    let mut updated = legacy.unwrap_or(text);
    if present {
        ctx.fs
            .write_atomic(&file, updated.as_bytes())
            .map_err(|e| Error::io("write", &file, &e))?;
        ctx.log(&format!(
            "swiftpm: removed {} from {}",
            unescaped.unwrap_or_default(),
            file.display()
        ));
        return Ok(None);
    }
    if !updated.is_empty() && !updated.ends_with('\n') {
        updated.push_str(eol);
    }
    for part in [EXCLUDE_MARK, eol, &line, eol] {
        updated.push_str(part);
    }
    // Only the repository's own folder: the folder a link leads to is
    // someone else's to make.
    if file == entry.file
        && let Some(dir) = file.parent()
    {
        ctx.mkdir(dir)?;
    }
    ctx.fs
        .write_atomic(&file, updated.as_bytes())
        .map_err(|e| Error::io("write", &file, &e))?;
    ctx.log(&format!("swiftpm: added {line} to {}", file.display()));
    Ok(Some(entry.file))
}

/// Removes the lines [`exclude`] added for `package`, its mark with them.
///
/// Also those an earlier dev-cache wrote unescaped. Every other byte stays,
/// line endings included, and a link stays a link.
///
/// # Errors
/// When git fails or the file cannot be written.
pub fn unexclude(ctx: &Ctx<'_>, package: &Path) -> Result<()> {
    let Some(entry) = exclude_entry(ctx, package)? else {
        return Ok(());
    };
    let (line, unescaped) = (entry.line(), entry.unescaped());
    let mut lines = vec![line.as_str()];
    lines.extend(unescaped.as_deref());
    let file = through_links(ctx.fs, &entry.file)?;
    let text = match ctx.fs.read_to_string(&file) {
        Ok(t) => t,
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(Error::io("read", &file, &e)),
    };
    let Some(updated) = without(&text, &lines) else {
        return Ok(());
    };
    ctx.fs
        .write_atomic(&file, updated.as_bytes())
        .map_err(|e| Error::io("write", &file, &e))?;
    ctx.log(&format!("swiftpm: removed {line} from {}", file.display()));
    Ok(())
}

/// Removes every link dev-cache made and forgets what it recorded.
///
/// `disable swiftpm` and `uninstall` do this: once `~/dev-cache` is gone, a link
/// would lead nowhere and break each build. The folders behind the links
/// stay, as every tool's data does. Re-running finishes an interrupted run.
///
/// # Errors
/// When a link cannot be removed or the record cannot be read or written.
pub fn unlink_all(ctx: &Ctx<'_>) -> Result<Vec<PathBuf>> {
    let mut registry = Registry::load(ctx.fs, &ctx.paths)?;
    let mut removed = Vec::new();
    let mut unreachable = Vec::new();
    for package in registry.packages.clone() {
        match ctx.fs.symlink_metadata(&package) {
            Ok(m) if m.is_dir() => {
                if unlink_one(ctx, &package)? {
                    removed.push(package.clone());
                }
                // A repository that git cannot read keeps its line; it
                // ignores a `.build` that is no longer there.
                if let Err(e) = unexclude(ctx, &package) {
                    ctx.log(&format!("swiftpm: {}", e.message()));
                }
            }
            Ok(_) => {}
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            // A disk that is not mounted or a folder that cannot be read:
            // its link may still be there, so the record keeps it.
            Err(e) => {
                unreachable.push(Error::io("inspect", &package, &e).message().to_owned());
                continue;
            }
        }
        registry.packages.retain(|p| *p != package);
        registry.save(ctx.fs, &ctx.paths)?;
    }
    registry.repos.clear();
    registry.save(ctx.fs, &ctx.paths)?;
    let failed = ctx.paths.swiftpm_failed_file();
    match ctx.fs.remove_file(&failed) {
        Err(e) if e.kind() != ErrorKind::NotFound => {
            return Err(Error::io("remove", &failed, &e));
        }
        _ => {}
    }
    if !unreachable.is_empty() {
        return Err(Error::new(format!(
            "{}; run it again once they can be read",
            unreachable.join("; ")
        )));
    }
    Ok(removed)
}

/// The folders the LaunchAgent watches besides the volumes folder.
///
/// Each added repository's `.git/worktrees`, which `git worktree add` changes,
/// so that a new worktree is linked within seconds rather than at the next
/// minute. `swiftpm add` records the main checkout, where that folder is. A
/// record that cannot be read adds none.
#[must_use]
pub fn watched(fs: &dyn Fs, paths: &Paths) -> Vec<PathBuf> {
    Registry::load(fs, paths)
        .map(|r| r.repos.iter().map(|r| r.join(".git/worktrees")).collect())
        .unwrap_or_default()
}

/// The real path of the folder `path`.
///
/// # Errors
/// When it does not exist or is not a folder.
pub fn folder(path: &Path) -> Result<PathBuf> {
    let real = std::fs::canonicalize(path).map_err(|e| Error::io("resolve", path, &e))?;
    if !real.is_dir() {
        return Err(Error::usage(format!("{} is not a folder", path.display())));
    }
    Ok(real)
}

/// A `swiftpm` command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    /// `swiftpm add <repo>`: link every worktree's `.build`, now and as
    /// worktrees are made.
    Add,
    /// `swiftpm remove <repo>`: stop linking new worktrees; links stay.
    Remove,
    /// `swiftpm link <package>`: link one package's `.build`.
    Link,
    /// `swiftpm unlink <package>`: remove one package's link.
    Unlink,
}

impl Command {
    /// Parses the word after `swiftpm`.
    #[must_use]
    pub fn parse(word: &str) -> Option<Self> {
        match word {
            "add" => Some(Self::Add),
            "remove" => Some(Self::Remove),
            "link" => Some(Self::Link),
            "unlink" => Some(Self::Unlink),
            _ => None,
        }
    }
}

/// Runs a `swiftpm` command on `path` under the lock; returns lines for
/// people and the JSON form.
///
/// # Errors
/// When not set up, the tool is not enabled (except for `remove` and
/// `unlink`, which only undo), the path is not a folder, or a step fails.
pub fn run(ctx: &Ctx<'_>, command: Command, path: &Path) -> Result<(Vec<String>, Json)> {
    let _lock = crate::lock::acquire(&ctx.paths, ctx.sys, switch::LOCK_TIMEOUT)?;
    let state = ctx.require_state()?;
    if matches!(command, Command::Add | Command::Link) && !enabled(&state) {
        return Err(Error::new(
            "swiftpm is not enabled; run `dev-cache enable swiftpm` first",
        ));
    }
    // A repository or package that is gone can still be removed by the
    // path it was added with.
    let path = match (command, folder(path)) {
        (_, Ok(real)) => real,
        (Command::Remove | Command::Unlink, Err(_)) => path.to_path_buf(),
        (_, Err(e)) => return Err(e),
    };
    let mut registry = Registry::load(ctx.fs, &ctx.paths)?;
    let (lines, extra) = match command {
        Command::Add => add(ctx, &state, &mut registry, &path)?,
        Command::Remove => {
            let main = repository(ctx, &path).unwrap_or_else(|_| path.clone());
            registry.repos.retain(|r| *r != path && *r != main);
            registry.save(ctx.fs, &ctx.paths)?;
            let mut lines: Vec<String> =
                crate::agent::rewatch_note(ctx, false).into_iter().collect();
            lines.push(format!(
                "{}: new worktrees are no longer linked; links made stay (`swiftpm unlink` removes one)",
                path.display()
            ));
            (lines, Vec::new())
        }
        Command::Link => link(ctx, &mut registry, &path)?,
        Command::Unlink => unlink(ctx, &mut registry, &path)?,
    };
    let mut pairs = vec![("path".to_owned(), Json::str(path.display().to_string()))];
    pairs.extend(extra);
    Ok((lines, Json::Obj(pairs)))
}

type Ran = (Vec<String>, Vec<(String, Json)>);

/// The folder `swiftpm add` records for `path`: the main checkout when
/// `path` is the top folder of one of its worktrees, so that the
/// LaunchAgent can watch `.git/worktrees` there.
///
/// # Errors
/// When `path` is not in a git repository or is not the top folder of a
/// worktree: the sweep links each worktree's top `.build`, which would not
/// be the package's.
fn repository(ctx: &Ctx<'_>, path: &Path) -> Result<PathBuf> {
    let Some(entry) = exclude_entry(ctx, path)? else {
        return Err(Error::usage(format!(
            "{} is not in a git repository; `swiftpm link` links a package alone",
            path.display()
        )));
    };
    if !entry.prefix.is_empty() {
        return Err(Error::usage(format!(
            "{} is not the top folder of its repository; `swiftpm add` takes the top \
             folder, and `swiftpm link` links a package in a subfolder",
            path.display()
        )));
    }
    // `<common>/info/exclude`: a common folder named `.git` sits in the main
    // checkout. Another (a bare repository, a separate git folder) has no
    // `.git/worktrees` to watch there, so the path stays and the minute
    // timer alone finds new worktrees.
    let common = entry.file.parent().and_then(Path::parent);
    Ok(match common {
        Some(c) if c.file_name().is_some_and(|n| n == ".git") => c
            .parent()
            .map_or_else(|| path.to_path_buf(), Path::to_path_buf),
        _ => path.to_path_buf(),
    })
}

fn add(ctx: &Ctx<'_>, state: &State, registry: &mut Registry, path: &Path) -> Result<Ran> {
    if !path.join("Package.swift").is_file() {
        return Err(Error::usage(format!(
            "{} has no Package.swift",
            path.display()
        )));
    }
    let repo = &repository(ctx, path)?;
    let mut lines = Vec::new();
    if !registry.repos.iter().any(|r| r == repo) {
        registry.repos.push(repo.clone());
        registry.save(ctx.fs, &ctx.paths)?;
    }
    if let Some(file) = exclude(ctx, repo)? {
        lines.push(format!("added /.build to {}", file.display()));
    }
    // The agent is what links worktrees made later, so `add` loads it.
    if let Some(note) = crate::agent::rewatch_note(ctx, true) {
        lines.push(note);
    }
    let swept = sweep(ctx, state);
    lines.extend(swept.lines());
    lines.push(format!(
        "{}: every worktree's free .build is linked, now and as worktrees are made",
        repo.display()
    ));
    Ok((lines, vec![("sweep".to_owned(), swept.to_json())]))
}

fn link(ctx: &Ctx<'_>, registry: &mut Registry, package: &Path) -> Result<Ran> {
    let mut lines = Vec::new();
    let (word, text) = match link_one(ctx, package)? {
        Outcome::Left(why) => return Err(Error::new(format!("not linked: {why}"))),
        Outcome::Linked => (
            "linked",
            format!(
                "linked {} to {}",
                package.join(LINKED).display(),
                link_value(&ctx.paths, package).display()
            ),
        ),
        Outcome::Already => (
            "already",
            format!("{} is already linked", package.join(LINKED).display()),
        ),
    };
    // Both, not either: a package linked again is no longer missing.
    if registry.remember(package) | registry.found(package) {
        registry.save(ctx.fs, &ctx.paths)?;
    }
    if let Some(file) = exclude(ctx, package)? {
        lines.push(format!("added /.build to {}", file.display()));
    }
    lines.push(text);
    Ok((lines, vec![("outcome".to_owned(), Json::str(word))]))
}

fn unlink(ctx: &Ctx<'_>, registry: &mut Registry, package: &Path) -> Result<Ran> {
    let mut lines = Vec::new();
    let removed =
        ctx.fs.symlink_metadata(package).is_ok_and(|m| m.is_dir()) && unlink_one(ctx, package)?;
    if registry.packages.iter().any(|p| p == package) {
        registry.packages.retain(|p| p != package);
        registry.save(ctx.fs, &ctx.paths)?;
        if line_needed(ctx, registry, package) {
            lines.push(
                "info/exclude kept: other worktrees of the repository use its line".to_owned(),
            );
        } else if let Err(e) = unexclude(ctx, package) {
            lines.push(format!("info/exclude kept: {}", e.message()));
        }
    }
    let build = package.join(LINKED);
    lines.push(if !removed {
        format!(
            "{} is not dev-cache's link; nothing removed",
            build.display()
        )
    } else if registry.repos.iter().any(|r| worktree_of(ctx, r, package)) {
        format!(
            "removed the link {}; as a worktree of an added repository it is linked again \
             within a minute (`swiftpm remove` the repository first)",
            build.display()
        )
    } else {
        format!(
            "removed the link {}; the next build makes a folder there",
            build.display()
        )
    });
    Ok((lines, vec![("removed".to_owned(), Json::Bool(removed))]))
}

/// Whether a package dev-cache still links, or will, needs the line
/// `package` has in `info/exclude`: the worktrees of one repository share
/// the file and the line. `package` itself counts when it is a worktree of
/// an added repository, which the sweep links again. When git cannot tell,
/// the line stays: a spare line only ignores a `.build` that is not there.
fn line_needed(ctx: &Ctx<'_>, registry: &Registry, package: &Path) -> bool {
    let Ok(Some(mine)) = exclude_entry(ctx, package) else {
        return false;
    };
    let mut failed = Vec::new();
    let others = candidates(ctx, registry, &mut failed);
    !failed.is_empty()
        || others
            .iter()
            .any(|p| exclude_entry(ctx, p).map_or(true, |e| e.as_ref() == Some(&mine)))
}

fn worktree_of(ctx: &Ctx<'_>, repo: &Path, path: &Path) -> bool {
    worktrees(ctx, repo).is_ok_and(|w| w.iter().any(|w| w == path))
}

#[cfg(test)]
mod tests;
