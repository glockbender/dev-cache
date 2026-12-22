//! The program carries its `Info.plist` in its `__TEXT,__info_plist`
//! section, which Agent Watch reads without running it: read back here from
//! the built program with `otool`, and parsed with `plutil`.
#![allow(clippy::unwrap_used, clippy::panic, missing_docs, reason = "test code")]

use std::io::Write as _;
use std::process::{Command, Stdio};

use dev_cache::json::Json;

/// The section's bytes, from `otool -X -s`: an address, then 32-bit words
/// in the machine's order, and the last few bytes one by one.
fn section(program: &str) -> Vec<u8> {
    let out = Command::new("otool")
        .args(["-X", "-s", "__TEXT", "__info_plist", program])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let mut bytes = Vec::new();
    for token in String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .flat_map(str::split_whitespace)
    {
        let n = u32::from_str_radix(token, 16).ok();
        match (token.len(), n) {
            (8, Some(word)) => bytes.extend(word.to_le_bytes()),
            (2, Some(byte)) => bytes.push(u8::try_from(byte).unwrap()),
            // The address of the line.
            (16, _) => {}
            _ => panic!("unexpected otool output: {token}"),
        }
    }
    bytes
}

/// The property list as JSON, by `plutil`.
fn parsed(plist: &[u8]) -> Json {
    let mut plutil = Command::new("plutil")
        .args(["-convert", "json", "-o", "-", "--", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    plutil.stdin.take().unwrap().write_all(plist).unwrap();
    let out = plutil.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", String::from_utf8_lossy(plist));
    Json::parse(&String::from_utf8(out.stdout).unwrap()).unwrap()
}

#[test]
fn the_program_carries_its_info_plist_for_agent_watch() {
    let plist = parsed(&section(env!("CARGO_BIN_EXE_dev-cache")));
    let keys: Vec<&str> = plist
        .as_object()
        .unwrap()
        .iter()
        .map(|(k, _)| k.as_str())
        .collect();
    assert_eq!(keys.len(), 3, "{keys:?}");
    assert_eq!(
        plist.get("CFBundleIdentifier").and_then(Json::as_str),
        Some(dev_cache::paths::AGENT_LABEL)
    );
    assert_eq!(
        plist
            .get("CFBundleShortVersionString")
            .and_then(Json::as_str),
        Some(env!("CARGO_PKG_VERSION"))
    );
    assert_eq!(
        plist.get("AgentWatchAdapterContracts"),
        Some(&Json::Arr(vec![Json::Int(dev_cache::adapter::CONTRACT)]))
    );
}
