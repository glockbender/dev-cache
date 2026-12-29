# One entry point for every quality gate. `make check` is what the pre-push
# hook runs; it never needs the VM and never touches the real ~/dev-cache.

SHELL := /bin/bash
.SHELLFLAGS := -euo pipefail -c

# Line-coverage floor in percent. Raise it when coverage grows; never lower it.
COVERAGE_FLOOR := $(shell cat .coverage-floor)
SHELL_SCRIPTS := hooks/pre-push $(wildcard scripts/*.sh) $(wildcard tests/*.sh) $(wildcard tests/vm/*.sh)

.PHONY: check fmt fmt-fix lint doc deny audit machete typos shellcheck test sparse-copy-test install-test release-test coverage mutants vm-test hooks install

check: fmt lint doc deny audit machete typos shellcheck sparse-copy-test install-test release-test coverage

fmt:
	cargo fmt --all --check

fmt-fix:
	cargo fmt --all

lint:
	cargo clippy --locked --all-targets --all-features -- -D warnings

doc:
	RUSTDOCFLAGS="-D warnings" cargo doc --locked --no-deps --document-private-items

deny:
	cargo deny --locked check

audit:
	cargo audit --deny warnings

machete:
	cargo machete

typos:
	typos

shellcheck:
	shellcheck $(SHELL_SCRIPTS)

# Plain test run without coverage, for quick iteration.
test:
	cargo nextest run --locked

# scripts/sparse-copy.py, used by hand to move tart VMs (see README).
sparse-copy-test:
	tests/sparse-copy.sh

# scripts/install.sh, signing ad hoc into a temporary folder.
install-test:
	tests/install.sh

release-test:
	tests/release.sh

# Runs the whole test suite once, instrumented, and enforces the floor.
coverage:
	cargo llvm-cov nextest --locked --fail-under-lines $(COVERAGE_FLOOR) --summary-only

# Mutation testing of the core modules; slow, run before a release.
mutants:
	cargo mutants --in-place=false --file 'src/*.rs' --exclude src/main.rs --exclude src/output.rs

# Full-path scenarios in a disposable tart VM; see tests/vm/README.md.
vm-test:
	scripts/vm-test.sh

hooks:
	git config core.hooksPath hooks

# Installs dev-cache signed with a local certificate, so that macOS asks
# once per machine, not after every reinstall, whether the LaunchAgent may
# access removable volumes. SIGN_IDENTITY=- signs ad hoc; see README.md.
SIGN_IDENTITY ?= dev-cache local signing

install:
	SIGN_IDENTITY='$(SIGN_IDENTITY)' scripts/install.sh

.PHONY: release
release:
	scripts/release.sh "$$VERSION"
