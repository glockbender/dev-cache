//! The event file: what happened to the volume.
//!
//! For notifications, `status`, `doctor` and agents. Small, versioned and on
//! the internal disk, so it can be read while the volume is gone or does not
//! answer.
//!
//! A file that cannot be read reads as empty, and the next save first moves
//! it aside: it only tells what happened, and nothing that keeps data safe
//! depends on it, except that a volume left only because it did not answer
//! is not recovered when it answers again (see [`Hang`]). A file from a
//! newer version reads as empty too, and is never written over.

use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::app::Ctx;
use crate::error::{Error, Result};
use crate::fs::Fs;
use crate::json::Json;
use crate::paths::Paths;
use crate::sys::Probe;

/// The file format's version.
pub const VERSION: i64 = 1;

/// How many events the file keeps.
const KEEP: usize = 20;

/// The title of every notification.
pub const TITLE: &str = "dev-cache";

/// What happened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// `~/dev-cache` points to the volume again.
    Attached,
    /// The volume is back, but the switch waits for processes.
    Deferred,
    /// Files written just before an unclean detach were deleted.
    Recovered,
    /// The volume went away without `dev-cache eject`.
    Detached,
    /// `dev-cache eject` unmounted the volume.
    Ejected,
    /// The volume did not answer: macOS may be waiting for an answer to
    /// a disk access prompt.
    Hung,
}

impl Kind {
    /// The name in the file.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Attached => "attached",
            Self::Deferred => "deferred",
            Self::Recovered => "recovered",
            Self::Detached => "detached",
            Self::Ejected => "ejected",
            Self::Hung => "hung",
        }
    }

    fn parse(name: &str) -> Option<Self> {
        [
            Self::Attached,
            Self::Deferred,
            Self::Recovered,
            Self::Detached,
            Self::Ejected,
            Self::Hung,
        ]
        .into_iter()
        .find(|k| k.as_str() == name)
    }
}

/// One thing that happened.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    /// Increasing number, never reused.
    pub id: i64,
    /// When, in seconds since 1970.
    pub at: i64,
    /// What.
    pub kind: Kind,
    /// What people are told.
    pub text: String,
}

/// The volume stopped answering.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hang {
    /// When it was found, in seconds since 1970.
    pub since: i64,
    /// Its mount point.
    pub mount: PathBuf,
    /// The probe left waiting, so that no run starts another meanwhile.
    pub probe: Probe,
    /// Whether `~/dev-cache` pointed to it then. If so, and its disk stays
    /// attached, no recovery is owed when it answers again: nothing was cut
    /// off, everything only waited.
    pub left_volume: bool,
}

/// The latest hang, kept after [`Hang`] is cleared: whether `~/dev-cache`
/// pointed to the volume when it stopped answering. The agent hook (see
/// [`crate::hook`]) tells a hang only when it did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LastHang {
    /// [`Hang::since`], also the `hung` event's time.
    pub since: i64,
    /// [`Hang::left_volume`].
    pub left_volume: bool,
}

/// The latest detach without eject, as Agent Watch's state file gives it
/// (`unclean_detach`): kept apart from the events, which roll over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Unclean {
    /// When a run last found `~/dev-cache` on the volume before it went.
    pub seen_at: Option<i64>,
    /// When a run noticed it gone.
    pub noticed_at: i64,
    /// When a run recovered it.
    pub recovered_at: Option<i64>,
}

impl Unclean {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let opt_int = |v: Option<i64>| v.map_or(Json::Null, Json::Int);
        Json::obj([
            ("seen_at", opt_int(self.seen_at)),
            ("noticed_at", Json::Int(self.noticed_at)),
            ("recovered_at", opt_int(self.recovered_at)),
        ])
    }

    fn from_json(json: &Json) -> Option<Self> {
        Some(Self {
            seen_at: json.get("seen_at").and_then(Json::as_i64),
            noticed_at: json.get("noticed_at")?.as_i64()?,
            recovered_at: json.get("recovered_at").and_then(Json::as_i64),
        })
    }
}

/// The whole file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Events {
    /// The next event's id.
    pub next_id: i64,
    /// The last event shown as a notification.
    pub notified: i64,
    /// The situation the last switch left, to tell events from repeats.
    pub situation: Option<String>,
    /// The volume does not answer.
    pub hang: Option<Hang>,
    /// When `init` asked the LaunchAgent to reach the volume.
    pub access_asked: Option<i64>,
    /// When the LaunchAgent last reached it after being asked.
    pub access_answered: Option<i64>,
    /// What the latest `eject --force` stopped: `{at, processes: [{pid,
    /// name, folder, wrote}]}`. A field rather than an event kind: an
    /// older dev-cache reads a file with a kind it does not know as
    /// unreadable.
    pub stopped: Option<Json>,
    /// When a run last found `~/dev-cache` on the volume, ready.
    pub seen_in_use: Option<i64>,
    /// The latest detach without eject. Like `stopped`, a field an older
    /// dev-cache drops when it saves the file.
    pub unclean: Option<Unclean>,
    /// The latest hang, set with its `hung` event. Like `stopped`, a field.
    pub last_hang: Option<LastHang>,
    /// Since when, and why, no switch could tell whether dev-cache may
    /// access removable volumes, `{since, text}`; cleared by the next switch
    /// made. Like `stopped`, a field.
    pub access_unknown: Option<Json>,
    /// The Go commands that ran across the latest flip onto the volume from
    /// the local folder, `{at, processes: [{pid, name, started_at}]}` (see
    /// [`crate::switch::Crossed`]): `status` names them while the link
    /// stays where that flip put it. Like `stopped`, a field.
    pub crossed: Option<Json>,
    /// The Go commands that ran when an eject took the link off the volume,
    /// in the same form, for the agent hook: of the latest eject that caught
    /// any, or could not list them. Apart from `crossed`,
    /// which the next switch onto the volume writes over.
    pub crossed_off: Option<Json>,
    /// The latest events, oldest first.
    pub events: Vec<Event>,
    /// What was found on disk.
    pub(crate) found: Found,
}

/// What [`Events::load`] found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Found {
    /// This version's file, or none.
    Current,
    /// A file that cannot be read: moved aside before the next save.
    Unreadable,
    /// A newer version's file: left alone.
    Newer,
}

impl Default for Events {
    fn default() -> Self {
        Self {
            next_id: 1,
            notified: 0,
            situation: None,
            hang: None,
            access_asked: None,
            access_answered: None,
            stopped: None,
            seen_in_use: None,
            unclean: None,
            last_hang: None,
            access_unknown: None,
            crossed: None,
            crossed_off: None,
            events: Vec::new(),
            found: Found::Current,
        }
    }
}

/// Seconds since 1970.
#[must_use]
pub fn secs(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

impl Events {
    /// Reads the file; empty when there is none, when it cannot be read and
    /// when a newer version wrote it.
    #[must_use]
    pub fn load(fs: &dyn Fs, paths: &Paths) -> Self {
        let text = match fs.read_to_string(&paths.events_file()) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Self::default(),
            Err(_) => return Self::found(Found::Unreadable),
        };
        let Ok(json) = Json::parse(&text) else {
            return Self::found(Found::Unreadable);
        };
        if json
            .get("version")
            .and_then(Json::as_i64)
            .is_some_and(|v| v > VERSION)
        {
            return Self::found(Found::Newer);
        }
        Self::from_json(&json).unwrap_or_else(|| Self::found(Found::Unreadable))
    }

    fn found(found: Found) -> Self {
        Self {
            found,
            ..Self::default()
        }
    }

    /// Whether a newer version of dev-cache wrote the file: then nothing is
    /// recorded, since this version cannot keep what that one wrote.
    #[must_use]
    pub fn from_newer_version(&self) -> bool {
        self.found == Found::Newer
    }

    /// Writes the file atomically. A file that could not be read is first
    /// moved aside, to `events.json.bad`.
    ///
    /// # Errors
    /// When a newer version wrote the file, or when the folder or the file
    /// cannot be written.
    pub fn save(&self, fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let file = paths.events_file();
        match self.found {
            Found::Newer => {
                return Err(Error::new(format!(
                    "{} is from a newer dev-cache: left alone",
                    file.display()
                )));
            }
            Found::Unreadable => {
                let aside = file.with_extension("json.bad");
                match fs.rename(&file, &aside) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(Error::io("move aside", &file, &e));
                    }
                    _ => {}
                }
            }
            Found::Current => {}
        }
        let dir = paths.state_dir();
        fs.create_dir_all(&dir)
            .map_err(|e| Error::io("create", &dir, &e))?;
        fs.write_atomic(&file, self.to_json().to_pretty().as_bytes())
            .map_err(|e| Error::io("write", &file, &e))
    }

    /// Removes the file; succeeds when there is none.
    ///
    /// # Errors
    /// When the file exists and cannot be removed.
    pub fn remove(fs: &dyn Fs, paths: &Paths) -> Result<()> {
        let file = paths.events_file();
        match fs.remove_file(&file) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(Error::io("remove", &file, &e))
            }
            _ => Ok(()),
        }
    }

    /// Adds an event, dropping the oldest beyond the ones kept.
    pub fn record(&mut self, at: i64, kind: Kind, text: impl Into<String>) {
        match kind {
            Kind::Detached => {
                self.unclean = Some(Unclean {
                    seen_at: self.seen_in_use,
                    noticed_at: at,
                    recovered_at: None,
                });
            }
            Kind::Recovered => {
                if let Some(u) = self.unclean.as_mut().filter(|u| u.recovered_at.is_none()) {
                    u.recovered_at = Some(at);
                }
            }
            // The switch sets `hang` before it records the event.
            Kind::Hung => {
                self.last_hang = Some(LastHang {
                    since: at,
                    left_volume: self.hang.as_ref().is_some_and(|h| h.left_volume),
                });
            }
            _ => {}
        }
        self.events.push(Event {
            id: self.next_id,
            at,
            kind,
            text: text.into(),
        });
        self.next_id += 1;
        let extra = self.events.len().saturating_sub(KEEP);
        self.events.drain(..extra);
    }

    /// The latest event of `kind`.
    #[must_use]
    pub fn last(&self, kind: Kind) -> Option<&Event> {
        self.events.iter().rev().find(|e| e.kind == kind)
    }

    /// Shows the events not shown yet as one notification and marks them
    /// shown. A notification that cannot be posted is logged.
    pub fn notify(&mut self, ctx: &Ctx<'_>) {
        let text = self
            .events
            .iter()
            .filter(|e| e.id > self.notified)
            .map(|e| e.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        self.notified = self.next_id - 1;
        if !text.is_empty()
            && let Err(e) = ctx.sys.notify(TITLE, &text)
        {
            ctx.log(&format!("could not show a notification: {e}"));
        }
    }

    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        let opt_int = |v: Option<i64>| v.map_or(Json::Null, Json::Int);
        Json::obj([
            ("version", Json::Int(VERSION)),
            ("next_id", Json::Int(self.next_id)),
            ("notified", Json::Int(self.notified)),
            ("situation", Json::opt_str(self.situation.clone())),
            (
                "hang",
                self.hang.as_ref().map_or(Json::Null, |h| {
                    Json::obj([
                        ("since", Json::Int(h.since)),
                        ("mount", Json::str(h.mount.display().to_string())),
                        ("probe", Json::Int(i64::from(h.probe.pid))),
                        ("probe_started", Json::Int(h.probe.started)),
                        ("left_volume", Json::Bool(h.left_volume)),
                    ])
                }),
            ),
            ("access_asked", opt_int(self.access_asked)),
            ("access_answered", opt_int(self.access_answered)),
            ("stopped", self.stopped.clone().unwrap_or(Json::Null)),
            ("seen_in_use", opt_int(self.seen_in_use)),
            (
                "unclean_detach",
                self.unclean.as_ref().map_or(Json::Null, Unclean::to_json),
            ),
            (
                "last_hang",
                self.last_hang.as_ref().map_or(Json::Null, |h| {
                    Json::obj([
                        ("since", Json::Int(h.since)),
                        ("left_volume", Json::Bool(h.left_volume)),
                    ])
                }),
            ),
            (
                "access_unknown",
                self.access_unknown.clone().unwrap_or(Json::Null),
            ),
            ("crossed", self.crossed.clone().unwrap_or(Json::Null)),
            (
                "crossed_off",
                self.crossed_off.clone().unwrap_or(Json::Null),
            ),
            (
                "events",
                Json::Arr(self.events.iter().map(Event::to_json).collect()),
            ),
        ])
    }

    fn from_json(json: &Json) -> Option<Self> {
        if json.get("version")?.as_i64()? != VERSION {
            return None;
        }
        let opt_int = |key: &str| json.get(key).and_then(Json::as_i64);
        let hang = match json.get("hang")? {
            Json::Null => None,
            h => Some(Hang {
                since: h.get("since")?.as_i64()?,
                mount: PathBuf::from(h.get("mount")?.as_str()?),
                // Without a start time (older files) the probe is never
                // taken for one still waiting: a run starts a new one.
                probe: Probe {
                    pid: u32::try_from(h.get("probe")?.as_i64()?).ok()?,
                    started: h.get("probe_started").and_then(Json::as_i64).unwrap_or(0),
                },
                left_volume: h.get("left_volume")?.as_bool()?,
            }),
        };
        let events = json
            .get("events")?
            .as_array()?
            .iter()
            .map(|e| {
                Some(Event {
                    id: e.get("id")?.as_i64()?,
                    at: e.get("at")?.as_i64()?,
                    kind: Kind::parse(e.get("kind")?.as_str()?)?,
                    text: e.get("text")?.as_str()?.to_owned(),
                })
            })
            .collect::<Option<Vec<_>>>()?;
        Some(Self {
            next_id: json.get("next_id")?.as_i64()?,
            notified: json.get("notified")?.as_i64()?,
            situation: json.get("situation")?.as_str().map(str::to_owned),
            hang,
            access_asked: opt_int("access_asked"),
            access_answered: opt_int("access_answered"),
            stopped: json.get("stopped").filter(|s| **s != Json::Null).cloned(),
            seen_in_use: opt_int("seen_in_use"),
            unclean: json.get("unclean_detach").and_then(Unclean::from_json),
            last_hang: json.get("last_hang").and_then(|h| {
                Some(LastHang {
                    since: h.get("since")?.as_i64()?,
                    left_volume: h.get("left_volume")?.as_bool()?,
                })
            }),
            access_unknown: json
                .get("access_unknown")
                .filter(|s| **s != Json::Null)
                .cloned(),
            crossed: json.get("crossed").filter(|s| **s != Json::Null).cloned(),
            crossed_off: json
                .get("crossed_off")
                .filter(|s| **s != Json::Null)
                .cloned(),
            events,
            found: Found::Current,
        })
    }
}

/// Notes that the LaunchAgent reached the volume, when `init` asked for
/// that (see [`crate::agent::first_access`]).
pub fn access_reached(ctx: &Ctx<'_>) {
    crate::watch::guarded(|| {
        let mut ev = Events::load(ctx.fs, &ctx.paths);
        if !ev.from_newer_version()
            && ev
                .access_asked
                .is_some_and(|a| ev.access_answered.is_none_or(|b| b < a))
        {
            ev.access_answered = Some(secs(ctx.sys.now()));
            if let Err(e) = ev.save(ctx.fs, &ctx.paths) {
                ctx.log(&format!("could not note the LaunchAgent's access: {e}"));
            }
        }
    });
}

impl Event {
    /// The JSON form.
    #[must_use]
    pub fn to_json(&self) -> Json {
        Json::obj([
            ("id", Json::Int(self.id)),
            ("at", Json::Int(self.at)),
            ("kind", Json::str(self.kind.as_str())),
            ("text", Json::str(self.text.clone())),
        ])
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::RealFs;
    use crate::testutil::{FakeSys, Steps, TempDir, test_paths};

    #[test]
    fn round_trips_and_keeps_the_latest() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        assert_eq!(Events::load(&RealFs, &paths), Events::default());
        let mut ev = Events::default();
        for i in 0..25 {
            ev.record(100 + i, Kind::Detached, format!("gone {i}"));
        }
        ev.record(200, Kind::Ejected, "ejected");
        ev.situation = Some("absent".into());
        ev.hang = Some(Hang {
            since: 5,
            mount: "/Volumes/devcache".into(),
            probe: Probe { pid: 7, started: 3 },
            left_volume: true,
        });
        ev.access_asked = Some(9);
        ev.save(&RealFs, &paths).unwrap();
        let back = Events::load(&RealFs, &paths);
        assert_eq!(back, ev);
        assert_eq!(back.events.len(), KEEP);
        assert_eq!(back.events[0].id, 7);
        assert_eq!(back.next_id, 27);
        assert_eq!(back.last(Kind::Detached).unwrap().text, "gone 24");
        assert!(back.last(Kind::Hung).is_none());
    }

    #[test]
    fn a_hung_event_keeps_whether_the_link_left_the_volume() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let mut ev = Events::default();
        let hang = |left_volume| Hang {
            since: 5,
            mount: "/Volumes/devcache".into(),
            probe: Probe { pid: 7, started: 3 },
            left_volume,
        };
        ev.hang = Some(hang(true));
        ev.record(5, Kind::Hung, "hung");
        // Kept once the hang itself is over.
        ev.hang = None;
        ev.save(&RealFs, &paths).unwrap();
        let mut back = Events::load(&RealFs, &paths);
        let left = LastHang {
            since: 5,
            left_volume: true,
        };
        assert_eq!(back.last_hang, Some(left));
        // Only the latest is kept, and a hang off the volume says so.
        back.hang = Some(Hang {
            since: 9,
            ..hang(false)
        });
        back.record(9, Kind::Hung, "hung");
        assert_eq!(
            back.last_hang,
            Some(LastHang {
                since: 9,
                left_volume: false
            })
        );
    }

    #[test]
    fn a_file_from_before_the_newer_fields_reads() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        let file = r#"{"version": 1, "next_id": 2, "notified": 1, "situation": "hung",
            "hang": {"since": 5, "mount": "/Volumes/devcache", "probe": 7, "left_volume": true},
            "access_asked": null, "access_answered": null, "events": []}"#;
        std::fs::write(paths.events_file(), file).unwrap();
        let ev = Events::load(&RealFs, &paths);
        assert_eq!(ev.found, Found::Current);
        // A probe with no start time is never taken for one still waiting.
        assert_eq!(ev.hang.unwrap().probe, Probe { pid: 7, started: 0 });
    }

    #[test]
    fn an_unreadable_file_reads_as_empty_and_is_moved_aside() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        let aside = paths.events_file().with_extension("json.bad");
        for text in [
            "not json",
            r#"{"version": 0}"#,
            r#"{"version": 1, "next_id": 1, "notified": 0, "situation": null, "hang": null, "events": [{"id": 1, "at": 1, "kind": "zzz", "text": ""}]}"#,
            r#"{"version": 1, "next_id": 1, "notified": 0, "situation": null, "hang": {"since": 1}, "events": []}"#,
        ] {
            std::fs::write(paths.events_file(), text).unwrap();
            let ev = Events::load(&RealFs, &paths);
            assert_eq!(ev.events, [], "{text}");
            assert_eq!(ev.next_id, 1);
            assert!(!ev.from_newer_version());
            ev.save(&RealFs, &paths).unwrap();
            assert_eq!(std::fs::read_to_string(&aside).unwrap(), text);
            assert_eq!(Events::load(&RealFs, &paths), Events::default());
        }
        // Gone meanwhile: nothing to move.
        let ev = Events::found(Found::Unreadable);
        std::fs::remove_file(paths.events_file()).unwrap();
        ev.save(&RealFs, &paths).unwrap();
        // A folder in its place cannot be read, nor moved onto a file.
        std::fs::remove_file(paths.events_file()).unwrap();
        std::fs::create_dir(paths.events_file()).unwrap();
        let ev = Events::load(&RealFs, &paths);
        assert_eq!(ev.found, Found::Unreadable);
        assert!(ev.save(&RealFs, &paths).is_err());
    }

    #[test]
    fn a_file_from_a_newer_version_is_left_alone() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        std::fs::create_dir_all(paths.state_dir()).unwrap();
        let text = r#"{"version": 2, "next_id": 40}"#;
        std::fs::write(paths.events_file(), text).unwrap();
        let mut ev = Events::load(&RealFs, &paths);
        assert!(ev.from_newer_version());
        ev.record(1, Kind::Attached, "attached");
        let err = ev.save(&RealFs, &paths).unwrap_err();
        assert!(err.to_string().contains("newer dev-cache"), "{err}");
        assert_eq!(std::fs::read_to_string(paths.events_file()).unwrap(), text);
    }

    #[test]
    fn notifies_each_event_once_in_one_notification() {
        let dir = TempDir::new();
        let paths = test_paths(&dir);
        let sys = FakeSys::new(paths.home(), Steps::none());
        let ctx = Ctx {
            paths,
            fs: &RealFs,
            sys: &sys,
            exe: PathBuf::from("/x"),
        };
        let mut ev = Events::default();
        ev.notify(&ctx);
        assert!(sys.notifications.borrow().is_empty());
        ev.record(1, Kind::Recovered, "recovered");
        ev.record(1, Kind::Attached, "attached");
        ev.notify(&ctx);
        ev.notify(&ctx);
        assert_eq!(
            *sys.notifications.borrow(),
            [(TITLE.to_owned(), "recovered\nattached".to_owned())]
        );
        assert_eq!(ev.notified, 2);
    }
}
