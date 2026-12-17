# dev-cache

Keeps heavy, rebuildable developer data (Go build cache, Go modules, tart VMs,
model caches) on an external encrypted APFS volume, falls back to a local
folder when that volume is absent, and survives the volume being pulled out
mid-write. macOS only.

Every tool is configured once to `~/dev-cache/<tool>`; `~/dev-cache` is a
symlink that points at `/Volumes/devcache/dev-cache` when the marked volume is
attached and at `~/.dev-cache-local` otherwise. See [DESIGN.md](DESIGN.md).

Status: under development, not ready for use.

## Development

```sh
make hooks   # once: run `make check` before every push
make check   # every quality gate: fmt, clippy, docs, deny, audit, machete, typos, shellcheck, tests + coverage floor
```

Tools: the pinned toolchain from `rust-toolchain.toml`, plus
`cargo install --locked cargo-nextest cargo-llvm-cov cargo-machete cargo-mutants cargo-deny cargo-audit typos-cli`
and `brew install shellcheck`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
