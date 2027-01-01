//! The optional uv and uvx links to dev-cache.

use std::env;
use std::ffi::OsString;
use std::fs;
use std::io::Write as _;
use std::os::unix::fs::{DirBuilderExt as _, MetadataExt as _};
use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

/// Find a real executable beyond the links, including when PATH repeats them.
fn program(name: &str) -> Option<PathBuf> {
    let own = env::current_exe().ok()?.metadata().ok()?;
    real_program(&crate::fs::RealFs, name, &path_dirs(), &[], Some(&own))
}

pub fn path_dirs() -> Vec<PathBuf> {
    env::split_paths(&env::var_os("PATH").unwrap_or_default())
        .filter(|dir| dir.is_absolute())
        .collect()
}

pub fn real_program(
    fs: &dyn crate::fs::Fs,
    name: &str,
    dirs: &[PathBuf],
    avoid: &[&Path],
    own: Option<&fs::Metadata>,
) -> Option<PathBuf> {
    crate::programs::find_matching(fs, name, dirs, avoid, |p, m| {
        !p.ends_with("dev-cache") && own.is_none_or(|o| (m.dev(), m.ino()) != (o.dev(), o.ino()))
    })
}

/// Replace a uv invocation before the CLI reads any non-Unicode arguments.
pub fn dispatch() -> Option<ExitCode> {
    let mut args = env::args_os();
    let exe = args.next()?;
    let name = Path::new(&exe).file_name()?.to_str()?;
    if !matches!(name, "uv" | "uvx") {
        return None;
    }
    let Some(real) = program(name) else {
        let _ = writeln!(std::io::stderr(), "dev-cache: no other {name} on PATH");
        return Some(ExitCode::from(127));
    };
    let mut command = Command::new(real);
    let args: Vec<_> = args.collect();
    if let Some(options) = options(name, &args)
        && let Some(home) = absolute("HOME")
    {
        if let Some(cache) = cache_dir(&options, &home) {
            // An environment override would leak into a nested uv invocation.
            command.arg("--cache-dir").arg(cache);
        }
        // uv also writes a lock in the tools directory, even with --no-cache.
        if options.tool
            && env::var_os("UV_TOOL_DIR").is_none()
            && env::var_os("XDG_DATA_HOME").is_none()
            && !writable(&home.join(".local/share/uv/tools"))
            && let Some(tools) = fallback(&home, "dev-cache-uv-tools")
        {
            command.env("UV_TOOL_DIR", tools);
        }
    }
    let error = command.args(args).exec();
    let _ = writeln!(std::io::stderr(), "dev-cache: cannot run {name}: {error}");
    Some(ExitCode::from(126))
}

fn absolute(key: &str) -> Option<PathBuf> {
    env::var_os(key)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

// Mode bits alone cannot tell whether the caller's sandbox allows writes.
// Probe the nearest existing parent when uv has yet to create its cache.
fn writable(path: &Path) -> bool {
    let Some(dir) = path.ancestors().find(|p| {
        !matches!(
            p.symlink_metadata(), Err(e) if e.kind() == std::io::ErrorKind::NotFound
        )
    }) else {
        return false;
    };
    let probe = dir.join(format!(".dev-cache-probe-{}", std::process::id()));
    fs::File::create_new(&probe).is_ok() && fs::remove_file(probe).is_ok()
}

fn fallback(home: &Path, name: &str) -> Option<PathBuf> {
    let tmp = absolute("TMPDIR")?;
    let parent = tmp.metadata().ok()?;
    if parent.mode() & 0o022 != 0 || parent.uid() != home.metadata().ok()?.uid() {
        return None;
    }
    let dir = tmp.join(name);
    let _ = fs::DirBuilder::new().mode(0o700).create(&dir);
    let meta = dir.symlink_metadata().ok()?;
    (meta.is_dir() && meta.uid() == parent.uid() && meta.mode() & 0o777 == 0o700 && writable(&dir))
        .then_some(dir)
}

fn cache_dir(options: &Options<'_>, home: &Path) -> Option<PathBuf> {
    let normal = home.join(".cache/uv");
    if options.explicit
        || (!options.isolated && writable(&normal))
        || !implicit_cache(options, &normal)
    {
        return None;
    }
    if options.isolated {
        let dir = home.join("dev-cache/uv-isolated");
        let _ = fs::create_dir(&dir);
        if dir.symlink_metadata().is_ok_and(|m| m.is_dir()) && writable(&dir) {
            return Some(dir);
        }
    }
    fallback(home, "dev-cache-uv")
}

// Ask uv rather than interpreting project, user and system TOML ourselves.
// A failed or unfamiliar answer leaves the user's settings alone.
fn implicit_cache(options: &Options<'_>, normal: &Path) -> bool {
    let Some(uv) = program("uv") else {
        return false;
    };
    let mut query = Command::new(uv);
    query.args(["cache", "dir"]).args(&options.config);
    if options.tool {
        // Tool commands ignore project configuration.
        query.args(["--project", "/"]);
    }
    let Ok(result) = query.output() else {
        return false;
    };
    result.status.success()
        && result.stdout.strip_suffix(b"\n") == Some(normal.as_os_str().as_encoded_bytes())
}

struct Options<'a> {
    config: Vec<&'a OsString>,
    tool: bool,
    isolated: bool,
    explicit: bool,
}

// Only options which consume the next word affect where the child command starts.
const VALUES: &str = "
    --directory --project --config-file --color --tls-ca-store --allow-insecure-host
    --extra --no-extra --group --no-group --only-group --no-editable-package --env-file
    --with --with-editable --with-requirements --package --python-platform --python
    --index --default-index --index-url --extra-index-url --find-links --index-strategy
    --keyring-provider --upgrade-package --upgrade-group --resolution --prerelease
    --prerelease-package --fork-strategy --exclude-newer --exclude-newer-package
    --no-sources-package --reinstall-package --link-mode --config-setting --config-settings
    --config-settings-package --no-build-isolation-package --no-build-package
    --no-binary-package --refresh-package --from --constraints --build-constraints
    --overrides --torch-backend --cache-dir";

fn options<'a>(name: &str, args: &'a [OsString]) -> Option<Options<'a>> {
    let mut config = Vec::new();
    let mut project = Vec::new();
    let mut command = if name == "uvx" { "tool run" } else { "" };
    let mut isolated = false;
    let mut explicit = ["UV_CACHE_DIR", "UV_NO_CACHE", "XDG_CACHE_HOME"]
        .iter()
        .any(|key| env::var_os(key).is_some());
    let mut words = args.iter();
    while let Some(arg) = words.next() {
        let text = arg.to_string_lossy();
        let word = text.as_ref();
        match word {
            "--" => break,
            "--help" | "--version" => return None,
            "help" if command.is_empty() => return None,
            "--isolated" if command == "run" => isolated = true,
            _ if word.starts_with("--") => {
                let key = word.split('=').next().unwrap_or_default();
                explicit |= matches!(key, "--cache-dir" | "--no-cache");
                let value = if key == word && VALUES.split_ascii_whitespace().any(|v| v == key) {
                    words.next()
                } else {
                    None
                };
                let settings = match key {
                    "--project" => &mut project,
                    "--directory" | "--config-file" | "--no-config" => &mut config,
                    _ => continue,
                };
                settings.push(arg);
                settings.extend(value);
            }
            _ if word.starts_with('-') && word != "-" => {
                let mut flags = word.chars().skip(1);
                while let Some(flag) = flags.next() {
                    if matches!(flag, 'h' | 'V') {
                        return None;
                    }
                    explicit |= flag == 'n';
                    if "wcbifPCp".contains(flag) {
                        if flags.next().is_none() {
                            words.next();
                        }
                        break;
                    }
                }
            }
            _ => {
                command = match (command, word) {
                    ("", "run") => "run",
                    ("", "tool") => "tool",
                    ("tool", "run") => "tool run",
                    ("run" | "tool run", _) => break,
                    _ => "other",
                }
            }
        }
    }
    let tool = command == "tool run";
    if !tool {
        config.extend(project);
    }
    Some(Options {
        isolated: isolated || tool,
        explicit,
        tool,
        config,
    })
}
