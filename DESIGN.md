# dev-cache — design

`dev-cache` keeps heavy, rebuildable developer data (Go build cache, Go modules, tart VMs, model caches) on an external encrypted APFS volume, falls back to a local folder when that volume is absent, and survives the volume being pulled out mid-write.

Status: design agreed 2026-12-17, not implemented.

## Environment

- macOS, Apple Silicon. The internal disk is regularly filled by coding-agent data (tens of GB written per day).
- An external SSD with two partitions: an exFAT partition shared with Windows, never touched by this tool, and an APFS volume (default name `devcache`, configurable) encrypted with a passphrase, owners ignored, case-insensitive. The passphrase is the user's; the tool never asks for it, stores it or passes it.
- exFAT is unsuitable for this data: no sparse files (tart disks take full size, clones become copies), no encryption, `._*` sidecar files for extended attributes.

## Core model

- One stable path: `~/dev-cache` is a symlink. Every tool is configured once to `~/dev-cache/<tool>` and never learns which disk is behind it.
- Targets: external `/Volumes/devcache/dev-cache` or local `~/.dev-cache-local`.
- The external target counts only when the volume is mounted, writable and holds the marker `.dev-cache-volume` (with the volume UUID), so another disk with the same name is never picked up.
- Mixing data between targets is safe: the Go build cache is content-addressed, modules are checked against `go.sum`. The worst case is a rebuild or re-download.

## Commands

Every command has human output by default and `--json` for machines. Non-interactive use never prompts.

- `dev-cache init` — first setup: create both targets and the marker, install the LaunchAgent, configure the chosen tools. Interactive in a terminal (checklist of tools with their current state); non-interactive with `--enable go-build,go-mod --disable tart --yes`.
- `dev-cache enable <tool>...` / `dev-cache disable <tool>...` — switch single tools on or off after init. `disable` restores the saved previous value.
- `dev-cache switch` — choose the target and flip the symlink (see "Switching"). Run by the LaunchAgent; safe to run by hand; idempotent.
- `dev-cache eject` — planned disconnect (see "Planned eject").
- `dev-cache status` — where the link points and why, volume state, dirty flag, enabled tools.
- `dev-cache doctor` — check that every enabled tool really resolves to `~/dev-cache/<tool>` (for Go: `go env GOCACHE`), that the link, LaunchAgent and marker are sane, and that a tool which needs a minimum version has it (Cargo 1.91 for `cargo-build`; a pre-release of 1.91 such as `1.91.0-nightly` counts as older, since `build.build-dir` became stable during that cycle). The default toolchain is checked from the home folder; every other toolchain rustup has installed is checked too, as a warning, because a workspace whose `rust-toolchain.toml` pins one uses it. A pinned toolchain that is not installed yet is not seen, and without rustup a toolchain file means nothing. It also warns when a tool's old default folder is written again (see "Old default folders"). Report and, with `--fix`, repair what can be repaired.
- `dev-cache uninstall` — restore every tool's previous value, remove the LaunchAgent, leave the data in place.

## Tool registry

Built in, one entry per tool: id, mechanism, default location, how doctor verifies it. First set:

- `go-build` — `go env -w GOCACHE=…` (Go reads its own env file on every run, from any shell, app or launchd). Verify with `go env GOCACHE`.
- `go-mod` — `go env -w GOMODCACHE=…`.
- `cargo-build` — env var `CARGO_BUILD_BUILD_DIR=~/dev-cache/cargo-build/{workspace-path-hash}` (Cargo's `build.build-dir`, stable since Cargo 1.91). Cargo expands the template, so each workspace gets its own folder of intermediate artifacts; final binaries stay in the workspace's `target/`. The registry and toolchains stay put: they share `~/.cargo` and `~/.rustup` with `~/.cargo/bin`, which must work without the disk. Known costs: Cargo copies final artifacts into `target/` on every build, which is a cheap APFS clone on one disk but a real copy across disks; and nothing records which workspace a per-workspace folder belongs to, so the folders of deleted workspaces and worktrees stay until `dev-cache prune` removes them. `prune [--older-than DAYS] [--dry-run]` removes `cargo-build/<2 hex>/<14 hex>` folders whose newest write is older than DAYS (30), locally and on the volume when attached. It touches nothing else: other names, symlinked roots, and a volume whose recovery is still owed (dirty flag set while the link points elsewhere) are left alone. It holds the lock (a dry run does not), refuses while Cargo builds run and checks again before each removal, and goes on past a folder it cannot remove, or a root or group it cannot read, reporting it with exit code 1; a root that disappears during the run (the disk pulled) or `ps` failing stops it, also with exit code 1. The report always keeps what was removed before. Age is the last compile, not the last use, because Cargo writes nothing there on a build without changes; a folder removed too early costs one full rebuild. Unlike recovery, prune ages a file by its mtime (a stamp ahead by its ctime): a change of metadata alone is not a build and must not keep an abandoned folder young. It runs only by hand.
- `tart` — env var `TART_HOME`: written to `~/.zshenv` and set for apps with `launchctl setenv` at login by the LaunchAgent. tart accepts a `TART_HOME` behind the symlink, and `tart clone` on the volume shares all blocks with its source. tart keeps every VM in one `TART_HOME`, and a clone shares blocks with its base only on the same volume, so tart moves as a whole or not at all: a base kept local cannot have cheap clones on the volume. Moving existing VMs is a separate, manual step (README, "Moving tart VMs"): `scripts/sparse-copy.py` copies a VM folder to the volume with only its data extents, keeping the disk image sparse, compares the contents of every copied file with the original, and renames the copy into place only then. Modes and symlinks are copied but not compared; extended attributes and ACLs are not copied. Measured on a 50 GB disk image holding 32.7 GB, copied to the encrypted volume: `dd conv=sparse` filled some of the holes (37 to 48 GB), `cp` ran at about 5 MB/s, the script took 44 s including the comparison and the flush to disk, and kept 32.7 GB. On a small sparse test file, `ditto` wrote the holes out and `cp` kept them. APFS clones are not shared across volumes, so VMs cloned from one base take their full size each after the move. Without the disk, `TART_HOME` points at the empty local folder: `tart list` is empty, and a VM kept only on the volume, such as the base of `make vm-test`, is unavailable; a VM pulled or cloned meanwhile lands in the local folder and is out of `tart list` once the volume is back.
- `huggingface` — env var `HF_HUB_CACHE=~/dev-cache/huggingface/hub`: only the hub cache (blobs, and snapshot symlinks relative to them, so the folder moves as a whole). The login token and the Xet cache stay under `HF_HOME` (`~/.cache/huggingface`) on the internal disk. huggingface_hub creates `hub` on first use. Without the disk, a model is downloaded again into the local folder on first use, and that copy stays there. Recovery deletes every hub file written in the window, blobs and refs alike; snapshot links stay. A dangling link makes the hub download that file again; a model whose ref went no longer resolves offline, even with its blobs intact, until the next online use (both measured with huggingface_hub 2.8). The window ends at the newest write, and only `dev-cache eject` clears the dirty flag, so after a Finder eject or a pulled cable a model fetched in the last minutes before the last write is downloaded again. The window is shared by the recent folders of every tool and has no lower bound: each further unclean disconnect with no newer write in any of them removes the next-newest minutes of hub downloads, however old. `ditto` keeps modification times, but recovery goes by the change time (see Recovery), so a hub copied to the volume counts as written when it was copied.
- `uv` — env var `UV_CACHE_DIR`. Not worth moving to another volume: uv puts packages into each environment as APFS clones of its cache, and clones work only within one volume. Across volumes every install is a full copy (measured: a 70 MB environment fully private instead of fully shared, a repeat install 1.3 s instead of 0.1 s), and moving the cache gives back less than its size, because environments share its blocks (here 1.93 GB allocated, 0.63 GB of it not shared). `UV_LINK_MODE=symlink` avoids the copies but breaks every environment while the link points at the other target.
- Tools without a setting: replace their default folder with a symlink to `~/dev-cache/<tool>`.

### Old default folders

A process that bypasses a tool's setting writes to the tool's default folder on the internal disk again. Go does so when run with `GOENV=off`: it then skips its env file, where `go env -w` keeps the dev-cache paths. A `GOCACHE` or `GOMODCACHE` in a process's own environment, or a program started before the tool was enabled, has the same effect. `doctor` watches the default folders that are fixed paths: `~/Library/Caches/go-build` for `go-build`, and `pkg/mod` under `~/go` and under the first entry of `go env GOPATH` for `go-mod` (a process with `GOENV=off` still reads a `GOPATH` variable). Cargo's `<workspace>/target` has no fixed path. When such a folder holds a file written after the tool was enabled, doctor warns with the path, its size, the last write and these causes; once the cause is found, the folder goes to the Trash, so that the next such write shows again. The state file records when each tool's setting took effect (`enabled_at`, in seconds rounded up, so that a write earlier in the same second does not count; set once, and re-applying keeps it). For a record from an older version without it, writes in the last 7 days count, which can also catch the last writes before the enable; the record gets a time when the tool is disabled and enabled again. The same window applies when the time is unreadable (it never blocks `disable` or `uninstall`), when it is ahead of the clock (the clock was ahead at the enable, which would hide every write), and after an older version saved the state file, which drops the field.

The folders can hold tens of thousands of files, so the walk lists folders and reads only the files of a folder whose modification time is after the enable: adding a file changes its folder's time. A file rewritten in place in an older folder is missed; Go writes new files. For `go-mod` only `cache/download` is searched, since Go downloads every module there before it extracts it. No symlink inside the folder or on the way to that sub-folder is followed, a symlink in place of the folder counts as routed elsewhere, and a folder reached by two paths (a symlinked `~/go`) warns once. Names starting with a dot do not count: Go writes none there, and Finder leaves a `.DS_Store` in a folder someone opens. The size is counted only for a warning; the search and the size together list at most 200,000 entries per folder.

Not in scope: a global `CARGO_TARGET_DIR` (it would mix all projects' builds; `build.build-dir` with the workspace hash keeps them apart).

## Previous values and rollback

- State file `~/Library/Application Support/dev-cache/state.json`, written atomically (temp file + rename). Per tool it also keeps when the setting took effect, for doctor's check of old default folders.
- Before changing anything, record per tool the exact previous state, distinguishing "unset" from "set to the default path". Example: when `GOCACHE` is unset in Go's env file (`go env GOENV`), `go env GOCACHE` still prints the default path; rollback must be `go env -u GOCACHE`, not `go env -w GOCACHE=<default>`, or the setting stops following Go's default. For `~/.zshenv`, record the exact line added (inside a marked block) or replaced. For symlinked folders, record the original path and where its old contents went.
- `disable` and `uninstall` restore from this record. Data written to the external target stays there; it is rebuildable.
- Each step is idempotent and logged, so an interrupted `init` or `disable` can be re-run to completion.

## Switching

- Lock: `~/.dev-cache.lock` taken with `flock`. `switch`, `eject` and recovery take it, and external cleanup scripts can take it too, so cleanup never runs mid-switch.
- The flip itself is atomic: create the new symlink beside the old one, then `rename` over it.
- A path is resolved on every file operation, so a tool that creates a temp file and renames it can fail if the link flips in between. Hence:
  - Volume appeared → do not flip at once. Wait until no process of a set-up tool that may write through the link runs (`go` for the Go caches; `cargo`, `rustc`, `cargo-nextest`, `cargo-llvm-cov` for `cargo-build`; `tart`) and nothing is open under the local target, then flip. Work continues locally while waiting.
  - Volume disappeared → flip to local at once; there is nothing left to protect.

## Planned eject

`dev-cache eject`: while the link points at the volume and `cargo-build` is set up, wait (bounded by the same timeout as the open files) for Cargo builds to end, and refuse if they do not: Cargo's build folder is not content-addressed, so a build that sees the folder change halfway can link outputs from both. Go's caches are content-addressed, so a Go build does not hold eject. Then flip to local, wait (bounded) until `lsof /Volumes/devcache` shows no open files, clear the dirty flag (only if the link pointed at the volume: a flag found otherwise belongs to an unclean disconnect whose recovery has not run), `diskutil unmount` of the `devcache` volume only. Unmounting rather than ejecting the whole disk leaves the disk's other partitions (the exFAT one) alone; eject the disk from Finder afterwards. If files stay open, name the processes and do not eject. Shells and apps started before `disable cargo-build` keep the old variable, and eject no longer waits for their builds; restart them after disabling. An eject that is refused or fails after the flip sets the flag again and points the link back at the volume, but first waits, bounded by the timeout once more, for Cargo builds that started in the local folder meanwhile. If they outlast that wait, the link stays local and the flag is removed: this is no unclean disconnect, and the next switch (the LaunchAgent, every minute) moves the link back once the builds end, without a recovery. Until then a process that still holds files on the volume writes without the flag's protection. If the flag cannot be removed then, the link stays local with the flag set and the next switch recovers the volume: a needless recovery costs a rebuild, while a build whose folder changes halfway can link stale outputs. A volume that disappears while eject waits for builds flips the link to local at once, as `switch` would, instead of after eject releases the lock. Eject holds the lock at most twice the timeout. Ejecting from Finder stays possible: macOS refuses while files are open.

## Pulled out mid-write: recovery

Writes cannot be paused: the volume disappears without warning and pending writes fail. Protection comes from APFS copy-on-write (the filesystem stays consistent; the last seconds of writes may be lost or files left partial) and from keeping only rebuildable data there.

- On use the tool sets a dirty flag on the volume; a clean `eject` clears it.
- Volume disappeared → flip to local at once; builds that were writing fail and are simply re-run.
- Volume reattached with the dirty flag set → before flipping back: `diskutil verifyVolume`; delete cache files written in the last minutes before the disconnect; remove half-downloaded Go modules and stale `.lock` files; then flip. `diskutil verifyVolume` unmounts the volume while it checks and does not always remount it at a custom mount point, so the tool remounts it at the same path itself. On the real encrypted volume at `/Volumes/devcache`, `verifyVolume` restores the mount itself and the volume stays unlocked, so recovery never needs the passphrase.
- "The last minutes" end at the newest write no later than the current time. A file counts as written at its change time (ctime): the kernel sets it to the real time on every write and every change of metadata, and no program can set it. The modification time (mtime) is not trusted: a build script can stamp a file ahead, and `cp -p`, `tar`, rustc's incremental cache and Cargo's dep-info files keep or set an older one. The later of the two would not do either: a stamp whose time has passed would end the window after the real last writes. A ctime later than the current time (a clock set back) falls back to the mtime. Cost: a file whose metadata alone changed in those minutes (`chmod`, a new hard link) goes too, which for a cache is a rebuild; Go's refresh of the mtime of a cache entry it uses (at most hourly) made such entries recent before as well.
- A tart VM running from the volume dies like on power loss; its guest filesystem recovers on next boot.

## LaunchAgent

`~/Library/LaunchAgents/<label>.plist` with `WatchPaths` on `/Volumes` and `RunAtLoad`, running `dev-cache agent`: re-apply `launchctl setenv` for the env-var tools, then switch. `StartInterval` 60 retries a switch that was deferred while a build ran. `WatchPaths` on `/Volumes` fires on both mount and unmount (measured in the VM: under 10 s). Every command that changes settings holds the lock, so two overlapping runs cannot record each other's settings as the previous values.

## Quality gates

A required part of the project, set up before the first feature; one command (`make check` or `cargo xtask check`) runs all of it, and a `pre-commit`/`pre-push` hook runs it too.

- Formatting: `rustfmt` with a checked-in `rustfmt.toml`; `cargo fmt --check`.
- Lints: `clippy` with `-D warnings` and the `pedantic`, `nursery` and `cargo` groups on, plus selected `restriction` lints (`unwrap_used`, `expect_used`, `panic`, `indexing_slicing`, `print_stdout` outside the output module, `undocumented_unsafe_blocks`); `#![forbid(unsafe_code)]` unless a syscall truly needs it; `[lints]` table in `Cargo.toml`. Exceptions only inline with a reason.
- Dependencies: `cargo-deny` (licenses, advisories, bans, duplicate versions, allowed sources), `cargo-audit`, `cargo-machete` for unused crates; `Cargo.lock` committed; pinned toolchain in `rust-toolchain.toml` with a declared MSRV.
- Docs: `cargo doc` with `-D warnings` (`missing_docs` on public items, broken intra-doc links).
- Tests: `cargo nextest`; coverage with `cargo llvm-cov`, with a floor that only goes up; property tests (`proptest`) for the path, state and rollback logic; mutation testing (`cargo-mutants`) on the core modules, run before a release rather than on every check.
- Spelling and shell: `typos`; `shellcheck` for any script.

## Tests

- Unit tests: pure logic (target choice, registry, state transitions, rollback records) against temporary folders, with the filesystem, `go`, `launchctl` and `diskutil` behind small traits so failures can be injected.
- Integration tests on the host, real but contained: a disposable `HOME` per test, a real `go` binary with its env file inside that `HOME`, and real volumes made with `hdiutil` (APFS disk images). Attach = connect, `hdiutil detach` = clean eject, `hdiutil detach -force` while a writer is running = the closest safe stand-in for pulling the disk out. They never touch the real `~/dev-cache`, Go env file, `~/.zshenv` or LaunchAgents.
- Full-path tests in a disposable macOS VM (tart): what cannot be contained on the host — installing the LaunchAgent, `WatchPaths` firing on mount and unmount, `launchctl setenv`, `~/.zshenv`, `go env -w` for the real user, `init` → `switch` → forced detach → recovery → `uninstall` leaving the machine as it was. The VM is cloned from a base image for each run and deleted after; its files live on the external `devcache` volume. Scenarios: clean first run, interrupted `init` resumed, volume appears while a build runs (switch waits), forced detach during a Go build and during module download (recovery cleans and the next build succeeds), reattach with the dirty flag, another disk named `devcache` without the marker (ignored), `eject` with an open file (refused, process named), full rollback restores `unset` as `unset`.
- A hardware check by hand before trusting it: one real unplug of the SSD during a build, then recovery.

## Implementation

- Rust, single static binary; standard library except a small crate for the interactive checklist and test-only crates. Unit tests on temporary folders; tests never touch the real `~/dev-cache`, Go env file or LaunchAgents.
- Verify by unmounting and remounting `devcache` with `diskutil` (no physical unplug needed), then a Go build in both modes.
- Rollout order: switcher and LaunchAgent → `go-build` (then offer to remove the old `~/Library/Caches/go-build`) → `go-mod` → the rest. `go env -w` changes every running session at once, so ask the user right before it.
