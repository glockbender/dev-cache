//! `status`: where the link points and why, volume, dirty flag, tools.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::access;
use crate::app::Ctx;
use crate::doctor;
use crate::error::Result;
use crate::events::{Event, Events, Kind};
use crate::json::Json;
use crate::ops::{self, ToolView};
use crate::paths::Paths;
use crate::prune::auto::Cleaning;
use crate::recovering::{self, Recovering};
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
    /// Why the LaunchAgent keeps off the volume, or why that cannot be
    /// told; `None` with access, or while no record tells.
    pub access: Option<access::Missing>,
    /// Dirty flag, when the volume is ready.
    pub dirty: Option<bool>,
    /// Whether the disk was detached and attached again while the link
    /// stayed on its volume, so a recovery is owed (`None`: no flag, or
    /// cannot tell).
    pub reattached: Option<bool>,
    /// The Cargo or Swift builds that owed recovery waits for.
    pub recovery_waits: Vec<Proc>,
    /// Why `lsof` failed while a switch to the volume or an owed recovery
    /// waits: until it works, what it waits for is not known.
    pub lsof_failed: Option<String>,
    /// The dirty flag an eject ended before its unmount cleared, while it
    /// is not back.
    pub cleared: Option<Cleared>,
    /// The recovery under way, and what is told of it.
    pub recovering: Option<(Recovering, String)>,
    /// Tools and their settings.
    pub tools: Vec<ToolView>,
    /// Whether the LaunchAgent is loaded (`None`: cannot tell).
    pub agent_loaded: Option<bool>,
    /// The latest detach without eject the event file records.
    pub last_detach: Option<Event>,
    /// Since when the volume has not answered, as the event file records.
    pub hung_since: Option<i64>,
    /// The flip that put the link where it is now, onto the volume, while
    /// the record of the Go commands that ran across it stands.
    pub moved: Option<switch::Crossed>,
    /// The daily cleaning, and what its last pass did.
    pub cleaning: Cleaning,
    /// The time of this status, in seconds since 1970.
    pub now: i64,
}

/// A dirty flag an eject cleared before an unmount it did not see through,
/// saved on the internal disk (see `switch::settle_cleared_flag`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Cleared {
    /// The UUID of the volume it is of; `None`: the file cannot be read,
    /// and counts as the flag of the volume found ready next.
    pub volume: Option<String>,
    /// Whether it is the ready volume's.
    pub here: bool,
    /// Whether it is known to be another volume's than the one ready, or,
    /// with none ready, the one the state file names.
    pub foreign: bool,
    /// Whether a recovery is owed: the disk is not in the attachment the
    /// flag names, or that cannot be told. Otherwise the flag comes back as
    /// it was at the next switch.
    pub owed: bool,
}

impl Cleared {
    fn to_json(&self) -> Json {
        Json::obj([
            ("volume", Json::opt_str(self.volume.clone())),
            ("ready", Json::Bool(self.here)),
            ("other_volume", Json::Bool(self.foreign)),
            ("recovery_owed", Json::Bool(self.owed)),
        ])
    }

    fn line(&self, waits: &switch::Busy) -> String {
        let cut = "cleared by an eject that ended before its unmount";
        match (&self.volume, self.here, self.foreign) {
            (_, true, _) if self.owed => format!(
                "dirty flag: {cut}, and the disk was attached again since, or that cannot be \
                 told: it comes back, and {}",
                owed_text(waits)
            ),
            (_, true, _) => {
                format!("dirty flag: {cut}; it comes back as it was at the next switch")
            }
            (Some(uuid), false, true) => format!(
                "dirty flag of volume {uuid}: {cut}; that volume is recovered once ready again. \
                 Until then an eject of another volume keeps that one's flag, so it is recovered \
                 at its next attach; if volume {uuid} is gone for good, remove \
                 ~/Library/Application Support/dev-cache/cleared-flag"
            ),
            (Some(uuid), false, false) => format!(
                "dirty flag of volume {uuid}: {cut}; it comes back once the volume is ready \
                 again, and the volume is recovered then if its disk was attached again meanwhile"
            ),
            (None, false, _) => {
                "the dirty flag an eject cleared cannot be read: the volume found ready next is \
                 recovered"
                    .to_owned()
            }
        }
    }
}

/// What an eject cut off before its unmount left of the dirty flag, read
/// without a line in the log: `None` when nothing, or when the flag is back
/// on the ready `volume`. With none ready, `expected` is the UUID the state
/// file names, if any: a file of that volume is never called another's.
pub(crate) fn cleared(ctx: &Ctx<'_>, volume: &Volume, expected: Option<&str>) -> Option<Cleared> {
    let (mount, uuid) = match volume {
        Volume::Ready { mount, uuid } => (Some(mount), Some(uuid.as_str())),
        _ => (None, expected),
    };
    // A disk that does not answer is still attached: once it does, its
    // flag comes back as it was.
    let left = !matches!(volume, Volume::Hung { .. });
    let (saved, foreign, owed) = match switch::saved_flag(ctx, uuid.unwrap_or_default()) {
        switch::Saved::None => return None,
        switch::Saved::Other(other) => (Some(other), uuid.is_some(), uuid.is_some() || left),
        switch::Saved::Mine(text) => (
            uuid.map(str::to_owned),
            false,
            mount.map_or(left, |m| {
                !switch::stayed_attached(&text, ctx.sys.attachment(m).ok().as_ref())
            }),
        ),
        switch::Saved::Damaged(_) => (None, false, true),
    };
    let back = mount.is_some_and(|m| ctx.fs.symlink_metadata(&switch::dirty_flag(m)).is_ok());
    if back && !foreign {
        return None;
    }
    Some(Cleared {
        volume: saved,
        here: mount.is_some() && !foreign,
        foreign,
        owed,
    })
}

impl Status {
    /// When the link moved onto the volume, and what Go commands ran then:
    /// what a session whose `go` command failed oddly looks for.
    fn moved_line(&self, c: &switch::Crossed) -> String {
        let ago = match self.now - c.at {
            s if s < 120 => format!("{} s ago", s.max(0)),
            _ => ago(self.now, c.at),
        };
        let when = c
            .clock
            .as_ref()
            .map_or_else(|| ago.clone(), |clock| format!("at {clock} ({ago})"));
        c.line(&format!("moved onto the volume {when}"))
    }
}

/// The record of the Go commands that ran across the flip that put `link`
/// where it is, onto a volume; `None` when the link is elsewhere, or moved
/// since that record was made.
fn crossed(ctx: &Ctx<'_>, ev: &Events, link: Option<&Path>) -> Option<switch::Crossed> {
    let link = link?;
    if link == ctx.paths.local_target() || ctx.paths.mount_of(link).is_none() {
        return None;
    }
    let c = ev.crossed.as_ref().and_then(switch::Crossed::from_json)?;
    (switch::flipped_at(ctx).ok()? == c.at).then_some(c)
}

/// How long before `now` the moment `secs` was, in words.
pub(crate) fn ago(now: i64, secs: i64) -> String {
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
            ("build", crate::update::version().json),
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
            (
                "access",
                Json::opt_str(self.access.as_ref().map(|a| a.text.clone())),
            ),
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
                "recovering",
                self.recovering
                    .as_ref()
                    .map_or(Json::Null, |(r, _)| r.to_json()),
            ),
            ("lsof_failed", Json::opt_str(self.lsof_failed.clone())),
            (
                "cleared_flag",
                self.cleared.as_ref().map_or(Json::Null, Cleared::to_json),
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
            ("cleaning", self.cleaning.to_json()),
            (
                "crossed",
                self.moved
                    .as_ref()
                    .map_or(Json::Null, switch::Crossed::to_json),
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
                "switch pending: should point to {}{}",
                self.desired.display(),
                match (&self.access, &self.lsof_failed) {
                    // Off the volume, a switch needs no access.
                    (Some(a), _) if a.keeps_off && matches!(self.volume, Volume::Ready { .. }) =>
                        format!("; {}", a.of_link("it waits for disk access")),
                    (_, Some(e)) => format!("; it waits until dev-cache can list open files ({e})"),
                    (_, None) => String::new(),
                }
            ));
        }
        if let Some((_, text)) = &self.recovering {
            lines.push(text.clone());
        } else {
            // Under its check the volume is unmounted: "not attached".
            lines.push(format!("volume: {}", self.volume.describe()));
        }
        if let Some(a) = &self.access {
            lines.push(format!("disk access: {}", a.text));
        }
        if let Some(m) = &self.moved {
            lines.push(self.moved_line(m));
        }
        if let Some(since) = self.hung_since {
            lines.push(format!("not answering since {}", ago(self.now, since)));
        }
        if let Some(e) = &self.last_detach {
            lines.push(detach_line(self.now, e.at));
        }
        let cleared_here = self.cleared.as_ref().filter(|c| c.here);
        let waits = switch::Busy {
            procs: self.recovery_waits.clone(),
            lsof_failed: self.lsof_failed.clone(),
        };
        if let Some(c) = &self.cleared {
            lines.push(c.line(&waits));
        }
        if let (Some(dirty), None, None) = (self.dirty, cleared_here, &self.recovering) {
            lines.push(format!(
                "dirty flag: {}",
                match (dirty, self.reattached) {
                    (true, Some(true)) => format!(
                        "set; the disk was detached and attached again since it was last seen \
                         in use; {}",
                        owed_text(&waits)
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
        lines.extend(self.cleaning.line(self.now));
        lines.push("tools:".to_owned());
        for v in &self.tools {
            let mark = v.status.map_or("-", crate::state::Status::as_str);
            lines.push(format!("  {:<12} {:<9} {}", v.tool.id, mark, v.current));
        }
        lines.extend(crate::update::version().lines);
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

/// What a switch to the volume waits for, as its own wait finds it (see
/// [`switch::busy`]): Cargo, tart and SwiftPM processes, files open in the local
/// folder outside Go's caches and, with `recovering` the mount of a disk it
/// recovers first, files open for writing in its dev-cache folder; or a
/// failed `lsof`.
/// Empty when not set up, or when `ps` fails.
pub(crate) fn switch_waits(
    ctx: &Ctx<'_>,
    state: Option<&State>,
    recovering: Option<&Path>,
) -> switch::Busy {
    state.map_or_else(switch::Busy::default, |state| {
        switch::busy(ctx, state, &ctx.paths.local_target(), recovering).unwrap_or_default()
    })
}

/// What happens to an owed recovery while `waits` hold it.
pub(crate) fn owed_text(waits: &switch::Busy) -> String {
    let lsof = waits
        .lsof_failed
        .as_ref()
        .map(|e| format!("dev-cache can list open files ({e})"));
    match (waits.procs.is_empty(), lsof) {
        (true, None) => {
            "the next switch recovers it, unless by then Cargo, tart or a Swift build runs, \
                         a file is open in the local folder outside Go's caches, or one is open \
                         for writing in the volume's dev-cache folder"
                .to_owned()
        }
        (true, Some(lsof)) => format!("its recovery waits until {lsof}"),
        (false, lsof) => format!(
            "its recovery waits for {} (Cargo, tart or Swift builds running, files open in the \
             local folder outside Go's caches, or files open for writing in the volume's dev-cache \
             folder){}; what Cargo and Swift builds write on the volume meanwhile goes too",
            switch::describe_procs(&waits.procs),
            lsof.map_or_else(String::new, |l| format!(", and until {l}"))
        ),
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
    let cleared = cleared(
        ctx,
        &volume,
        state.as_ref().and_then(|s| s.volume_uuid.as_deref()),
    );
    let owed_here = cleared.as_ref().is_some_and(|c| c.here && c.owed);
    let owed = reattached == Some(true) || owed_here;
    let desired = switch::desired_target(&ctx.paths, &volume);
    let local = ctx.paths.local_target();
    let flip_waits = link.as_deref() == Some(local.as_path()) && desired != local;
    let waits = match &volume {
        Volume::Ready { mount, .. } if owed || flip_waits => switch_waits(
            ctx,
            state.as_ref(),
            (owed || dirty == Some(true)).then_some(mount.as_path()),
        ),
        _ => switch::Busy::default(),
    };
    let ev = Events::load(ctx.fs, &ctx.paths);
    let moved = crossed(ctx, &ev, link.as_deref()).map(|c| switch::Crossed {
        clock: ctx.sys.local_clock(c.at),
        ..c
    });
    Ok(Status {
        moved,
        recovering: recovering::now(ctx).map(|r| {
            let now = crate::events::secs(ctx.sys.now());
            (r, r.describe(ctx.paths.volume_name(), now))
        }),
        cleaning: Cleaning::load(ctx),
        // Before `init` no LaunchAgent waits for it.
        access: state.as_ref().and_then(|_| access::missing(ctx)),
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
        desired,
        tools: ops::tool_views(ctx, state.as_ref()),
        agent_loaded: ctx.sys.agent_loaded().ok(),
        dirty,
        reattached,
        recovery_waits: if owed { waits.procs } else { Vec::new() },
        lsof_failed: waits.lsof_failed,
        cleared,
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
    fn names_the_go_commands_that_ran_across_the_move_while_the_link_stays() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths: paths.clone(),
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let target = Paths::external_target(&paths.volumes_dir().join("devcache"));
        std::fs::create_dir_all(&target).unwrap();
        std::os::unix::fs::symlink(&target, paths.link()).unwrap();
        let at = switch::flipped_at(&ctx).unwrap();
        let go = |pid, started_at| crate::sys::ProcInfo {
            pid,
            ppid: 1,
            uid: 501,
            started_at,
            path: "/usr/local/go/bin/go".into(),
        };
        let save = |c: switch::Crossed| {
            Events {
                crossed: Some(c.to_json()),
                ..Events::default()
            }
            .save(&RealFs, &paths)
            .unwrap();
        };
        let record = |ran: Vec<crate::sys::ProcInfo>, at: i64, left_at: Option<i64>| {
            save(switch::Crossed {
                at,
                left_at,
                ran,
                unknown: None,
                clock: None,
            });
        };
        let later = |secs: i64| {
            sys.now
                .set(UNIX_EPOCH + Duration::from_secs(u64::try_from(at + secs).unwrap()));
        };
        let clock = crate::sys::Sys::local_clock(&sys, at).unwrap();
        record(vec![go(7, 1), go(8, 2)], at, None);
        later(95);
        let s = run(&ctx).unwrap();
        let line = format!(
            "moved onto the volume at {clock} (95 s ago) while these Go commands ran: go (7), \
             go (8); one that failed then can simply be rerun"
        );
        assert!(s.lines().contains(&line), "{:?}", s.lines());
        let json = s.to_json();
        let crossed = json.get("crossed").unwrap();
        assert_eq!(crossed.get("at").unwrap().as_i64(), Some(at));
        assert_eq!(
            crossed.get("processes").unwrap().as_array().unwrap().len(),
            2
        );
        // Nothing ran: the time still tells a session that a failure then
        // had another cause.
        record(Vec::new(), at, None);
        later(600);
        let line = format!("moved onto the volume at {clock} (10 min ago); no Go command ran then");
        assert!(run(&ctx).unwrap().lines().contains(&line));
        // What ran is not known: the reason stays.
        save(switch::Crossed {
            at,
            left_at: None,
            ran: Vec::new(),
            unknown: Some("ps did not end within 10s".into()),
            clock: None,
        });
        let line = format!(
            "moved onto the volume at {clock} (10 min ago); dev-cache could not list the Go \
             commands running then (ps did not end within 10s); one that failed then can simply \
             be rerun"
        );
        assert!(run(&ctx).unwrap().lines().contains(&line));
        // Left for a recovery first: those that ran across that move count.
        record(vec![go(7, 1)], at, Some(at - 130));
        let line = format!(
            "moved onto the volume at {clock} (10 min ago), 2 min after leaving the volume, \
             while these Go commands ran: go (7); one that failed then can simply be rerun"
        );
        assert!(run(&ctx).unwrap().lines().contains(&line));
        record(Vec::new(), at, Some(at - 30));
        let line = format!(
            "moved onto the volume at {clock} (10 min ago), 30 s after leaving the volume; no \
             Go command ran then"
        );
        assert!(run(&ctx).unwrap().lines().contains(&line));
        // A record of another flip, or a link elsewhere, says nothing.
        record(vec![go(7, 1)], at - 5, None);
        assert_eq!(run(&ctx).unwrap().moved, None);
        record(vec![go(7, 1)], at, None);
        std::fs::remove_file(paths.link()).unwrap();
        std::fs::create_dir_all(paths.local_target()).unwrap();
        std::os::unix::fs::symlink(paths.local_target(), paths.link()).unwrap();
        let s = run(&ctx).unwrap();
        assert_eq!(s.moved, None);
        assert_eq!(s.to_json().get("crossed"), Some(&Json::Null));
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
        assert!(lines.iter().any(|l| l.contains("behind other windows")));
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
        assert!(doctor::run(&ctx, false).unwrap().lines().iter().any(|l| {
            l.contains("Answer a disk access prompt if one is on screen; until the volume")
        }));

        // Answering again before the next switch: the record is not shown.
        sys.hung.borrow_mut().clear();
        let s = run(&ctx).unwrap();
        assert!(!s.lines().iter().any(|l| l.contains("not answering")));
        assert_eq!(s.to_json().get("hung_since"), Some(&Json::Null));
    }

    #[test]
    fn dirty_flag_shows_for_a_ready_volume() {
        let s = Status {
            cleaning: Cleaning::default(),
            access: None,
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
            lsof_failed: None,
            cleared: None,
            recovering: None,
            tools: Vec::new(),
            agent_loaded: None,
            last_detach: None,
            hung_since: None,
            moved: None,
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
    #[expect(clippy::too_many_lines, reason = "one story, told in order")]
    fn shows_a_flag_an_eject_cleared_until_it_is_back() {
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
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        let ready = Volume::Ready {
            mount: mount.clone(),
            uuid: "U".into(),
        };
        let gone = Volume::NotMounted {
            path: mount.clone(),
        };
        assert_eq!(cleared(&ctx, &ready, None), None);
        let current = sys.attachment.borrow().clone().unwrap().id();
        let save = |text: &str| std::fs::write(paths.cleared_flag(), text).unwrap();
        save(&format!("U\nin use since 1; seen 2; attach {current}\n"));
        let stayed = cleared(&ctx, &ready, None).unwrap();
        assert!(stayed.here && !stayed.owed);
        *sys.attachment.borrow_mut() = None;
        let owed = cleared(&ctx, &ready, None).unwrap();
        assert!(owed.here && owed.owed);
        // Not ready: the volume the state names keeps its own; another one,
        // or one that does not answer, is told apart.
        let own = cleared(&ctx, &gone, Some("U")).unwrap();
        assert_eq!(own.volume.as_deref(), Some("U"));
        assert!(!own.here && !own.foreign && own.owed);
        let hung = Volume::Hung {
            mount: mount.clone(),
            probe: sys.hung_probe(),
        };
        assert!(!cleared(&ctx, &hung, Some("U")).unwrap().owed);
        let unpinned = cleared(&ctx, &gone, None).unwrap();
        assert!(!unpinned.foreign && unpinned.owed);
        let elsewhere = cleared(&ctx, &gone, Some("B")).unwrap();
        assert_eq!(elsewhere.volume.as_deref(), Some("U"));
        assert!(!elsewhere.here && elsewhere.foreign && elsewhere.owed);
        let beside = Volume::Ready {
            mount: mount.clone(),
            uuid: "B".into(),
        };
        std::fs::write(switch::dirty_flag(&mount), "x").unwrap();
        assert!(cleared(&ctx, &beside, None).unwrap().foreign);
        std::fs::remove_file(switch::dirty_flag(&mount)).unwrap();
        save("damaged");
        let damaged = cleared(&ctx, &ready, None).unwrap();
        assert_eq!((damaged.volume, damaged.here), (None, true));
        assert!(!cleared(&ctx, &gone, None).unwrap().here);
        // A first line that names no volume is not the one of no volume.
        save("\nin use since 1\n");
        let nameless = cleared(&ctx, &gone, None).unwrap();
        assert_eq!((nameless.volume, nameless.here), (None, false));
        // Back on the volume, it is moot.
        std::fs::write(switch::dirty_flag(&mount), "x").unwrap();
        assert_eq!(cleared(&ctx, &ready, None), None);
        assert!(!paths.log_file().exists(), "status writes no log");

        let with = |c: Cleared| Status {
            cleaning: Cleaning::default(),
            access: None,
            set_up: true,
            link: Some(paths.local_target()),
            desired: Paths::external_target(&mount),
            volume: ready.clone(),
            dirty: Some(false),
            reattached: Some(false),
            recovery_waits: Vec::new(),
            lsof_failed: None,
            cleared: Some(c),
            recovering: None,
            tools: Vec::new(),
            agent_loaded: Some(true),
            last_detach: None,
            hung_since: None,
            moved: None,
            now: 0,
        };
        let lines = |c: Cleared| with(c).lines().join("\n");
        let owed = lines(owed);
        assert!(owed.contains("attached again since, or that cannot be told: it comes back, and the next switch recovers it"), "{owed}");
        assert!(!owed.lines().any(|l| l == "dirty flag: clear"), "{owed}");
        assert!(lines(stayed).contains("it comes back as it was at the next switch"));
        let other = lines(elsewhere.clone());
        assert!(other.contains("dirty flag of volume U: cleared by an eject"));
        assert!(other.contains("remove ~/Library/Application Support/dev-cache/cleared-flag"));
        let own = lines(own);
        assert!(
            own.contains("it comes back once the volume is ready again") && !own.contains("remove"),
            "{own}"
        );
        let unread = Cleared {
            volume: None,
            here: false,
            foreign: false,
            owed: true,
        };
        assert!(lines(unread).contains("cannot be read: the volume found ready next is recovered"));
        let json = with(elsewhere).to_json();
        let c = json.get("cleared_flag").unwrap();
        assert_eq!(c.get("volume").unwrap().as_str(), Some("U"));
        assert_eq!(c.get("recovery_owed").unwrap().as_bool(), Some(true));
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
            cleaning: Cleaning::default(),
            access: None,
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
            lsof_failed: None,
            cleared: None,
            recovering: None,
            tools: Vec::new(),
            agent_loaded: Some(true),
            last_detach: None,
            hung_since: None,
            moved: None,
            now: 0,
        };
        assert!(s.lines().iter().any(|l| l.contains(
            "the next switch recovers it, unless by then Cargo, tart or a Swift build runs"
        )));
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
        assert!(waiting.lines().iter().any(|l| {
            l.contains("its recovery waits for cargo (7) (Cargo, tart or Swift builds running")
        }));
        let json = waiting.to_json();
        let waits = json.get("recovery_waits_for").unwrap().as_array().unwrap();
        assert_eq!(waits[0].get("name").unwrap().as_str(), Some("cargo"));
    }

    #[test]
    fn a_switch_held_by_a_failed_lsof_says_so() {
        let mount = PathBuf::from("/Volumes/devcache");
        let held = Status {
            cleaning: Cleaning::default(),
            access: None,
            set_up: true,
            link: Some(PathBuf::from("/local")),
            desired: Paths::external_target(&mount),
            volume: Volume::Ready {
                mount,
                uuid: "U".into(),
            },
            dirty: Some(false),
            reattached: Some(false),
            recovery_waits: Vec::new(),
            lsof_failed: Some("lsof failed (exit status: 1)".into()),
            cleared: None,
            recovering: None,
            tools: Vec::new(),
            agent_loaded: Some(true),
            last_detach: None,
            hung_since: None,
            moved: None,
            now: 0,
        };
        let lines = held.lines();
        assert!(
            lines[1].starts_with("switch pending: should point to ")
                && lines[1].ends_with(
                    "; it waits until dev-cache can list open files (lsof failed (exit status: 1))"
                ),
            "{lines:?}"
        );
        assert_eq!(
            held.to_json().get("lsof_failed").unwrap().as_str(),
            Some("lsof failed (exit status: 1)")
        );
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
        assert!(switch_waits(&ctx, Some(&state), Some(&mount)).is_empty());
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
        // Cargo, anything open in the local folder outside Go's caches and a
        // writer in the volume's dev-cache folder hold it, Go's included; a
        // reader there, a writer elsewhere on the volume, Go running and a
        // file open in Go's local caches do not.
        sys.open.borrow_mut().extend([
            (external.join("huggingface/x.incomplete"), proc(9, "hf")),
            (local.join("go-build/x"), proc(10, "go")),
            (external.join("go-build/y"), proc(13, "go")),
            (local.join("uv/z"), proc(14, "uv")),
            (mount.join("notes.txt"), proc(11, "vim")),
        ]);
        sys.open_reading
            .borrow_mut()
            .push((external.join("cargo-build/m.dylib"), proc(12, "srv")));
        assert_eq!(
            switch_waits(&ctx, Some(&state), Some(&mount)).procs,
            [
                proc(7, "cargo"),
                proc(9, "hf"),
                proc(13, "go"),
                proc(14, "uv")
            ]
        );
        assert!(switch_waits(&ctx, None, Some(&mount)).is_empty());
        // A failed lsof: what it would have listed is not known.
        *sys.open_error.borrow_mut() = Some("lsof failed (exit status: 1)".into());
        let waits = switch_waits(&ctx, Some(&state), Some(&mount));
        assert_eq!(
            waits.lsof_failed.as_deref(),
            Some("lsof failed (exit status: 1)")
        );
        assert_eq!(
            owed_text(&waits),
            "its recovery waits for cargo (7) (Cargo, tart or Swift builds running, files open in \
             the local folder outside Go's caches, or files open for writing in the volume's \
             dev-cache folder), and until dev-cache can list open files (lsof failed (exit \
             status: 1)); what Cargo and Swift builds write on the volume meanwhile goes too"
        );
        sys.procs.borrow_mut().clear();
        let waits = switch_waits(&ctx, Some(&state), Some(&mount));
        assert_eq!(
            owed_text(&waits),
            "its recovery waits until dev-cache can list open files (lsof failed (exit status: 1))"
        );
    }
}
