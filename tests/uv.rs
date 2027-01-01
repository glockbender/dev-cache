//! Exercise the uv links through exec, without an installed uv or any user settings.
#![allow(clippy::unwrap_used, reason = "test fixtures")]

use std::fs;
use std::os::unix::fs::{PermissionsExt as _, symlink};
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};

struct Home(PathBuf);

impl Home {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let home = fs::canonicalize(std::env::temp_dir())
            .unwrap()
            .join(format!("dc-uv-{}-{id}", std::process::id()));
        fs::create_dir(&home).unwrap();
        for dir in ["bin", "real", "dev-cache/uv-isolated", "tmp"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        for name in ["uv", "uvx"] {
            symlink(env!("CARGO_BIN_EXE_dev-cache"), home.join("bin").join(name)).unwrap();
            let exe = home.join("real").join(name);
            fs::write(
                &exe,
                r#"#!/bin/sh
[ "$PWD" = "$HOME" ] || exit 1
if [ "$1 $2" = "cache dir" ]; then
    [ "${0##*/}" = uv ] || exit 1
    case " $* " in
        *" --project local "*) echo local ;;
        *" --no-config "*) echo "$HOME/.cache/uv" ;;
        *" --config-file other.toml "*) echo other ;;
        *) echo "${CONFIGURED_CACHE-$HOME/.cache/uv}" ;;
    esac
    exit
fi
echo called >> calls
printf %s "${UV_TOOL_DIR-unset}" > tools
printf '%s\n' "${0##*/}" "${UV_CACHE_DIR-unset}" "$@"
exit 37
"#,
            )
            .unwrap();
            fs::set_permissions(exe, fs::Permissions::from_mode(0o755)).unwrap();
        }
        Self(home)
    }

    fn command(&self, name: &str) -> Command {
        let path = std::env::join_paths(["bin", "bin", "real"].map(|p| self.0.join(p))).unwrap();
        let mut cmd = Command::new(self.0.join("bin").join(name));
        cmd.current_dir(&self.0)
            .env_clear()
            .env("HOME", &self.0)
            .env("TMPDIR", self.0.join("tmp"))
            .env("PATH", path);
        if let Some(profile) = std::env::var_os("LLVM_PROFILE_FILE") {
            cmd.env("LLVM_PROFILE_FILE", profile);
        }
        cmd
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

#[test]
fn uvx_execs_the_next_binary_once_and_keeps_raw_arguments() {
    use std::os::unix::ffi::OsStrExt as _;
    let home = Home::new();
    let output = home
        .command("uvx")
        .arg("lint")
        .arg(std::ffi::OsStr::from_bytes(b"x\xff"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(37), "{output:?}");
    let expected = format!(
        "uvx\nunset\n--cache-dir\n{}/dev-cache/uv-isolated\nlint\n",
        home.0.display()
    );
    assert_eq!(output.stdout, [expected.as_bytes(), b"x\xff\n"].concat());
    assert_eq!(
        fs::read_to_string(home.0.join("calls")).unwrap(),
        "called\n"
    );
}

fn check(cmd: &mut Command, args: &[&str], cache: Option<PathBuf>) {
    let output = cmd.args(args).output().unwrap();
    assert_eq!(output.status.code(), Some(37), "{output:?}");
    let flags = cache.map_or_else(String::new, |p| format!("--cache-dir\n{}\n", p.display()));
    let got = String::from_utf8(output.stdout).unwrap();
    assert_eq!(
        got.splitn(3, '\n').nth(2).unwrap(),
        format!("{flags}{}\n", args.join("\n"))
    );
}

#[test]
fn routing_stops_at_the_command_run_by_uv() {
    let home = Home::new();
    for (name, args, isolated) in [
        (
            "uv",
            &[
                "--color",
                "never",
                "run",
                "--with",
                "foo",
                "--isolated",
                "lint",
                "-n",
            ][..],
            true,
        ),
        (
            "uv",
            &["tool", "--offline", "run", "lint", "--cache-dir=foo"],
            true,
        ),
        ("uv", &["run", "script", "--isolated"], false),
        ("uv", &["run", "--", "--isolated"], false),
        ("uv", &["sync", "--isolated"], false),
        (
            "uv",
            &["run", "--isolated", "--cache-dir", "mine", "lint"],
            false,
        ),
        ("uvx", &["-qwhuman", "lint", "--version"], true),
        (
            "uv",
            &["run", "-qw", "foo", "--isolated", "lint", "-h"],
            true,
        ),
        ("uvx", &["--cache-dir=mine", "lint"], false),
        ("uvx", &["--no-cache", "lint"], false),
        ("uvx", &["-qn", "lint"], false),
    ] {
        check(
            &mut home.command(name),
            args,
            isolated.then(|| home.0.join("dev-cache/uv-isolated")),
        );
    }
    for key in ["UV_CACHE_DIR", "UV_NO_CACHE"] {
        check(home.command("uvx").env(key, "1"), &["lint"], None);
    }
}

#[test]
fn respect_configured_cache_unless_uv_would_ignore_the_config() {
    let home = Home::new();
    for (name, args) in [
        ("uvx", &["lint", "--no-config"][..]),
        ("uv", &["run", "--isolated", "lint", "--no-config"]),
    ] {
        check(
            home.command(name).env("CONFIGURED_CACHE", "mine"),
            args,
            None,
        );
    }
    check(
        &mut home.command("uv"),
        &["tool", "run", "--config-file", "other.toml", "lint"],
        None,
    );
    check(
        home.command("uv").env("CONFIGURED_CACHE", "mine"),
        &["run", "--no-config", "--isolated", "lint"],
        Some(home.0.join("dev-cache/uv-isolated")),
    );
}

#[test]
fn unwritable_implicit_caches_share_only_a_private_tmpdir_cache() {
    let home = Home::new();
    fs::write(home.0.join(".cache"), "").unwrap();
    let isolated = home.0.join("dev-cache/uv-isolated");
    fs::remove_dir(&isolated).unwrap();
    fs::write(&isolated, "").unwrap();
    let cache = home.0.join("tmp/dev-cache-uv");
    for (name, args) in [
        ("uv", &["sync"][..]),
        ("uv", &["run", "lint", "--cache-dir=foo"]),
        ("uvx", &["lint"]),
    ] {
        check(&mut home.command(name), args, Some(cache.clone()));
    }
    assert_eq!(
        cache.metadata().unwrap().permissions().mode() & 0o777,
        0o700
    );
    check(
        home.command("uv").env("CONFIGURED_CACHE", "mine"),
        &["sync"],
        None,
    );
    fs::remove_dir(&cache).unwrap();
    symlink(&home.0, &cache).unwrap();
    check(&mut home.command("uv"), &["sync"], None);
    check(home.command("uv").env_remove("TMPDIR"), &["sync"], None);
}

#[test]
fn only_tool_commands_redirect_unwritable_implicit_tool_state() {
    let home = Home::new();
    let tools = || fs::read_to_string(home.0.join("tools")).unwrap();
    check(&mut home.command("uvx"), &["-n", "lint"], None);
    assert_eq!(tools(), "unset");
    fs::write(home.0.join(".local"), "").unwrap();
    for (name, args) in [
        ("uvx", &["-n", "lint"][..]),
        ("uv", &["tool", "run", "--no-cache", "lint"]),
    ] {
        check(&mut home.command(name), args, None);
        assert_eq!(
            tools(),
            home.0.join("tmp/dev-cache-uv-tools").to_str().unwrap()
        );
        check(home.command(name).env("UV_TOOL_DIR", "mine"), args, None);
        assert_eq!(tools(), "mine");
    }
    check(&mut home.command("uv"), &["run", "lint"], None);
    assert_eq!(tools(), "unset");
}

#[test]
fn raw_explicit_cache_paths_are_not_overridden() {
    use std::os::unix::ffi::OsStrExt as _;
    let home = Home::new();
    let output = home
        .command("uvx")
        .arg(std::ffi::OsStr::from_bytes(b"--cache-dir=x\xff"))
        .arg("lint")
        .output()
        .unwrap();
    assert_eq!(output.stdout, b"uvx\nunset\n--cache-dir=x\xff\nlint\n");
}

#[test]
fn tools_ignore_project_settings_even_with_a_project_argument() {
    let home = Home::new();
    check(
        &mut home.command("uv"),
        &["run", "--project", "local", "--isolated", "lint"],
        None,
    );
    check(
        &mut home.command("uv"),
        &["--project", "local", "tool", "run", "lint"],
        Some(home.0.join("dev-cache/uv-isolated")),
    );
}

#[test]
fn two_dev_cache_installations_cannot_send_uv_back_to_each_other() {
    let home = Home::new();
    let old = home.0.join("old");
    fs::create_dir(&old).unwrap();
    // A sentinel instead of another copy of this binary so a regression cannot loop.
    fs::write(old.join("dev-cache"), "#!/bin/sh\nexit 12\n").unwrap();
    fs::set_permissions(old.join("dev-cache"), fs::Permissions::from_mode(0o755)).unwrap();
    symlink("dev-cache", old.join("uv")).unwrap();
    let path = std::env::join_paths([home.0.join("bin"), old]).unwrap();
    let out = home
        .command("uv")
        .env("PATH", path)
        .arg("sync")
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(127));
}

#[test]
fn explicit_xdg_cache_wins_even_when_unwritable() {
    let home = Home::new();
    let xdg = home.0.join(".cache");
    fs::write(&xdg, "").unwrap();
    for (name, args) in [
        ("uv", &["sync"][..]),
        ("uv", &["run", "--isolated", "lint"]),
        ("uvx", &["lint"]),
    ] {
        check(
            home.command(name)
                .env("XDG_CACHE_HOME", &xdg)
                .env("CONFIGURED_CACHE", xdg.join("uv")),
            args,
            None,
        );
    }
}

#[test]
fn help_and_version_do_not_need_writable_cache_or_tools() {
    let home = Home::new();
    fs::write(home.0.join(".cache"), "").unwrap();
    fs::write(home.0.join(".local"), "").unwrap();
    for name in ["uv", "uvx"] {
        for flag in ["--help", "-h", "--version", "-V", "-qh"] {
            check(&mut home.command(name), &[flag], None);
        }
    }
    check(&mut home.command("uv"), &["help", "tool", "run"], None);
    assert!(home.0.join("tmp").read_dir().unwrap().next().is_none());
}
