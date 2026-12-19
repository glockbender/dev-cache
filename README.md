# dev-cache

Keeps heavy, rebuildable developer data (Go build cache, Go modules, Cargo
build artifacts, tart VMs, model caches) on an external encrypted APFS volume,
falls back to a local folder when that volume is absent, and survives the
volume being pulled out mid-write. macOS only.

Every tool is configured once to `~/dev-cache/<tool>`; `~/dev-cache` is a
symlink that points at `/Volumes/devcache/dev-cache` when the marked volume is
attached and at `~/.dev-cache-local` otherwise. See [DESIGN.md](DESIGN.md).

Status: implemented and tested (unit, host and VM scenarios); in use by the author since 2026-12-19.

## Install and use

```sh
cargo install --locked --path .   # the LaunchAgent runs this binary, so keep it at a stable path
dev-cache init                    # checklist of tools; asks before adopting the volume
dev-cache status                  # where ~/dev-cache points and why
dev-cache eject                   # before unplugging: wait for Cargo builds and open files, unmount
dev-cache doctor --fix            # check and repair the whole setup
dev-cache prune --dry-run         # Cargo build folders with no build for 30 days (drop --dry-run to remove)
dev-cache uninstall               # restore every previous setting; the data stays
```

Every command takes `--json`. `init --enable go-build,go-mod --yes` runs
without questions. Roll out in the order from DESIGN.md: the switcher and the
LaunchAgent first, then `go-build`, then `go-mod`, then the rest. Enabling a Go
tool runs `go env -w`, which changes every running shell at once.

Install or reinstall only while you are at the Mac. The LaunchAgent runs the
binary on its own, so macOS asks whether `dev-cache` may access files on a
removable volume. It asks again after every reinstall: an ad-hoc signed build
is a new program to macOS. Until someone answers, the agent waits. Other
programs' first access to removable volumes may wait behind the same
question: on 2026-12-19, `go` and Cargo builds using the volume hung for about
two hours. The same holds for any script launchd runs against the volume.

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

uv is better left on the internal disk: its environments are APFS clones of its
cache, so a cache on another volume makes every install a full copy (see
DESIGN.md).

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

### Tests

- Unit tests inject a failure at every changing step (`FailFs`, `FakeSys`) and
  check that a re-run ends in the exact expected state.
- `tests/host.rs` runs the real binary against APFS sparse images made with
  `hdiutil`, inside a temporary `HOME`. `DEV_CACHE_VOLUMES_DIR` moves
  `/Volumes` and `DEV_CACHE_SANDBOX` keeps `launchctl` and process lookups in
  a folder, so these tests never touch the real account. They are part of
  `make check`.
- `tests/sparse-copy.sh` checks `scripts/sparse-copy.py` on a small sparse
  folder; it is part of `make check`.
- `make vm-test` (`scripts/vm-test.sh`) clones a tart VM, runs
  `tests/vm/guest.sh` in the real user session there (LaunchAgent, WatchPaths,
  `launchctl setenv`, forced detach mid-build) and deletes the clone. Set
  `DEV_CACHE_VM_BASE` to choose the base VM. It needs a VM with the tart guest
  agent and is not part of `make check`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
