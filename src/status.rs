//! `status`: where the link points and why, volume, dirty flag, tools.

use std::path::{Path, PathBuf};

use crate::app::Ctx;
use crate::error::Result;
use crate::json::Json;
use crate::ops::{self, ToolView};
use crate::paths::Paths;
use crate::state::State;
use crate::switch;
use crate::sys::Proc;
use crate::volume::{self, Volume};

/// Everything `status` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    /// Whether `init` has run.
    pub set_up: bool,
    /// Where `~/dev-cache` points (`None`: missing).
    pub link: Option<PathBuf>,
    /// Where it should point now.
    pub desired: PathBuf,
    /// The volume.
    pub volume: Volume,
    /// Dirty flag, when the volume is ready.
    pub dirty: Option<bool>,
    /// Whether the disk was detached and attached again while the link
    /// stayed on its volume, so a recovery is owed (`None`: no flag, or
    /// cannot tell).
    pub reattached: Option<bool>,
    /// The Cargo builds that owed recovery waits for.
    pub recovery_waits: Vec<Proc>,
    /// Tools and their settings.
    pub tools: Vec<ToolView>,
    /// Whether the LaunchAgent is loaded (`None`: cannot tell).
    pub agent_loaded: Option<bool>,
}

impl Status {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("set_up", Json::Bool(self.set_up)),
            (
                "link",
                Json::opt_str(self.link.as_ref().map(|p| p.display().to_string())),
            ),
            ("desired", Json::str(self.desired.display().to_string())),
            (
                "switch_pending",
                Json::Bool(self.link.as_ref() != Some(&self.desired)),
            ),
            ("volume", self.volume.to_json()),
            ("dirty", self.dirty.map_or(Json::Null, Json::Bool)),
            (
                "reattached_unnoticed",
                self.reattached.map_or(Json::Null, Json::Bool),
            ),
            (
                "recovery_waits_for",
                switch::procs_json(&self.recovery_waits),
            ),
            (
                "agent_loaded",
                self.agent_loaded.map_or(Json::Null, Json::Bool),
            ),
            (
                "tools",
                Json::Arr(self.tools.iter().map(ToolView::to_json).collect()),
            ),
        ])
    }

    /// Lines for people.
    #[must_use]
    pub fn lines(&self) -> Vec<String> {
        let mut lines = Vec::new();
        if !self.set_up {
            lines.push("not set up; run `dev-cache init`".to_owned());
        }
        lines.push(self.link.as_ref().map_or_else(
            || "~/dev-cache is missing".to_owned(),
            |p| format!("~/dev-cache -> {}", p.display()),
        ));
        if self.link.as_ref() != Some(&self.desired) {
            lines.push(format!(
                "switch pending: should point to {}",
                self.desired.display()
            ));
        }
        lines.push(format!("volume: {}", self.volume.describe()));
        if let Some(dirty) = self.dirty {
            lines.push(format!(
                "dirty flag: {}",
                match (dirty, self.reattached) {
                    (true, Some(true)) => format!(
                        "set; the disk was detached and attached again since it was last seen \
                         in use; {}",
                        owed_text(&self.recovery_waits)
                    ),
                    (true, _) => "set (in use, not ejected yet)".to_owned(),
                    (false, _) => "clear".to_owned(),
                }
            ));
        }
        lines.push(format!(
            "LaunchAgent: {}",
            match self.agent_loaded {
                Some(true) => "loaded",
                Some(false) => "not loaded",
                None => "unknown",
            }
        ));
        lines.push("tools:".to_owned());
        for v in &self.tools {
            let mark = v.status.map_or("-", crate::state::Status::as_str);
            lines.push(format!("  {:<12} {:<9} {}", v.tool.id, mark, v.current));
        }
        lines
    }
}

/// Whether the disk was detached and attached again while `link` stayed on
/// its volume, so a recovery is owed: the dirty flag on `mount` names another
/// attachment than the current one, or records when a run found one. With
/// the link elsewhere the detach was noticed, and the recovery is owed
/// anyway. Read without a line in the log, since status changes nothing.
pub(crate) fn reattached(ctx: &Ctx<'_>, mount: &Path, link: Option<&Path>) -> Option<bool> {
    if link != Some(Paths::external_target(mount).as_path()) {
        return Some(false);
    }
    switch::reattached_since_flag(ctx, mount, ctx.sys.attachment(mount).ok().as_ref())
}

/// What an owed recovery of the disk mounted at `mount` waits for: Cargo
/// builds, which the switch never moves the link under, and processes with
/// a file open for writing in the volume's dev-cache folder, which the
/// recovery could delete under them. A part is left out when `ps` or `lsof`
/// fails.
pub(crate) fn recovery_waits(ctx: &Ctx<'_>, state: Option<&State>, mount: &Path) -> Vec<Proc> {
    let mut waits = state.map_or_else(Vec::new, |state| {
        ctx.sys
            .processes_named(&switch::unmixable_writers(state))
            .unwrap_or_default()
    });
    let written = Paths::external_target(mount);
    for p in ctx
        .sys
        .open_files_under(&[], &[&written])
        .unwrap_or_default()
    {
        if !waits.contains(&p) {
            waits.push(p);
        }
    }
    waits.sort();
    waits
}

/// What happens to an owed recovery while `waits` run.
pub(crate) fn owed_text(waits: &[Proc]) -> String {
    if waits.is_empty() {
        "the next switch recovers it, unless a Cargo build runs or a file is open for writing \
         in the volume's dev-cache folder by then"
            .to_owned()
    } else {
        format!(
            "its recovery waits for {} (Cargo builds, or files open for writing in the volume's \
             dev-cache folder); what they write there meanwhile goes too",
            switch::describe_procs(waits)
        )
    }
}

/// Collects the status; never changes anything.
///
/// # Errors
/// When the state file is broken or `~/dev-cache` is not a symlink.
pub fn run(ctx: &Ctx<'_>) -> Result<Status> {
    let state = State::load(ctx.fs, &ctx.paths)?;
    let volume = volume::probe(
        ctx.fs,
        ctx.sys,
        &ctx.paths,
        state.as_ref().and_then(|s| s.volume_uuid.as_deref()),
    );
    let link = switch::current_link(ctx)?;
    let (dirty, reattached) = match &volume {
        Volume::Ready { mount, .. } => (
            Some(ctx.fs.symlink_metadata(&switch::dirty_flag(mount)).is_ok()),
            reattached(ctx, mount, link.as_deref()),
        ),
        _ => (None, None),
    };
    let recovery_waits = if reattached == Some(true) {
        match &volume {
            Volume::Ready { mount, .. } => recovery_waits(ctx, state.as_ref(), mount),
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };
    Ok(Status {
        set_up: state.is_some(),
        link,
        desired: switch::desired_target(&ctx.paths, &volume),
        tools: ops::tool_views(ctx, state.as_ref()),
        agent_loaded: ctx.sys.agent_loaded().ok(),
        dirty,
        reattached,
        recovery_waits,
        volume,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::ops::{InitOptions, init};
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

    #[test]
    fn before_and_after_init() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let s = run(&ctx).unwrap();
        assert!(!s.set_up);
        assert!(s.lines()[0].contains("not set up"));
        assert!(s.lines().iter().any(|l| l.contains("switch pending")));
        assert_eq!(
            s.to_json().get("switch_pending").unwrap().as_bool(),
            Some(true)
        );

        let options = InitOptions {
            enable: vec![crate::tools::find("go-build").unwrap()],
            ..InitOptions::default()
        };
        init(&ctx, &options).unwrap();
        let s = run(&ctx).unwrap();
        assert!(s.set_up);
        assert_eq!(s.link, Some(paths.local_target()));
        assert_eq!(s.dirty, None);
        assert_eq!(s.agent_loaded, Some(true));
        let lines = s.lines();
        assert!(
            lines
                .iter()
                .any(|l| l.contains("go-build") && l.contains("enabled"))
        );
        assert!(lines.iter().any(|l| l.contains("LaunchAgent: loaded")));
        assert!(!lines.iter().any(|l| l.contains("switch pending")));
        assert_eq!(
            s.to_json().get("tools").unwrap().as_array().unwrap().len(),
            crate::tools::TOOLS.len()
        );
    }

    #[test]
    fn dirty_flag_shows_for_a_ready_volume() {
        let s = Status {
            set_up: true,
            link: None,
            desired: PathBuf::from("/v/dev-cache"),
            volume: Volume::Ready {
                mount: PathBuf::from("/v"),
                uuid: "U".into(),
            },
            dirty: Some(true),
            reattached: Some(false),
            recovery_waits: Vec::new(),
            tools: Vec::new(),
            agent_loaded: None,
        };
        let lines = s.lines();
        assert!(lines.iter().any(|l| l.contains("dirty flag: set (in use")));
        assert!(lines.iter().any(|l| l.contains("~/dev-cache is missing")));
        assert!(lines.iter().any(|l| l.contains("LaunchAgent: unknown")));
        let clean = Status {
            dirty: Some(false),
            agent_loaded: Some(false),
            ..s
        };
        assert!(
            clean
                .lines()
                .iter()
                .any(|l| l.contains("dirty flag: clear"))
        );
        assert!(clean.lines().iter().any(|l| l.contains("not loaded")));
    }

    #[test]
    fn shows_a_disk_attached_again_unnoticed() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let mount = dir.path().join("vol");
        std::fs::create_dir_all(&mount).unwrap();
        let flag = switch::dirty_flag(&mount);
        let current = sys.attachment.borrow().clone().unwrap().id();
        let on_volume = Paths::external_target(&mount);
        let reads = |text: &str| {
            std::fs::write(&flag, text).unwrap();
            reattached(&ctx, &mount, Some(&on_volume))
        };
        assert_eq!(
            reads(&format!("in use since 1; seen 2; attach {current}; x\n")),
            Some(false)
        );
        assert_eq!(
            reads("in use since 1; seen 2; attach boot-0/disk9s1/1; x\n"),
            Some(true)
        );
        // With the link local the detach was noticed: not an unnoticed one.
        assert_eq!(
            reattached(&ctx, &mount, Some(&paths.local_target())),
            Some(false)
        );
        // An older flag, or an attachment that cannot be read: cannot tell.
        assert_eq!(reads("in use since 1; x\n"), None);
        *sys.attachment.borrow_mut() = None;
        assert_eq!(
            reads("in use since 1; seen 2; attach boot-0/disk9s1/1; x\n"),
            None
        );
        // Unless a run recorded when it found the disk attached again.
        assert_eq!(
            reads("in use since 1; seen 2; attach boot-0/disk9s1/1; reattached 3; x\n"),
            Some(true)
        );
        assert!(!paths.log_file().exists(), "status writes no log");

        let s = Status {
            set_up: true,
            link: Some(Paths::external_target(&mount)),
            desired: Paths::external_target(&mount),
            volume: Volume::Ready {
                mount,
                uuid: "U".into(),
            },
            dirty: Some(true),
            reattached: Some(true),
            recovery_waits: Vec::new(),
            tools: Vec::new(),
            agent_loaded: Some(true),
        };
        assert!(
            s.lines()
                .iter()
                .any(|l| l.contains("the next switch recovers it, unless a Cargo build runs"))
        );
        assert_eq!(
            s.to_json().get("reattached_unnoticed").unwrap().as_bool(),
            Some(true)
        );
        let cargo = Proc {
            pid: 7,
            name: "cargo".into(),
        };
        let waiting = Status {
            recovery_waits: vec![cargo],
            ..s
        };
        assert!(
            waiting
                .lines()
                .iter()
                .any(|l| l.contains("its recovery waits for cargo (7) (Cargo builds"))
        );
        let json = waiting.to_json();
        let waits = json.get("recovery_waits_for").unwrap().as_array().unwrap();
        assert_eq!(waits[0].get("name").unwrap().as_str(), Some("cargo"));
    }

    #[test]
    fn an_owed_recovery_waits_for_cargo_builds_and_writers_on_the_volume() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let local = paths.local_target();
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let mount = dir.path().join("vol");
        let mut state = State::new("devcache".into());
        assert!(recovery_waits(&ctx, Some(&state), &mount).is_empty());
        let proc = |pid, name: &str| Proc {
            pid,
            name: name.into(),
        };
        sys.procs
            .borrow_mut()
            .extend([proc(7, "cargo"), proc(8, "go")]);
        sys.procs_for_calls.set(9);
        for id in ["go-build", "cargo-build"] {
            state.tools.insert(
                id.into(),
                crate::state::ToolRecord {
                    status: crate::state::Status::Enabled,
                    var: "X".into(),
                    previous: crate::state::Previous::GoEnv { value: None },
                    enabled_at: None,
                },
            );
        }
        let external = Paths::external_target(&mount);
        // A writer in the volume's dev-cache folder holds it; a reader there,
        // and a writer in the local folder or elsewhere on the volume, do not.
        sys.open.borrow_mut().extend([
            (external.join("huggingface/x.incomplete"), proc(9, "hf")),
            (local.join("go-build/x"), proc(10, "go")),
            (mount.join("notes.txt"), proc(11, "vim")),
        ]);
        sys.open_reading
            .borrow_mut()
            .push((external.join("cargo-build/m.dylib"), proc(12, "srv")));
        assert_eq!(
            recovery_waits(&ctx, Some(&state), &mount),
            [proc(7, "cargo"), proc(9, "hf")]
        );
        assert_eq!(recovery_waits(&ctx, None, &mount), [proc(9, "hf")]);
    }
}
