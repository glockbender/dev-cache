# dev-cache

Keeps heavy, rebuildable developer data (Go build cache, Go modules, Go's
temporary build folders, Cargo
build artifacts, SwiftPM `.build` folders, tart VMs, model caches) on an external encrypted APFS volume,
falls back to a local folder when that volume is absent, and survives the
volume being pulled out mid-write. macOS only.

Every tool is configured once to `~/dev-cache/<tool>`; `~/dev-cache` is a
symlink that points at `/Volumes/devcache/dev-cache` when the marked volume is
attached and at `~/.dev-cache-local` otherwise. See [DESIGN.md](DESIGN.md).

Status: implemented and tested (unit, host and VM scenarios); in use by the author since 2026-12-19.

## Install and use

```sh
make install                      # build, sign with your local certificate, put it in ~/.cargo/bin
dev-cache update --check          # newest vX.Y.Z release, without installing
dev-cache update                  # build, sign, replace, repair and verify
dev-cache update --from .         # this checkout, including uncommitted changes
dev-cache update --rollback       # restore the previous program and state.json
dev-cache init                    # checklist of tools; asks before adopting the volume
dev-cache status                  # where ~/dev-cache points and why
dev-cache spotlight status        # indexing on the marked volume, not individual folder exclusions
dev-cache eject                   # before unplugging: wait for Cargo and Swift builds and open files, unmount
dev-cache eject --force           # then stop what still holds the volume (lists it and asks; --yes skips)
dev-cache doctor --fix            # check and repair the whole setup
dev-cache switch --force          # move onto the attached volume now; stops Cargo and Swift builds and tart after asking
dev-cache prune --dry-run         # Cargo and SwiftPM build folders with no build for 7 days on the disk, 1 day in the local folder (drop --dry-run to remove)
dev-cache prune --all             # empty the caches on both disks, except tart VMs (asks; --yes skips); --local or --external: on one
dev-cache prune --auto on         # run `dev-cache prune` once a day by itself
dev-cache enable go-tmp           # Go's work folders and test programs too; read "Go's temporary folders" first
dev-cache enable uv-isolated      # disposable uv environments only; see "Isolated uv commands"
dev-cache enable swiftpm          # then: link the .build of every worktree of a Swift package repository
dev-cache swiftpm add <repo>      #   now, and as worktrees are made (the LaunchAgent links them)
dev-cache uninstall               # restore every previous setting; the data stays
```

Every command takes `--json`. `init --enable go-build,go-mod --yes` runs
without questions; it marks a disk with no dev-cache marker only when no disk
was set up under that name before or it is that disk, and a plain `init` asks to use one in
place of the disk set up before. A disk pulled without `dev-cache eject` is checked on its
return, and what the caches got in the minutes before the pull is deleted,
so builds redo it. A restart with the disk attached counts as such a pull
once: it also deletes what the caches got after the restart until the first
check, usually seconds, longer while a Cargo or Swift build holds it.

That check can take many minutes on a disk with millions of files. A
notification says when it starts, and `dev-cache status` and `dev-cache
doctor` say how far it is and, once it ran to its end before, about how long
is left. You need not wait for it to unplug the disk: `dev-cache eject` stops
it and unmounts, and it starts again when the disk is attached next (within
about a minute if the eject did not go through). Only its
first step, in which macOS checks the disk for damage, cannot be stopped
halfway: eject then says so and waits for that step, up to 15 minutes. When
eject gives up because another dev-cache command runs, it names the command
and what to do, with the `diskutil` command that takes the disk away at once
and what that breaks.

Roll out in the order from DESIGN.md: the switcher and the LaunchAgent first, then
`go-build`, then `go-mod`, then the rest. Enabling a Go tool runs
`go env -w`, which changes every running shell at once.

Install with `make install`, not `cargo install`. The LaunchAgent runs
`dev-cache` on its own, so macOS asks whether it may access files on
removable volumes and remembers the answer for that program. `cargo install`
signs ad hoc, which makes every rebuild a new program to macOS, so it asks
again after each one. `make install` signs with a local certificate and a
fixed identifier, so the answer holds across rebuilds as long as you keep
the certificate; a new certificate is a new program to macOS. Create the
certificate once per Mac (see "Signing identity"); without it `make install`
stops and changes nothing. `make install SIGN_IDENTITY=-` signs ad hoc instead.
`INSTALL_DIR=<folder>` installs elsewhere. The LaunchAgent never sees a
half-installed program: `make install` builds in `target/install-stage`, then
signs a copy next to the installed one and renames it over it. It also refreshes an older LaunchAgent property list for this installed
copy if the service is loaded. It never starts a stopped service. Cargo's install
record is not updated. If you once installed with `cargo install`, that old
record stays: `cargo install --list` shows its version, and `cargo uninstall
dev-cache` deletes the copy `make install` put there. To remove dev-cache,
delete the file.

The first run after a signed install still asks once, so install while you
are at the Mac and answer. `dev-cache init` starts the LaunchAgent and waits
for that run when the volume is attached: click Allow if macOS asks. Until
someone answers, other programs' access to the volume waits behind the same
question: on 2026-12-19, `go` and Cargo builds using the volume hung for
almost two hours. The same holds for any script launchd runs against the
volume. dev-cache itself no longer waits for good: when the volume does not
answer for about 20 s while the internal disk does, before or during a
command, `~/dev-cache` points to the local folder (while the whole Mac is slow
it stays on the volume, for up to about two minutes, and other dev-cache
commands wait or say that it is busy), a notification says that macOS may be waiting for an answer or that
the disk or the system does not answer (a busy or restarting system service
does this too), and the link moves back without a recovery once the volume
answers. A command that was running then stops with an error; run it again
once the volume answers. When a recorded answer keeps the LaunchAgent off the
disk (access still needed, refused, or given to a dev-cache signed otherwise),
`dev-cache status` and `dev-cache doctor` say so, with the command that asks
again. While the LaunchAgent is stopped (`adapter stop`), a grant alone does not
move `~/dev-cache`: `dev-cache doctor --fix`, or `repair` or `start` of the
adapter, then does. `dev-cache doctor` also warns when the program the
LaunchAgent runs is signed ad hoc, when an agent run has lasted over a
minute with no disk check to explain it, and when the volume does not answer.

The LaunchAgent stays running. It listens for disk changes with macOS's
`diskutil activity` rather than reacting to every write on a mounted disk.
It checks at startup, on disk changes, when SwiftPM worktrees change, after
a gap such as sleep, and once a minute even if the event stream fails.
If a check stalls and the mount disappears, the listener moves
`~/dev-cache` to the prepared local folder without waiting for that check.
Only a fresh check can move it back. A disk that is still mounted but not
answering follows the timeout rules above.
The listener and its children belong to one launchd job: stopping that
service stops all of them. A listener already in use notices a replacement of its program and
restarts after its current check.

The LaunchAgent shows a notification when the volume is attached (or the
switch to it waits for running builds), recovered, ejected, detached without
eject, or does not answer. The latest events are in
`~/Library/Application Support/dev-cache/events.json`; `dev-cache status`
shows the last detach without eject. The switch onto the volume does not wait
for Go: `dev-cache status` and the notification name the `go` commands that
ran when the link moved, since one of them may fail once; rerun it.

### Spotlight on a dedicated cache volume

To keep Spotlight from indexing a **whole volume** used only for caches, run
`dev-cache spotlight off`. For a shared disk, exclude just the cache folder
in System Settings → Spotlight → Search Privacy instead. The command does
not edit that list or change the local fallback folder.

Run `dev-cache spotlight status` to check the volume or `dev-cache spotlight on`
to re-enable indexing. All three commands use the same volume check as dev-cache:
the marked volume must be attached, writable and match the UUID recorded at
setup. If macOS cannot report the current state, dev-cache stops without
changing it. A change runs macOS's `mdutil` through `sudo`, which can
ask for your password in the terminal. Do not run dev-cache itself as root.
With `--json` or without a terminal, a change needs existing sudo permission
and fails rather than prompting. Checking the setting or requesting its current
value needs no sudo. The JSON fields are `mount`, `uuid`, `enabled` and `changed`.

This is a macOS volume setting, not a tool that the LaunchAgent manages.
Neither switching disks nor uninstalling dev-cache reverses it.

### Updates

For the first version with `update`, run `make install` in the new checkout.
Thereafter use the installed service's copy of `dev-cache update`. Nothing
updates on a timer. It takes the highest numeric `vX.Y.Z` tag from
`glockbender/dev-cache`, never the tip of a branch. Until a tag exists,
use `--from FOLDER` for a local build. `status` and `--version` show the
version, commit and whether the build is local. `--check` just lists the
installed build and the latest release.

An install needs git, Cargo, network access and the original local signing
certificate. Wait for any eject or recovery to finish. If the disk changes
while building, retry after checking `status`. A disk already away is fine.
A local build uses the files in the folder, not just its commit. Use only a
checkout you trust: building runs its code. A later plain update returns to
releases. If that would drop a local commit or uncommitted work, it asks
first. Without a terminal, pass `--force` to accept that loss. This flag
never overrides a changed tag or a signature mismatch.

The old program saves its executable and settings together. After replacement
the new one repairs the setup and a running service must finish a check.
Failure triggers automatic rollback. `dev-cache update --rollback` restores
the last saved pair without git, Cargo or the network. It also restores that
snapshot's settings, not later edits. Neither operation starts a service
stopped through Agent Watch. This is not a backup of cache contents.

### Agent Watch

Agent Watch, a menu bar app, runs dev-cache as
`dev-cache adapter <command> --json --contract 1`. Each command prints JSON
lines and ends with a result; DESIGN.md describes them. Besides `describe`,
`status`, `run`, `grant-access` and `cancel`, these change the setup:

- `setup --answers <file>` does what `dev-cache init` does, with the caches
  and the volume name Agent Watch asked for. Before it takes an unmarked
  volume, or moves the LaunchAgent from another installed copy, it asks: the
  result carries a token to give back with `--confirm`. While the disk is
  attached and access to removable volumes is not allowed, it refuses:
  `grant-access` comes first.
- `repair` does what `dev-cache doctor --fix` does, and `uninstall` what
  `dev-cache uninstall` does.
- `stop` unloads the LaunchAgent and removes its property list, so
  `~/dev-cache` stops following the disk. It stays stopped through `setup`,
  `repair` and new logins, until `start`, or until you run `dev-cache init`
  or `dev-cache doctor --fix`; `doctor` shows a warning. Run `dev-cache eject` before you unplug a disk
  that the link still points to; `setup`, `repair`, `switch` and
  `switch --force` say so too when they leave it there while the service is
  stopped. From the next login until `start`, apps
  opened from the Dock or Finder lose the variables of `cargo-build`, `tart`,
  `huggingface` and `uv` (a shell keeps them), and `stop` names those set up.
- `start` loads the LaunchAgent again, or starts a run when it is loaded.

Each waits up to 10 s for another dev-cache command to finish, then ends
`busy`. The program carries an `Info.plist` in its `__TEXT,__info_plist`
section: its identifier, its version and the contract versions it speaks.
Agent Watch reads it without running the program, and `codesign` binds it
into the signature.

### Signing identity

Once per Mac, create a self-signed code-signing certificate in your login
keychain. In a new, empty folder:

```sh
cat > cert.cnf <<'EOF'
[req]
distinguished_name = dn
x509_extensions = ext
prompt = no
[dn]
CN = dev-cache local signing
[ext]
basicConstraints = critical, CA:false
keyUsage = critical, digitalSignature
extendedKeyUsage = critical, codeSigning
EOF
(umask 077; /usr/bin/openssl genrsa -out key.pem 2048)
/usr/bin/openssl req -new -x509 -days 3650 -key key.pem -config cert.cnf -out cert.pem
security import key.pem -t priv -f openssl -x -T /usr/bin/codesign
security import cert.pem
rm key.pem
security find-identity -p codesigning   # lists "dev-cache local signing"
```

- Keep all three extensions. With `extendedKeyUsage` alone, or with
  `basicConstraints` added, `find-identity` still lists the certificate but
  `codesign` answers "no identity found", so `make install` stops at signing
  (the installed program stays as it was).
- Make the key with `genrsa`, which writes a traditional RSA key. `req
  -newkey` in macOS's LibreSSL writes a PKCS#8 key, which `security import -f
  openssl` rejects.
- `-T /usr/bin/codesign` lets `codesign` use the key; the keychain may still
  ask once.
- `umask 077` keeps `key.pem` readable only by you while it exists, and `-x`
  makes the key non-extractable: the keychain signs with it but will not give
  it back. Delete `key.pem` once imported. To sign with the same certificate on
  another Mac, keep a copy of `key.pem` somewhere safe before deleting it:
  there is no later export.
- `find-identity` marks the certificate `CSSMERR_TP_NOT_TRUSTED`, and with
  `-v` does not list it at all. That is expected: signing does not need the
  certificate to be trusted, and `make install` looks it up without `-v`.
- Another name works too: `make install SIGN_IDENTITY="<name or SHA-1>"`.

### Agent Watch actions

Agent Watch, a menu bar app, runs `dev-cache adapter run <action> --json
--contract 1`. Besides `eject`, `eject-force` and `doctor`, two actions ask
first: run without `--confirm`, each changes nothing and ends with a question
and a token; run again with `--confirm <token>` within 2 minutes, it acts.

- `switch-force` ("Move Caches to Disk Now") does what `dev-cache switch
  --force` does. The question names the Cargo and Swift builds and tart VMs
  it would stop; with the token it stops only those and moves the link. Go,
  Hugging Face and files open in the local folder never hold it.
- `prune-local` ("Clear Local Fallback Caches", not in the menu) does what
  `dev-cache prune --local --all` does, VMs left alone, and only while `~/dev-cache` points to the
  disk. The question lists each tool's size; with the token it deletes for
  good the folders it measured. Files open in `~/.dev-cache-local`, or a
  tool that started before the link last moved, keep it from deleting
  anything: it stops no process.

While `eject` or a confirmed `eject-force` waits, it prints a `holders` line
each time the list of what it waits for changes. Every line, and Agent
Watch's state file, stays within the contract's 64 KB. `adapter cancel`
stops either action between steps: a forced switch before its next round of
stopping, a prune before its next file, keeping what it deleted. Both are
recorded as Agent Watch's last action, also when run from the terminal.

### Go's temporary folders

`dev-cache enable go-tmp` sets `GOTMPDIR`, so the work folders and test
programs of every `go build`, `go test` and `go run` are made on the disk
instead of in `$TMPDIR`. It is off unless you enable it. What tests make with
`t.TempDir()` stays in `$TMPDIR`: Go takes that folder from the environment
only, which this setting does not change.

The sandbox of a coding agent may let commands write only to the project,
`$TMPDIR` and `/tmp`. Every `go build` and `go test` there would then fail with
`go: creating work dir: … operation not permitted`.

- **Codex**: enabling `go-tmp` adds `GOTMPDIR = "/tmp"` for Codex's commands to
  its settings, under `[shell_environment_policy.set]` in
  `$CODEX_HOME/config.toml` or `~/.codex/config.toml`. Restart open Codex
  sessions. Go's work folders of all Codex sessions then stay on the internal
  disk, also of those with full access. A `GOTMPDIR` you set there stays as it
  is. Disabling `go-tmp`, or `uninstall`, takes the line out again. If you
  install Codex later, run `dev-cache doctor --fix`.
- **Claude Code**: its sandbox is off by default. When your settings turn it
  on, `dev-cache doctor` names the folders to add to
  `sandbox.filesystem.allowWrite`; it does not change the settings.
- **Another agent**: let it write to `/Volumes/devcache/dev-cache/go-tmp` and
  `~/.dev-cache-local/go-tmp`, or set `GOTMPDIR` to `/tmp` for its commands.

A sandbox that cannot write to Go's build cache still fails some commands, with
or without dev-cache: those that need an entry the cache does not have yet, such
as a first `go vet` or `go test -race`. Give such a command a cache of its own,
`env GOCACHE=/tmp/codex-go-cache go vet ./...`, or allow it outside the sandbox
when the agent asks. dev-cache does not set this: a second cache for every
session would take gigabytes of the internal disk.

- When `~/dev-cache` moves onto the disk, running tests and programs finish
  where they started. A Go command that is still compiling then may fail once,
  because its build cache moves; so may any running one when `~/dev-cache`
  leaves the disk (an eject, a pull). Rerun it.
- `dev-cache eject` waits 30 s for a test that runs from the disk, then
  refuses and names it. `eject --force` stops it after asking.
- Pull the disk without `eject` during a test and the test program does not
  end: it keeps a processor core busy until `go test` kills it, a minute after
  its timeout (11 minutes by default). To end it at once, find it with
  `pgrep -lf go-tmp/go-build` and `kill -KILL` its number; runs started after
  the pull are in that list too.
- The LaunchAgent removes what killed commands leave behind: `go-build…`
  folders that no running command uses and that nothing changed for 30 minutes. This includes
  a folder kept with `go build -work`; copy it, or run that command with
  another `GOTMPDIR`.
- `GOENV=off`, or a `GOTMPDIR` in a program's environment, bypasses the
  setting.

### Moving tart VMs

tart keeps every VM in one `TART_HOME`, and a clone shares blocks with its
base only on the same volume, so tart moves as a whole or not at all.
`dev-cache enable tart` only sets `TART_HOME`; VMs already in `~/.tart` stay
there and no longer show in `tart list`. Copy them first, so that shells
started after `enable` find them at once. Attach the volume, make sure no VM
runs (`pgrep -x tart` prints nothing), then:

```sh
mkdir -p /Volumes/devcache/dev-cache/tart/vms
scripts/sparse-copy.py ~/.tart/vms/<name> /Volumes/devcache/dev-cache/tart/vms/<name>
dev-cache enable tart        # then open a new shell
tart list                    # in the new shell: the moved VMs
```

Copy to the volume's own path, not through `~/dev-cache`: a flip during the
copy would put the rest of it on the internal disk. The script keeps the disk
image sparse, compares the contents of every copied file with the original
and only then renames `<name>.partial` to `<name>`; a run that stops halfway
leaves `<name>.partial` to trash. Modes and symlinks are copied but not
compared; extended attributes and ACLs are not copied. `dd conv=sparse` filled
some holes of a VM disk, and `cp` copied it at about 5 MB/s. VMs cloned from
one base no longer share blocks after the move. Trash `~/.tart` once no shell
or app started before `enable tart` still uses it; that also discards
`~/.tart/cache` (pulled images and IPSWs), and the space comes back when the
Trash is emptied. Without the disk, the moved VMs are unavailable,
and a VM pulled or cloned meanwhile lands in the local folder and is out of
`tart list` once the volume is back.

### SwiftPM build folders

`swiftpm add <repo>` (the top folder of the repository or of any of its
worktrees) turns each worktree's `.build` into a link to
`~/dev-cache/swiftpm/<hash of the worktree's path>`, and the LaunchAgent does
the same for worktrees made later, by any program. `swiftpm link <package>`
links one package, also one in a subfolder. Only a missing or empty
`.build` is linked: one that holds a build stays where it is until
`swift package reset` (run in that worktree) deletes it; `dev-cache doctor`
names those. Install the new dev-cache before `enable swiftpm`: an older one
cannot read the state file afterwards. The first build after linking, and
after each move between the volume and the local folder, starts from scratch.
`swift package reset` removes the link; the LaunchAgent puts it back. So that
a link does not keep git from deleting a worktree, the LaunchAgent leaves alone
worktrees in a `.worktree-quarantine` folder, worktrees without a
`Package.swift`, and worktrees with tracked files missing (a deletion not yet
staged counts), which `dev-cache doctor` names. dev-cache
adds `/.build` to the repository's `.git/info/exclude`, because `.build/` in a
`.gitignore` does not match a link. `dev-cache prune` removes the folders of
worktrees that are gone. An editor that runs sourcekit-lsp on a linked package
keeps its index open there, so after a detach `~/dev-cache` returns to the
volume only once that editor closes or restarts its language server.

### Isolated uv commands

Keep the normal uv cache on the same volume as project `.venv` folders so
APFS can share their files. To put disposable environments on the cache disk,
run `dev-cache enable uv-isolated` and open a new shell. If you already use
`dev-cache enable uv` for the whole cache, disable that mode first.

This adds two links in `~/.local/bin`, without replacing existing commands or
editing shell settings. Put that directory before the real uv and uvx on
`PATH`. Check with `command -v uv`, `command -v uvx` and `dev-cache doctor`.
An absolute path to the original program bypasses the links.

- `uv run --isolated`, `uvx` and `uv tool run` use `~/dev-cache/uv-isolated`.
  Like other caches it follows the link to local storage when the disk is away.
- `uv sync` and ordinary `uv run` keep their usual cache and environment.
  Explicit cache flags, environment overrides and custom cache paths win.
- When the automatic cache is not writable, as in a sandbox, the links try
  a private `$TMPDIR/dev-cache-uv`. Tool runs also need a writable lock folder;
  if necessary they use `$TMPDIR/dev-cache-uv-tools` instead of the default
  tools folder. No sandbox permission changes. A cold cache may need network access.

`dev-cache disable uv-isolated` removes only its own links. Cached files stay.
Before rollback, match the snapshot’s uv-isolated setting as the command directs.

### Agent hook

`dev-cache hook` tells a coding agent, once per event in each session (a new
subagent keeps its own context and hears it again), that the errors of its
commands came from the cache disk: detached without `dev-cache eject`, not
answering, a forced eject or switch that stopped commands, or a switch onto
the volume or an eject while Go commands ran. The agent then reruns the command instead of
fixing an error that is not there. Otherwise it prints nothing, and it always
exits 0 within 5 s. Agent Watch installs it for Claude Code and Codex. Without
Agent Watch, add it by hand; for Claude Code, in `~/.claude/settings.json`
(the path is where `make install` put the program):

```json
{
  "hooks": {
    "PostToolUseFailure": [{"matcher": "Bash", "hooks": [
      {"type": "command", "command": "'/Users/you/.cargo/bin/dev-cache' hook || :", "timeout": 5}]}],
    "UserPromptSubmit": [{"hooks": [
      {"type": "command", "command": "'/Users/you/.cargo/bin/dev-cache' hook || :", "timeout": 5}]}]
  }
}
```

Codex takes the same groups in `~/.codex/hooks.json`, with `PostToolUse` in
place of `PostToolUseFailure`, and runs them only once you trust them in
`/hooks`. Neither entry has been tried on a live agent yet. Each call costs
the agent a program start; see DESIGN.md, "Agent hook".

## Development

```sh
make hooks     # once: run `make check` before every push
make check     # every quality gate: fmt, clippy, docs, deny, audit, machete, typos, shellcheck, tests + coverage floor
make mutants   # mutation testing; slow, run before a release
make vm-test   # full-path scenarios in a throwaway tart VM; see below
```

Tools: the pinned toolchain from `rust-toolchain.toml`, plus
`cargo install --locked cargo-nextest cargo-llvm-cov cargo-machete cargo-mutants cargo-deny cargo-audit typos-cli`
and `brew install shellcheck`.

### Preparing a release

From a clean checkout of the reviewed code, choose a version higher than all
existing releases. For example:

```sh
make release VERSION=0.2.0
```

This checks tag availability, sets the package version in Cargo.toml and
Cargo.lock, runs `make check`, commits changed version files and prepares an
annotated tag locally. Nothing is pushed. Review the commit and tag before
publishing; do not move a published tag. Publishing the tag makes the
release available to `update`; no binary upload is needed.

### Tests

- Unit tests inject a failure at every changing step (`FailFs`, `FakeSys`) and
  check that a re-run ends in the exact expected state.
- `tests/host.rs` runs the real binary against APFS sparse images made with
  `hdiutil`, inside a temporary `HOME`. `DEV_CACHE_VOLUMES_DIR` moves
  `/Volumes` and `DEV_CACHE_SANDBOX` keeps `launchctl` and process lookups in
  a folder, so these tests never touch the real account; with
  `AGENT_WATCH_ADAPTER_SANDBOX` they run the adapter's commands as Agent
  Watch runs them. They are part of `make check`.
- `tests/info_plist.rs` reads the `Info.plist` back from the built program
  with `otool`, and `tests/install.sh` checks that the signature binds it.
- `tests/sparse-copy.sh` checks `scripts/sparse-copy.py` on a small sparse
  folder; it is part of `make check`.
- `make vm-test` (`scripts/vm-test.sh`) clones a tart VM, runs
  `tests/vm/guest.sh` in the real user session there (LaunchAgent, disk events,
  `launchctl setenv`, forced detach mid-build) and deletes the clone. Set
  `DEV_CACHE_VM_BASE` to choose the base VM.
  `DEV_CACHE_VM_ONLY="3c 4" make vm-test` runs only those scenarios, by the
  numbers in the `if want` lines of the script, after the setup: to try a fix,
  before a run of all of them. It needs a VM with the tart guest agent and is not part of `make
  check`. Its waits have time limits, so a loaded Mac can fail a scenario that
  is fine: the script prints the load average at the start, warns when it is
  above the number of cores, and prints it again when the run failed.
  A failed run leaves a folder `target/vm-test-<name of the VM>/`: `host.log`
  and `vmtest-evidence/samples.log` have the load, the busiest processes, the
  link and how fast the disks answered, every few seconds;
  `vmtest-evidence/steps.log` has the waits and most builds with their time,
  and the moves of the link, looked at once a second, with whether dev-cache
  made them;
  `vmtest-evidence/fail-<n>/` the state at each failure. The logs and state
  files of dev-cache and the output of the scenarios are there too.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
