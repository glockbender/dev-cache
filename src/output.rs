//! The only module that prints: command reports, errors and the prompts of
//! interactive `init` and `uninstall`.
#![allow(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "the single place that writes to the terminal"
)]

use std::io::{self, BufRead as _, IsTerminal as _, Write as _};

use crate::error::Error;
use crate::json::Json;

/// A finished command's output.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    /// Lines for people.
    pub lines: Vec<String>,
    /// The `--json` form.
    pub json: Json,
    /// Exit code (0 unless the command reports a refusal).
    pub exit_code: u8,
}

impl Report {
    /// A successful report.
    #[must_use]
    pub const fn ok(lines: Vec<String>, json: Json) -> Self {
        Self {
            lines,
            json,
            exit_code: 0,
        }
    }
}

/// Prints a report.
pub fn emit(report: &Report, json: bool) {
    if json {
        print!("{}", report.json.to_pretty());
    } else {
        for line in &report.lines {
            println!("{line}");
        }
    }
}

/// Prints one JSON object per line. A closed output (the reader quit) is
/// no reason to panic: the command has done its work, and what it would
/// have printed is lost.
pub fn emit_lines(lines: &[Json]) {
    let mut out = io::stdout().lock();
    for line in lines {
        if writeln!(out, "{}", line.to_line()).is_err() {
            return;
        }
    }
    let _ = out.flush();
}

/// Prints an error: on stderr for people, as JSON on stdout with `--json`.
pub fn emit_error(err: &Error, json: bool) {
    if json {
        print!(
            "{}",
            Json::obj([("error", Json::str(err.message()))]).to_pretty()
        );
    } else {
        eprintln!("dev-cache: {err}");
    }
}

/// Questions asked during interactive commands.
pub trait Prompt {
    /// Whether a person can answer (stdin and stdout are terminals).
    fn interactive(&self) -> bool;

    /// Shows `text` and reads one answer line.
    ///
    /// # Errors
    /// When the terminal cannot be read.
    fn ask(&self, text: &str) -> io::Result<String>;

    /// Tells a person what to do while a command waits.
    fn say(&self, _text: &str) {}
}

/// The terminal.
#[derive(Debug, Default, Clone, Copy)]
pub struct Terminal;

impl Prompt for Terminal {
    fn interactive(&self) -> bool {
        io::stdin().is_terminal() && io::stdout().is_terminal()
    }

    fn say(&self, text: &str) {
        // Standard error, so that `--json` output stays one document.
        eprintln!("{text}");
    }

    fn ask(&self, text: &str) -> io::Result<String> {
        print!("{text}");
        io::stdout().flush()?;
        let mut line = String::new();
        if io::stdin().lock().read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no answer"));
        }
        Ok(line.trim().to_owned())
    }
}
