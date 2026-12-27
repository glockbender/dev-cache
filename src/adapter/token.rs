//! The tokens of a two-step confirmation. `needs_confirmation` hands one
//! out for a command and the holders it showed; the same command run again
//! with `--confirm <token>` uses it once, within two minutes. A token is a
//! file on the internal disk named by 16 random bytes in hex.

use std::fmt::Write as _;
use std::io::Read as _;

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::events::secs;
use crate::force::Holding;
use crate::fs::staging_writer;
use crate::json::Json;

/// How long a token is good for, in seconds: the contract's most.
pub(super) const LIFE: i64 = crate::recovering::QUESTION;

/// A holder as a confirmation showed it: the process, by pid and start,
/// and whether it was to be stopped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Shown {
    pub pid: u32,
    pub started_at: i64,
    pub stoppable: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct Claimed {
    pub expires_at: i64,
    pub holders: Vec<Shown>,
}

impl Shown {
    fn to_json(self) -> Json {
        Json::obj([
            ("pid", Json::Int(i64::from(self.pid))),
            ("started_at", Json::Int(self.started_at)),
            ("stoppable", Json::Bool(self.stoppable)),
        ])
    }

    fn from_json(json: &Json) -> Option<Self> {
        Some(Self {
            pid: u32::try_from(json.get("pid")?.as_i64()?).ok()?,
            started_at: json.get("started_at")?.as_i64()?,
            stoppable: json.get("stoppable")?.as_bool()?,
        })
    }
}

/// Stores a token for `command` and `holders`, as shown; returns it and
/// when it expires. Tokens that expired are removed.
///
/// # Errors
/// When no random bytes can be read, or the file cannot be written.
pub(super) fn issue(ctx: &Ctx<'_>, command: &str, holders: &[Holding]) -> Result<(String, i64)> {
    let shown = holders.iter().map(|h| {
        Shown {
            pid: h.proc.pid,
            started_at: h.started_at,
            stoppable: h.stoppable,
        }
        .to_json()
    });
    store(ctx, command, "holders", Json::Arr(shown.collect()))
}

/// Stores a token for `command` and what it asked about, `subject`, which
/// [`take_for`] gives back; returns it and when it expires.
///
/// # Errors
/// As [`issue`].
pub(super) fn issue_for(ctx: &Ctx<'_>, command: &str, subject: Json) -> Result<(String, i64)> {
    store(ctx, command, "subject", subject)
}

fn store(ctx: &Ctx<'_>, command: &str, key: &str, value: Json) -> Result<(String, i64)> {
    let now = secs(ctx.sys.now());
    forget_expired(ctx, now);
    let token = random_hex()?;
    let expires_at = now + LIFE;
    let doc = Json::obj([
        ("command", Json::str(command)),
        ("expires_at", Json::Int(expires_at)),
        (key, value),
    ]);
    let dir = ctx.paths.state_dir().join("confirm");
    let file = dir.join(&token);
    ctx.fs
        .create_dir_all(&dir)
        .and_then(|()| ctx.fs.write_atomic(&file, doc.to_pretty().as_bytes()))
        .map_err(|e| Error::io("write", &file, &e))?;
    Ok((token, expires_at))
}

/// Uses `token` for `command`: the holders it was shown with, if it is
/// one this dev-cache handed out for `command` and it has not expired. It
/// is gone afterwards, whether it was good or not.
pub(super) fn take(ctx: &Ctx<'_>, token: &str, command: &str) -> Option<Claimed> {
    let (expires_at, doc) = claim(ctx, token, command)?;
    let holders = doc
        .get("holders")?
        .as_array()?
        .iter()
        .map(Shown::from_json)
        .collect::<Option<_>>()?;
    Some(Claimed {
        expires_at,
        holders,
    })
}

/// Uses `token` for `command`: the subject [`issue_for`] stored, if it is
/// one handed out for `command` and it has not expired. It is gone
/// afterwards, whether it was good or not.
pub(super) fn take_for(ctx: &Ctx<'_>, token: &str, command: &str) -> Option<Json> {
    claim(ctx, token, command).and_then(|(_, doc)| doc.get("subject").cloned())
}

/// The document of `token`, with when it expires, if good for `command`.
fn claim(ctx: &Ctx<'_>, token: &str, command: &str) -> Option<(i64, Json)> {
    // Only what `issue` makes names a file: nothing else is read.
    if !published(token) {
        return None;
    }
    let file = ctx.paths.state_dir().join("confirm").join(token);
    let claimed = file.with_extension(format!("claimed-{}", std::process::id()));
    // Only the invocation that wins the rename may use the token.
    ctx.fs.rename(&file, &claimed).ok()?;
    let text = ctx.fs.read_to_string(&claimed);
    let _ = ctx.fs.remove_file(&claimed);
    let doc = Json::parse(&text.ok()?).ok()?;
    let expires_at = doc.get("expires_at")?.as_i64()?;
    if doc.get("command")?.as_str()? != command || secs(ctx.sys.now()) >= expires_at {
        return None;
    }
    Some((expires_at, doc))
}

fn published(name: &str) -> bool {
    name.len() == 32 && name.bytes().all(|b| b.is_ascii_hexdigit())
}

/// Removes expired tokens, claimed or not, and staging files whose writer
/// ended, without interfering with issue or take: a token taken after it
/// expired is refused whether its file is there or not.
fn forget_expired(ctx: &Ctx<'_>, now: i64) {
    let Ok(files) = ctx.fs.read_dir(&ctx.paths.state_dir().join("confirm")) else {
        return;
    };
    let mut staging = Vec::new();
    for file in files {
        let Some(name) = file.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let token = name
            .split_once(".claimed-")
            .map_or(name, |(token, _)| token);
        if !published(token) {
            if let Some(pid) = staging_writer(&file) {
                staging.push((file, pid));
            }
            continue;
        }
        let expired = ctx
            .fs
            .read_to_string(&file)
            .ok()
            .and_then(|t| Json::parse(&t).ok())
            .and_then(|d| d.get("expires_at").and_then(Json::as_i64))
            .is_none_or(|at| at <= now);
        if expired {
            let _ = ctx.fs.remove_file(&file);
        }
    }
    // Listed before the snapshot: a writer that is not in it has ended.
    if staging.is_empty() {
        return;
    }
    let Ok(table) = ctx.sys.process_table() else {
        return;
    };
    for (file, pid) in staging {
        if !table.iter().any(|p| p.pid == pid) {
            let _ = ctx.fs.remove_file(&file);
        }
    }
}

/// 16 random bytes, in hex.
fn random_hex() -> Result<String> {
    let mut bytes = [0_u8; 16];
    std::fs::File::open("/dev/urandom")
        .and_then(|mut f| f.read_exact(&mut bytes))
        .map_err(|e| Error::new(format!("cannot read /dev/urandom: {e}")))?;
    Ok(bytes.iter().fold(String::new(), |mut hex, b| {
        let _ = write!(hex, "{b:02x}");
        hex
    }))
}
