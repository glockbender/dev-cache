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
    /// No setting: a folder of each package, named here, is replaced by a
    /// symlink into `~/dev-cache/<tool>` (see `swiftpm`).
    Link(&'static str),
    /// Per-command selection through uv and uvx on PATH.
    UvShims,
}

impl Mechanism {
    /// The variable name, or for [`Self::Link`] the folder linked.
    #[must_use]
    pub const fn var(self) -> &'static str {
        match self {
            Self::GoEnv(v) | Self::EnvVar(v) | Self::Link(v) => v,
            Self::UvShims => "PATH",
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
    /// Leftover regular files removed: (sub-folder, file-name suffix). Scoped
    /// to sub-folders so a module's own `Cargo.lock` is never touched.
    pub leftovers: &'static [(&'static str, &'static str)],
    /// Go's `cache/download/<module>/@v/<version>.partial` markers: remove the
    /// half-extracted `<module>@<version>` folder, then the marker. Go itself
    /// trusts an extracted folder once the marker is gone, so the marker must
    /// never be deleted alone.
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
    /// That folder, when it is a fixed one doctor can watch: whatever is
    /// written there after the tool was enabled bypassed the setting.
    pub old_default: Option<OldDefault>,
    /// Appended to `~/dev-cache/<id>` to form the setting's value; empty for
    /// most tools. Cargo's `{workspace-path-hash}` gives each workspace its
    /// own folder; Hugging Face's `/hub` keeps the hub cache in the same
    /// sub-folder it has under `HF_HOME`.
    pub value_suffix: &'static str,
    /// Processes that may write through the link while the tool works.
    pub writers: &'static [&'static str],
    /// Whether a build that sees the folder change halfway can combine
    /// outputs from both. Go's caches are content-addressed, so mixing is
    /// safe; Cargo's build folder is not.
    pub unsafe_to_mix: bool,
    /// Whether its processes may run on across a flip of the link: Go's
    /// caches are content-addressed, and a command the flip catches may
    /// fail once, then passes on retry (a host test shows it for one `go
    /// build`). A forced switch neither waits for nor stops them, only the
    /// other tools' processes.
    pub crosses_flip: bool,
    /// Whether the switch onto the volume (the LaunchAgent's, `switch`'s)
    /// waits for its processes, and for files open in its folder under the
    /// local target. Go's do not hold it, for the reason [`Self::crosses_flip`]
    /// gives: agent sessions run Go almost without pause, and a `go run`
    /// program, mapped from the build cache, lives as long as it serves, so
    /// the wait could last all day. Cargo, tart and SwiftPM write in place,
    /// and a Hugging Face or uv download renames into place: a flip under
    /// one fails a large download.
    pub switch_waits: bool,
    /// Cleanup after an unclean disconnect.
    pub recovery: Recovery,
    /// The oldest version of the tool that reads the setting, if any.
    pub needs: Option<Needs>,
}

/// What a folder path is relative to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Under {
    /// The home folder.
    Home,
    /// Go's GOPATH: `~/go`, and the first entry of `go env GOPATH` when that
    /// differs.
    GoPath,
}

/// A tool's default folder, watched once the tool points elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OldDefault {
    /// What `path` is relative to.
    pub under: Under,
    /// The folder.
    pub path: &'static str,
    /// The sub-folder every write passes through (`""` for all of it); only
    /// it is searched, to keep the walk short.
    pub probe: &'static str,
    /// What writes there although the tool is enabled, for the report.
    pub bypass: &'static str,
}

/// A program version a tool needs before its setting has any effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Needs {
    /// The program whose `--version` is checked.
    pub program: &'static str,
    /// The oldest (major, minor) version that works.
    pub min: (u32, u32),
    /// What happens on an older version.
    pub otherwise: &'static str,
    /// Which installation the check sees, for the report.
    pub scope: &'static str,
    /// What to do about an older version.
    pub remedy: &'static str,
    /// Whether the program comes with each rustup toolchain, so that every
    /// installed one is checked too: a workspace whose `rust-toolchain.toml`
    /// pins one gets it, whatever the default is.
    pub per_toolchain: bool,
}

/// The tool whose folder holds the work folders of running Go commands:
/// every one fails while it is missing (see [`crate::gotmp`]).
pub const GO_TMP: &str = "go-tmp";

/// Only disposable uv environments use the cache on the volume.
pub const UV_ISOLATED: &str = "uv-isolated";

const UV: Tool = Tool {
    id: "uv",
    what: "uv package cache",
    mechanism: Mechanism::EnvVar("UV_CACHE_DIR"),
    default_location: "~/.cache/uv",
    old_default: None,
    value_suffix: "",
    writers: &[],
    unsafe_to_mix: false,
    crosses_flip: true,
    switch_waits: true,
    // uv writes through temporary folders and renames; nothing to clean.
    recovery: Recovery {
        recent: &[],
        leftovers: &[],
        go_partial: false,
    },
    needs: None,
};

/// Every supported tool, in display order.
pub const TOOLS: &[Tool] = &[
    Tool {
        id: "go-build",
        what: "Go build cache",
        mechanism: Mechanism::GoEnv("GOCACHE"),
        default_location: "~/Library/Caches/go-build",
        old_default: Some(OldDefault {
            under: Under::Home,
            path: "Library/Caches/go-build",
            probe: "",
            bypass: "a process that runs Go with GOENV=off (Go then skips its env file) or with \
                     GOCACHE in its own environment, or a program started before go-build was \
                     enabled that kept the old location",
        }),
        value_suffix: "",
        writers: &["go"],
        unsafe_to_mix: false,
        crosses_flip: true,
        switch_waits: false,
        recovery: Recovery {
            recent: &[""],
            leftovers: &[],
            go_partial: false,
        },
        needs: None,
    },
    Tool {
        id: "go-mod",
        what: "Go module cache",
        mechanism: Mechanism::GoEnv("GOMODCACHE"),
        default_location: "~/go/pkg/mod",
        old_default: Some(OldDefault {
            under: Under::GoPath,
            path: "pkg/mod",
            // Go downloads every module here before it extracts it beside.
            probe: "cache/download",
            bypass: "a process that runs Go with GOENV=off (Go then skips its env file) or with \
                     GOMODCACHE in its own environment, or a program started before go-mod was \
                     enabled that kept the old location",
        }),
        value_suffix: "",
        writers: &["go"],
        unsafe_to_mix: false,
        crosses_flip: true,
        switch_waits: false,
        recovery: Recovery {
            recent: &["cache/download"],
            leftovers: &[("cache/download", ".lock"), ("cache/download", ".tmp")],
            go_partial: true,
        },
        needs: None,
    },
    Tool {
        id: GO_TMP,
        what: "Go work folders and test programs (GOTMPDIR)",
        mechanism: Mechanism::GoEnv("GOTMPDIR"),
        default_location: "$TMPDIR",
        // Everything writes to $TMPDIR: a write there tells nothing.
        old_default: None,
        value_suffix: "",
        writers: &["go"],
        unsafe_to_mix: false,
        // A work folder is not content-addressed: the move onto the volume
        // bridges those in use (see `gotmp::flip_bridged`).
        crosses_flip: true,
        switch_waits: false,
        // No later command reads a work folder; `gotmp::sweep` clears them.
        recovery: Recovery {
            recent: &[],
            leftovers: &[],
            go_partial: false,
        },
        needs: None,
    },
    Tool {
        id: "cargo-build",
        what: "Cargo intermediate build artifacts (build.build-dir)",
        mechanism: Mechanism::EnvVar("CARGO_BUILD_BUILD_DIR"),
        default_location: "<workspace>/target",
        old_default: None,
        value_suffix: "/{workspace-path-hash}",
        writers: &["cargo", "rustc", "cargo-nextest", "cargo-llvm-cov"],
        unsafe_to_mix: true,
        crosses_flip: false,
        switch_waits: true,
        // Final binaries stay in each workspace's target/. Cargo rebuilds a
        // unit whose output or fingerprint is missing, and rustc starts over
        // when its incremental state is incomplete.
        recovery: Recovery {
            recent: &[""],
            leftovers: &[],
            go_partial: false,
        },
        // build.build-dir is stable since Cargo 1.91; older Cargo ignores
        // the variable without a word.
        needs: Some(Needs {
            program: "cargo",
            min: (1, 91),
            otherwise: "older Cargo ignores CARGO_BUILD_BUILD_DIR and builds into target/",
            scope: "default toolchain",
            remedy: "make a newer toolchain the default, e.g. `rustup update stable && rustup default stable`",
            per_toolchain: true,
        }),
    },
    Tool {
        id: "tart",
        what: "tart virtual machines and images",
        mechanism: Mechanism::EnvVar("TART_HOME"),
        default_location: "~/.tart",
        old_default: None,
        value_suffix: "",
        writers: &["tart"],
        unsafe_to_mix: false,
        crosses_flip: false,
        switch_waits: true,
        // VM disks are not cheap to rebuild; a VM recovers like after power loss.
        recovery: Recovery {
            recent: &[],
            leftovers: &[],
            go_partial: false,
        },
        needs: None,
    },
    Tool {
        id: "huggingface",
        what: "Hugging Face Hub downloads (models, dataset files)",
        // Only the hub cache: the login token and the Xet cache stay under
        // HF_HOME on the internal disk.
        mechanism: Mechanism::EnvVar("HF_HUB_CACHE"),
        default_location: "~/.cache/huggingface/hub",
        old_default: None,
        value_suffix: "/hub",
        writers: &[],
        unsafe_to_mix: false,
        crosses_flip: true,
        switch_waits: true,
        // A blob written just before the disconnect may be cut short, so
        // every hub file written then goes: blobs and refs, not the snapshot
        // links. A dangling link makes the hub download that file again; a
        // missing ref makes the model unresolvable offline, even with its
        // blobs intact, until the next online use (both measured with
        // huggingface_hub 2.8). Only `dev-cache eject` clears the dirty flag,
        // so after a Finder eject or a pulled cable a model fetched in the
        // last minutes before the volume was last seen in use is downloaded
        // again; one fetched ten minutes or more before that stays (see
        // `recovery::cut_short`).
        recovery: Recovery {
            recent: &["hub"],
            leftovers: &[("hub", ".incomplete"), ("hub/.locks", ".lock")],
            go_partial: false,
        },
        needs: None,
    },
    UV,
    Tool {
        id: "swiftpm",
        what: "SwiftPM build folders (each linked package's .build)",
        mechanism: Mechanism::Link(".build"),
        default_location: "<package>/.build",
        old_default: None,
        // One folder per package, named by a hash of its path, as Cargo's
        // {workspace-path-hash} names one per workspace.
        value_suffix: "/{package-path-hash}",
        // `swift run` replaces itself with the product, so it holds nothing
        // once built. Cargo writes there too where a project points
        // CARGO_TARGET_DIR into .build, as Agent Watch's Taskfile does.
        writers: &[
            "swift-build",
            "swift-test",
            "swift-run",
            "swift-package",
            "cargo",
            "rustc",
        ],
        // Like Cargo's, a SwiftPM build folder is not content-addressed.
        unsafe_to_mix: true,
        crosses_flip: false,
        // A build writes in place, as Cargo's does.
        switch_waits: true,
        // A build rebuilds what is missing; a dependency clone in
        // `repositories/` cut short needs `swift package reset`, as it
        // would after any cut.
        recovery: Recovery {
            recent: &[""],
            leftovers: &[],
            go_partial: false,
        },
        needs: None,
    },
    Tool {
        id: UV_ISOLATED,
        what: "uv run --isolated, uvx and uv tool run (via ~/.local/bin)",
        mechanism: Mechanism::UvShims,
        ..UV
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
        assert_eq!(
            ids(),
            "go-build, go-mod, go-tmp, cargo-build, tart, huggingface, uv, swiftpm, uv-isolated"
        );
    }

    #[test]
    fn recovery_stays_inside_the_folder_the_setting_names() {
        for tool in TOOLS.iter().filter(|t| !t.value_suffix.contains('{')) {
            let dir = tool.value_suffix.trim_start_matches('/');
            let subs = tool
                .recovery
                .recent
                .iter()
                .chain(tool.recovery.leftovers.iter().map(|(sub, _)| sub));
            for sub in subs {
                assert!(
                    dir.is_empty() || *sub == dir || sub.starts_with(&format!("{dir}/")),
                    "{}: recovery folder {sub:?} is outside {dir:?}",
                    tool.id
                );
            }
        }
        let hf = find("huggingface").unwrap();
        assert_eq!(hf.mechanism, Mechanism::EnvVar("HF_HUB_CACHE"));
        assert_eq!(hf.value_suffix, "/hub");
    }

    #[test]
    fn only_go_runs_on_across_a_switch_that_waits() {
        let free: Vec<&str> = TOOLS
            .iter()
            .filter(|t| !t.switch_waits)
            .map(|t| t.id)
            .collect();
        assert_eq!(free, ["go-build", "go-mod", "go-tmp"]);
        // What the waiting switch lets through, a forced one does too.
        assert!(TOOLS.iter().all(|t| t.switch_waits || t.crosses_flip));
    }
}
