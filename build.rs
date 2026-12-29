//! Embeds the program's `Info.plist` in its `__TEXT,__info_plist` section.
//!
//! Agent Watch reads it without running the program
//! (`CFBundleCopyInfoDictionaryForURL`): the identifier, the version and
//! the adapter contract versions the program speaks. `codesign` then binds
//! it into the signature. A `#[link_section]` static would need `unsafe`,
//! which the crate forbids, so the linker gets the file instead.

use std::io::{self, Write as _};
use std::path::PathBuf;
use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned())
}

/// The identifier: the signing identifier and the LaunchAgent's label.
const IDENTIFIER: &str = "io.github.glockbender.dev-cache";

/// The adapter contract versions, as `adapter::CONTRACT` gives them; a
/// host test reads them back from the built program and compares.
const CONTRACTS: [u32; 1] = [1];

fn main() -> io::Result<()> {
    let var = |key: &str| std::env::var(key).map_err(|e| io::Error::other(format!("{key}: {e}")));
    let out = PathBuf::from(var("OUT_DIR")?);
    let version = var("CARGO_PKG_VERSION")?;
    let mut contracts = String::new();
    for c in CONTRACTS {
        contracts.push_str("\t\t<integer>");
        contracts.push_str(&c.to_string());
        contracts.push_str("</integer>\n");
    }
    let plist = format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>CFBundleIdentifier</key>
	<string>{IDENTIFIER}</string>
	<key>CFBundleShortVersionString</key>
	<string>{version}</string>
	<key>AgentWatchAdapterContracts</key>
	<array>
{contracts}	</array>
</dict>
</plist>
"#
    );
    let file = out.join("Info.plist");
    std::fs::write(&file, plist)?;
    // The linker splits its argument at commas.
    let path = file.to_str().filter(|p| !p.contains(',')).ok_or_else(|| {
        io::Error::other(format!("{} cannot be given to the linker", file.display()))
    })?;
    let mut stdout = io::stdout().lock();
    // Only the program carries it: tests and the library need none.
    writeln!(
        stdout,
        "cargo::rustc-link-arg-bins=-Wl,-sectcreate,__TEXT,__info_plist,{path}"
    )?;
    for key in ["DEV_CACHE_COMMIT", "DEV_CACHE_RELEASE", "DEV_CACHE_DIRTY"] {
        writeln!(stdout, "cargo::rerun-if-env-changed={key}")?;
    }
    let supplied = var("DEV_CACHE_COMMIT").ok();
    if supplied.is_none() {
        for name in [
            Some("HEAD".to_owned()),
            git(&["symbolic-ref", "-q", "HEAD"]),
        ]
        .into_iter()
        .flatten()
        {
            if let Some(path) = git(&["rev-parse", "--git-path", &name]) {
                writeln!(stdout, "cargo::rerun-if-changed={path}")?;
            }
        }
    }
    let commit = supplied
        .or_else(|| git(&["rev-parse", "--verify", "HEAD"]))
        .filter(|s| s.len() == 40 && s.bytes().all(|b| b.is_ascii_hexdigit()))
        .unwrap_or_else(|| "unknown".to_owned());
    writeln!(stdout, "cargo::rustc-env=DEV_CACHE_COMMIT={commit}")?;
    writeln!(stdout, "cargo::rerun-if-changed=build.rs")
}
