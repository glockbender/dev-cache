# Proposal: automatic cleaning of build caches

Status: accepted by the owner on 2026-12-27 and implemented: `prune` with an age for each disk, `--all`, `--auto`. How it works is in `DESIGN.md`, "Cleaning the caches"; this page keeps the measurements and the reasons.
Measured 2026-12-27 on the author's Mac. Sizes are decimal GB unless GiB is written.

## Recommendation

Extend `dev-cache prune` and let the existing LaunchAgent run it once a day, for Cargo and SwiftPM build folders only, on both disks. Leave the scripts that watch the whole internal disk where they are.

The boundary: **dev-cache cleans only the build folders under its own two roots, `/Volumes/devcache/dev-cache` and `~/.dev-cache-local`; whatever watches or cleans the rest of the Mac stays outside it.**

This keeps the external disk from filling and removes what the local folder keeps after the disk was away. It does not stop the internal disk from filling in general. That disk was down to 6 GB on 2026-12-27 with almost no dev-cache data on it: swap held 47.6 GiB, tart VMs about 38 GB of their own blocks (since moved to the external disk), worktrees 32 GiB, `/private/tmp` 15 GB.

## What the measurements say

| Cache on the external disk | Size | Who limits it today |
|---|---|---|
| `go-build` | 279 GB, 2.87 million files (sample of 8 of 256 folders; agrees with a full walk) | Go: removes what was unused for 5 days; 3 % is older |
| `cargo-build` | 127 GB, 95 folders, 275,000 files | **nobody** |
| `swiftpm` | 8 GB, 27 folders | nobody, but small |
| `huggingface` | 2.5 GB | the user |
| `go-mod`, `tart` | not measured (`du` timed out; it counts tart clones in full) | the user |

- **Cargo is the cache without a limit.** It took 127 GB in 8 days, about 16 GB a day. Projected, today's 30-day rule lets it reach about 480 GB, a 7-day rule about 110-130 GB. With 496 GiB free there is no hurry.
- **`prune` has never removed a build folder here.** At 30 days nothing is old enough yet, and it refuses while any Cargo or Swift build runs anywhere. There were 4 to 12 build processes in each of ten looks over 50 s. A daily run under that rule would rarely get a turn.
- **The local folder does fill the internal disk while the external one is away.** `prune --local`, run by hand, freed 12.6, 69.5 and 40.7 GiB on 21, 22 and 23 December. The Go script does not touch Cargo folders, which had reached 44 GiB there.
- **The Go script has had nothing to do since 24 December**, because the Go cache moved to the external disk. Before that it removed about 52 GB in four days. The decision to trim Go on the volume at 14 days can never take effect: Go does it at 5.

## Rules

| Cache | External disk | Local folder on the internal disk |
|---|---|---|
| `cargo-build` | no build for 7 days | no build for 1 day |
| `swiftpm` | no build for 7 days, or its package is gone | no build for 1 day, or its package is gone |
| `go-build` | Go's own 5 days | `go-cache-trim.py`, as now: 6 h, 3 h when space is low |
| `go-mod`, `huggingface`, `uv`, `tart` | never automatic | never automatic; `prune --all` asks, and leaves `tart` alone |

What each choice frees now, and what it costs:

| Rule | Frees now | Cost |
|---|---|---|
| Cargo, 7 days | 0.6 GB; its value is the limit | one full rebuild of a project that comes back after a week |
| Cargo, 5 days | 31 GB | the same, for projects idle over a long weekend |
| Cargo, 3 days | 59 GB | the same, more often |
| Go on the volume, 72 h / 48 h / 24 h (not proposed) | 108 / 141 / 178 GB | at 48 h about 2-4 % of entries were used again later than that (one snapshot), plus a walk of 2.87 million files, 2-10 minutes |
| Local folder, 1 day | at most 2 GiB (all it holds) | one rebuild per project, only while the disk is away |

A fresh build of a mid-size project is 1-1.5 GB; the largest folders are 6.5 GB. Rebuild time was not measured. The local limit is short because that folder grew by about 22 GiB of Cargo data a day, and once the link is back on the volume nothing there is used.

No size budget: age alone holds the size, and a budget needs the same walk. If less than 150 GB is free on the external disk, the daily pass says so; it does not delete more by itself. (The crate has no free-space helper yet; it would run `df`.) That is about two days of the fastest growth seen.

The check after an unclean disconnect hardly gets faster: Cargo's files are 9 % of what it reads.

## The command

Extend `prune`; no new command. Two separate choices, which mean the same on both disks: **where** (`--local`, `--external`, or both when neither is given) and **how much** (what is stale, or `--all`).

| | Stale only | Everything |
|---|---|---|
| both disks | `prune` | `prune --all` |
| internal disk | `prune --local` | `prune --local --all` |
| external disk | `prune --external` | `prune --external --all` |

- **Stale only** follows the rules above and asks nothing.
- **`--all`** empties every cache dev-cache manages there: builds, Go's cache and modules, models. It always asks first, with the size of each cache on each disk; `--yes` skips the question. It never deletes tart VMs: they cannot be rebuilt, and `tart delete` removes them.
- **`--all` refuses while the caches are in use**, and names what uses them, on either disk. Today that check exists for the local folder only.
- `--dry-run` works with each form: what would go, per disk and cache, and what is in use.
- `--older-than DAYS` sets one age for both disks; not with `--all`. Without it, the default changes from 30 days to the table above.
- `prune --auto on|off` runs plain `prune` once a day. Nothing ever runs `--all` by itself.
- Sizes get the right label: `prune` prints GiB as "GB" today.

**What changes for existing use.** `prune --local` means "everything local" today and will mean "what is stale locally", so an old habit deletes less, never more. `prune --local --yes` without `--all` ends in an error that names the new form, so a script does not quietly free less. Agent Watch's action "Clear Local Fallback Caches" keeps its name and does `prune --local --all`; like it, it no longer deletes local VMs.

## The service

- **The same LaunchAgent, no second one.** Only the signed `dev-cache` may read the volume without a macOS question; an unanswered one hung builds for almost two hours on 2026-12-19. `adapter stop` and `uninstall` must also stop everything.
- **A separate child process, once a day.** After a switch that ended normally, the agent starts a hidden `dev-cache` child, as it already does for notifications. The walk takes about 26 s; inside the minute run it would hold the lock and delay a switch.
- **During builds.** For Cargo it tests each folder instead of the whole Mac. A folder goes only when its own lock is free, no running program was started from it (`ps` shows the path), and its age still holds; then it is renamed aside and deleted. If `ps` fails, the folder stays. Both tests are needed. Tried on throwaway projects with Cargo 1.98.1: the lock `debug/.cargo-build-lock` is held while Cargo compiles, but it is free while `cargo test`, `cargo run` and `cargo nextest` run what they built; test programs then show up in `ps` under the folder. A build waiting for the lock succeeded after the folder was removed under it, and so did a second one started meanwhile. Between two test programs of one run neither test sees anything: that run would fail once, and only in a folder with no compile for the whole age limit.
- **SwiftPM differs.** Its `.lock` was never seen held during a build (55 looks with `flock`, Swift 6.4), so it cannot tell whether a folder is in use. SwiftPM folders keep today's check for any Cargo or Swift build, so their automatic pass will rarely get a turn on a busy Mac. That is acceptable for 8 GB.
- **Recovery, eject.** It takes the dev-cache lock for each removal, not for the whole pass. Under the lock it checks again that this is the marked volume, that the link has not moved, that no recovery is owed, and that the disk was not detached and attached again unnoticed (the dirty flag names the attachment; today's `owes_recovery` does not look at that). The folder is only renamed under the lock and deleted after it, so an eject, which moves the link before it waits for open files, stops the deletion within a few entries.
- **Disk gone or not answering.** Without the disk, a pass covers the local folder only. While the child only reads, it holds no lock, so the watcher that guards lock holders does not cover it. It therefore gets a time limit (15 minutes: a dry run took 40 s on a loaded Mac, and deleting comes on top), and the agent starts no new pass while an old one is alive. A child stuck on a volume that does not answer should then block neither a switch nor a build; step 3 tests it. During a removal it holds the lock and the watcher covers it.
- **Telling the owner.** A line in the log and in `dev-cache status` (when, how much, what was skipped); one notification a day at most, when a pass freed 10 GB or more, when passes keep failing, or when the external disk is low.
- **Off by default**, because the repository is public. The setting and the last result live in a file of their own, so an older dev-cache still reads its state and events.

## Existing scripts and timers

| Item | Decision | Why |
|---|---|---|
| `disk-guard.sh`, `disk-triage.py`, `disk-census.py` | stay | they watch the whole internal disk and delete nothing |
| `disk-pressure-clean.py` | stays | leftover Go work folders in the temporary folder (26.6 GB since 20 December) and Docker's build cache are not dev-cache's |
| `go-cache-trim.py` | stays for now | it works, it matters only while the disk is away, and low space triggers it |
| `docker-builder-prune` timer | retire | 2.3 GB in 25 days; the low-space cleaner does the same |
| `worktree-cleanup` skill | stays, by hand | it owns worktrees; its idle pass skips a `.build` that is a link and a `target` whose Cargo build folder is elsewhere, so it does not clean dev-cache's folders |

Docker, the Trash, swap, worktrees and VM images are never cleaned by dev-cache. Disk Guard, planned for Agent Watch and not built, should show dev-cache's result rather than clean these folders itself.

## Moving over

Each cache has one cleaner on each disk from the first day, so nothing needs handing over: no script touches Cargo or SwiftPM folders, and dev-cache does not touch Go's. No script starts `dev-cache`: whether macOS would then ask about python or about dev-cache was not tested.

If the Go script moves in later: stop its timer, remove its step from `disk-pressure-clean.py`, wait for a running pass to end, then turn the new rule on.

## Steps

1. After the two open branches that change eject and recovery are merged: `prune` with the ages and the choice of disk above, the per-folder tests for Cargo, the lock per removal and the size label. Tests with a real Cargo build, a running test program, an eject and a disk pulled during a pass.
2. `--all` for both disks, with the question, the check for use and the exception for VMs. The owner then runs `prune --dry-run` and `prune` by hand.
3. `prune --auto on|off`, the daily child, the `status` line, notifications. A run in the test VM, where launchd is real. Record the changed decision in `DESIGN.md`.
4. Only if the external disk really gets low: a Go trim at 48 h, in small batches.

## Not to build

A general disk cleaner or free-space daemon; a second LaunchAgent; size budgets or a rules file; automatic `prune --all`; cleaning of `go-mod`, `huggingface`, `uv` or `tart`; a Go trimmer for the volume now; telling deleted Cargo workspaces apart (only 37 of 95 folders name their workspace, and 7 of those, 8.8 GB, are gone).

## The two advisers

Both got the same text and did not see each other's answer: `gpt-6.3-astra` on `codex-primary` and Fable on `claude-primary`, both at effort high, read-only. The owner chose the subscriptions; the coordinating session suggested the models and the effort. The table sides with Fable on the service, although Fable had not read `switch.rs`, `eject.rs` or the two open branches and `gpt-6.3-astra` had. The check for an unnoticed reattachment comes from the latter; both asked for giving way to an eject.

**Both said:** extend `prune`; use the existing LaunchAgent; keep whole-disk scripts outside; retire the Docker timer; never clean modules, models or VMs automatically; the 14-day Go rule is pointless; today's incident was not caused by these caches.

| Question | `gpt-6.3-astra` | Fable | Taken |
|---|---|---|---|
| What to automate first | Go, when under 200 GiB is free, at 72 h; Cargo by hand at 5 days | Cargo and SwiftPM at 7 days; Go never | Fable: Go already has a limit, Cargo has none |
| `go-cache-trim.py` | move in, then retire | stays | Fable for now: a rewrite frees nothing more |
| Where it runs | batches of 2-3 s inside the agent run | a daily child process | Fable: the lock stays free |
| Builds | wait for Go builds to end; Cargo by hand until exclusion is proven | each folder's own lock | each folder for Cargo, but the lock alone is not enough, and it does not work for SwiftPM: both tested |
| Local Cargo folders | by hand at 5 days | 2 days | 1 day: neither was told how much `prune --local` had freed |

Fable's strongest argument against the plan: it frees 0.6 GB today on a half-empty disk and adds a process that touches the volume. Step 1 alone is the smaller alternative; it relies on someone remembering to run it.

## Not checked

- Rebuild time, and how often a project comes back after 7 days: the disk is 8 days old.
- Cargo's lock with other versions, profiles and target platforms; the test covered `debug` only. Doc tests and long-lived programs started by a test were not tried.
- How often a project is tested but not compiled for days: such use does not count as a build, so its folder can go and costs one rebuild.
- That the daily child gets the agent's access to the volume, and outlives the run. Both are expected from how existing children behave; step 3 tests them.
- The growth figures are projections from 8 days that include moving in.

## Decisions of the owner

1. Automatic cleaning of Cargo and SwiftPM folders, 7 days on the external disk and 1 day locally: **yes** (2026-12-27). It replaces the decision of 2026-12-19 that `prune` runs only by hand.
2. The same commands for both disks, stale or everything: **yes** (2026-12-27). Whether stale tart VMs should go too was asked afterwards and is open: nothing on this Mac records which VM is a base image, and tart's own `tart prune --entries vms --older-than` makes no exception for one. Until then `--all` leaves VMs alone.
3. Leave `go-cache-trim.py` outside dev-cache for now. Open; recommended: yes.
4. Retire the daily Docker timer. Open; recommended: yes. It is outside dev-cache and can wait.
