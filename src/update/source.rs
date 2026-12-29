//! Only a fetched tag, checked against its previously observed commit, or
//! the explicit local directory. Never switch a user's checkout.
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{COMMIT, RELEASE, VERSION, checked, io};
use crate::error::{Error, Result};
use crate::fs::{Fs as _, RealFs};

const URL: &str = "https://github.com/glockbender/dev-cache.git";

#[derive(Debug, PartialEq, Eq)]
pub struct Source {
    pub folder: PathBuf,
    pub version: String,
    pub commit: String,
    pub dirty: bool,
    pub release: bool,
}

fn version(tag: &str) -> Option<[u64; 3]> {
    let mut parts = tag.strip_prefix('v')?.split('.');
    let mut result = [0; 3];
    for n in &mut result {
        let part = parts.next()?;
        *n = part.parse().ok()?;
        if n.to_string() != part {
            return None;
        }
    }
    parts.next().is_none().then_some(result)
}

fn latest(list: &str) -> Result<(String, String)> {
    let mut tags = BTreeMap::new();
    for line in list.lines() {
        let Some((id, tag)) = line.split_once("\trefs/tags/") else {
            continue;
        };
        let peeled = tag.strip_suffix("^{}");
        let name = peeled.unwrap_or(tag);
        if let Some(number) = version(name) {
            let item = (name.to_owned(), id.to_owned());
            if peeled.is_some() {
                tags.insert(number, item);
            } else {
                tags.entry(number).or_insert(item);
            }
        }
    }
    tags.pop_last().map(|(_, item)| item).ok_or_else(|| {
        Error::new("no vX.Y.Z release yet; retry after the first tag or use update --from FOLDER")
    })
}

fn git(at: &Path) -> Command {
    let mut command = Command::new(crate::programs::locate("git"));
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_COMMON_DIR",
        "GIT_INDEX_FILE",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        command.env_remove(key);
    }
    command
        .current_dir(at)
        .env("GIT_TERMINAL_PROMPT", "0")
        .env("GIT_OPTIONAL_LOCKS", "0");
    command
}

fn manifest(folder: &Path) -> Result<String> {
    let path = folder.join("Cargo.toml");
    let file = fs::read_to_string(&path)
        .map_err(io("cannot read Cargo.toml; choose a dev-cache checkout"))?;
    let package = file
        .split_once("[package]")
        .map_or("", |(_, p)| p)
        .split('[')
        .next()
        .unwrap_or_default();
    let field = |key| {
        package.lines().find_map(|line| {
            let (k, v) = line.split_once('=')?;
            (k.trim() == key).then(|| v.trim().trim_matches('"'))
        })
    };
    let v = field("version").unwrap_or_default();
    if field("name") != Some("dev-cache") || version(&format!("v{v}")).is_none() {
        return Err(Error::new(
            "expected a dev-cache package with version X.Y.Z; check Cargo.toml",
        ));
    }
    Ok(v.to_owned())
}

pub fn local(at: &Path) -> Result<Source> {
    let folder = fs::canonicalize(at).map_err(io("cannot open local source; check --from"))?;
    let version = manifest(&folder)?;
    let commit = checked(
        git(&folder).args(["rev-parse", "--verify", "HEAD"]),
        "use a local git checkout with a commit",
    )?;
    let dirty = !checked(
        git(&folder).args(["status", "--porcelain"]),
        "check the local git checkout",
    )?
    .is_empty();
    Ok(Source {
        folder,
        version,
        commit,
        dirty,
        release: false,
    })
}

pub fn remote_tags() -> Result<String> {
    checked(
        git(Path::new("/")).args(["ls-remote", "--tags", URL, "v*"]),
        "cannot read release tags; check the network and retry",
    )
}

pub fn newest(cache: &Path, pins: &Path) -> Result<Source> {
    let listing = remote_tags()?;
    let (tag, commit) = latest(&listing)?;
    let source = Source {
        folder: cache.join("source"),
        version: tag.trim_start_matches('v').to_owned(),
        commit,
        dirty: false,
        release: true,
    };
    source.check_pin(pins)?;
    Ok(source)
}

impl Source {
    pub fn current(&self) -> bool {
        self.release && RELEASE && self.version == VERSION && self.commit == COMMIT
    }

    fn check_pin(&self, pins: &Path) -> Result<()> {
        let seen = fs::read_to_string(pins.join(&self.version));
        let changed = match seen {
            Ok(id) => id != self.commit,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
            Err(e) => return Err(io("cannot read release history; check permissions")(e)),
        };
        if changed || (RELEASE && self.version == VERSION && self.commit != COMMIT) {
            return Err(Error::new(format!(
                "tag v{} moved; do not install it, check the release",
                self.version
            )));
        }
        Ok(())
    }

    pub fn fetch(&mut self, work: &Path, pins: &Path) -> Result<bool> {
        self.fetch_from(URL, work, pins, COMMIT)
    }

    fn fetch_from(&mut self, url: &str, work: &Path, pins: &Path, installed: &str) -> Result<bool> {
        let repo = &self.folder;
        let failure = "cannot fetch release; check the network and the source cache";
        if !repo.exists() {
            checked(git(work).args(["init", "--bare"]).arg(repo), failure)?;
        }
        if checked(
            git(repo).args(["rev-parse", "--is-bare-repository"]),
            failure,
        )? != "true"
        {
            return Err(Error::new(
                "expected a bare source cache; move it aside and retry",
            ));
        }
        let tag = format!("refs/tags/v{}", self.version);
        checked(git(repo).args(["fetch", "--no-tags", url, &tag]), failure)?;
        let head = checked(
            git(repo).args(["rev-parse", "--verify", "FETCH_HEAD^{commit}"]),
            failure,
        )?;
        if head != self.commit {
            return Err(Error::new(
                "release tag changed during fetch; check the release",
            ));
        }
        self.check_pin(pins)?;
        fs::create_dir_all(pins).map_err(io("cannot keep release history"))?;
        RealFs
            .write_atomic(&pins.join(&self.version), head.as_bytes())
            .map_err(io("cannot record release commit"))?;
        let pin = format!("refs/dev-cache/releases/{}", self.version);
        checked(git(repo).args(["update-ref", &pin, &head]), failure)?;
        let contains = git(repo)
            .args(["merge-base", "--is-ancestor", installed, &head])
            .output()
            .is_ok_and(|o| o.status.success());
        let tree = work.join("release");
        fs::create_dir(&tree).map_err(io("cannot create release folder"))?;
        checked(
            git(repo)
                .arg("--work-tree")
                .arg(&tree)
                .args(["checkout", "-f", &head, "--", "."]),
            failure,
        )?;
        if manifest(&tree)? != self.version {
            return Err(Error::new(
                "release tag and Cargo.toml disagree; check the release",
            ));
        }
        self.folder = tree;
        Ok(contains)
    }

    pub fn build(&self, work: &Path, identity: &str) -> Result<PathBuf> {
        let stage = work.join("build");
        let temporary = work.join("tmp");
        fs::create_dir(&temporary).map_err(io("cannot create temporary build folder"))?;
        let mut cmd = super::installer();
        cmd.current_dir(&self.folder)
            .arg("--stage")
            .arg(&stage)
            .env("CARGO", crate::programs::locate("cargo"))
            .env("SIGN_IDENTITY", identity)
            .env("CARGO_HOME", work.join("cargo"))
            .env("CARGO_TARGET_DIR", work.join("target"))
            .env("CARGO_BUILD_BUILD_DIR", work.join("intermediate"))
            .env("DEV_CACHE_COMMIT", &self.commit)
            .env("DEV_CACHE_RELEASE", if self.release { "1" } else { "0" })
            .env("DEV_CACHE_DIRTY", if self.dirty { "1" } else { "0" })
            .env("TMPDIR", &temporary)
            .env("TMP", &temporary)
            .env("TEMP", &temporary);
        checked(
            &mut cmd,
            "build or signing failed; check the source, Cargo and signing certificate",
        )?;
        if !self.release && local(&self.folder)? != *self {
            return Err(Error::new(
                "local checkout changed while building; retry the update",
            ));
        }
        Ok(stage.join("dev-cache"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn only_numeric_releases_and_peeled_commits() {
        let list = "a\trefs/tags/v1.9.9\nb\trefs/tags/v1.10.0^{}\nc\trefs/tags/v1.10.0\nd\trefs/tags/v2.0.0-beta";
        assert_eq!(
            latest(list).unwrap(),
            ("v1.10.0".to_owned(), "b".to_owned())
        );
        for invalid in ["main", "v1", "v1.2.3.4", "v01.1.1", "v0.0.+2", "1.2.3"] {
            assert!(version(invalid).is_none());
        }
        assert!(latest("").is_err());
    }
}
