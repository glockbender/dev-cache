//! `status`: where the link points and why, volume, dirty flag, tools.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::app::Ctx;
use crate::doctor;
use crate::error::Result;
use crate::events::{Event, Events, Kind};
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
    /// The latest detach without eject the event file records.
    pub last_detach: Option<Event>,
    /// Since when the volume has not answered, as the event file records.
    pub hung_since: Option<i64>,
    /// The time of this status, in seconds since 1970.
    pub now: i64,
}

/// When `secs` seconds since 1970 was, in words.
fn ago(now: i64, secs: i64) -> String {
    let at = |s: i64| UNIX_EPOCH + Duration::from_secs(u64::try_from(s).unwrap_or(0));
    doctor::ago(at(now), at(secs))
}

fn detach_line(now: i64, at: i64) -> String {
    format!("last detach without eject: {}", ago(now, at))
}

/// The latest detach without eject, in words, for `doctor`.
pub(crate) fn last_detach_text(now: SystemTime, ev: &Events) -> Option<String> {
    let now = crate::events::secs(now);
    ev.last(Kind::Detached).map(|e| detach_line(now, e.at))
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
                "last_unclean_detach",
                self.last_detach.as_ref().map_or(Json::Null, Event::to_json),
            ),
            ("hung_since", self.hung_since.map_or(Json::Null, Json::Int)),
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
        if let Some(since) = self.hung_since {
            lines.push(format!("not answering since {}", ago(self.now, since)));
        }
        if let Some(e) = &self.last_detach {
            lines.push(detach_line(self.now, e.at));
        }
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

/// What an owed recovery of the disk mounted at `mount` waits for: what
/// the switch's own wait finds (see [`switch::busy`]), writers of set-up
/// tools, files open in the local folder and files open for writing in the
/// volume's dev-cache folder. Empty when not set up, or when `ps` or `lsof`
/// fails.
pub(crate) fn recovery_waits(ctx: &Ctx<'_>, state: Option<&State>, mount: &Path) -> Vec<Proc> {
    state.map_or_else(Vec::new, |state| {
        switch::busy(ctx, state, &ctx.paths.local_target(), Some(mount)).unwrap_or_default()
    })
}

/// What happens to an owed recovery while `waits` run.
pub(crate) fn owed_text(waits: &[Proc]) -> String {
    if waits.is_empty() {
        "the next switch recovers it, unless by then a set-up tool writes, a file is open in \
         the local folder, or one is open for writing in the volume's dev-cache folder"
            .to_owned()
    } else {
        format!(
            "its recovery waits for {} (set-up tools writing, files open in the local folder, \
             or files open for writing in the volume's dev-cache folder); what Cargo builds \
             write on the volume meanwhile goes too",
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
    let ev = Events::load(ctx.fs, &ctx.paths);
    Ok(Status {
        last_detach: ev.last(Kind::Detached).cloned(),
        // Only while it does not answer: a record outlives that until the
        // next switch.
        hung_since: match &volume {
            Volume::Hung { mount, .. } => ev
                .hang
                .as_ref()
                .filter(|h| &h.mount == mount)
                .map(|h| h.since),
            _ => None,
        },
        now: crate::events::secs(ctx.sys.now()),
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
    fn shows_a_volume_that_does_not_answer_and_the_last_detach() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let mount = paths.volumes_dir().join("devcache");
        std::fs::create_dir(&mount).unwrap();
        sys.hung.borrow_mut().push(mount.clone());
        let now = crate::events::secs(sys.now.get());
        let mut ev = Events::default();
        ev.record(now - 3600, Kind::Detached, "gone");
        ev.hang = Some(crate::events::Hang {
            since: now - 120,
            mount,
            probe: sys.hung_probe(),
            left_volume: true,
        });
        ev.save(&RealFs, &paths).unwrap();
        let s = run(&ctx).unwrap();
        let lines = s.lines();
        assert!(lines.iter().any(|l| l.contains("disk access prompt")));
        State::new("devcache".into()).save(&RealFs, &paths).unwrap();
        assert!(lines.contains(&"not answering since 2 min ago".to_owned()));
        assert!(lines.contains(&"last detach without eject: 60 min ago".to_owned()));
        let json = s.to_json();
        assert_eq!(json.get("hung_since").unwrap().as_i64(), Some(now - 120));
        assert_eq!(
            json.get("last_unclean_detach")
                .unwrap()
                .get("kind")
                .unwrap()
                .as_str(),
            Some("detached")
        );
        assert!(
            doctor::run(&ctx, false)
                .unwrap()
                .lines()
                .iter()
                .any(|l| l.contains("answer it, and until then"))
        );

        // Answering again before the next switch: the record is not shown.
        sys.hung.borrow_mut().clear();
        let s = run(&ctx).unwrap();
        assert!(!s.lines().iter().any(|l| l.contains("not answering")));
        assert_eq!(s.to_json().get("hung_since"), Some(&Json::Null));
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
            last_detach: None,
            hung_since: None,
            now: 0,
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
            last_detach: None,
            hung_since: None,
            now: 0,
        };
        assert!(
            s.lines()
                .iter()
                .any(|l| l.contains("the next switch recovers it, unless by then a set-up tool"))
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
                .any(|l| l.contains("its recovery waits for cargo (7) (set-up tools writing"))
        );
        let json = waiting.to_json();
        let waits = json.get("recovery_waits_for").unwrap().as_array().unwrap();
        assert_eq!(waits[0].get("name").unwrap().as_str(), Some("cargo"));
    }

    #[test]
    fn an_owed_recovery_waits_for_what_the_switch_waits_for() {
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
        // Writers of set-up tools, anything open in the local folder and a
        // writer in the volume's dev-cache folder hold it; a reader there and
        // a writer elsewhere on the volume do not.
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
            [
                proc(7, "cargo"),
                proc(8, "go"),
                proc(9, "hf"),
                proc(10, "go")
            ]
        );
        assert!(recovery_waits(&ctx, None, &mount).is_empty());
    }
}
