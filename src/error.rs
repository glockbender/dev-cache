//! The single error type: a message for the user plus an exit code.

use std::fmt;
use std::path::Path;

/// An error that ends a command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    message: String,
    exit_code: u8,
    for_eject: bool,
}

/// Result alias used across the crate.
pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    /// A failure with exit code 1.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 1,
            for_eject: false,
        }
    }

    /// A usage error (bad arguments) with exit code 2.
    #[must_use]
    pub fn usage(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            exit_code: 2,
            for_eject: false,
        }
    }

    /// The end of a recovery that made way for an eject: nothing is wrong,
    /// so no state file or menu shows it as a failure.
    #[must_use]
    pub fn for_eject(message: impl Into<String>) -> Self {
        Self {
            for_eject: true,
            ..Self::new(message)
        }
    }

    /// Whether a recovery made way for an eject.
    #[must_use]
    pub const fn is_for_eject(&self) -> bool {
        self.for_eject
    }

    /// An I/O error on `path` while doing `action`.
    #[must_use]
    pub fn io(action: &str, path: &Path, err: &std::io::Error) -> Self {
        Self::new(format!("{action} {}: {err}", path.display()))
    }

    /// The same error with `note` added to its message; the exit code stays.
    #[must_use]
    pub fn with_note(mut self, note: &str) -> Self {
        self.message = format!("{}; {note}", self.message);
        self
    }

    /// The message shown to the user.
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The process exit code.
    #[must_use]
    pub const fn exit_code(&self) -> u8 {
        self.exit_code
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for Error {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_note_keeps_the_exit_code() {
        let e = Error::usage("bad flag").with_note("see --help");
        assert_eq!(e.message(), "bad flag; see --help");
        assert_eq!(e.exit_code(), 2);
    }

    #[test]
    fn carries_message_and_code() {
        let e = Error::usage("bad flag");
        assert_eq!(e.exit_code(), 2);
        assert_eq!(e.to_string(), "bad flag");
        let io = std::io::Error::other("boom");
        let e = Error::io("read", Path::new("/x"), &io);
        assert_eq!(e.message(), "read /x: boom");
        assert_eq!(e.exit_code(), 1);
    }
}
