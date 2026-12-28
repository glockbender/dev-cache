//! Go in an agent's sandbox while `go-tmp` is set up.
//!
//! Codex's sandbox lets commands write to the project, `$TMPDIR` and `/tmp`
//! only, so with `GOTMPDIR` in `~/dev-cache/go-tmp` every `go build` there
//! fails before it compiles. Codex can set variables for the commands it
//! runs, and an environment variable wins over Go's env file: [`follow`]
//! adds `GOTMPDIR` to Codex's settings while `go-tmp` is set up, and takes
//! it back after. Its `writable_roots` would keep the work folders on the
//! disk, but the permission profile the Codex app uses ignores them.
//!
//! Claude Code's sandbox is off by default; [`claude_gap`] only tells what
//! its settings lack.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::json::Json;
use crate::paths::Paths;
use crate::state::State;
use crate::tools::GO_TMP;

/// The variable set for Codex's commands.
const VAR: &str = "GOTMPDIR";
/// The table of Codex's settings with variables for its commands.
const TABLE: [&str; 2] = ["shell_environment_policy", "set"];
/// The line added, which also tells it from a person's. `/tmp` and not
/// `$TMPDIR`: a value is taken as it stands, no variable in it is replaced.
const LINE: &str = "GOTMPDIR = \"/tmp\" # dev-cache: its sandbox cannot write to go-tmp";

/// The table's header where it was missing. Its comment tells it, too.
const HEADER: &str = "[shell_environment_policy.set] # added by dev-cache";

/// What dev-cache added to Codex's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Added {
    /// The settings file, links not followed.
    pub file: PathBuf,
    /// Whether the file did not exist.
    pub created: bool,
}

impl Added {
    /// The JSON form, for the state file.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("file", Json::str(self.file.to_string_lossy().into_owned())),
            ("created", Json::Bool(self.created)),
        ])
    }

    /// Reads [`Self::to_json`]'s form; `None` for any other.
    #[must_use]
    pub fn from_json(json: &Json) -> Option<Self> {
        Some(Self {
            file: PathBuf::from(json.get("file")?.as_str()?),
            created: json.get("created")?.as_bool()?,
        })
    }
}

/// `GOTMPDIR` in Codex's settings.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    /// No Codex here.
    NoCodex,
    /// Not set: every Go build in its sandbox fails.
    Missing(PathBuf),
    /// The line dev-cache adds.
    Ours(PathBuf),
    /// Another value, which stays.
    Theirs(PathBuf),
    /// The file cannot be read, or not be changed safely: why.
    Unclear(PathBuf, String),
}

impl Setting {
    /// In words; `None` without Codex.
    #[must_use]
    pub fn describe(&self) -> Option<String> {
        Some(match self {
            Self::NoCodex => return None,
            Self::Missing(file) => format!(
                "Codex: {VAR} is not set in {}, so every `go build` in its sandbox fails",
                file.display()
            ),
            Self::Ours(file) => {
                format!("Codex: {VAR}=/tmp for its commands, in {}", file.display())
            }
            Self::Theirs(file) => format!(
                "Codex: {} sets {VAR} already, left as it is",
                file.display()
            ),
            Self::Unclear(file, why) => format!(
                "Codex: {} was left as it is ({why}); every `go build` in its sandbox \
                 fails unless `[{}]` there has `{VAR} = \"/tmp\"`",
                file.display(),
                TABLE.join(".")
            ),
        })
    }
}

/// How Codex's settings are now.
#[must_use]
pub fn setting(ctx: &Ctx<'_>, state: Option<&State>) -> Setting {
    let file = file(ctx, state);
    match read(ctx, &file) {
        Ok(None) => Setting::NoCodex,
        Ok(Some((_, text, _))) => match find(&text) {
            Ok(Found::Var { ours: true, .. }) => Setting::Ours(file),
            Ok(Found::Var { ours: false, .. }) => Setting::Theirs(file),
            Ok(Found::Table { .. } | Found::Nothing) => Setting::Missing(file),
            Err(why) => Setting::Unclear(file, why),
        },
        Err(e) => Setting::Unclear(file, e.message().to_owned()),
    }
}

/// Brings Codex's settings in line with whether `go-tmp` is set up, with
/// the lock held. Returns what it did, for people.
///
/// What goes wrong with Codex's file is told, not returned as an error: it
/// must not fail the change to `go-tmp`, and doctor names it from then on.
///
/// # Errors
/// When the state file cannot be written.
pub fn follow(ctx: &Ctx<'_>, state: &mut State) -> Result<Vec<String>> {
    if state.tools.contains_key(GO_TMP) {
        Ok(add(ctx, state))
    } else {
        remove(ctx, state)
    }
}

fn add(ctx: &Ctx<'_>, state: &mut State) -> Vec<String> {
    let now = setting(ctx, Some(state));
    if let Setting::Ours(file) = &now
        && state.codex.is_none()
    {
        // Left by an uninstall that could not write the file.
        state.codex = Some(Added {
            file: file.clone(),
            created: false,
        });
        if let Err(e) = ctx.save(state) {
            return vec![e.message().to_owned()];
        }
    }
    let Setting::Missing(file) = &now else {
        let tell = matches!(now, Setting::Theirs(_) | Setting::Unclear(..));
        return now.describe().filter(|_| tell).into_iter().collect();
    };
    let changed = change(ctx, file, false, |text, exists| {
        let text = with_line(text)?;
        // Before the file changes, so that an interruption leaves a record
        // of a line that may not be there, not a line without a record.
        state.codex = Some(Added {
            file: file.clone(),
            created: !exists,
        });
        ctx.save(state).map_err(|e| e.message().to_owned())?;
        Ok(Some(text))
    });
    vec![match changed {
        Ok(_) => format!(
            "Codex: added {VAR}=/tmp for its commands to {}, as its sandbox cannot write to \
             {GO_TMP}; restart open Codex sessions",
            file.display()
        ),
        Err(why) => Setting::Unclear(file.clone(), why)
            .describe()
            .unwrap_or_default(),
    }]
}

fn remove(ctx: &Ctx<'_>, state: &mut State) -> Result<Vec<String>> {
    let Some(added) = state.codex.clone() else {
        return Ok(Vec::new());
    };
    let file = added.file.display();
    let changed = change(ctx, &added.file, added.created, |text, _| {
        without_line(text)
    });
    let line = match changed {
        Ok(true) => format!("Codex: removed {VAR} from {file}; restart open Codex sessions"),
        Ok(false) => format!("Codex: {file} no longer has the line dev-cache added; left as it is"),
        // The record stays, so that repeating it finishes. An uninstall
        // drops it all the same: the line harms no build.
        Err(why) => {
            return Ok(vec![format!(
                "Codex: {file} was left as it is ({why}); remove the line `{LINE}` by hand"
            )]);
        }
    };
    state.codex = None;
    ctx.save(state)?;
    Ok(vec![line])
}

/// The settings file: the one a line was added to, else that of the Codex
/// this process's environment names.
fn file(ctx: &Ctx<'_>, state: Option<&State>) -> PathBuf {
    state.and_then(|s| s.codex.as_ref()).map_or_else(
        || ctx.paths.codex_dir().join("config.toml"),
        |added| added.file.clone(),
    )
}

/// The real file behind `file`, its text, and whether it exists; `None`
/// when there is no Codex: its folder is missing.
fn read(ctx: &Ctx<'_>, file: &Path) -> Result<Option<(PathBuf, String, bool)>> {
    let dir = file.parent().unwrap_or(file);
    match ctx.fs.metadata(dir) {
        Ok(m) if m.is_dir() => {}
        Err(e) if e.kind() != ErrorKind::NotFound => return Err(Error::io("read", dir, &e)),
        _ => return Ok(None),
    }
    let (real, text) = settings_text(ctx, file)?;
    let exists = text.is_some();
    Ok(Some((real, text.unwrap_or_default(), exists)))
}

/// The real file behind an agent's settings file, and its text, `None` when
/// it is missing.
fn settings_text(ctx: &Ctx<'_>, file: &Path) -> Result<(PathBuf, Option<String>)> {
    let real = match ctx.fs.symlink_metadata(file) {
        // A write beside the link would replace it.
        Ok(m) if m.file_type().is_symlink() => {
            std::fs::canonicalize(file).map_err(|e| Error::io("resolve", file, &e))?
        }
        _ => file.to_path_buf(),
    };
    if !ctx.paths.may_reach(&real) {
        return Err(Error::new("a test copy reaches no file outside its HOME"));
    }
    // A read of a pipe could wait forever, with the lock held.
    if ctx.fs.metadata(&real).is_ok_and(|m| !m.is_file()) {
        return Err(Error::new(format!("{} is not a file", real.display())));
    }
    match ctx.fs.read_to_string(&real) {
        Ok(text) => Ok((real, Some(text))),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok((real, None)),
        Err(e) => Err(Error::io("read", &real, &e)),
    }
}

/// Writes what `edit` makes of the text; `None` from it writes nothing. With
/// `ours`, dev-cache made the file: it goes when nothing is left in it.
/// Returns whether it changed.
///
/// Codex writes this file as well, so it is read again right before the
/// write, and edited anew when it changed.
fn change(
    ctx: &Ctx<'_>,
    file: &Path,
    ours: bool,
    mut edit: impl FnMut(&str, bool) -> std::result::Result<Option<String>, String>,
) -> std::result::Result<bool, String> {
    let get = || read(ctx, file).map_err(|e| e.message().to_owned());
    let mut before = get()?;
    for _ in 0..5 {
        let Some((real, text, exists)) = &before else {
            return Ok(false);
        };
        let Some(new) = edit(text, *exists)? else {
            return Ok(false);
        };
        let now = get()?;
        if now != before {
            before = now;
            continue;
        }
        let (done, what) = if ours && new.trim().is_empty() {
            (ctx.fs.remove_file(real), "remove")
        } else {
            (ctx.fs.write_atomic(real, new.as_bytes()), "write")
        };
        done.map_err(|e| Error::io(what, real, &e).message().to_owned())?;
        ctx.log(&format!("{what} {}: {VAR} for Codex", real.display()));
        return Ok(true);
    }
    Err("another program keeps changing it".to_owned())
}

/// Where [`VAR`] stands, in byte offsets.
#[derive(Debug, PartialEq, Eq)]
enum Found {
    /// The statement that sets it.
    Var {
        start: usize,
        end: usize,
        ours: bool,
        /// Where its table starts, when that is all dev-cache's.
        table: Option<usize>,
    },
    /// Its table without it; `end` is that of the header's line.
    Table { end: usize },
    /// Neither.
    Nothing,
}

/// Finds [`VAR`] in Codex's settings.
///
/// # Errors
/// When the text is not TOML as far as [`statements`] reads it, or sets the
/// table in another form than under its own header.
fn find(text: &str) -> std::result::Result<Found, String> {
    let all = statements(text)?;
    let is_line = |s: &Statement, line| text[s.start..s.end].trim_end_matches(['\r', '\n']) == line;
    let mut table: Vec<String> = Vec::new();
    let mut found = Found::Nothing;
    // The table's header, and whether a setting came after it.
    let mut under: Option<(&Statement, bool)> = None;
    // Why no header can be added; the variable may still follow.
    let mut clash: Option<String> = None;
    let mut dotted = None;
    for (i, s) in all.iter().enumerate() {
        let path: Vec<&str> = match s.kind {
            Kind::Key => table.iter().chain(&s.keys).map(String::as_str).collect(),
            _ => s.keys.iter().map(String::as_str).collect(),
        };
        let inside = path.starts_with(&TABLE);
        match s.kind {
            Kind::Header if path == TABLE => {
                if found != Found::Nothing {
                    return Err(format!("it has `[{}]` twice", TABLE.join(".")));
                }
                found = Found::Table { end: s.end };
                under = Some((s, false));
            }
            Kind::Key if table == TABLE => {
                let Some((header, others)) = under else {
                    return Err("its tables cannot be told apart".to_owned());
                };
                if path.get(2) == Some(&VAR) {
                    if matches!(found, Found::Var { .. }) {
                        return Err(format!("it sets {VAR} twice"));
                    }
                    let next = all.get(i + 1);
                    let after = &text[s.end..next.map_or(text.len(), |n| n.start)];
                    let alone = !others
                        && next.is_none_or(|n| n.kind != Kind::Key)
                        && text[header.end..s.start].trim().is_empty()
                        // A comment up to the next header may be about its table.
                        && after.trim().is_empty();
                    // Read on: what follows may make it no TOML.
                    found = Found::Var {
                        start: s.start,
                        end: s.end,
                        ours: is_line(s, LINE),
                        table: (alone && is_line(header, HEADER)).then_some(header.start),
                    };
                }
                under = Some((header, true));
            }
            // Set all the same, so nothing is missing.
            Kind::Key if inside && path.get(2) == Some(&VAR) => {
                dotted = Some(Found::Var {
                    start: s.start,
                    end: s.end,
                    ours: false,
                    table: None,
                });
            }
            // `set.X = …`, `set = {…}`, an inline table above it, or an
            // array of tables: a header of its own would clash with it.
            _ if inside
                || (s.kind != Kind::Header && !path.is_empty() && TABLE.starts_with(&path)) =>
            {
                clash
                    .get_or_insert_with(|| format!("it sets `{}` in another form", path.join(".")));
            }
            _ => {}
        }
        if s.kind != Kind::Key {
            table.clone_from(&s.keys);
        }
    }
    match (dotted, clash) {
        (Some(_), _) if found != Found::Nothing => Err("it sets its table twice".to_owned()),
        (Some(var), _) => Ok(var),
        (None, Some(why)) => Err(why),
        (None, None) => Ok(found),
    }
}

/// `text` with [`LINE`], under a [`HEADER`] where the table is missing.
fn with_line(text: &str) -> std::result::Result<String, String> {
    let newline = if text.contains("\r\n") { "\r\n" } else { "\n" };
    let (at, table) = match find(text)? {
        Found::Table { end } => (end, false),
        Found::Nothing => (text.len(), true),
        Found::Var { .. } => return Err(format!("it sets {VAR} by now")),
    };
    let (before, after) = text.split_at(at);
    let mut out = before.to_owned();
    // A text without a last newline gets none after the line either, which
    // tells `without_line` that the one before it was added.
    let open = !out.is_empty() && !out.ends_with('\n');
    if open {
        out.push_str(newline);
    }
    if table {
        if !out.is_empty() {
            out.push_str(newline);
        }
        out.push_str(HEADER);
        out.push_str(newline);
    }
    out.push_str(LINE);
    if !open {
        out.push_str(newline);
    }
    out.push_str(after);
    // What Codex would make of it: exactly one such line, in its table.
    match find(&out) {
        Ok(Found::Var { ours: true, .. }) => Ok(out),
        _ => Err("the line could not be placed".to_owned()),
    }
}

/// `text` without [`LINE`], and without [`HEADER`] when nothing else is
/// under it; `None` when the line is not there as it was added.
fn without_line(text: &str) -> std::result::Result<Option<String>, String> {
    let Found::Var {
        start,
        end,
        ours: true,
        table,
    } = find(text)?
    else {
        return Ok(None);
    };
    let mut before = &text[..start];
    if let Some(header) = table {
        before = &text[..header];
        // The blank line added above the header.
        for blank in ["\r\n", "\n"] {
            if let Some(cut) = before.strip_suffix(blank)
                && cut.ends_with('\n')
            {
                before = cut;
                break;
            }
        }
    }
    if !text[start..end].ends_with('\n') {
        before = before.strip_suffix('\n').unwrap_or(before);
        before = before.strip_suffix('\r').unwrap_or(before);
    }
    Ok(Some(format!("{before}{}", &text[end..])))
}

/// What a statement is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `[a.b]`
    Header,
    /// `[[a.b]]`
    ArrayHeader,
    /// `a.b = …`
    Key,
}

/// One statement: its keys and its lines, the last one's newline included.
#[derive(Debug, PartialEq, Eq)]
struct Statement {
    kind: Kind,
    keys: Vec<String>,
    start: usize,
    end: usize,
}

/// The statements of a TOML text, without reading their values: enough to
/// add a line in the right place without a TOML library.
///
/// # Errors
/// When a header or key is malformed, or a string or bracket is not closed.
fn statements(text: &str) -> std::result::Result<Vec<Statement>, String> {
    let mut out = Vec::new();
    let mut scan = Scan { text, at: 0 };
    loop {
        scan.skip(|c| c.is_ascii_whitespace());
        let start = scan.at;
        let fail = |what: &str| {
            let line = text[..start].matches('\n').count() + 1;
            Err(format!("line {line}: {what}"))
        };
        match scan.peek() {
            None => return Ok(out),
            Some('#') => {
                scan.skip(|c| c != '\n');
                continue;
            }
            _ => {}
        }
        // The indent belongs to the statement: it goes with it.
        let line_start = text[..start].rfind('\n').map_or(0, |i| i + 1);
        let kind = if scan.eat("[[") {
            Kind::ArrayHeader
        } else if scan.eat("[") {
            Kind::Header
        } else {
            Kind::Key
        };
        let Some(keys) = scan.keys() else {
            return fail("no key it can read");
        };
        let closed = match kind {
            Kind::ArrayHeader => scan.eat("]]"),
            Kind::Header => scan.eat("]"),
            Kind::Key => scan.eat("="),
        };
        if !closed {
            return fail("neither a setting nor a table");
        }
        if kind == Kind::Key {
            scan.blanks();
            if matches!(scan.peek(), None | Some('\n' | '\r' | '#')) || !scan.value() {
                return fail("a value, a string or a bracket that does not end");
            }
        }
        scan.blanks();
        if scan.peek() == Some('#') {
            scan.skip(|c| c != '\n');
        }
        if !matches!(scan.peek(), None | Some('\n')) {
            return fail("something after its end");
        }
        scan.eat("\n");
        out.push(Statement {
            kind,
            keys,
            start: line_start,
            end: scan.at,
        });
    }
}

/// A place in a text.
struct Scan<'a> {
    text: &'a str,
    at: usize,
}

impl Scan<'_> {
    fn rest(&self) -> &str {
        &self.text[self.at..]
    }

    fn peek(&self) -> Option<char> {
        self.rest().chars().next()
    }

    fn eat(&mut self, what: &str) -> bool {
        let there = self.rest().starts_with(what);
        if there {
            self.at += what.len();
        }
        there
    }

    fn skip(&mut self, wanted: impl Fn(char) -> bool) {
        let rest = self.rest();
        self.at += rest.find(|c| !wanted(c)).unwrap_or(rest.len());
    }

    /// Spaces, tabs, and the carriage return of a line's end.
    fn blanks(&mut self) {
        self.skip(|c| matches!(c, ' ' | '\t' | '\r'));
    }

    /// A key and the dotted ones after it.
    fn keys(&mut self) -> Option<Vec<String>> {
        let mut keys = Vec::new();
        loop {
            self.blanks();
            let from = self.at;
            let key = match self.peek()? {
                // An escape could spell a key another way: not read.
                '"' | '\'' => {
                    self.string().then_some(())?;
                    let key = &self.text[from + 1..self.at - 1];
                    (!key.contains(['\\', '\n', '"', '\''])).then(|| key.to_owned())?
                }
                _ => {
                    self.skip(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'));
                    let key = &self.text[from..self.at];
                    (!key.is_empty()).then(|| key.to_owned())?
                }
            };
            keys.push(key);
            self.blanks();
            if !self.eat(".") {
                return Some(keys);
            }
        }
    }

    /// Passes a string of any of the four kinds; `false` when it does not
    /// end.
    fn string(&mut self) -> bool {
        for (quote, many, escapes) in [
            ("\"\"\"", true, true),
            ("'''", true, false),
            ("\"", false, true),
            ("'", false, false),
        ] {
            if !self.eat(quote) {
                continue;
            }
            while let Some(c) = self.peek() {
                if escapes && c == '\\' {
                    self.at += 1;
                    if let Some(escaped) = self.peek() {
                        self.at += escaped.len_utf8();
                    }
                } else if self.eat(quote) {
                    // Up to two more quotes may belong to the text.
                    while many && self.eat(&quote[..1]) {}
                    return true;
                } else if c == '\n' && !many {
                    return false;
                } else {
                    self.at += c.len_utf8();
                }
            }
            return false;
        }
        false
    }

    /// Passes a value up to its line's end or a comment; `false` when a
    /// string or a bracket in it does not end.
    fn value(&mut self) -> bool {
        let mut open = Vec::new();
        while let Some(c) = self.peek() {
            match c {
                '"' | '\'' => {
                    if !self.string() {
                        return false;
                    }
                    continue;
                }
                '#' | '\n' if open.is_empty() => return true,
                '#' => {
                    self.skip(|c| c != '\n');
                    continue;
                }
                '[' => open.push(']'),
                '{' => open.push('}'),
                ']' | '}' if open.pop() != Some(c) => return false,
                _ => {}
            }
            self.at += c.len_utf8();
        }
        open.is_empty()
    }
}

/// The `go-tmp` folders Claude Code's sandbox lets no command write to,
/// when a person's settings turn it on; empty otherwise.
///
/// # Errors
/// When the settings cannot be read.
pub fn claude_gap(ctx: &Ctx<'_>) -> Result<Vec<PathBuf>> {
    let file = claude_settings(ctx);
    let (_, Some(text)) = settings_text(ctx, &file)? else {
        return Ok(Vec::new());
    };
    let json = Json::parse(&text).map_err(|e| Error::new(format!("{}: {e}", file.display())))?;
    let sandbox = json.get("sandbox");
    if sandbox
        .and_then(|s| s.get("enabled"))
        .and_then(Json::as_bool)
        != Some(true)
    {
        return Ok(Vec::new());
    }
    let allowed: Vec<PathBuf> = sandbox
        .and_then(|s| s.get("filesystem"))
        .and_then(|f| f.get("allowWrite"))
        .and_then(Json::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(Json::as_str)
        .map(|p| {
            p.strip_prefix("~/")
                .map_or_else(|| PathBuf::from(p), |rest| ctx.paths.home().join(rest))
        })
        .collect();
    let mount = ctx.paths.volumes_dir().join(ctx.paths.volume_name());
    Ok([
        Paths::external_target(&mount).join(GO_TMP),
        ctx.paths.local_target().join(GO_TMP),
    ]
    .into_iter()
    .filter(|folder| !allowed.iter().any(|a| folder.starts_with(a)))
    .collect())
}

/// A person's Claude Code settings.
#[must_use]
pub fn claude_settings(ctx: &Ctx<'_>) -> PathBuf {
    ctx.paths.home().join(".claude/settings.json")
}

#[cfg(test)]
mod tests;
