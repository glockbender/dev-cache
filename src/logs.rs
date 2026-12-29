//! Keeps the two logs small: a cap on each, and no line for what a run of
//! the LaunchAgent said before.

use std::fs::{self, File};
use std::io::{self, Read as _, Seek as _, SeekFrom, Write as _};
use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};
use std::path::{Path, PathBuf};

use crate::app::Ctx;
use crate::fs::O_NOFOLLOW;
use crate::json::Json;

/// The size past which a log is set aside.
const CAP: u64 = 1 << 20;

/// Sets each log larger than `CAP` aside as `<name>.1`, over the last.
///
/// For the LaunchAgent alone, under the lock: two processes doing it at once
/// could put a log just begun over the full one. By a rename, which loses no
/// line: whoever has the log open, as the listener has its own for this very run,
/// writes on to the one set aside, and the next to open it makes a new one.
/// A failure is not told: the line would go into the log that cannot be kept
/// small, once a run.
pub fn cap(ctx: &Ctx<'_>) {
    for file in [ctx.paths.log_file(), ctx.paths.agent_log_file()] {
        let _ = set_aside(&file, CAP);
    }
}

/// The name a log is set aside under.
fn aside(file: &Path) -> PathBuf {
    let mut name = file.as_os_str().to_owned();
    name.push(".1");
    name.into()
}

fn set_aside(file: &Path, cap: u64) -> io::Result<()> {
    let meta = fs::symlink_metadata(file)?;
    let len = meta.len();
    // A link someone put there leads to a file that is not ours to cut.
    if len <= cap || !meta.is_file() || meta.nlink() > 1 {
        return Ok(());
    }
    let aside = aside(file);
    fs::rename(file, &aside)?;
    // One that grew before there was a cap would stay as large as it is for
    // as long as the new one takes to fill. Cut in place: the listener has this
    // very file open for what the run prints at its end.
    if len > 2 * cap {
        let mut end = Vec::new();
        let mut old = File::options()
            .read(true)
            .append(true)
            .custom_flags(O_NOFOLLOW)
            .open(&aside)?;
        // Another file may have taken the name since.
        let now = old.metadata()?;
        if (now.dev(), now.ino(), now.nlink()) != (meta.dev(), meta.ino(), 1) {
            return Ok(());
        }
        old.seek(SeekFrom::End(-i64::try_from(cap).unwrap_or(i64::MAX)))?;
        old.read_to_end(&mut end)?;
        let line = end.iter().position(|b| *b == b'\n').map_or(0, |at| at + 1);
        old.set_len(0)?;
        old.write_all(end.get(line..).unwrap_or_default())?;
    }
    Ok(())
}

/// Whether `lines`, what a run of the LaunchAgent has to say, differ from
/// what the one before said; they are recorded for the next. A record that
/// cannot be read or written makes them news.
pub fn news(ctx: &Ctx<'_>, lines: &[String]) -> bool {
    let file = ctx.paths.agent_said_file();
    let text = Json::Arr(lines.iter().cloned().map(Json::Str).collect()).to_pretty();
    if ctx.fs.read_to_string(&file).is_ok_and(|said| said == text) {
        return false;
    }
    let _ = ctx.fs.write_atomic(&file, text.as_bytes());
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::TempDir;

    #[test]
    fn a_log_within_its_cap_stays_and_a_larger_one_is_set_aside() {
        let dir = TempDir::new();
        let log = dir.path().join("a.log");
        assert!(set_aside(&log, 10).is_err(), "no log yet");
        fs::write(&log, "12345\n789\n").unwrap();
        set_aside(&log, 10).unwrap();
        assert!(log.exists() && !aside(&log).exists());
        // Open for the job that runs, as the listener has it.
        let mut open = File::options().append(true).open(&log).unwrap();
        writeln!(open, "more").unwrap();
        set_aside(&log, 10).unwrap();
        assert!(!log.exists());
        writeln!(open, "late").unwrap();
        assert_eq!(aside(&log), dir.path().join("a.log.1"));
        assert_eq!(
            fs::read_to_string(aside(&log)).unwrap(),
            "12345\n789\nmore\nlate\n"
        );
        // The next takes its place.
        fs::write(&log, "the second one\n").unwrap();
        set_aside(&log, 10).unwrap();
        assert_eq!(fs::read_to_string(aside(&log)).unwrap(), "the second one\n");
    }

    #[test]
    fn a_log_that_is_a_link_to_another_file_is_left_alone() {
        let dir = TempDir::new();
        let (log, theirs) = (dir.path().join("a.log"), dir.path().join("theirs"));
        fs::write(&theirs, "a line\n".repeat(9)).unwrap();
        for link in [std::os::unix::fs::symlink, fs::hard_link] {
            link(&theirs, &log).unwrap();
            set_aside(&log, 5).unwrap();
            assert!(!aside(&log).exists());
            assert_eq!(fs::metadata(&theirs).unwrap().len(), 63);
            fs::remove_file(&log).unwrap();
        }
    }

    #[test]
    fn of_a_log_far_past_its_cap_the_last_whole_lines_stay() {
        let dir = TempDir::new();
        let log = dir.path().join("a.log");
        fs::write(&log, "first\nsecond\nthird\nfourth\n").unwrap();
        // As the listener has it open for the run that sets it aside.
        let mut open = File::options().append(true).open(&log).unwrap();
        set_aside(&log, 12).unwrap();
        writeln!(open, "last").unwrap();
        assert!(!log.exists());
        assert_eq!(fs::read_to_string(aside(&log)).unwrap(), "fourth\nlast\n");
    }
}
