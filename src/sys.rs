//! External commands (`go`, `launchctl`, `diskutil`, `lsof`, `ps`) behind a
//! trait so tests can replace them and inject failures.
//!
//! With `DEV_CACHE_SANDBOX=<dir>` the real implementation keeps every
//! login-session effect (`launchctl` environment and agents) and the process
//! probe inside `<dir>`, so host integration tests never reach the real
//! session. Volume commands stay real: tests use their own disk images.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::time::{Duration, SystemTime};

use crate::error::{Error, Result};
use crate::paths::AGENT_LABEL;

/// Environment variable that turns on the sandbox (tests only).
pub const SANDBOX_ENV: &str = "DEV_CACHE_SANDBOX";

/// A process that blocks a switch or an eject.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct Proc {
    /// Process id.
    pub pid: u32,
    /// Command name.
    pub name: String,
}

/// Everything the tool asks of the operating system.
pub trait Sys {
    /// The APFS volume UUID of the volume mounted at `mount`.
    ///
    /// # Errors
    /// When `diskutil` fails or prints no UUID.
    fn volume_uuid(&self, mount: &Path) -> Result<String>;

    /// The first line `<program> --version` prints, run in `dir` so that a
    /// toolchain file in the current folder does not choose the version.
    ///
    /// # Errors
    /// When the program is missing or fails.
    fn program_version(&self, program: &str, dir: &Path) -> Result<String>;

    /// `go env <var>`: the value Go uses.
    ///
    /// # Errors
    /// When `go` is missing or fails.
    fn go_env(&self, var: &str) -> Result<String>;

    /// The value of `var` in Go's env file (`go env GOENV`); `None` when
    /// unset there, even though `go env <var>` then prints a default.
    ///
    /// # Errors
    /// When `go` fails, Go's env file is turned off, or it cannot be read.
    fn go_env_file_value(&self, var: &str) -> Result<Option<String>>;

    /// `go env -w <var>=<value>`.
    ///
    /// # Errors
    /// When `go` fails.
    fn go_env_set(&self, var: &str, value: &str) -> Result<()>;

    /// `go env -u <var>`.
    ///
    /// # Errors
    /// When `go` fails.
    fn go_env_unset(&self, var: &str) -> Result<()>;

    /// `launchctl getenv`; `None` when unset.
    ///
    /// # Errors
    /// When `launchctl` fails.
    fn launchctl_getenv(&self, var: &str) -> Result<Option<String>>;

    /// `launchctl setenv`.
    ///
    /// # Errors
    /// When `launchctl` fails.
    fn launchctl_setenv(&self, var: &str, value: &str) -> Result<()>;

    /// `launchctl unsetenv`.
    ///
    /// # Errors
    /// When `launchctl` fails.
    fn launchctl_unsetenv(&self, var: &str) -> Result<()>;

    /// Loads the LaunchAgent into the login session.
    ///
    /// # Errors
    /// When `launchctl bootstrap` fails.
    fn agent_load(&self, plist: &Path) -> Result<()>;

    /// Unloads the LaunchAgent; succeeds when it is not loaded.
    ///
    /// # Errors
    /// When `launchctl bootout` fails for another reason.
    fn agent_unload(&self) -> Result<()>;

    /// Whether the LaunchAgent is loaded.
    ///
    /// # Errors
    /// When `launchctl` cannot be run.
    fn agent_loaded(&self) -> Result<bool>;

    /// Running processes whose command name is one of `names`.
    ///
    /// # Errors
    /// When `ps` fails.
    fn processes_named(&self, names: &[&str]) -> Result<Vec<Proc>>;

    /// Processes with a file open under `dir`.
    ///
    /// # Errors
    /// When `lsof` fails.
    fn open_files_under(&self, dir: &Path) -> Result<Vec<Proc>>;

    /// `diskutil verifyVolume`.
    ///
    /// # Errors
    /// When verification fails; the message carries `diskutil`'s output.
    fn verify_volume(&self, mount: &Path) -> Result<()>;

    /// `diskutil unmount` of one volume (never the whole disk).
    ///
    /// # Errors
    /// When `diskutil` refuses.
    fn unmount_volume(&self, mount: &Path) -> Result<()>;

    /// The current time.
    fn now(&self) -> SystemTime {
        SystemTime::now()
    }

    /// Sleeps; tests make it instant.
    fn sleep(&self, d: Duration) {
        std::thread::sleep(d);
    }
}

/// The real operating system, optionally sandboxed.
#[derive(Debug, Clone, Default)]
pub struct RealSys {
    sandbox: Option<PathBuf>,
}

impl RealSys {
    /// The real system; `sandbox` keeps session effects in a folder.
    #[must_use]
    pub const fn new(sandbox: Option<PathBuf>) -> Self {
        Self { sandbox }
    }

    fn sandbox_env_file(&self, var: &str) -> Option<PathBuf> {
        self.sandbox
            .as_ref()
            .map(|s| s.join("launchctl/env").join(var))
    }
}

fn run(program: &str, args: &[&str]) -> Result<Output> {
    Command::new(program)
        .args(args)
        .output()
        .map_err(|e| Error::new(format!("cannot run {program}: {e}")))
}

fn run_ok(program: &str, args: &[&str]) -> Result<String> {
    let out = run(program, args)?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(Error::new(format!(
            "{program} {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        )))
    }
}

fn uid() -> Result<String> {
    Ok(run_ok("/usr/bin/id", &["-u"])?.trim().to_owned())
}

fn path_arg(path: &Path) -> Result<&str> {
    path.to_str()
        .ok_or_else(|| Error::new(format!("path is not UTF-8: {}", path.display())))
}

fn sandbox_io(action: &str, path: &Path) -> impl FnOnce(std::io::Error) -> Error {
    let path = path.to_path_buf();
    let action = action.to_owned();
    move |e| Error::io(&action, &path, &e)
}

/// A field of `diskutil info` output, such as `Volume UUID`.
#[must_use]
pub fn parse_info_field(info: &str, field: &str) -> Option<String> {
    info.lines().find_map(|line| {
        let (key, value) = line.split_once(':')?;
        (key.trim() == field)
            .then(|| value.trim().to_owned())
            .filter(|v| !v.is_empty())
    })
}

/// Parses `diskutil info` output for the volume UUID.
#[must_use]
pub fn parse_volume_uuid(info: &str) -> Option<String> {
    parse_info_field(info, "Volume UUID")
}

/// The (major, minor) version in a `--version` line such as
/// `cargo 1.98.1 (abc123 2026-10-01)`: the first word that starts with a
/// digit.
#[must_use]
pub fn parse_version(line: &str) -> Option<(u32, u32)> {
    let word = line
        .split_whitespace()
        .find(|w| w.starts_with(|c: char| c.is_ascii_digit()))?;
    let mut parts = word.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts
        .next()?
        .split(|c: char| !c.is_ascii_digit())
        .next()?
        .parse()
        .ok()?;
    Some((major, minor))
}

fn is_mount_point(path: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    let parent = path.parent().unwrap_or(path);
    match (fs::metadata(path), fs::metadata(parent)) {
        (Ok(m), Ok(p)) => m.dev() != p.dev(),
        _ => false,
    }
}

/// Parses `ps -axo pid=,comm=` output, keeping processes named in `names`.
#[must_use]
pub fn parse_ps(output: &str, names: &[&str]) -> Vec<Proc> {
    output
        .lines()
        .filter_map(|line| {
            let (pid, comm) = line.trim_start().split_once(char::is_whitespace)?;
            let name = Path::new(comm.trim()).file_name()?.to_str()?;
            names
                .contains(&name)
                .then(|| {
                    Some(Proc {
                        pid: pid.parse().ok()?,
                        name: name.to_owned(),
                    })
                })
                .flatten()
        })
        .collect()
}

/// Parses `lsof -F pcn` output, keeping processes with a file under `dir`.
#[must_use]
pub fn parse_lsof(output: &str, dir: &Path) -> Vec<Proc> {
    let mut found = Vec::new();
    let mut pid = 0;
    let mut name = String::new();
    for line in output.lines() {
        let mut chars = line.chars();
        match chars.next() {
            Some('p') => pid = chars.as_str().parse().unwrap_or(0),
            Some('c') => chars.as_str().clone_into(&mut name),
            Some('n') if Path::new(chars.as_str()).starts_with(dir) => {
                let proc = Proc {
                    pid,
                    name: name.clone(),
                };
                if !found.contains(&proc) {
                    found.push(proc);
                }
            }
            _ => {}
        }
    }
    found.sort();
    found
}

impl Sys for RealSys {
    fn volume_uuid(&self, mount: &Path) -> Result<String> {
        let info = run_ok("/usr/sbin/diskutil", &["info", path_arg(mount)?])?;
        parse_volume_uuid(&info)
            .ok_or_else(|| Error::new(format!("no volume UUID for {}", mount.display())))
    }

    fn program_version(&self, program: &str, dir: &Path) -> Result<String> {
        // rustup sets RUSTUP_TOOLCHAIN for everything a toolchain binary
        // starts, and it beats both the default and toolchain files.
        let out = Command::new(program)
            .arg("--version")
            .current_dir(dir)
            .env_remove("RUSTUP_TOOLCHAIN")
            .output()
            .map_err(|e| Error::new(format!("cannot run {program}: {e}")))?;
        if !out.status.success() {
            return Err(Error::new(format!(
                "{program} --version failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            )));
        }
        Ok(String::from_utf8_lossy(&out.stdout)
            .lines()
            .next()
            .unwrap_or_default()
            .to_owned())
    }

    fn go_env(&self, var: &str) -> Result<String> {
        Ok(run_ok("go", &["env", var])?
            .trim_end_matches('\n')
            .to_owned())
    }

    fn go_env_file_value(&self, var: &str) -> Result<Option<String>> {
        let file = self.go_env("GOENV")?;
        if file.is_empty() || file == "off" {
            return Err(Error::new(
                "Go's env file is turned off (GOENV=off); go env -w cannot work",
            ));
        }
        let file = PathBuf::from(file);
        match fs::read_to_string(&file) {
            Ok(text) => Ok(crate::goenv::env_file_value(&text, var)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(Error::io("read", &file, &e)),
        }
    }

    fn go_env_set(&self, var: &str, value: &str) -> Result<()> {
        run_ok("go", &["env", "-w", &format!("{var}={value}")]).map(drop)
    }

    fn go_env_unset(&self, var: &str) -> Result<()> {
        run_ok("go", &["env", "-u", var]).map(drop)
    }

    fn launchctl_getenv(&self, var: &str) -> Result<Option<String>> {
        let value = if let Some(file) = self.sandbox_env_file(var) {
            match fs::read_to_string(&file) {
                Ok(v) => v,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(Error::io("read", &file, &e)),
            }
        } else {
            run_ok("/bin/launchctl", &["getenv", var])?
        };
        let value = value.trim_end_matches('\n');
        Ok((!value.is_empty()).then(|| value.to_owned()))
    }

    fn launchctl_setenv(&self, var: &str, value: &str) -> Result<()> {
        if let Some(file) = self.sandbox_env_file(var) {
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir).map_err(sandbox_io("create", dir))?;
            }
            return fs::write(&file, value).map_err(sandbox_io("write", &file));
        }
        run_ok("/bin/launchctl", &["setenv", var, value]).map(drop)
    }

    fn launchctl_unsetenv(&self, var: &str) -> Result<()> {
        if let Some(file) = self.sandbox_env_file(var) {
            return match fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(Error::io("remove", &file, &e))
                }
                _ => Ok(()),
            };
        }
        run_ok("/bin/launchctl", &["unsetenv", var]).map(drop)
    }

    fn agent_load(&self, plist: &Path) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("launchctl/loaded");
            if let Some(dir) = file.parent() {
                fs::create_dir_all(dir).map_err(sandbox_io("create", dir))?;
            }
            return fs::write(&file, path_arg(plist)?).map_err(sandbox_io("write", &file));
        }
        match run_ok(
            "/bin/launchctl",
            &["bootstrap", &format!("gui/{}", uid()?), path_arg(plist)?],
        ) {
            // bootstrap fails with "5: Input/output error" when the job is
            // already loaded; that is the state we want.
            Err(_) if self.agent_loaded()? => Ok(()),
            other => other.map(drop),
        }
    }

    fn agent_unload(&self) -> Result<()> {
        if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("launchctl/loaded");
            return match fs::remove_file(&file) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                    Err(Error::io("remove", &file, &e))
                }
                _ => Ok(()),
            };
        }
        if !self.agent_loaded()? {
            return Ok(());
        }
        run_ok(
            "/bin/launchctl",
            &["bootout", &format!("gui/{}/{AGENT_LABEL}", uid()?)],
        )?;
        // launchd finishes a bootout after the command returns; a bootstrap
        // issued before that fails, so wait (bounded) until the job is gone.
        for _ in 0..50 {
            if !self.agent_loaded()? {
                break;
            }
            self.sleep(Duration::from_millis(100));
        }
        Ok(())
    }

    fn agent_loaded(&self) -> Result<bool> {
        if let Some(sandbox) = &self.sandbox {
            return Ok(sandbox.join("launchctl/loaded").exists());
        }
        let out = run(
            "/bin/launchctl",
            &["print", &format!("gui/{}/{AGENT_LABEL}", uid()?)],
        )?;
        Ok(out.status.success())
    }

    fn processes_named(&self, names: &[&str]) -> Result<Vec<Proc>> {
        let listing = if let Some(sandbox) = &self.sandbox {
            let file = sandbox.join("processes");
            match fs::read_to_string(&file) {
                Ok(text) => text,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
                Err(e) => return Err(Error::io("read", &file, &e)),
            }
        } else {
            run_ok("/bin/ps", &["-axo", "pid=,comm="])?
        };
        Ok(parse_ps(&listing, names))
    }

    fn open_files_under(&self, dir: &Path) -> Result<Vec<Proc>> {
        // Resolve symlinks (`/tmp` → `/private/tmp`): lsof prints real paths.
        let dir = fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
        // `-w` silences warnings; exit status 1 only means "nothing listed".
        let out = run("/usr/sbin/lsof", &["-n", "-P", "-w", "-F", "pcn"])?;
        Ok(parse_lsof(&String::from_utf8_lossy(&out.stdout), &dir))
    }

    fn verify_volume(&self, mount: &Path) -> Result<()> {
        // verifyVolume unmounts the volume to check it and does not always
        // mount it back where it was (seen with custom mount points), so
        // remember the device and put it back ourselves.
        let info = run_ok("/usr/sbin/diskutil", &["info", path_arg(mount)?])?;
        let device = parse_info_field(&info, "Device Identifier")
            .ok_or_else(|| Error::new(format!("no device for {}", mount.display())))?;
        let verified = run_ok("/usr/sbin/diskutil", &["verifyVolume", &device]);
        if !is_mount_point(mount) {
            let _ = fs::create_dir_all(mount);
            let at_place = ["mount", "-mountPoint", path_arg(mount)?, &device];
            run_ok("/usr/sbin/diskutil", &at_place)
                .or_else(|_| run_ok("/usr/sbin/diskutil", &["mount", &device]))
                .map_err(|e| {
                    Error::new(format!(
                        "{} was not mounted back after verification: {e}",
                        mount.display()
                    ))
                })?;
            if !is_mount_point(mount) {
                return Err(Error::new(format!(
                    "the volume came back at another place than {}; run `dev-cache switch` again",
                    mount.display()
                )));
            }
        }
        verified.map(drop)
    }

    fn unmount_volume(&self, mount: &Path) -> Result<()> {
        run_ok("/usr/sbin/diskutil", &["unmount", path_arg(mount)?]).map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn parses_diskutil_info() {
        let info = "   Volume Name:               devcache\n   Volume UUID:               ABC-123\n   Disk / Partition UUID:     X\n";
        assert_eq!(parse_volume_uuid(info).as_deref(), Some("ABC-123"));
        assert_eq!(parse_volume_uuid("   Volume UUID:   \n"), None);
        assert_eq!(parse_volume_uuid("nothing"), None);
        let info = "   Device Identifier:         disk8s1\n";
        assert_eq!(
            parse_info_field(info, "Device Identifier").as_deref(),
            Some("disk8s1")
        );
        assert!(!is_mount_point(Path::new("/nonexistent/x")));
    }

    #[test]
    fn parses_ps_output() {
        let out = "  1 /sbin/launchd\n 42 /opt/homebrew/bin/go\n 43 go\n 44 gopls\n bad line\n 45 /x/tart\n 46 /Volumes/My Shared Files/go/bin/go\n";
        let procs = parse_ps(out, &["go", "tart"]);
        assert_eq!(
            procs,
            vec![
                Proc {
                    pid: 42,
                    name: "go".into()
                },
                Proc {
                    pid: 43,
                    name: "go".into()
                },
                Proc {
                    pid: 45,
                    name: "tart".into()
                },
                Proc {
                    pid: 46,
                    name: "go".into()
                },
            ]
        );
    }

    #[test]
    fn parses_lsof_output() {
        let out = "p10\ncgo\nf1\nn/dev/null\nn/v/dev-cache/a\nn/v/dev-cache/b\np11\nctart\nn/other\np12\ncvim\nn/v/dev-cache\n";
        let procs = parse_lsof(out, Path::new("/v/dev-cache"));
        assert_eq!(
            procs,
            vec![
                Proc {
                    pid: 10,
                    name: "go".into()
                },
                Proc {
                    pid: 12,
                    name: "vim".into()
                }
            ]
        );
    }

    #[test]
    fn sandbox_keeps_session_effects_in_a_folder() {
        let dir = TempDir::new();
        let sys = RealSys::new(Some(dir.path().to_path_buf()));
        assert_eq!(sys.launchctl_getenv("TART_HOME").unwrap(), None);
        sys.launchctl_setenv("TART_HOME", "/x").unwrap();
        assert_eq!(
            sys.launchctl_getenv("TART_HOME").unwrap().as_deref(),
            Some("/x")
        );
        sys.launchctl_unsetenv("TART_HOME").unwrap();
        sys.launchctl_unsetenv("TART_HOME").unwrap();
        assert_eq!(sys.launchctl_getenv("TART_HOME").unwrap(), None);

        assert!(!sys.agent_loaded().unwrap());
        sys.agent_load(Path::new("/p.plist")).unwrap();
        assert!(sys.agent_loaded().unwrap());
        sys.agent_unload().unwrap();
        sys.agent_unload().unwrap();
        assert!(!sys.agent_loaded().unwrap());

        assert!(sys.processes_named(&["go"]).unwrap().is_empty());
        fs::write(
            dir.path().join("processes"),
            "7 /usr/local/go/bin/go\n8 cargo\n",
        )
        .unwrap();
        assert_eq!(
            sys.processes_named(&["go"]).unwrap(),
            vec![Proc {
                pid: 7,
                name: "go".into()
            }]
        );
    }

    #[test]
    fn lsof_finds_a_file_this_process_holds() {
        let dir = TempDir::new();
        let path = dir.path().join("held");
        let _file = fs::File::create(&path).unwrap();
        let procs = RealSys::new(None).open_files_under(dir.path()).unwrap();
        assert!(
            procs.iter().any(|p| p.pid == std::process::id()),
            "{procs:?}"
        );
    }

    #[test]
    fn parses_version_lines() {
        assert_eq!(
            parse_version("cargo 1.98.1 (abc123 2026-10-01)"),
            Some((1, 98))
        );
        assert_eq!(
            parse_version("cargo 1.91.0-nightly (abc 2025-08-01)"),
            Some((1, 91))
        );
        assert_eq!(parse_version("tool 2.7"), Some((2, 7)));
        assert_eq!(parse_version("cargo 1"), None);
        assert_eq!(parse_version("cargo"), None);
        assert_eq!(parse_version(""), None);
    }

    #[test]
    fn reads_a_program_version_in_a_folder() {
        let dir = TempDir::new();
        let sys = RealSys::new(None);
        let line = sys.program_version(env!("CARGO"), dir.path()).unwrap();
        assert!(line.starts_with("cargo "), "{line}");
        assert!(!line.contains('\n'));
        assert!(parse_version(&line).is_some_and(|v| v >= (1, 91)));
        // ls has no --version on macOS: the failure names the program.
        assert!(
            sys.program_version("/bin/ls", dir.path())
                .is_err_and(|e| e.message().contains("/bin/ls --version failed"))
        );
        assert!(
            sys.program_version("/nonexistent/prog", dir.path())
                .is_err_and(|e| e.message().contains("cannot run /nonexistent/prog"))
        );
    }

    #[test]
    fn a_program_version_is_read_without_rustup_toolchain() {
        use std::os::unix::fs::PermissionsExt as _;
        // Under rustup's cargo the tests inherit the variable; without
        // rustup there is nothing to drop and nothing to show.
        if std::env::var_os("RUSTUP_TOOLCHAIN").is_none() {
            return;
        }
        let dir = TempDir::new();
        let probe = dir.path().join("probe");
        fs::write(
            &probe,
            "#!/bin/sh\nif [ -z \"$RUSTUP_TOOLCHAIN\" ]; then echo 'probe unset'; else echo \"probe $RUSTUP_TOOLCHAIN\"; fi\necho second\n",
        )
        .unwrap();
        fs::set_permissions(&probe, fs::Permissions::from_mode(0o755)).unwrap();
        let line = RealSys::new(None)
            .program_version(probe.to_str().unwrap(), dir.path())
            .unwrap();
        assert_eq!(line, "probe unset");
    }
}
