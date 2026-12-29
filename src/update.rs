//! Explicit, source-built updates. The running (old) program owns the swap,
//! checks and rollback; a broken replacement need not be able to run.
mod source;
mod swap;

use std::fs::{self, File};
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::output::{Prompt, Report};
use crate::{agent, lock, recovering, sys};

const VERSION: &str = env!("CARGO_PKG_VERSION");
const COMMIT: &str = env!("DEV_CACHE_COMMIT");
const RELEASE: bool =
    matches!(option_env!("DEV_CACHE_RELEASE"), Some(r) if matches!(r.as_bytes(), b"1"));
const DIRTY: bool =
    matches!(option_env!("DEV_CACHE_DIRTY"), Some(d) if matches!(d.as_bytes(), b"1"));

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Options {
    Check,
    Release { force: bool },
    Local(PathBuf),
    Rollback,
}

pub struct Silent;
impl Prompt for Silent {
    fn interactive(&self) -> bool {
        false
    }
    fn ask(&self, _: &str) -> std::io::Result<String> {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

fn identity(version: &str, commit: &str, release: bool, dirty: bool) -> Json {
    Json::obj([
        ("version", Json::str(version)),
        ("commit", Json::str(commit)),
        ("release", Json::Bool(release)),
        ("dirty", Json::Bool(dirty)),
    ])
}

fn label(build: &Json) -> String {
    let field = |key| build.get(key).and_then(Json::as_str).unwrap_or("unknown");
    let source = if build.get("release") == Some(&Json::Bool(true)) {
        "release"
    } else if build.get("dirty") == Some(&Json::Bool(true)) {
        "local build, not a release; includes uncommitted changes"
    } else {
        "local build, not a release"
    };
    format!("{} ({}; {source})", field("version"), field("commit"))
}

pub fn version() -> Report {
    let build = identity(VERSION, COMMIT, RELEASE, DIRTY);
    Report::ok(vec![format!("dev-cache {}", label(&build))], build)
}

fn io(why: &str) -> impl Fn(std::io::Error) -> Error + '_ {
    move |e| Error::new(format!("{why}: {e}"))
}

fn checked(cmd: &mut Command, why: &str) -> Result<String> {
    let output = cmd.stdin(Stdio::null()).output().map_err(io(why))?;
    if !output.status.success() {
        let detail = String::from_utf8_lossy(&output.stderr);
        // Cargo prints progress before a compiler or codesign failure.
        let mut lines = detail.lines().map(str::trim).filter(|s| !s.is_empty());
        let message = lines
            .clone()
            .find(|s| {
                s.starts_with("error") || s.starts_with("fatal:") || s.starts_with("install:")
            })
            .or_else(|| lines.next_back())
            .unwrap_or("command failed");
        return Err(Error::new(format!("{why}: {message}")));
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn installer() -> Command {
    let mut cmd = Command::new("/bin/bash");
    cmd.args(["-c", include_str!("../scripts/install.sh"), "install.sh"]);
    cmd
}

fn signing_identity() -> Result<String> {
    let identity = checked(
        installer().arg("--identity"),
        "check SIGN_IDENTITY and the local certificate (README: Signing identity)",
    )?;
    if identity.len() != 40 || !identity.bytes().all(|c| c.is_ascii_hexdigit()) {
        return Err(Error::new(
            "update requires a local certificate; set SIGN_IDENTITY, not ad hoc signing",
        ));
    }
    Ok(identity)
}

fn safe(ctx: &Ctx<'_>) -> Result<()> {
    if !ctx.paths.may_reach(&ctx.exe)
        || agent::other_copy(ctx).is_some()
        || agent::program(ctx).is_none()
    {
        return Err(Error::new(
            "run update with the service's installed copy after dev-cache init",
        ));
    }
    if recovering::wanted(ctx) || recovering::now(ctx).is_some() {
        return Err(Error::new(
            "eject or recovery in progress; wait for it to finish and retry",
        ));
    }
    Ok(())
}

fn ready(ctx: &Ctx<'_>) -> Result<lock::Lock> {
    let guard = lock::acquire(&ctx.paths, ctx.sys, Duration::ZERO)
        .map_err(|e| e.with_note("wait for the current command to finish and retry update"))?;
    safe(ctx)?;
    Ok(guard)
}

// Only the mount table and device nodes, never a lookup on the volume.
// A reattach with the same name can reuse a device number.
fn disks(ctx: &Ctx<'_>) -> Result<Vec<(PathBuf, SystemTime)>> {
    let table = sys::run_within(Path::new("/sbin/mount"), &[], Duration::from_secs(10))?;
    if !table.status.success() {
        return Err(Error::new(
            "cannot list mounted disks; check the disk and retry",
        ));
    }
    let mut result = Vec::new();
    for line in String::from_utf8_lossy(&table.stdout).lines() {
        let Some((device, rest)) = line.split_once(" on ") else {
            continue;
        };
        let Some((mount, _)) = rest.rsplit_once(" (") else {
            continue;
        };
        let mount = Path::new(mount);
        if mount.parent() == Some(ctx.paths.volumes_dir())
            && mount
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| ctx.paths.is_candidate_mount_name(n))
        {
            let when = fs::metadata(device)
                .and_then(|m| m.created())
                .map_err(io("cannot identify disk; reconnect and retry"))?;
            result.push((mount.to_owned(), when));
        }
    }
    result.sort();
    Ok(result)
}

struct Work(PathBuf);
impl Work {
    fn new(parent: &Path) -> Result<Self> {
        let path = parent.join(format!(
            "update-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_nanos()
        ));
        fs::DirBuilder::new()
            .mode(0o700)
            .create(&path)
            .map_err(io("cannot create private update folder"))?;
        Ok(Self(path))
    }
}
impl Drop for Work {
    fn drop(&mut self) {
        if !self.0.as_os_str().is_empty() {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn confirm(prompt: &dyn Prompt, force: bool) -> Result<()> {
    if force {
        return Ok(());
    }
    let warning = "the release may lose your local hotfix";
    if !prompt.interactive() {
        return Err(Error::new(format!(
            "{warning}; retry with --force to replace it"
        )));
    }
    let answer = prompt
        .ask(&format!("{warning}; replace it? [y/N] "))
        .map_err(io("cannot read confirmation"))?;
    if matches!(answer.to_ascii_lowercase().as_str(), "y" | "yes") {
        Ok(())
    } else {
        Err(Error::new("local build kept; nothing installed"))
    }
}

fn internal(ctx: &Ctx<'_>, path: &Path) -> Result<()> {
    let home = fs::metadata(ctx.paths.home()).map_err(io("cannot locate home"))?;
    let nearest = path
        .ancestors()
        .find(|p| p.symlink_metadata().is_ok())
        .unwrap_or(path);
    let real = fs::canonicalize(nearest).map_err(io("cannot resolve update folder"))?;
    if !ctx.paths.may_reach(path)
        || real.starts_with(ctx.paths.volumes_dir())
        || fs::metadata(&real)
            .map_err(io("cannot check update location"))?
            .dev()
            != home.dev()
    {
        return Err(Error::new(format!(
            "move {} onto the internal disk and retry",
            path.display()
        )));
    }
    Ok(())
}

pub fn run(ctx: &Ctx<'_>, options: &Options, prompt: &dyn Prompt) -> Result<Report> {
    let cache = ctx.paths.home().join("Library/Caches/dev-cache");
    let pins = ctx.paths.state_dir().join("release-commits");
    let rollback = *options == Options::Rollback;
    if !rollback {
        checked(
            Command::new(crate::programs::locate("git")).arg("--version"),
            "install git and retry",
        )?;
    }
    if *options == Options::Check {
        let source = source::newest(&cache, &pins)?;
        return Ok(availability(&source));
    }
    safe(ctx)?;
    internal(ctx, &ctx.exe)?;
    internal(ctx, &ctx.paths.state_dir())?;
    let before = disks(ctx)?;
    let mut source = match options {
        Options::Local(path) => {
            source::remote_tags()?;
            Some(source::local(path)?)
        }
        Options::Release { .. } => Some(source::newest(&cache, &pins)?),
        Options::Rollback => None,
        Options::Check => return Err(Error::usage("use update --check alone")),
    };
    if let Some(s) = &source
        && s.current()
    {
        return Ok(availability(s));
    }
    let sign = if rollback {
        None
    } else {
        checked(
            Command::new(crate::programs::locate("cargo"))
                .env_remove("CARGO_HOME")
                .current_dir(ctx.paths.home())
                .arg("--version"),
            "install cargo and retry",
        )?;
        Some(signing_identity()?)
    };
    drop(ready(ctx)?);
    let guard = File::options()
        .create(true)
        .truncate(false)
        .write(true)
        .open(ctx.paths.state_dir().join("update.lock"))
        .map_err(io("cannot open update lock"))?;
    guard
        .try_lock()
        .map_err(|_| Error::new("another update is running; wait for it and retry"))?;
    let plan = swap::Plan::capture(ctx, before)?;
    if let (Some(s), Some(cert)) = (&mut source, sign) {
        internal(ctx, &cache.join("source"))?;
        fs::create_dir_all(&cache).map_err(io("cannot create internal source cache"))?;
        let work = Work::new(&cache)?;
        if let Options::Release { force } = options {
            let contains = s.fetch(&work.0, &pins)?;
            if RELEASE && !contains {
                return Err(Error::new(
                    "release does not descend from this version; check the tag",
                ));
            }
            if !RELEASE && (!contains || DIRTY) {
                confirm(prompt, *force)?;
            }
        }
        let build = identity(&s.version, &s.commit, s.release, s.dirty);
        prompt.say(&format!("Building {}", label(&build)));
        let staged = s.build(&work.0, &cert)?;
        plan.install(ctx, &staged, &build, None)
    } else {
        plan.rollback(ctx)
    }
}

fn availability(source: &source::Source) -> Report {
    let state = if source.current() {
        "already current"
    } else {
        "latest release"
    };
    Report::ok(
        vec![format!(
            "dev-cache {}: {state} v{} ({})",
            label(&version().json),
            source.version,
            source.commit
        )],
        Json::obj([
            ("installed", version().json),
            (
                "latest",
                identity(&source.version, &source.commit, true, false),
            ),
            ("current", Json::Bool(source.current())),
        ]),
    )
}

pub fn acknowledge(ctx: &Ctx<'_>) {
    let dir = ctx.paths.state_dir();
    if let Ok(request) = fs::read_to_string(dir.join("update-request"))
        && request
            .split_once('\n')
            .is_some_and(|(_, build)| build == version().json.to_line())
    {
        let _ = ctx
            .fs
            .write_atomic(&dir.join("update-receipt"), request.as_bytes());
    }
}
