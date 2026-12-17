//! The built-in tool registry: one entry per tool.

/// How a tool learns its cache location.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mechanism {
    /// A setting in Go's env file, written with `go env -w`. Go reads that
    /// file on every run, from any shell, app or launchd job.
    GoEnv(&'static str),
    /// An environment variable: a line in `~/.zshenv` for shells and
    /// `launchctl setenv` for apps.
    EnvVar(&'static str),
}

impl Mechanism {
    /// The variable name.
    #[must_use]
    pub const fn var(self) -> &'static str {
        match self {
            Self::GoEnv(v) | Self::EnvVar(v) => v,
        }
    }
}

/// A file-name rule for leftovers that recovery removes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Leftover {
    /// Names ending with the text.
    Suffix(&'static str),
    /// Names containing the text.
    Contains(&'static str),
}

impl Leftover {
    /// Whether `name` matches.
    #[must_use]
    pub fn matches(self, name: &str) -> bool {
        match self {
            Self::Suffix(s) => name.ends_with(s),
            Self::Contains(s) => name.contains(s),
        }
    }
}

/// What recovery cleans after the volume was pulled out mid-write.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Recovery {
    /// Sub-folders (relative to the tool folder, `""` for all of it) where
    /// files written in the last minutes before the disconnect are deleted.
    /// Only for content that is cheap to fetch or rebuild again.
    pub recent: &'static [&'static str],
    /// Leftover files removed anywhere in the tool folder.
    pub leftovers: &'static [Leftover],
    /// Go's `<module>@<version>.partial` markers: remove the half-extracted
    /// module folder together with its marker.
    pub go_partial: bool,
}

/// One supported tool.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tool {
    /// Identifier and folder name under `~/dev-cache`.
    pub id: &'static str,
    /// What the tool keeps there.
    pub what: &'static str,
    /// How the tool is pointed at its folder.
    pub mechanism: Mechanism,
    /// Where the tool keeps its data by default.
    pub default_location: &'static str,
    /// Cleanup after an unclean disconnect.
    pub recovery: Recovery,
}

/// Every supported tool, in display order.
pub const TOOLS: &[Tool] = &[
    Tool {
        id: "go-build",
        what: "Go build cache",
        mechanism: Mechanism::GoEnv("GOCACHE"),
        default_location: "~/Library/Caches/go-build",
        recovery: Recovery {
            recent: &[""],
            leftovers: &[],
            go_partial: false,
        },
    },
    Tool {
        id: "go-mod",
        what: "Go module cache",
        mechanism: Mechanism::GoEnv("GOMODCACHE"),
        default_location: "~/go/pkg/mod",
        recovery: Recovery {
            recent: &["cache/download"],
            leftovers: &[Leftover::Suffix(".lock"), Leftover::Contains(".tmp")],
            go_partial: true,
        },
    },
    Tool {
        id: "tart",
        what: "tart virtual machines and images",
        mechanism: Mechanism::EnvVar("TART_HOME"),
        default_location: "~/.tart",
        // VM disks are not cheap to rebuild; a VM recovers like after power loss.
        recovery: Recovery {
            recent: &[],
            leftovers: &[],
            go_partial: false,
        },
    },
    Tool {
        id: "huggingface",
        what: "Hugging Face models and datasets",
        mechanism: Mechanism::EnvVar("HF_HOME"),
        default_location: "~/.cache/huggingface",
        recovery: Recovery {
            recent: &[],
            leftovers: &[Leftover::Suffix(".incomplete"), Leftover::Suffix(".lock")],
            go_partial: false,
        },
    },
    Tool {
        id: "uv",
        what: "uv package cache",
        mechanism: Mechanism::EnvVar("UV_CACHE_DIR"),
        default_location: "~/.cache/uv",
        recovery: Recovery {
            recent: &[],
            leftovers: &[Leftover::Contains(".tmp")],
            go_partial: false,
        },
    },
];

/// Looks a tool up by id.
#[must_use]
pub fn find(id: &str) -> Option<&'static Tool> {
    TOOLS.iter().find(|t| t.id == id)
}

/// All ids, comma-separated, for messages.
#[must_use]
pub fn ids() -> String {
    TOOLS.iter().map(|t| t.id).collect::<Vec<_>>().join(", ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_is_consistent() {
        let mut all: Vec<&str> = TOOLS.iter().map(|t| t.id).collect();
        all.sort_unstable();
        all.dedup();
        assert_eq!(all.len(), TOOLS.len(), "duplicate ids");
        let mut vars: Vec<&str> = TOOLS.iter().map(|t| t.mechanism.var()).collect();
        vars.sort_unstable();
        vars.dedup();
        assert_eq!(vars.len(), TOOLS.len(), "duplicate variables");
        assert_eq!(
            find("go-build").unwrap().mechanism,
            Mechanism::GoEnv("GOCACHE")
        );
        assert!(find("cargo").is_none());
        assert_eq!(ids(), "go-build, go-mod, tart, huggingface, uv");
    }

    #[test]
    fn leftover_rules_match_names() {
        assert!(Leftover::Suffix(".lock").matches("v1.2.3.lock"));
        assert!(!Leftover::Suffix(".lock").matches("v1.lock.zip"));
        assert!(Leftover::Contains(".tmp").matches("v1.zip.tmp12345"));
        assert!(!Leftover::Contains(".tmp").matches("v1.zip"));
    }
}
