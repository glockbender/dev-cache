#!/usr/bin/env bash
# Full-path scenarios from DESIGN.md, run inside a disposable macOS VM by
# scripts/vm-test.sh. Uses the real user session: LaunchAgent, disk events, launchctl setenv, ~/.zshenv, go env -w. Never run it on a host.
set -uo pipefail

shared="/Volumes/My Shared Files"
label=io.github.glockbender.dev-cache

# tart exec may run as root; the scenarios need the logged-in user's session.
if [[ $(id -u) == 0 ]]; then
    # Without the Command Line Tools, /usr/bin/git only offers to install
    # them, for the LaunchAgent too. Pointed at the host's, shared
    # read-only, it runs the builtins dev-cache uses (worktree list,
    # rev-parse).
    if ! xcode-select -p >/dev/null 2>&1 && [[ -x "$shared/clt/usr/bin/git" ]]; then
        xcode-select --switch "$shared/clt"
    fi
    user=$(stat -f %Su /dev/console)
    exec launchctl asuser "$(id -u "$user")" sudo -u "$user" -H /bin/bash "$0" "$@"
fi
if [[ ! -d "$shared/dc" ]] || [[ $(sysctl -n kern.hv_vmm_present 2>/dev/null) != 1 ]]; then
    echo "refusing to run outside the test VM" >&2
    exit 2
fi

work="$HOME/vmtest"
mkdir -p "$work/bin"
cp "$shared/dc/dev-cache" "$work/bin/dev-cache"
# A path without spaces for the shared Go toolchain; no cgo, so no C compiler.
ln -sfn "$shared/go" "$work/go"
ln -sfn "$shared/rust" "$work/rust"
export PATH="$work/bin:$work/go/bin:$work/rust/bin:/usr/bin:/bin:/usr/sbin:/sbin"
export GOTOOLCHAIN=local GOFLAGS=-modcacherw CGO_ENABLED=0
log_file="$HOME/Library/Logs/dev-cache.log"
state_dir="$HOME/Library/Application Support/dev-cache"
# Recoveries made: the line each logs. The agent's closing line repeats it,
# later, after the link is back, so it is not counted.
recoveries() { grep -c '] recovery: deleted' "$log_file" 2>/dev/null || true; }
dc() { dev-cache "$@"; }
# Files for the case of a failure: note, output, kept, moment, sample.
# shellcheck source=tests/vm/evidence.sh
. "$shared/dc/evidence.sh"
sample &
sampler=$!
trap 'kill "$sampler" 2>/dev/null' EXIT

passed=() failed=()
pass() {
    passed+=("$1")
    echo "PASS $1"
    note "PASS $1"
}
fail() {
    failed+=("$1: $2")
    echo "FAIL $1: $2"
    moment "$1" "$2"
}
# The VM goes with its log: whether a slow host held a probe up, and what
# dev-cache made of it.
summary() {
    unit_ends
    echo
    echo "looks at a silent volume and tools that ran out of time (none is best):"
    grep -E 'has not answered|did not answer|answered after all|stopped answering|does not answer|did not end within' "$log_file" || echo "  none"
    echo
    echo "${#passed[@]} passed, ${#failed[@]} failed"
    # macOS bash 3.2 treats an empty array as unset under set -u.
    for f in ${failed[@]+"${failed[@]}"}; do echo "  FAIL $f"; done
    partial && echo "only a part ran:$only"
    ((${#failed[@]} == 0))
}
# The scenarios asked for by number (all without any), between spaces.
only=" $* "
# 5e looks for a file that 5b wrote and waited for to grow old.
[[ $only != *" 5e "* ]] || only+="5b "
partial() { [[ $only != "  " ]]; }
unit="" unit_from=0
unit_ends() {
    [[ -z $unit ]] || echo "scenario $unit took $((SECONDS - unit_from))s"
    unit=""
}
# want <number>: whether that scenario is to run. Each begins with the disk in
# use, as the one before it leaves it; for a chosen one this sees to it.
want() {
    unit_ends
    partial && [[ $only != *" $1 "* ]] && return 1
    unit=$1 unit_from=$SECONDS
    note "scenario $1 begins"
    if partial && ! link_is "$external"; then
        attach "$work/main"
        wait_for 300 link_is "$external" >/dev/null || fail "before scenario $1" "link $(link)"
    fi
    return 0
}
link() { readlink "$HOME/dev-cache" 2>/dev/null || echo "(none)"; }
local_target="$HOME/.dev-cache-local"
external=/Volumes/devcache/dev-cache

# wait_for <seconds> <command...>: polls once a second; prints elapsed seconds.
wait_for() {
    local limit=$1 start=$SECONDS took
    shift
    note "waiting up to ${limit}s for: $*"
    while ((SECONDS - start < limit)); do
        if "$@"; then
            took=$((SECONDS - start))
            note "after ${took}s: $*"
            echo "$took"
            return 0
        fi
        sleep 1
    done
    note "in vain for ${limit}s: $*; link $(link); $(busiest 5)"
    return 1
}
link_is() { [[ $(link) == "$1" ]]; }
events_file="$HOME/Library/Application Support/dev-cache/events.json"
# event_kinds: the kinds the event file records, oldest first.
event_kinds() {
    local i=0 k out=()
    while k=$(plutil -extract "events.$i.kind" raw -o - "$events_file" 2>/dev/null); do
        out+=("$k")
        i=$((i + 1))
    done
    echo "${out[*]}"
}
event_field() { plutil -extract "$1" raw -o - "$events_file" 2>/dev/null; }
last_event() { # last_event <field>: that field of the latest event
    local n
    n=$(event_kinds | wc -w)
    event_field "events.$((n - 1)).$1"
}

image() { # image <file> : a fresh 4 GB APFS image named devcache
    rm -f "$1.sparseimage"
    hdiutil create -quiet -size 4g -fs APFS -type SPARSE -volname devcache "$1" >/dev/null
}
# attach <image>: sets $dev to the image's whole-disk device. Detaching by
# device also works after `dev-cache eject`, which only unmounts the volume.
dev=""
attach() {
    local out
    out=$(hdiutil attach -nobrowse "$1.sparseimage") || return 1
    dev=$(head -1 <<<"$out" | awk '{print $1}')
}
detach() {
    [[ -n $dev ]] && hdiutil detach "$@" "$dev" >>"$(output detach)" 2>&1
    dev=""
}

snapshot() {
    local f
    f=$(go env GOENV)
    # A missing env file and an empty one both mean "nothing set".
    echo "go env file:"; grep -v '^[[:space:]]*$' "$f" 2>/dev/null || echo "(none)"
    echo "zshenv:"; if [[ -e $HOME/.zshenv ]]; then shasum "$HOME/.zshenv"; else echo "(none)"; fi
    for v in TART_HOME HF_HUB_CACHE UV_CACHE_DIR CARGO_BUILD_BUILD_DIR; do echo "$v=$(launchctl getenv "$v")"; done
    echo "agents:"; ls "$HOME/Library/LaunchAgents" 2>/dev/null
    launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1 && echo loaded || echo not-loaded
    echo "link: $(link)"
}

reset() {
    kept uninstall dc uninstall --yes
    detach -force
    image "$work/main"
    attach "$work/main"
}

mkdir -p "$work/hello" "$work/sleeper" "$work/rs/a/src" "$work/rs/b/src"
# A Cargo workspace of two library crates (no linker needed). Crate a takes
# several seconds to build; crate b checks a's VALUE at compile time, so b
# fails to build against a stale a.
printf '[workspace]\nmembers = ["a", "b"]\nresolver = "2"\n' >"$work/rs/Cargo.toml"
printf '[package]\nname = "a"\nversion = "0.1.0"\nedition = "2021"\n' >"$work/rs/a/Cargo.toml"
printf '[package]\nname = "b"\nversion = "0.1.0"\nedition = "2021"\n\n[dependencies]\na = { path = "../a" }\n' >"$work/rs/b/Cargo.toml"
# Every function depends on the value, so a new value recompiles all of a,
# even with rustc's incremental cache.
rs_value() {
    for i in $(seq 1 3000); do
        echo "pub fn f$i(x: u64) -> u64 { let v: Vec<u64> = (0..x).map(|j| j.wrapping_mul($i + $1)).collect(); v.iter().fold(0, |a, b| a ^ b) }"
    done >"$work/rs/a/src/gen.rs"
    printf 'mod gen;\npub use gen::*;\npub const VALUE: u32 = %s;\n' "$1" >"$work/rs/a/src/lib.rs"
    printf 'const _: () = assert!(a::VALUE == %s);\n' "$1" >"$work/rs/b/src/lib.rs"
}
rs_value 1
zcargo() { (cd "$work/rs" && zsh -c 'cargo build -q'); }
printf 'module example.com/hello\n\ngo 1.21\n' >"$work/hello/go.mod"
printf 'package main\n\nfunc main() {}\n' >"$work/hello/main.go"
printf 'module example.com/sleeper\n\ngo 1.21\n' >"$work/sleeper/go.mod"
# Sleeps for the seconds its argument gives, 40 by default, or until the stop
# file appears.
cat >"$work/sleeper/main.go" <<EOF
package main

import (
	"os"
	"strconv"
	"time"
)

func main() {
	n := 40
	if len(os.Args) > 1 {
		n, _ = strconv.Atoi(os.Args[1])
	}
	for i := 0; i < n*10; i++ {
		if _, err := os.Stat("$work/stop-sleeper"); err == nil {
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
}
EOF
# A test that says it runs, then waits for the stop file.
mkdir -p "$work/waits"
printf 'module example.com/waits\n\ngo 1.21\n' >"$work/waits/go.mod"
cat >"$work/waits/waits_test.go" <<EOF
package waits

import (
	"os"
	"testing"
	"time"
)

func TestWaits(t *testing.T) {
	if err := os.WriteFile("$work/test-runs", nil, 0o600); err != nil {
		t.Fatal(err)
	}
	for i := 0; i < 3000; i++ {
		if _, err := os.Stat("$work/stop-test"); err == nil {
			return
		}
		time.Sleep(100 * time.Millisecond)
	}
	t.Fatal("never stopped")
}
EOF
# Linking a real binary needs a C linker the VM lacks, so a copy of sleep
# named cargo stands in for a long Cargo build.
mkdir -p "$work/fake"
cp /bin/sleep "$work/fake/cargo"

# What several scenarios use. One that is skipped must leave nothing out for
# another, so a function or file used by two belongs here.
hook_in='{"session_id": "vm-hook", "hook_event_name": "PostToolUseFailure", "cwd": "/tmp"}'
# Agent Watch's state file.
aw_file="$HOME/Library/Application Support/dev-cache/agentwatch-state.json"
aw() { plutil -extract "$1" raw -o - "$aw_file" 2>/dev/null; }
aw_run() { dc adapter run "$@" --json --contract 1; }
deferred() { [[ $(event_field situation) == deferred* ]]; }
rs_gate="$work/rs-gate"
rm -rf "$rs_gate" && mkdir -p "$rs_gate"
cat >"$work/rs-hold" <<EOF
#!/bin/bash
# Holds the compile of crate a for up to two minutes, until released.
prev=
for a; do
    if [[ \$prev == --crate-name && \$a == a ]]; then
        touch "$rs_gate/reached"
        for _ in \$(seq 1 1200); do [[ -e "$rs_gate/release" ]] && break; sleep 0.1; done
        kill -0 "\$PPID" 2>/dev/null || exit 130
    fi
    prev=\$a
done
exec "\$@"
EOF
chmod +x "$work/rs-hold"
# The Cargo build, held at crate a. Clear the gate before starting it, in
# the foreground, so that no wait finds the last build's files.
zcargo_held() { (cd "$work/rs" && RUSTC_WRAPPER="$work/rs-hold" zsh -c 'cargo build -q'); }
# Compiling, go may fail when the link moves; only its running program is
# sure to go on.
start_sleeper() { # start_sleeper <scenario>: sets $go_job once its program runs
    (cd "$work/sleeper" && exec go run . 300) >"$work/gorun.log" 2>&1 &
    go_job=$!
    sleeper_runs_or_go_ended() { pgrep -x sleeper >/dev/null || ! kill -0 "$go_job" 2>/dev/null; }
    wait_for 300 sleeper_runs_or_go_ended >/dev/null
    pgrep -x sleeper >/dev/null ||
        fail "$1" "go run did not start its program, so what follows about go says nothing: $(cat "$work/gorun.log")"
}
# rollback <label>: uninstall, then compare with the state before any test.
# A leftover here is recorded as "previous" by the next init, so check every
# uninstall, not only the last one.
rollback() {
    local out code after
    out=$(dc uninstall --yes 2>&1)
    code=$?
    after=$(snapshot)
    if ((code == 0)) && [[ $before == "$after" && ! -e $aw_file ]]; then
        pass "rollback $1"
    else
        fail "rollback $1" "uninstall exit $code: $out
$(diff <(echo "$before") <(echo "$after"))
Agent Watch's state file: $(ls "$aw_file" 2>&1)
log:
$(tail -15 "$log_file")"
    fi
}

before=$(snapshot)

# 1. Clean first run: init on an attached volume, real session effects. Init
#    starts the LaunchAgent and waits for its first access to the volume.
reset
if dc init --enable go-build,go-mod,cargo-build,tart --yes >"$work/init.log" 2>&1 &&
    grep -q 'the LaunchAgent reached /Volumes/devcache' "$work/init.log" &&
    link_is "$external" &&
    [[ $(go env GOCACHE) == "$HOME/dev-cache/go-build" ]] &&
    [[ $(launchctl getenv TART_HOME) == "$HOME/dev-cache/tart" ]] &&
    [[ $(zsh -c 'echo $TART_HOME') == "$HOME/dev-cache/tart" ]] &&
    launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1 &&
    (cd "$work/hello" && go build -o /dev/null .); then
    pass "clean first run"
else
    fail "clean first run" "$(cat "$work/init.log"; snapshot)"
fi
# 1b. An update from a dev-cache whose LaunchAgent ran at the lowest
#     priority: doctor names the old property list, and --fix renews it.
#     launchd calls a job of ProcessType Standard a daemon.
agent_list="$HOME/Library/LaunchAgents/$label.plist"
spawn_type() { launchctl print "gui/$(id -u)/$label" 2>/dev/null | awk '/spawn type/ {print $4}'; }
fresh=$(spawn_type)
launchctl bootout "gui/$(id -u)/$label" 2>/dev/null
plutil -replace ProcessType -string Background "$agent_list"
wait_for 30 launchctl bootstrap "gui/$(id -u)" "$agent_list" >/dev/null 2>&1
old=$(spawn_type)
dc doctor >"$work/doctor-old.log" 2>&1
dc doctor --fix >"$work/doctor-fix.log" 2>&1
if [[ $fresh == daemon && $old == background && $(spawn_type) == daemon ]] &&
    grep -q 'an older one wrote it' "$work/doctor-old.log"; then
    pass "doctor --fix renews an older LaunchAgent list"
else
    fail "renew the LaunchAgent list" "fresh $fresh, old $old, now $(spawn_type): $(cat "$work/doctor-old.log" "$work/doctor-fix.log")"
fi
# Init's own notification is posted from this shell; from here on only the
# LaunchAgent posts them.
sleep 2
started=$(date '+%Y-%m-%d %H:%M:%S')

plist="$HOME/Library/LaunchAgents/$label.plist"
agent_gone() { ! launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; }
agent_out() {
    launchctl bootout "gui/$(id -u)/$label" 2>/dev/null
    wait_for 15 agent_gone >/dev/null || fail "$1" "the LaunchAgent could not be booted out"
}
agent_in() { # bootstrap can fail for a moment right after a bootout
    for _ in $(seq 1 10); do
        launchctl bootstrap "gui/$(id -u)" "$plist" 2>/dev/null && return 0
        sleep 1
    done
    fail "$1" "the LaunchAgent could not be loaded again"
}

# The body of each `if want` is not indented: they are the script's chapters.
# Without 2, which grants access, those that act for Agent Watch lack it.
if partial && [[ $only != *" 2 "* ]]; then
    dc adapter grant-access --json --contract 1 >"$work/grant.jsonl" 2>&1 || fail "grant-access" "$(cat "$work/grant.jsonl")"
fi

if want 2; then
# 2. Disk events fire on unmount and on mount. The timer is 60 s, so a
#    flip within 15 s can only come from disk events. The mount is timed after
#    a clean eject, so no recovery runs before the flip.
detach
if t=$(wait_for 90 link_is "$local_target"); then
    if ((t <= 15)); then pass "agent flips on unmount (${t}s)"; else fail "disk events on unmount" "only after ${t}s (timer)"; fi
else
    fail "agent flips on unmount" "link still $(link)"
fi
# 2b. Reattach with the dirty flag set: recovery runs before the flip.
seen=$(recoveries)
attach "$work/main"
if wait_for 150 link_is "$external" >/dev/null && (($(recoveries) > seen)); then
    pass "reattach with the dirty flag runs recovery"
else
    fail "reattach with the dirty flag" "link $(link); $(tail -3 "$log_file")"
fi
# 2c. Each change is recorded in the event file and shown once, as one
#     notification per run; Notification Center files osascript's
#     notifications under Script Editor.
# The events are written just after the link flips.
kinds_are() { [[ $(event_kinds) == "$1" ]]; }
wait_for 30 kinds_are "attached detached recovered attached" >/dev/null
kinds=$(event_kinds)
dc status --json >"$work/status.json" 2>&1
detach_kind=$(plutil -extract last_unclean_detach.kind raw -o - "$work/status.json" 2>/dev/null)
shown=$(log show --start "$started" --style compact --predicate '(process == "usernoted" OR process == "NotificationCenter") AND eventMessage CONTAINS "com.apple.ScriptEditor2"' 2>/dev/null | grep -c 'ScriptEditor2' || true)
if [[ $kinds == "attached detached recovered attached" ]] &&
    (($(event_field notified) == $(event_field next_id) - 1)) &&
    [[ $detach_kind == detached ]] &&
    ! grep -q 'could not show a notification' "$log_file" &&
    ((shown > 0)); then
    pass "changes recorded and shown as notifications ($shown Notification Center log lines)"
else
    fail "events and notifications" "kinds: $kinds; notified $(event_field notified) of next $(event_field next_id); status detach: $detach_kind; shown: $shown; $(grep -E 'notification|deferred' "$log_file" | tail -4)"
fi
# 2c'. The agent hook tells a session of that detach without eject once, as
#      one JSON line, within its 5 s, and says nothing the next time.
t0=$(date +%s)
said=$(printf '%s' "$hook_in" | dc hook 2>&1; echo "exit $?")
again=$(printf '%s' "$hook_in" | dc hook 2>&1; echo "exit $?")
took=$(($(date +%s) - t0))
if [[ $said == '{"hookSpecificOutput":{"hookEventName":"PostToolUseFailure","additionalContext":"dev-cache: the cache disk \"devcache\" was detached without eject; dev-cache noticed it at '*'fix nothing."}}'$'\n''exit 0' ]] &&
    [[ $again == "exit 0" ]] && ((took <= 5)); then
    pass "agent hook tells the detach once (${took}s)"
else
    fail "agent hook" "first: $said; again: $again; took ${took}s"
fi
# 2d. The LaunchAgent's runs leave Agent Watch's state file, which tells the
#     detach and its recovery; `adapter describe` answers at once and finds
#     Go by its file. A run may be writing its start: wait for its end.
aw_ran() { [[ $(aw service.last_run.exit) == 0 ]]; }
wait_for 10 aw_ran >/dev/null
# This guest's go is the host's, behind a link into /Volumes: describe
# leaves it out without looking there. A go outside it is found.
found_go() { grep -o '"program":"go","found":[^,}]*' | sed 's/.*"found"://; s/"//g'; }
mkdir -p "$work/found"
printf '#!/bin/sh\n' >"$work/found/go"
chmod +x "$work/found/go"
t0=$(date +%s)
dc adapter describe --json --contract 1 >"$work/describe.jsonl" 2>&1
took=$(($(date +%s) - t0))
go_found=$(head -1 "$work/describe.jsonl" | found_go)
go_outside=$(PATH="$work/found:$PATH" dc adapter describe --json --contract 1 | head -1 | found_go)
if [[ $(aw status.line) == "Caches: devcache" ]] &&
    [[ $(aw service.state) == enabled ]] && aw_ran &&
    [[ -n $(aw unclean_detach.noticed_at) && -n $(aw unclean_detach.recovered_at) ]] &&
    ((took <= 5)) && [[ $go_found == null && $go_outside == "$work/found/go" ]] &&
    dc adapter status --json --contract 1 | grep -q 'Caches: devcache'; then
    pass "Agent Watch's state file and adapter describe (${took}s)"
else
    fail "Agent Watch's state file" "$(cat "$aw_file" "$work/describe.jsonl" 2>&1 | head -60); took ${took}s; go $(command -v go); found $go_found, outside $go_outside"
fi
# 2e. grant-access touches the volume only through a one-off launchd job
#     running this binary, then removes the job and its files. This VM
#     raises no question, so access is granted at once.
probe_job="gui/$(id -u)/$label.access-probe"
dc adapter grant-access --json --contract 1 >"$work/grant.jsonl" 2>&1
grant_code=$?
# The job's property list and result go; its lock (access-probe.lock) stays.
probe_left=$(compgen -G "$state_dir/access-probe[.-]*" | grep -v '/access-probe\.lock$')
if ((grant_code == 0)) && grep -q '"outcome":"done"' "$work/grant.jsonl" &&
    ! launchctl print "$probe_job" >/dev/null 2>&1 && [[ -z $probe_left ]] &&
    [[ $(aw access.state) == granted ]] &&
    [[ $(plutil -extract state raw -o - "$state_dir/access.json" 2>/dev/null) == granted ]] &&
    [[ $(plutil -extract requirement raw -o - "$state_dir/access.json" 2>/dev/null) == 'cdhash H"'* ]]; then
    pass "grant-access through a one-off launchd job"
else
    fail "grant-access" "exit $grant_code: $(cat "$work/grant.jsonl"); left: $probe_left; job: $(launchctl print "$probe_job" 2>&1 | head -2); state file: $(aw access.state); record: $(cat "$state_dir/access.json" 2>&1)"
fi
kept eject dc eject
detach
# Without the disk the job finds nothing: no answer to record.
dc adapter grant-access --json --contract 1 >"$work/grant-none.jsonl" 2>&1
grant_code=$?
if ((grant_code == 1)) && grep -q '"code":"no_volume"' "$work/grant-none.jsonl" &&
    ! launchctl print "$probe_job" >/dev/null 2>&1; then
    pass "grant-access without the disk"
else
    fail "grant-access without the disk" "exit $grant_code: $(cat "$work/grant-none.jsonl")"
fi
attach "$work/main"
if t=$(wait_for 90 link_is "$external"); then
    if ((t <= 15)); then pass "agent flips on mount (${t}s)"; else fail "disk events on mount" "only after ${t}s (timer)"; fi
else
    fail "agent flips on mount" "link still $(link)"
fi
fi

if want 2f; then
# 2f. The agent sets its output log aside once it is past its cap, keeping
#     its last lines, and the next child begins a new one; on a disk where nothing
#     changes, neither log then grows.
agent_log="$HOME/Library/Logs/dev-cache.agent.log"
# Put there whole: a run while it grew would cut it before its last lines.
{
    cat "$agent_log"
    head -c 3000000 /dev/zero | tr '\0' x | fold -w 99
    printf '\nthe last line before the cap\n'
} >"$work/large.log"
mv "$work/large.log" "$agent_log"
if wait_for 90 test -e "$agent_log.1" >/dev/null && wait_for 90 test -e "$agent_log" >/dev/null &&
    grep -q 'the last line before the cap' "$agent_log.1" &&
    (($(stat -f %z "$agent_log.1") < 1100000 && $(stat -f %z "$agent_log") < 10000)); then
    pass "a large agent log is set aside, and the next run opens a new one"
else
    fail "log set aside" "$(ls -l "$agent_log"* 2>&1)"
fi
sleep 5
lines() { cat "$agent_log" "$log_file" | wc -l; }
before_lines=$(lines)
last=$(aw service.last_run.started_at)
count=0
for _ in $(seq 1 150); do
    date >"$external/go-build/write-$RANDOM" || { fail "quiet runs" "write failed"; break; }
    current=$(aw service.last_run.started_at)
    if [[ -n $current && $last != "$current" ]]; then
        last=$current
        ((count+=1))
    fi
    sleep 1
done
if (($(lines) == before_lines && count >= 2 && count <= 3)); then
    pass "$count quiet runs despite writes every second"
else
    fail "quiet runs" "$before_lines lines, now $(lines); $count runs: $(tail -4 "$agent_log" "$log_file")"
fi
fi

if want 2g; then
# Kill each resident process just before a forced detach. Both must return,
# including the initial check even when nobody heard the detach.
listener_pid() { launchctl print "gui/$(id -u)/$label" | awk '$1 == "pid" {print $3; exit}'; }
source_pid() { pgrep -P "$(listener_pid)" -x diskutil; }
for who in source listener; do
    sleep 12
    old_source=$(source_pid)
    victim=$old_source
    if [[ $who == listener ]]; then victim=$(listener_pid); fi
    if [[ ! $victim =~ ^[1-9][0-9]*$ ]] || ! kill -9 "$victim"; then
        fail "kill $who" "pid: $victim"
        break
    fi
    detach -force
    if t=$(wait_for 15 link_is "$local_target") && wait_for 10 source_pid >/dev/null &&
        [[ $(source_pid) != "$old_source" ]] && ! kill -0 "$old_source" 2>/dev/null; then
        pass "after losing $who the link moves in ${t}s and the source is replaced"
    else
        fail "restart $who" "link $(link); source $old_source -> $(source_pid)"
    fi
    attach "$work/main"
    wait_for 180 link_is "$external" >/dev/null || fail "attach after losing $who" "link $(link)"
done
old_listener=$(listener_pid)
cp "$shared/dc/dev-cache" "$work/bin/replacement"
mv "$work/bin/replacement" "$work/bin/dev-cache"
replaced() { local now; now=$(listener_pid); [[ -n $now && $now != "$old_listener" ]]; }
if wait_for 30 replaced >/dev/null; then
    pass "replacing the program restarts the listener"
else
    fail "replacing the program" "listener is still $old_listener"
fi
fi

if want 2h; then
# Freeze the whole check, including its watchdog, after it took the command lock.
listener=$(launchctl print "gui/$(id -u)/$label" | awk '$1 == "pid" {print $3; exit}')
if result=$(perl -MTime::HiRes=clock_gettime,CLOCK_MONOTONIC,sleep,lstat -MJSON::PP - "$listener" "$dev" "$local_target" "$external" <<'PERL'
use strict;
use Fcntl qw(:flock);
use POSIX qw(WNOHANG);
sub now { clock_gettime(CLOCK_MONOTONIC) }
use warnings;
my ($parent, $disk, $local, $external) = @ARGV;
my $link = "$ENV{HOME}/dev-cache";
my $holder = "$ENV{HOME}/.dev-cache.lock.holder";
my $stopped;
END { kill 'CONT', $stopped if $stopped }
sub until_true {
    my ($limit, $test) = @_;
    my $end = now() + $limit;
    do { return 1 if $test->(); sleep 0.01 } while now() < $end;
    return 0;
}
sub running_check {
    open my $f, '<', $holder or return;
    my $h = decode_json(<$f>);
    return $h->{command}[0] eq 'agent' ? $h->{pid} : undef;
}
my $request = "$ENV{HOME}/Library/Application Support/dev-cache/run-now";
open(my $f, '>', $request) or die $!;
close $f;
my $pid;
until_true(60, sub { $pid = running_check() }) or die "no active check";
my $ppid = qx(ps -p $pid -o ppid=);
die "not the listener's child" unless $parent && $ppid == $parent;
kill 'STOP', $pid or die $!;
$stopped = $pid;
open my $lock, '<', "$ENV{HOME}/.dev-cache.lock" or die $!;
sub frozen {
    return qx(ps -p $pid -o state=) =~ /T/ && (running_check() // 0) == $pid
        && !flock($lock, LOCK_EX | LOCK_NB) && $!{EWOULDBLOCK} && 1;
}
die "missed check" unless frozen() && readlink($link) eq $external;
my $start = now();
my $pull = fork // die $!;
if (!$pull) {
    undef $stopped;
    exec 'hdiutil', 'detach', '-quiet', '-force', $disk or die $!;
}
my ($seen, $done);
until_true(90, sub {
    $seen //= now() if readlink($link) eq $local;
    if (!$done && waitpid($pull, WNOHANG) == $pull) {
        die "detach failed" if $?;
        $done = now();
    }
    return $done && ($seen || now() - $done > 5);
}) or die "detach timed out";
die "still external 5s after detach; frozen=" . frozen() unless $seen;
die "check no longer stopped" unless frozen();
my $identity = join ':', (lstat $link)[1,9];
kill 'CONT', $pid or die $!;
undef $stopped;
until_true(60, sub { !kill 0, $pid }) or die "resumed check stuck";
sleep 2;
die "resumed check replaced the link" unless readlink($link) eq $local && join(':', (lstat $link)[1,9]) eq $identity;
printf "check %d stopped: link local at %.0f ms, detach returned at %.0f ms, unchanged after resume",
    $pid, 1000*($seen-$start), 1000*($done-$start);
PERL
); then
    pass "$result"
else
    fail "detach with a frozen check" "$result; link $(link)"
fi
if ! link_is "$external" || [[ ! -d $external ]]; then
    attach "$work/main"
    wait_for 180 link_is "$external" >/dev/null || fail "attach after a frozen check" "link $(link)"
fi
fi

if want 3; then
# 3. Volume appears while a build runs: the switch does not wait for Go, and
#    names the go command that ran across the move; it waits for Cargo. The
#    first `go run` caches the program in the local build cache, so the
#    second runs it from there, as on 2026-12-21: neither go nor that
#    program holds the switch. The detach was not an eject, so the recovery
#    runs first; it does not wait for Go either.
detach
wait_for 90 link_is "$local_target" >/dev/null
rm -f "$work/stop-sleeper"
(cd "$work/sleeper" && kept go-run-first go run . 0)
(cd "$work/sleeper" && exec go run . 150) >"$(output go-run)" 2>&1 &
sleeper=$!
wait_for 30 pgrep -x sleeper >/dev/null
mapped=$(lsof -n -P -w -c sleeper -a -d txt -F n 2>/dev/null | grep -c "^n$local_target/go-build/")
seen=$(recoveries)
attach "$work/main"
name="the switch does not wait for a Go build and names it"
crossed_go() { [[ $(event_field crossed.processes.0.name) == go ]]; }
if t=$(wait_for 120 link_is "$external") && kill -0 "$sleeper" 2>/dev/null; then
    # The agent writes its events just after the link moves.
    wait_for 30 crossed_go >/dev/null
    status=$(dc status 2>&1)
    if (($(recoveries) > seen)) && ((mapped > 0)) &&
        crossed_go && [[ $(last_event text) == *"rerun them: go ("* ]] &&
        [[ $status == *"moved onto the volume at "*"while these Go commands ran: go ("* ]]; then
        pass "$name (${t}s)"
    else
        fail "$name" "recoveries $(recoveries) (was $seen); mapped from the local cache: $mapped; crossed: $(event_field crossed.processes.0.name); events: $(event_kinds); last: $(last_event text); status: $status"
    fi
else
    fail "$name" "link $(link) after the attach, go $(kill -0 "$sleeper" 2>&1 && echo alive || echo ended)"
fi
touch "$work/stop-sleeper"
wait "$sleeper"
rm -f "$work/stop-sleeper"
# 3b. A Cargo build holds the switch until it ends.
detach
wait_for 90 link_is "$local_target" >/dev/null
"$work/fake/cargo" 300 &
fake_cargo=$!
sleep 1
attach "$work/main"
sleep 20
if link_is "$local_target"; then
    kill "$fake_cargo"
    wait "$fake_cargo" 2>/dev/null
    if t=$(wait_for 150 link_is "$external"); then pass "the switch waits for a Cargo build (${t}s after it ended)"; else fail "switch after a Cargo build" "link still $(link)"; fi
else
    fail "the switch waits for a Cargo build" "flipped while cargo ran: $(link)"
    kill "$fake_cargo"
    wait "$fake_cargo" 2>/dev/null
fi
fi

if want 3c; then
# 3c. go-tmp: a `go test` running while the link moves onto the volume ends
#     well, through the bridge to its work folder; one that runs from the
#     volume holds a plain eject. A missing folder comes back with the next
#     agent run. The tool is disabled again for the scenarios below.
# Go first compiles the test and what it imports. A move or an eject during
# that is another case, in which Go may fail, so nothing goes on before the
# test itself runs.
start_test() { # start_test <scenario>: sets $gotest; fails unless its test runs
    rm -f "$work/test-runs" "$work/stop-test"
    (cd "$work/waits" && exec go test -count=1 .) >"$work/gotest.log" 2>&1 &
    gotest=$!
    test_runs_or_go_ended() { [[ -e $work/test-runs ]] || ! kill -0 "$gotest" 2>/dev/null; }
    wait_for 300 test_runs_or_go_ended >/dev/null
    [[ -e $work/test-runs ]] && return 0
    local why="go test ended before its test ran"
    kill "$gotest" 2>/dev/null && why="the test did not start within 300s"
    wait "$gotest"
    # go dies at SIGTERM without its test, which could just have started.
    pkill -KILL -x waits.test
    fail "$1" "$why: $(cat "$work/gotest.log")"
    return 1
}
name="a go test runs on across the switch, in its bridged work folder"
if dc enable go-tmp >"$work/gotmp.log" 2>&1 && [[ $(go env GOTMPDIR) == "$HOME/dev-cache/go-tmp" ]]; then
    detach
    wait_for 90 link_is "$local_target" >/dev/null
    if start_test "$name"; then
        folder=$(basename "$(find "$local_target/go-tmp" -maxdepth 1 -name 'go-build*' | head -1)")
        attach "$work/main"
        t=$(wait_for 120 link_is "$external")
        bridge=$(readlink "$external/go-tmp/$folder")
        alive=$(kill -0 "$gotest" 2>/dev/null && echo yes)
        touch "$work/stop-test"
        wait "$gotest"
        code=$?
        if [[ -n $t && $alive == yes && $bridge == "$local_target/go-tmp/$folder" ]] && ((code == 0)); then
            pass "$name (${t}s)"
        else
            fail "$name" "link $(link), alive ${alive:-no}, bridge ${bridge:-none} for ${folder:-no folder}, exit $code: $(cat "$work/gotest.log")"
        fi
    else
        attach "$work/main"
    fi
    wait_for 150 link_is "$external" >/dev/null
    name="a go test run from the volume holds a plain eject"
    if ! link_is "$external"; then
        fail "$name" "the link is not on the volume: $(link)"
    elif start_test "$name"; then
        out=$(dc eject --timeout 2 2>&1)
        code=$?
        touch "$work/stop-test"
        wait "$gotest"
        test_code=$?
        if ((code == 1)) && [[ $out == *"waits.test"* ]] && link_is "$external" && ((test_code == 0)); then
            pass "$name"
        else
            fail "$name" "eject exit $code, test exit $test_code, link $(link): $out; $(cat "$work/gotest.log")"
        fi
    fi
    # The scenarios from here on need the disk, also after an eject that
    # should have been refused.
    if ! link_is "$external"; then
        detach
        attach "$work/main"
        wait_for 150 link_is "$external" >/dev/null
    fi
    name="the agent makes a missing go-tmp again"
    # A run under way may have looked at the local folder already, and make
    # only the other: the next run, within a minute, makes both.
    both_there() { [[ -d $external/go-tmp && -d $local_target/go-tmp ]]; }
    rm -rf "$external/go-tmp" "$local_target/go-tmp"
    if wait_for 150 both_there >/dev/null; then
        pass "$name"
    else
        fail "$name" "link $(link): $(ls -d "$external/go-tmp" "$local_target/go-tmp" 2>&1)"
    fi
    if ! dc disable go-tmp >"$work/gotmp.log" 2>&1 || [[ $(go env GOTMPDIR) == "$HOME/dev-cache/go-tmp" ]]; then
        fail "disable go-tmp" "GOTMPDIR $(go env GOTMPDIR): $(cat "$work/gotmp.log")"
    fi
    rm -f "$work/test-runs" "$work/stop-test"
else
    fail "enable go-tmp" "$(cat "$work/gotmp.log")"
fi
fi

if want 4; then
# 4. Forced detach during a Go build, then recovery on reattach. The detach
#    has to hit go while it compiles and writes its cache on the volume, and
#    a fixed delay does not ensure that. For about its first second go loads
#    packages, reading its module index from the cache, and a detach then
#    stops it before it compiles anything. Once it compiles, it ignores
#    failed cache writes and writes to the local cache after the link moves,
#    so its exit status tells nothing. A -toolexec wrapper therefore holds
#    the compile of net/http, which comes after many packages went to the
#    cache, until the disk is gone: the build cannot end before the detach.
gate="$work/gate"
rm -rf "$gate" && mkdir -p "$gate"
cat >"$work/hold" <<EOF
#!/bin/bash
# Holds the compile of net/http for up to two minutes, until released.
prev=
for a; do
    if [[ \$prev == -p && \$a == net/http ]]; then
        touch "$gate/reached"
        for _ in \$(seq 1 1200); do [[ -e "$gate/release" ]] && break; sleep 0.1; done
    fi
    prev=\$a
done
exec "\$@"
EOF
chmod +x "$work/hold"
touch "$gate/start"
(cd "$work/hello" && go build -a -toolexec "$work/hold" -o /dev/null std >"$work/build.log" 2>&1) &
builder=$!
held=no written=0
logged=$(wc -l <"$log_file")
held_or_ended() { [[ -e $gate/reached ]] || ! kill -0 "$builder" 2>/dev/null; }
took=$(wait_for 300 held_or_ended) || took="over 300"
if [[ -e $gate/reached ]]; then
    written=$(find "$external/go-build" -type f -newer "$gate/start" | wc -l)
    kill -0 "$builder" 2>/dev/null && held=yes
fi
detach -force
touch "$gate/release"
wait "$builder"
build_exit=$?
if [[ $held != yes ]] || ((written == 0)); then
    fail "forced detach during a build" "the build was not held compiling at the detach (held: $held; $((written)) cache files written on the volume; waited ${took}s; build exit $build_exit): $(tail -5 "$work/build.log"); $(tail -n +$((logged + 1)) "$log_file" | tail -5)"
    wait_for 90 link_is "$local_target" >/dev/null
    attach "$work/main"
    wait_for 150 link_is "$external" >/dev/null
elif wait_for 90 link_is "$local_target" >/dev/null && (cd "$work/hello" && go build -o /dev/null .); then
    seen=$(recoveries)
    attach "$work/main"
    if wait_for 150 link_is "$external" >/dev/null &&
        (($(recoveries) > seen)) &&
        left=$(find "$external/go-build" -type f -newer "$gate/start" | wc -l) && ((left == 0)) &&
        (cd "$work/hello" && kept go-build-std go build -a -o /dev/null std); then
        pass "forced detach during a build recovers (build held after ${took}s, exit $build_exit; $((written)) cache files written before the detach, all deleted)"
    else
        fail "recovery after forced detach during a build" "left ${left:-?}; $(tail -5 "$log_file")"
    fi
else
    fail "forced detach during a build" "link $(link)"
fi
fi

if want 4b; then
# 4b. Eject while the LaunchAgent's run recovers the volume, once in the disk
#     check of macOS and once while files are deleted: many, written right
#     before the pull, keep it busy. Each time the agent logs that it stopped
#     for the eject, the volume is unmounted and the recovery stays owed: the
#     attach after both deletes the rest. An eject that came too late for
#     the step proves nothing, and is tried again.
under_way() { # under_way <field>: of the recovery that runs
    plutil -extract "$1" raw -o - "$HOME/Library/Application Support/dev-cache/recovery.json" 2>/dev/null
}
step_is() { [[ $(under_way step) == "$1" ]]; } # step_is <step>: whether a recovery is at it
many="$external/go-build/vmtest"
files() { find "$many" -type f 2>/dev/null | wc -l; }
image_gone() {
    local images
    images=$(hdiutil info) && [[ $images != *"$work/main.sparseimage"* ]]
}
# away: the pull; 0 once the image is detached and the link left it, else
# $why says what did not happen. $dev stays set while the image is attached.
away() {
    local was=$dev
    for _ in 1 2 3; do
        dev=$was
        detach -force
        wait_for 10 image_gone >/dev/null && break
    done
    image_gone || { dev=$was why="the image did not detach"; return 1; }
    wait_for 90 link_is "$local_target" >/dev/null && return 0
    why="the link stayed on the volume after the detach"
    return 1
}
# fill: many new files on the volume, then the pull. A recovery keeps files
# older than ten minutes at the pull, and a loaded Mac can take longer than
# that for all of them: it gets as many as it makes in four.
fill() {
    why="the volume was not taken into use"
    link_is "$external" || attach "$work/main"
    wait_for 300 link_is "$external" >/dev/null || return 1
    why="the files were not made"
    mkdir -p "$many"
    perl -e 'my $end = time + 240;
        for (1 .. 100000) { last if time > $end; open(my $f, ">", "$ARGV[0]/$_") or die $! }' "$many" || return 1
    made=$(files)
    why="only $((made)) files were made in time"
    ((made >= 5000)) || return 1
    sync
    away
}
# at_step <step>: waits for it; for clean, for the first deletions. The process
# that is at it is then $checker. 1 when the recovery ended before, 2 when
# neither came in time.
checker=
at_step() {
    local first=
    checker=
    for _ in $(seq 1 1500); do
        if step_is "$1" && checker=$(under_way pid); then
            [[ $1 == check ]] && return 0
            [[ -z $first ]] && first=$(files)
            (($(files) < first)) && return 0
        fi
        link_is "$external" && return 1 # recovered already
        sleep 0.05
    done
    return 2
}
fresh() { tail -n +$((logged + 1)) "$log_file"; } # the log since $logged lines
# cut_for_eject: the recent files $checker deleted before it stopped for an
# eject, 0 if none; nothing when it did not stop for one. Only its lines count:
# it may have failed, and another run have stopped before it began a recovery.
cut_for_eject() {
    fresh | awk -v run="[$checker]" '
        $2 != run { next }
        $3 == "recovery:" && $4 == "deleted" && /before it ended early$/ { cut = $5 }
        $3 == "agent:" && /was stopped, because the disk is being ejected/ { last = cut + 0 }
        END { if (last != "") print last }'
}
stopped_for_eject() { [[ -n $(cut_for_eject) ]]; }
# recovered_files: the recent files deleted by the last fresh recovery that got to
# its end; nothing when none did.
recovered_files() { fresh | sed -n 's/.*\] recovery: deleted \([0-9]*\) recently written files.*Go modules$/\1/p' | tail -1; }
# late: 1, for an eject that came too late, if the recovery owed at the
# attach did run to its end; else 2, for a flag that was lost.
late() {
    [[ -n $(recovered_files) ]] && return 1
    saw="no recovery ran, though one was owed: $saw"
    return 2
}
# eject_at <step>, with a recovery owed: 0 when the eject stopped it at that
# step, 1 when it came too late, 2 when something is wrong. Says what it saw
# in $saw.
eject_at() {
    local out code cut
    logged=$(wc -l <"$log_file")
    attach "$work/main"
    at_step "$1"
    code=$?
    if ((code != 0)); then
        saw="step $1 not seen, link $(link): $(fresh | tail -5)"
        ((code == 1)) || return 2
        late
        return
    fi
    out=$(dc eject 2>&1)
    code=$?
    if ((code != 0)) || [[ -e /Volumes/devcache/.dev-cache-volume ]] || ! link_is "$local_target"; then
        saw="exit $code, link $(link): $out; $(fresh | tail -5)"
        return 2
    fi
    wait_for 20 stopped_for_eject >/dev/null
    cut=$(cut_for_eject)
    saw="$((${cut:-0})) files deleted before it stopped: $out; $(fresh | tail -5)"
    if [[ -z $cut ]]; then
        late
        return
    fi
    if [[ $1 == check ]]; then
        ((cut == 0)) && grep -q 'cannot stop this check halfway' <<<"$out"
    else
        ((cut > 0))
    fi
}
owed=no
for step in check clean; do
    for try in 1 2 3; do
        if [[ $owed == no ]] && ! fill; then
            fail "eject during a recovery, at its step $step" "not set up, $why: $(files) files, link $(link)"
            break 2
        fi
        eject_at "$step"
        code=$?
        owed=no
        stopped_for_eject && owed=yes
        if ! away; then
            fail "eject during a recovery, at its step $step" "$why, link $(link): $saw"
            break 2
        fi
        if ((code == 0)); then
            pass "eject during a recovery, at its step $step, stops it and unmounts the volume (try $try; ${saw%%:*})"
            break
        elif ((code == 2 || try == 3)); then
            fail "eject during a recovery, at its step $step" "try $try: $saw"
            break
        fi
    done
done
logged=$(wc -l <"$log_file")
image_gone && attach "$work/main"
if wait_for 300 link_is "$external" >/dev/null && [[ $owed == yes ]] && rest=$(recovered_files) &&
    ((${rest:-0} > 0 && $(files) == 0)) && (cd "$work/hello" && kept go-build-std go build -a -o /dev/null std); then
    pass "the attach after an eject during a recovery recovers the rest ($rest of $((made)) files)"
else
    fail "recovery after an eject during one" "owed: $owed, link $(link), $(files) of $((${made:-0})) files left, changed at $(find "$many" -type f -exec stat -f %c {} + 2>/dev/null | sort -n | sed -n '1p;$p' | paste -sd - -): $(fresh | tail -5)"
fi
if ! link_is "$external" || image_gone; then
    # The scenarios after this one would test the local folder.
    fail "the volume in use after the ejects" "the run ends here: link $(link)"
    summary
    exit 1
fi
fi

if want 5; then
# 5. Forced detach during module download, then recovery and go mod verify.
mkdir -p "$work/mods" && printf 'module example.com/mods\n\ngo 1.21\n' >"$work/mods/go.mod"
(cd "$work/mods" && GOFLAGS=-modcacherw kept go-mod-download go mod download golang.org/x/tools@v0.30.0) &
downloader=$!
sleep 2
detach -force
wait "$downloader"
cut=$?
wait_for 90 link_is "$local_target" >/dev/null
attach "$work/main"
if wait_for 150 link_is "$external" >/dev/null &&
    (cd "$work/mods" && kept go-get go get golang.org/x/tools@v0.30.0 && go mod verify); then
    # Exit 0 means the download finished before the detach: nothing was cut.
    pass "forced detach during module download recovers (download exit $cut)"
else
    fail "forced detach during module download" "link $(link)"
fi
fi

if want 5b; then
# 5b. Forced detach during a cargo rebuild over an older build. Recovery
#     must keep the old units and delete the recent ones, and Cargo must then
#     rebuild b against the new a, not link the stale one. Recovery judges a
#     file by its change time (ctime), which nothing can set back, so the
#     older build has to be older than the 10-minute window for real.
if ! out=$(zcargo 2>&1); then
    fail "cargo build before the detach" "$out"
fi
touch "$work/old-build"
# For scenario 5e: written now, so that it is older than the window by then.
mkdir -p "$external/go-build/ff" && printf old >"$external/go-build/ff/unnoticed-old"
older=$SECONDS
while ((SECONDS - older < 11 * 60)); do sleep 10; done
rs_value 2
kept cargo-build zcargo &
cargo_job=$!
# Detach while rustc compiles crate a; a fixed delay misses a fast rebuild.
for _ in $(seq 1 600); do
    pgrep -f 'rustc.*--crate-name a ' >/dev/null && break
    sleep 0.1
done
sleep 0.5
detach -force
wait "$cargo_job"
cargo_exit=$?
wait_for 90 link_is "$local_target" >/dev/null
seen=$(recoveries)
attach "$work/main"
if ((cargo_exit == 0)); then
    fail "forced detach during a cargo build" "the build finished before the detach; nothing was interrupted"
elif wait_for 150 link_is "$external" >/dev/null && (($(recoveries) > seen)) &&
    kept=$(find "$external/cargo-build" -type f ! -newercc "$work/old-build" | wc -l) && ((kept > 0)) &&
    left=$(find "$external/cargo-build" -type f -newercc "$work/old-build" | wc -l) && ((left == 0)) &&
    out=$(zcargo 2>&1) && ! [[ -d $work/rs/target/debug/deps ]]; then
    pass "forced detach during a cargo rebuild recovers (build exit $cargo_exit, $((kept)) old files kept, recent ones deleted)"
else
    fail "recovery after forced detach during a cargo build" "link $(link); kept ${kept:-?}; recent left ${left:-?}; ${out:-}; $(tail -3 "$log_file")"
fi
fi

if want 5c; then
# 5c. Eject waits for a running Cargo build and refuses when it outlasts the
#     timeout, leaving the link on the volume; after the build it ejects.
#     The rebuild takes about two seconds, and eject may first wait for the
#     lock while a LaunchAgent run holds it (one follows the recovery of 5b
#     by about ten seconds): the build could end before eject looks. A
#     RUSTC_WRAPPER therefore holds the compile of crate a until the
#     refusal is in. Released after cargo was stopped, it compiles nothing.
rs_value 3
kept cargo-build zcargo_held &
cargo_job=$!
reached=no
wait_for 120 test -e "$rs_gate/reached" >/dev/null && reached=yes
out=$(dc --json eject --timeout 0 2>&1)
code=$?
touch "$rs_gate/release"
wait "$cargo_job"
cargo_exit=$?
if ((code == 1)) && [[ $out == *'"outcome": "busy"'* ]] && link_is "$external" &&
    [[ -e /Volumes/devcache ]] && ((cargo_exit == 0)); then
    pass "eject refused while a Cargo build runs"
else
    fail "eject refused while a Cargo build runs" "code $code, build exit $cargo_exit, compile held $reached, link $(link): $out"
fi
if kept eject dc eject && ! [[ -e /Volumes/devcache ]] && link_is "$local_target"; then
    pass "eject after the Cargo build"
else
    fail "eject after the Cargo build" "link $(link)"
fi
detach
attach "$work/main"
wait_for 150 link_is "$external" >/dev/null
fi

if want 5d; then
# 5d. A Cargo build that starts in the local folder while eject waits for an
#     open file keeps the link there: eject is refused, the flag stays (the
#     volume was in use), and the LaunchAgent recovers the volume and moves
#     the link back after the build. The fake cargo stands in for a long
#     build.
(exec 3>"$external/go-build/held"; exec sleep 60) &
holder=$!
sleep 1
seen=$(recoveries)
dc --json eject --timeout 3 >"$work/eject.json" 2>&1 &
eject_job=$!
wait_for 10 link_is "$local_target" >/dev/null
"$work/fake/cargo" 30 &
fake_cargo=$!
wait "$eject_job"
code=$?
out=$(cat "$work/eject.json")
if ((code == 1)) && [[ $out == *'"outcome": "refused"'* && $out == *'"link": "local"'* ]] &&
    link_is "$local_target" && [[ -e /Volumes/devcache/.dev-cache-dirty ]]; then
    pass "eject keeps the link local while a Cargo build started there runs"
else
    fail "eject keeps the link local while a Cargo build started there runs" "code $code, link $(link): $out"
fi
kill "$holder" "$fake_cargo" 2>/dev/null
wait "$holder" "$fake_cargo" 2>/dev/null
if wait_for 90 link_is "$external" >/dev/null && (($(recoveries) > seen)); then
    pass "the LaunchAgent recovers the volume and moves the link back after the build"
else
    fail "link back after the build" "link $(link), recoveries $(recoveries) (was $seen)"
fi
fi

if want 5e; then
# 5e. A forced detach and attach that no agent run sees: the agent is booted
#     out meanwhile. Its first run once it is back finds the flag naming
#     another attachment of the disk and recovers before the link is used
#     further: a file written just before the detach goes, and so does one
#     written through the link after the attach; one written before scenario
#     5b's wait stays, and the flag names the new attachment, made between
#     the moments before and after the attach.
attachment() { sed -n 's/.*; attach \([^;]*\);.*/\1/p' /Volumes/devcache/.dev-cache-dirty 2>/dev/null; }
noticed() { grep -c 'was detached and attached again since' "$log_file" 2>/dev/null || true; }
# unnoticed_reattach <scenario> <file>: writes <file> on the volume, then
# detaches and attaches the disk with the agent booted out; sets $first,
# $attach_from and $attach_to (not $before: that holds the first snapshot).
unnoticed_reattach() {
    kept switch dc switch
    first=$(attachment)
    printf cut >"$2"
    sync # so that the forced detach cannot lose it
    agent_out "$1"
    detach -force
    sleep 2 # the device node's time has whole seconds
    attach_from=$(date +%s)
    attach "$work/main"
    attach_to=$(date +%s)
    if ! link_is "$external" || ! [[ -e $2 ]]; then
        fail "$1" "the volume did not come back as it was: link $(link)"
    fi
}
made_between() { # made_between <attachment>: its time within the attach
    local at=${1##*/}
    [[ $at =~ ^[0-9]+$ ]] && ((attach_from <= at && at <= attach_to))
}
cut=$external/go-build/ff/unnoticed-cut
since=$external/go-build/fe/unnoticed-since
seen=$(recoveries)
noticed_before=$(noticed)
unnoticed_reattach "unnoticed detach and attach" "$cut"
mkdir -p "$(dirname "$since")" && printf since >"$since"
agent_in "unnoticed detach and attach"
second=""
# verifyVolume unmounts the volume while it checks, so the file's absence
# alone proves nothing; wait for the recovery's line and the link instead.
recovered() { (($(recoveries) > seen)); }
if wait_for 90 recovered >/dev/null && wait_for 150 link_is "$external" >/dev/null &&
    ! [[ -e $cut || -e $since ]] &&
    (($(noticed) >= noticed_before + 1)) &&
    [[ -e $external/go-build/ff/unnoticed-old ]] &&
    second=$(attachment) && [[ -n $first && -n $second && $second != "$first" ]] &&
    made_between "$second"; then
    pass "a detach and attach no agent run saw is recovered (old file kept, recent ones deleted)"
else
    fail "unnoticed detach and attach" "link $(link); attachment ${first:-?} -> ${second:-?} (attached $attach_from..$attach_to, now $(date +%s)); noticed $(noticed) (was $noticed_before); old file $([[ -e $external/go-build/ff/unnoticed-old ]] && echo kept || echo gone); since file $([[ -e $since ]] && echo kept || echo gone); $(tail -5 "$log_file"); agent: $(launchctl print "gui/$(id -u)/$label" 2>&1 | grep -E '^\s(state|runs|last exit code|pid) ' | tr -s '\t\n' ' '); its output: $(tail -5 "$HOME/Library/Logs/dev-cache.agent.log" 2>&1)"
fi

# 5f. Without a detach a run only records the sighting.
seen=$(recoveries)
out=$(dc --json switch 2>&1)
if [[ $out == *'"outcome": "unchanged"'* && $out == *'"recovery": null'* &&
    $out == *'"reattached_unnoticed": false'* ]] && (($(recoveries) == seen)) &&
    [[ -n $second && $(attachment) == "$second" ]] && link_is "$external"; then
    pass "a run without a detach does not recover"
else
    fail "a run without a detach does not recover" "attachment $(attachment) (was ${second:-?}): $out"
fi

# 5g. A file held open on the volume during an unnoticed detach and attach
#     holds its recovery: the recovery could delete it while it is written.
#     The first switch moves the link local and waits, deleting nothing; the
#     next one after the holder ends recovers.
name="an open file on a volume attached again unnoticed holds the recovery"
cut=$external/go-build/ff/held-cut
held=$external/go-build/fd/held
seen=$(recoveries)
unnoticed_reattach "$name" "$cut"
mkdir -p "$(dirname "$held")"
(
    exec 9>"$held"
    printf partial >&9
    sleep 20
) &
holder=$!
sleep 1
out=$(dc --json switch 2>&1)
doctor=$(dc doctor 2>&1)
if [[ $out == *'"outcome": "deferred"'* && $out == *'"reattached_unnoticed": true'* &&
    $out == *'"recovery": null'* ]] && link_is "$local_target" &&
    [[ -e $cut && -e $held ]] && grep -q 'reattached ' /Volumes/devcache/.dev-cache-dirty &&
    [[ $doctor == *"open for writing in the volume's dev-cache folder, which is recovered first"* ]]; then
    wait "$holder"
    out=$(dc --json switch 2>&1)
    if [[ $out == *'"outcome": "flipped"'* ]] && (($(recoveries) > seen)) &&
        link_is "$external" && ! [[ -e $cut || -e $held ]] &&
        [[ -e $external/go-build/ff/unnoticed-old ]]; then
        pass "$name"
    else
        fail "$name" "after the holder ended: link $(link): $out"
    fi
else
    wait "$holder"
    fail "$name" "with the file open: link $(link): $out; doctor: $doctor"
fi
agent_in "$name"
fi

if want 6; then
# 6. Another disk named devcache without the marker is ignored.
detach
wait_for 90 link_is "$local_target" >/dev/null
image "$work/other"
attach "$work/other"
sleep 15
if link_is "$local_target" && dc --json status | grep -q '"unmarked"'; then pass "unmarked volume ignored"; else fail "unmarked volume ignored" "link $(link)"; fi
detach
attach "$work/main"
wait_for 90 link_is "$external" >/dev/null
fi

if want 6b; then
# 6b. The disk is pulled and comes back as "devcache 1", another one having
#     taken its name, before any agent run: the first run moves the link off
#     the old name before the recovery, and then onto the new one.
kept switch dc switch
cut=$external/go-build/ff/renamed-cut
mkdir -p "$(dirname "$cut")" && printf cut >"$cut"
sync
agent_out "another name"
detach -force
image "$work/other"
other=$(hdiutil attach -nobrowse "$work/other.sparseimage" | awk 'NR == 1 {print $1}')
attach "$work/main"
moved="/Volumes/devcache 1/dev-cache"
logged=$(wc -l <"$log_file")
came=$(ls -d "$moved" 2>&1)
agent_in "another name"
if wait_for 150 link_is "$moved" >/dev/null && ! [[ -e "$moved/go-build/ff/renamed-cut" ]] &&
    steps=$(tail -n +$((logged + 1)) "$log_file" | grep -oE 'dev-cache -> .*|not ejected cleanly; recovering|recovery: deleted' | xargs -I{} echo "{};") &&
    [[ $steps == *"-> $local_target;"*recovering*"recovery: deleted"*"-> $moved;"* ]]; then
    pass "a disk back under another name is recovered with the link local, then used"
else
    fail "another name" "link $(link); came as $came; steps: ${steps:-?}; $(tail -8 "$log_file")"
fi
detach -force
hdiutil detach -force "$other" >>"$(output detach)" 2>&1
wait_for 90 link_is "$local_target" >/dev/null
attach "$work/main"
wait_for 150 link_is "$external" >/dev/null || fail "back under its own name" "link $(link)"
fi

if want 7; then
# 7. Eject with an open file is refused and names the process.
# Both ejects may first wait for the agent's own run.
held_from=$(date +%s)
(exec 3>"$external/go-build/held"; exec sleep 180) &
holder=$!
held_by=$(($(date +%s) + 1))
sleep 1
out=$(dc eject --timeout 2 2>&1)
code=$?
if ((code == 1)) && [[ $out == *"sleep"* ]] && link_is "$external"; then pass "eject refused with an open file"; else fail "eject refused" "code $code: $out"; fi
# The same refusal in JSON, as AgentWatch's adapter contract gives holders.
# What it tells a person meanwhile goes to stderr, beside the document.
dc --json eject --timeout 0 >"$work/held.json" 2>"$work/held.err"
code=$?
held_field() { plutil -extract "$1" raw -o - "$work/held.json" 2>/dev/null; }
# Another process may hold the disk as well.
at=0
while pid=$(held_field "holders.$at.pid") && [[ $pid != "$holder" ]]; do at=$((at + 1)); done
started=$(held_field "holders.$at.started_at")
if ((code == 1)) && [[ $(held_field code) == held && $pid == "$holder" &&
    $(held_field "holders.$at.mode") == write && $(held_field "holders.$at.stoppable") == true &&
    $started =~ ^[0-9]+$ ]] && ((held_from - 1 <= started && started <= held_by)); then
    pass "a refusal names its holders for AgentWatch"
else
    fail "a refusal names its holders for AgentWatch" "exit $code, started between $held_from and $held_by: $(cat "$work/held.err" "$work/held.json")"
fi
kill "$holder" 2>/dev/null
wait "$holder" 2>/dev/null
if kept eject dc eject && ! [[ -e /Volumes/devcache ]] && link_is "$local_target"; then pass "eject after close"; else fail "eject after close" "$(link)"; fi
detach
attach "$work/main"
wait_for 150 link_is "$external" >/dev/null
fi

if want 7b; then
# 7b. eject --force stops a running Cargo build, its compiler with it, and
#     keeps the dirty flag: the next attach recovers, and the build then
#     succeeds. Job control gives the build SIGINT at its default, as in a
#     terminal; a script's background job ignores it.
rs_value 5
set -m
kept cargo-build zcargo &
cargo_job=$!
set +m
for _ in $(seq 1 600); do
    pgrep -f 'rustc.*--crate-name a ' >/dev/null && break
    sleep 0.1
done
seen=$(recoveries)
out=$(dc --json eject --timeout 0 --force --yes 2>&1)
code=$?
wait "$cargo_job"
cargo_exit=$?
if ((code == 0)) && [[ $out == *'"outcome": "ejected"'* && $out == *'"name": "cargo"'* ]] &&
    ! [[ -e /Volumes/devcache ]] && link_is "$local_target" && ((cargo_exit != 0)) &&
    ! pgrep -f 'rustc.*--crate-name a ' >/dev/null &&
    [[ $(event_field stopped.processes.0.name) == cargo ]]; then
    pass "eject --force stops a Cargo build (build exit $cargo_exit)"
else
    fail "eject --force stops a Cargo build" "code $code, build exit $cargo_exit, link $(link): $out"
fi
detach
attach "$work/main"
if wait_for 150 link_is "$external" >/dev/null && (($(recoveries) > seen)) && out=$(zcargo 2>&1); then
    pass "the volume a forced eject stopped a build on is recovered, and the build succeeds"
else
    fail "recovery after eject --force" "link $(link), recoveries $(recoveries) (was $seen): ${out:-}"
fi
fi

if want 7c; then
# 7c. eject --force leaves a shell working in the volume running and
#     unmounts under it; a reader that ignores SIGINT and SIGTERM gets
#     SIGKILL. No writer was stopped, so the flag is cleared.
echo x >"$external/go-build/read-held"
(cd "$external/go-mod" && exec sleep 300) &
worker=$!
(trap '' INT TERM; exec 3<"$external/go-build/read-held"; exec sleep 300) &
reader=$!
sleep 1
seen=$(recoveries)
start=$SECONDS
out=$(dc --json eject --timeout 1 --force --yes 2>&1)
code=$?
took=$((SECONDS - start))
if ((code == 0)) && [[ $out == *'"forced_unmount": true'* ]] && ! [[ -e /Volumes/devcache ]] &&
    kill -0 "$worker" 2>/dev/null && ! kill -0 "$reader" 2>/dev/null && ((took >= 20)) &&
    grep -q "eject --force sent SIGKILL to sleep ($reader)" "$log_file"; then
    pass "eject --force unmounts under a working folder and ends a reader with SIGKILL (${took}s)"
else
    fail "eject --force with a working folder and a stubborn reader" "code $code, ${took}s, worker $(kill -0 "$worker" 2>&1 && echo alive), reader $(kill -0 "$reader" 2>&1 && echo alive): $out"
fi
kill "$worker" "$reader" 2>/dev/null
wait "$worker" "$reader" 2>/dev/null
detach
attach "$work/main"
if wait_for 150 link_is "$external" >/dev/null && (($(recoveries) == seen)); then
    pass "a forced eject that stopped only a reader owes no recovery"
else
    fail "no recovery after stopping a reader" "link $(link), recoveries $(recoveries) (was $seen)"
fi
rm -f "$external/go-build/read-held"

# 7c'. A plain eject does not wait for a Go command that holds no file on
#      the volume, and the agent hook then names it. A copy of sleep named go
#      stands in: a real build would hold files there now and then.
cp /bin/sleep "$work/fake/go"
"$work/fake/go" 300 &
fake_go=$!
sleep 1
out=$(dc eject 2>&1)
code=$?
said=$(printf '%s' "$hook_in" | dc hook 2>&1)
if ((code == 0)) && ! [[ -e /Volumes/devcache ]] && link_is "$local_target" &&
    [[ $(event_field crossed_off.processes.0.name) == go ]] &&
    [[ $said == *'~/dev-cache left the cache disk \"devcache\" for an eject at '*' while these Go commands ran: \"go\" ('"$fake_go"'). If one of yours failed then or later'* ]]; then
    pass "agent hook names the Go command a plain eject moved the link under"
else
    fail "agent hook after a plain eject under a Go command" "code $code, link $(link), crossed_off $(event_field crossed_off.processes.0.name): $out; hook: $said"
fi
kill "$fake_go" 2>/dev/null
wait "$fake_go" 2>/dev/null
detach
attach "$work/main"
wait_for 150 link_is "$external" >/dev/null || fail "link back after the eject under a Go command" "link $(link)"
fi

if want 7d; then
# 7d. switch --force moves the link onto the volume over Cargo builds that
#     the LaunchAgent's switch waits for, stops them, and leaves a Go
#     command running, naming it. The fake cargo and the Go command start in
#     the local folder before the volume is attached again; the fake cargo
#     holds that switch. The real build starts once the switch waits, so it
#     still runs at the force. Job control lets the fake cargo take SIGINT.
kept eject dc eject
detach
rm -f "$work/stop-sleeper"
start_sleeper "a Go command to run across switch --force"
set -m
"$work/fake/cargo" 300 &
fake_cargo=$!
set +m
sleep 1
attach "$work/main"
wait_for 30 deferred >/dev/null
rs_value 6
set -m
kept cargo-build zcargo &
cargo_job=$!
set +m
for _ in $(seq 1 600); do
    pgrep -f 'rustc.*--crate-name a ' >/dev/null && break
    sleep 0.1
done
out=$(dc switch --force </dev/null 2>&1)
code=$?
if ((code == 2)) && [[ $out == *"--yes"* ]] && link_is "$local_target"; then
    pass "switch --force without a terminal needs --yes"
else
    fail "switch --force without a terminal" "code $code, link $(link): $out"
fi
out=$(dc --json switch --force --yes 2>&1)
code=$?
wait "$cargo_job"
cargo_exit=$?
if kinds=$(event_kinds) && ((code == 0)) &&
    [[ $out == *'"outcome": "flipped"'* && $out == *'"name": "cargo"'* ]] &&
    link_is "$external" && ((cargo_exit != 0)) && ! kill -0 "$fake_cargo" 2>/dev/null &&
    ! pgrep -f 'rustc.*--crate-name a ' >/dev/null && kill -0 "$go_job" 2>/dev/null &&
    [[ $(event_field stopped.processes.0.name) == cargo ]] &&
    [[ $(event_field crossed.processes.0.name) == go && $(last_event text) == *"rerun them: go ("* ]] &&
    [[ $kinds == *"deferred attached" ]]; then
    pass "switch --force stops the Cargo builds the switch waits for, and leaves go running and names it (build exit $cargo_exit)"
else
    fail "switch --force over a Cargo build" "code $code, build exit $cargo_exit, link $(link), fake cargo $(kill -0 "$fake_cargo" 2>&1 && echo alive), go $(kill -0 "$go_job" 2>&1 && echo alive), events $(event_kinds), last: $(last_event text): $out"
fi
kill "$fake_cargo" 2>/dev/null
wait "$fake_cargo" 2>/dev/null

# 7e. prune --local --all refuses while the Go command started before the flip
#     runs, then deletes what the local folder holds and keeps its tool
#     folders.
dc --json prune --local --all --yes >"$work/prune.json" 2>&1
code=$?
prune_field() { plutil -extract "disks.0.$1" raw -o - "$work/prune.json" 2>/dev/null; }
if ((code == 1)) && [[ $(prune_field outcome) == refused && $(prune_field before_flip.0.name) == go ]] &&
    [[ -n $(ls -A "$local_target/cargo-build") ]]; then
    pass "prune --local --all refuses while a Go command from before the flip runs"
else
    fail "prune --local --all with a Go command from before the flip" "code $code: $(cat "$work/prune.json")"
fi
touch "$work/stop-sleeper"
wait "$go_job"
rm -f "$work/stop-sleeper"
dc --json prune --local --all --yes >"$work/prune.json" 2>&1
code=$?
if ((code == 0)) && [[ $(prune_field outcome) == pruned ]] && link_is "$external" &&
    [[ -d $local_target/cargo-build && -z $(ls -A "$local_target/cargo-build") ]] &&
    [[ -d $local_target/go-build && -z $(ls -A "$local_target/go-build") ]] &&
    [[ -n $(ls -A "$external/go-build") ]]; then
    pass "prune --local --all empties the local tool folders once nothing from before the flip runs"
else
    fail "prune --local --all" "code $code, link $(link): $(cat "$work/prune.json"); $(ls -A "$local_target"/*)"
fi
fi

if want 7e2; then
# 7e2. prune --auto on: the LaunchAgent's next run starts a pass of its own,
#      which outlives that run, may read the volume, and removes a build
#      folder of last month but not a new one.
stale="$external/cargo-build/ab/00000000000001"
young="$external/cargo-build/ab/00000000000002"
for d in "$stale" "$young"; do
    mkdir -p "$d/debug"
    touch "$d/debug/.cargo-build-lock"
done
find "$stale" -exec touch -h -t "$(date -v-30d +%Y%m%d%H%M)" {} +
auto_out=$(dc prune --auto on 2>&1)
pass_ended() { [[ $(plutil -extract ended_at raw -o - "$state_dir/cleaning.json" 2>/dev/null) == [0-9]* ]]; }
# The run comes within a minute, and a pass may take 15.
t=$(wait_for 1000 pass_ended) || t="no end in 1000"
auto_status=$(dc status 2>&1)
# Renamed aside first: only without a leftover is the folder deleted.
aside=$(compgen -G "$external/cargo-build/.pruned-*")
auto_failures=$(plutil -extract failures raw -o - "$state_dir/cleaning.json" 2>/dev/null)
if [[ $t != no* && ! -e $stale && -z $aside && $auto_failures == 0 && -e $young ]] &&
    [[ $auto_status == *"daily cleaning of stale build folders: on; last pass"* ]]; then
    pass "prune --auto on: the LaunchAgent starts a pass, which removes the stale folder on the volume (${t}s)"
else
    fail "prune --auto on" "pass ended after: ${t}s; $auto_out; stale $([[ -e $stale ]] && echo kept || echo gone), left aside: ${aside:-nothing}, young $([[ -e $young ]] && echo kept || echo gone); $(cat "$state_dir/cleaning.json" 2>&1)
status: $auto_status
log:
$(tail -30 "$log_file")"
fi
kept prune-auto-off dc prune --auto off
rm -rf "$stale" "$young"
fi

if want 7f; then
# 7f. Agent Watch's eject actions, run as Agent Watch runs them, with the
#     access 2e granted. `run eject` names a writer in a `holders` line and
#     ends `refused` `held`; `adapter cancel` stops one waiting for the
#     writer within 10 s and points the link back; `eject-force` asks
#     first, changing nothing, then stops the writer its token covers.
(exec 3>"$external/go-build/held"; exec sleep 300) &
holder=$!
sleep 1
aw_run eject >"$work/run-eject.jsonl" 2>&1
code=$?
# Waiting for the lock (the LaunchAgent's run) comes first, if at all.
if ((code == 1)) && grep -v '"type":"progress"' "$work/run-eject.jsonl" | head -1 | grep -q '"type":"holders"' &&
    tail -1 "$work/run-eject.jsonl" | grep -q '"code":"held"' &&
    grep -q "\"pid\":$holder," "$work/run-eject.jsonl" && link_is "$external"; then
    pass "adapter run eject names its holders and ends held"
else
    fail "adapter run eject with a writer" "code $code, link $(link): $(cat "$work/run-eject.jsonl")"
fi
# The binary itself, so that its pid is the command's.
dev-cache adapter run eject --json --contract 1 >"$work/cancelled.jsonl" 2>&1 &
ejecting=$!
wait_for 20 link_is "$local_target" >/dev/null
start=$SECONDS
dc adapter cancel --pid "$ejecting" --json --contract 1 >"$work/cancel.jsonl" 2>&1
wait "$ejecting"
code=$?
took=$((SECONDS - start))
if ((code == 130 && took <= 10)) && grep -q '"outcome":"done"' "$work/cancel.jsonl" &&
    tail -1 "$work/cancelled.jsonl" | grep -q '"outcome":"cancelled"' &&
    link_is "$external" && [[ $(aw last_action.outcome) == cancelled ]]; then
    pass "adapter cancel stops an eject waiting for an open file (${took}s)"
else
    fail "adapter cancel" "code $code, ${took}s, link $(link): $(cat "$work/cancel.jsonl" "$work/cancelled.jsonl")"
fi
aw_run eject-force >"$work/ask.jsonl" 2>&1
code=$?
token=$(grep -o '"token":"[0-9a-f]*"' "$work/ask.jsonl" | cut -d'"' -f4)
if ((code == 0)) && grep -q '"outcome":"needs_confirmation"' "$work/ask.jsonl" &&
    grep -q "\"pid\":$holder," "$work/ask.jsonl" && [[ -n $token ]] &&
    link_is "$external" && kill -0 "$holder" 2>/dev/null; then
    pass "adapter run eject-force asks first and changes nothing"
else
    fail "adapter run eject-force, asking" "code $code, link $(link): $(cat "$work/ask.jsonl")"
fi
seen=$(recoveries)
aw_run eject-force --confirm "${token:-none}" >"$work/forced.jsonl" 2>&1
code=$?
# The result by its type: bash reaps the holder while the run goes on and
# writes that it was terminated to the run's output, after the result.
if ((code == 0)) && grep '"type":"result"' "$work/forced.jsonl" | grep -q '"outcome":"done"' &&
    ! [[ -e /Volumes/devcache ]] && ! kill -0 "$holder" 2>/dev/null &&
    link_is "$local_target" && [[ $(aw last_action.id) == eject-force ]]; then
    pass "adapter run eject-force with its token stops the writer and ejects"
else
    fail "adapter run eject-force, confirmed" "code $code, link $(link), holder $(ps -o stat= -p "$holder" 2>&1), volume $(ls -d /Volumes/devcache 2>&1), last action $(aw last_action.id) $(aw last_action.outcome): $(cat "$work/forced.jsonl")"
fi
kill "$holder" 2>/dev/null
wait "$holder" 2>/dev/null
detach
attach "$work/main"
if wait_for 150 link_is "$external" >/dev/null && (($(recoveries) > seen)); then
    pass "the volume eject-force stopped a writer on is recovered"
else
    fail "recovery after adapter eject-force" "link $(link), recoveries $(recoveries) (was $seen)"
fi
fi

if want 7g; then
# 7g. SwiftPM: `swiftpm add` links a repository's .build into the volume and
#     keeps it out of git status; a worktree made later is linked by the
#     LaunchAgent (worktree folder changes, else the timer); the
#     folders follow the link to the local folder on a detach; disable takes
#     the links and the exclude lines away. No Swift in the VM: no build.
sw="$work/swpkg"
mkdir -p "$sw/Sources/x"
printf '// swift-tools-version:5.9\n' >"$sw/Package.swift"
printf '.build/\n' >"$sw/.gitignore"
gitq() { git -c user.name=t -c user.email=t@example.com -c commit.gpgsign=false -C "$@"; }
if ! gitq "$sw" init -q -b main || ! gitq "$sw" add . || ! gitq "$sw" commit -q -m init; then
    fail "swiftpm" "no working git in the guest: $(git --version 2>&1)"
else
    dc enable swiftpm >"$work/sw.log" 2>&1
    dc swiftpm add "$sw" >>"$work/sw.log" 2>&1
    code=$?
    sw_target=$(readlink "$sw/.build")
    sw_hash=${sw_target##*/}
    if ((code == 0)) && [[ $sw_target == "$HOME/dev-cache/swiftpm/"* ]] &&
        [[ -d $external/swiftpm/$sw_hash && -d $local_target/swiftpm/$sw_hash ]] &&
        [[ -z $(gitq "$sw" status --porcelain) ]] &&
        grep -q "<string>$sw/.git/worktrees</string>" "$HOME/Library/LaunchAgents/$label.plist"; then
        pass "swiftpm add links .build onto the volume and keeps it out of git status"
    else
        fail "swiftpm add" "code $code, .build -> $sw_target: $(cat "$work/sw.log"); $(gitq "$sw" status --porcelain)"
    fi
    wt="$work/swwt"
    gitq "$sw" worktree add -q --detach "$wt"
    wt_linked() { [[ -L $wt/.build && -d $wt/.build ]]; }
    if t=$(wait_for 90 wt_linked); then
        if ((t <= 15)); then
            pass "a new worktree is linked by the LaunchAgent within ${t}s (worktree change)"
        else
            fail "worktree change" "linked only after ${t}s"
        fi
    else
        fail "new worktree linked" "$(ls -la "$wt"); $(tail -5 "$log_file")"
    fi
    detach
    if wait_for 90 link_is "$local_target" >/dev/null && [[ -d $sw/.build && -d $wt/.build ]]; then
        pass "linked .build folders resolve to the local folder after a detach"
    else
        fail "swiftpm after a detach" "link $(link); $(ls -la "$sw/.build" "$wt/.build" 2>&1)"
    fi
    attach "$work/main"
    wait_for 150 link_is "$external" >/dev/null
    dc disable swiftpm >>"$work/sw.log" 2>&1
    code=$?
    if ((code == 0)) && [[ ! -e $sw/.build && ! -L $sw/.build && ! -L $wt/.build ]] &&
        ! grep -q 'dev-cache swiftpm' "$sw/.git/info/exclude" &&
        [[ -d $external/swiftpm/$sw_hash ]] &&
        ! grep -q "$sw/.git/worktrees" "$HOME/Library/LaunchAgents/$label.plist"; then
        pass "disable swiftpm removes the links and the exclude lines, and keeps the folders"
    else
        fail "disable swiftpm" "code $code: $(tail -5 "$work/sw.log"); $(ls -la "$sw" "$wt")"
    fi
fi
fi

if want 7h; then
# 7h. Agent Watch's switch-force over a Cargo build, set up as 7d: the
#     question names the build and changes nothing; with the token the build
#     is stopped and the link moves, the Go command left running and named.
kept eject dc eject
detach
rm -f "$work/stop-sleeper"
start_sleeper "a Go command to run across adapter run switch-force"
set -m
"$work/fake/cargo" 300 &
fake_cargo=$!
set +m
sleep 1
attach "$work/main"
wait_for 30 deferred >/dev/null
rs_value 7
rm -f "$rs_gate/reached" "$rs_gate/release"
set -m
kept cargo-build zcargo_held &
cargo_job=$!
set +m
# Held at the compile of crate a, as in 5c: both runs must find the build.
reached=no
wait_for 120 test -e "$rs_gate/reached" >/dev/null && reached=yes
aw_run switch-force >"$work/switch-ask.jsonl" 2>&1
code=$?
token=$(grep -o '"token":"[0-9a-f]*"' "$work/switch-ask.jsonl" | cut -d'"' -f4)
if ((code == 0)) && grep -q '"outcome":"needs_confirmation"' "$work/switch-ask.jsonl" &&
    grep -q '"name":"cargo"' "$work/switch-ask.jsonl" && [[ -n $token ]] &&
    link_is "$local_target" && pgrep -f 'rustc.*--crate-name a ' >/dev/null; then
    pass "adapter run switch-force asks first, naming the Cargo build, and changes nothing"
else
    fail "adapter run switch-force, asking" "code $code, compile held $reached, link $(link): $(cat "$work/switch-ask.jsonl")"
fi
aw_run switch-force --confirm "${token:-none}" >"$work/switch-forced.jsonl" 2>&1
code=$?
touch "$rs_gate/release"
wait "$cargo_job"
cargo_exit=$?
if ((code == 0)) && grep '"type":"result"' "$work/switch-forced.jsonl" | grep -q '"outcome":"done"' &&
    link_is "$external" && ((cargo_exit != 0)) && ! kill -0 "$fake_cargo" 2>/dev/null &&
    kill -0 "$go_job" 2>/dev/null && [[ $(event_field crossed.processes.0.name) == go ]] &&
    [[ $(aw last_action.id) == switch-force && $(aw last_action.outcome) == "done" ]]; then
    pass "adapter run switch-force with its token stops the build and moves the link (build exit $cargo_exit)"
else
    fail "adapter run switch-force, confirmed" "code $code, build exit $cargo_exit, compile held $reached, link $(link), fake cargo $(kill -0 "$fake_cargo" 2>&1 && echo alive), go $(kill -0 "$go_job" 2>&1 && echo alive), last event: $(last_event text), last action $(aw last_action.id) $(aw last_action.outcome): $(cat "$work/switch-forced.jsonl")"
fi
kill "$fake_cargo" 2>/dev/null
wait "$fake_cargo" 2>/dev/null
touch "$work/stop-sleeper"
wait "$go_job"
rm -f "$work/stop-sleeper"
fi

if want 7i; then
# 7i. Agent Watch's prune-local, the link on the volume: a file open in the
#     local folder refuses it, naming its holder and stopping none; then it
#     asks with each tool's size, changing nothing, and with the token
#     empties the local tool folders and keeps them.
mkdir -p "$local_target/go-build/zz"
echo x >"$local_target/go-build/zz/f"
(exec 3>"$local_target/go-build/held"; exec sleep 300) &
holder=$!
sleep 1
aw_run prune-local >"$work/prune-held.jsonl" 2>&1
code=$?
if ((code == 1)) && tail -1 "$work/prune-held.jsonl" | grep -q '"code":"held"' &&
    grep -q "\"pid\":$holder," "$work/prune-held.jsonl" &&
    ! grep -q '"stoppable":true' "$work/prune-held.jsonl" &&
    kill -0 "$holder" 2>/dev/null && [[ -e $local_target/go-build/zz/f ]]; then
    pass "adapter run prune-local names what has a file open in the local folder and stops none"
else
    fail "adapter run prune-local with an open file" "code $code: $(cat "$work/prune-held.jsonl")"
fi
kill "$holder" 2>/dev/null
wait "$holder" 2>/dev/null
aw_run prune-local >"$work/prune-ask.jsonl" 2>&1
code=$?
token=$(grep -o '"token":"[0-9a-f]*"' "$work/prune-ask.jsonl" | cut -d'"' -f4)
if ((code == 0)) && grep -q '"outcome":"needs_confirmation"' "$work/prune-ask.jsonl" &&
    grep -q '"text":"go-build: ' "$work/prune-ask.jsonl" && [[ -n $token ]] &&
    [[ -e $local_target/go-build/zz/f ]]; then
    pass "adapter run prune-local asks with each tool's size and deletes nothing"
else
    fail "adapter run prune-local, asking" "code $code: $(cat "$work/prune-ask.jsonl")"
fi
aw_run prune-local --confirm "${token:-none}" >"$work/prune-done.jsonl" 2>&1
code=$?
if ((code == 0)) && grep '"type":"result"' "$work/prune-done.jsonl" | grep -q '"outcome":"done"' &&
    [[ -d $local_target/go-build && -z $(ls -A "$local_target/go-build") ]] &&
    link_is "$external" && [[ -n $(ls -A "$external/go-build") ]] &&
    [[ $(aw last_action.id) == prune-local && $(aw last_action.outcome) == "done" ]]; then
    pass "adapter run prune-local with its token empties the local tool folders and keeps them"
else
    fail "adapter run prune-local, confirmed" "code $code, link $(link), last action $(aw last_action.id) $(aw last_action.outcome): $(cat "$work/prune-done.jsonl"); $(ls -A "$local_target"/*)"
fi
fi

if want update; then
# A previous build with the same signature, using only the VM's executable.
# A malformed previous state forces a failure after the pair has been swapped.
update_pid() { launchctl print "gui/$(id -u)/$label" | awk '$1 == "pid" {print $3; exit}'; }
save_pair() {
    local dir="$state_dir/update-test"
    mkdir -p "$dir" &&
        cp "$work/bin/dev-cache" "$dir/dev-cache.previous" &&
        cp "$state_dir/state.json" "$dir/state.json" &&
        dc --json --version >"$dir/build.json" &&
        printf update-test >"$state_dir/previous"
}
# The service has just started. Wait until its initial checks release the lock.
sleep 8
cp "$state_dir/state.json" "$work/state-before"
original_inode=$(stat -f %i "$work/bin/dev-cache")
save_pair
echo '{"version":999}' >"$state_dir/update-test/state.json"
if ! dc update --rollback >"$work/update-failed" 2>&1 &&
    grep -q 'restored the previous program and settings' "$work/update-failed" &&
    cmp "$state_dir/state.json" "$work/state-before" &&
    [[ $(stat -f %i "$work/bin/dev-cache") == "$original_inode" && $(cat "$state_dir/previous") == update-test ]] &&
    cmp "$work/bin/dev-cache" "$shared/dc/dev-cache" && [[ -n $(update_pid) ]]; then
    pass "automatic rollback restores the pair and the service"
else
    fail "automatic rollback" "$(cat "$work/update-failed")"
fi
# Only the image in this guest. Stand in for network, certificate and
# compilation with the already signed guest build. The disk, command lock,
# staging, signature comparison and refusal are real.
sleep 8
mock="$work/update-tools"
mkdir -p "$mock"
dc --version --json >"$mock/build.json"
printf '[package]\nname = "dev-cache"\nversion = "%s"\n' "$(plutil -extract version raw -o - "$mock/build.json")" >"$mock/Cargo.toml"
cat >"$mock/git" <<'SH'
#!/bin/bash
if [[ $1 == rev-parse ]]; then plutil -extract commit raw -o - "$PWD/build.json"; fi
SH
cat >"$mock/cargo" <<'SH'
#!/bin/bash
set -eu
[[ $1 == build ]] || exit 0
hdiutil detach -force "$IMAGE_DEVICE"
sleep 6
mkdir -p "$CARGO_TARGET_DIR/release"
cp "$HOME/vmtest/bin/dev-cache" "$CARGO_TARGET_DIR/release/dev-cache"
SH
cat >"$mock/security" <<'SH'
#!/bin/bash
echo '1) AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "dev-cache local signing"'
SH
printf '#!/bin/bash\nexit 0\n' >"$mock/codesign"
chmod +x "$mock"/{git,cargo,security,codesign}
if ! IMAGE_DEVICE="$dev" PATH="$mock:$PATH" dc update --from "$mock" >"$work/update-pull" 2>&1 &&
    grep -q 'disk changed during update' "$work/update-pull" &&
    [[ $(stat -f %i "$work/bin/dev-cache") == "$original_inode" && $(cat "$state_dir/previous") == update-test ]] &&
    link_is "$local_target"; then
    pass "a pull during the build leaves the installed program and rollback pair alone"
    dev=""
else
    fail "pull during update" "$(cat "$work/update-pull"); link $(link)"
    detach
fi
sleep 3
save_pair
previous_pid=$(update_pid)
if dc update --rollback >"$work/update-active" 2>&1 &&
    [[ $(stat -f %i "$work/bin/dev-cache") != "$original_inode" ]] &&
    [[ -n $(update_pid) && $(update_pid) != "$previous_pid" && $(aw service.last_run.exit) == 0 ]] &&
    link_is "$local_target"; then
    pass "manual rollback restarts the service and gets a run with the disk away"
else
    fail "active rollback" "$(cat "$work/update-active"); $(tail -4 "$log_file")"
fi
dc adapter stop --json --contract 1 >"$work/update-stop"
save_pair
if dc update --rollback >"$work/update-stopped" 2>&1 &&
    [[ -e $state_dir/service-stopped && ! -e $agent_list ]] && agent_gone; then
    pass "manual rollback keeps the stopped service stopped"
else
    fail "stopped rollback" "$(cat "$work/update-stopped")"
fi
dc adapter start --json --contract 1 >"$work/update-start"
attach "$work/main"
wait_for 120 link_is "$external" >/dev/null || fail "attach after update" "link $(link)"
fi

if want 7j; then
# 7j. Agent Watch's lifecycle commands. `adapter stop` unloads the job and
#     removes its property list: after an eject the link stays local when
#     the disk comes back (a loaded job moves it within seconds), doctor
#     only warns, and repair and setup keep it stopped; with the link on
#     the disk they say to eject first, as stop does.
#     `start` loads it again and the link follows the disk. `uninstall`
#     restores what `dev-cache uninstall` restores, and `setup` sets up
#     again from Agent Watch's answers.
aw_cmd() { dc adapter "$@" --json --contract 1; }
agent_plist="$HOME/Library/LaunchAgents/$label.plist"
job_loaded() { launchctl print "gui/$(id -u)/$label" >/dev/null 2>&1; }
printf '{"tools": ["go-build", "go-mod", "cargo-build", "tart"], "volume": "devcache"}\n' >"$work/answers.json"
old_children=$(pgrep -P "$(launchctl print "gui/$(id -u)/$label" | awk '$1 == "pid" {print $3; exit}')")
[[ -n $old_children ]] || fail "service stop" "no children found before stop"
aw_cmd stop >"$work/stop.jsonl" 2>&1
code=$?
for pid in $old_children; do
    if kill -0 "$pid" 2>/dev/null; then fail "service stop" "child $pid survived bootout"; fi
done
if ((code == 0)) && ! job_loaded && [[ ! -e $agent_plist ]] && link_is "$external" &&
    [[ $(aw service.state) == stopped && $(aw last_action.id) == stop ]]; then
    pass "adapter stop unloads the LaunchAgent and removes its property list"
else
    fail "adapter stop" "code $code, loaded $(job_loaded && echo yes), link $(link): $(cat "$work/stop.jsonl")"
fi
kept eject dc eject
detach
sleep 20
attach "$work/main"
sleep 20
doctor_out=$(dc doctor 2>&1)
doctor_code=$?
if link_is "$local_target" && ! job_loaded && ((doctor_code == 0)) &&
    grep -q 'stopped by .dev-cache adapter stop' <<<"$doctor_out"; then
    pass "a stopped LaunchAgent leaves the link local when the disk comes back; doctor warns"
else
    fail "stopped across a detach" "link $(link), loaded $(job_loaded && echo yes), doctor $doctor_code: $(tail -5 <<<"$doctor_out")"
fi
aw_cmd repair >"$work/repair.jsonl" 2>&1
repair_code=$?
aw_cmd setup --answers "$work/answers.json" >"$work/setup-stopped.jsonl" 2>&1
setup_code=$?
if ((repair_code == 0 && setup_code == 0)) && ! job_loaded && [[ ! -e $agent_plist ]] &&
    grep -q '"outcome":"done"' "$work/setup-stopped.jsonl" && link_is "$external" &&
    grep -q 'run .dev-cache eject. before unplugging' "$work/setup-stopped.jsonl"; then
    pass "adapter repair and setup keep a stopped LaunchAgent stopped and say to eject"
else
    fail "repair and setup while stopped" "repair $repair_code, setup $setup_code, loaded $(job_loaded && echo yes), link $(link): $(cat "$work/repair.jsonl" "$work/setup-stopped.jsonl")"
fi
aw_cmd start >"$work/start.jsonl" 2>&1
code=$?
# Its first run puts the link back on the disk, if repair had not.
if ((code == 0)) && job_loaded && [[ -e $agent_plist ]] && wait_for 60 link_is "$external" >/dev/null; then
    pass "adapter start loads the LaunchAgent again, and the link is on the disk"
else
    fail "adapter start" "code $code, loaded $(job_loaded && echo yes), link $(link): $(cat "$work/start.jsonl")"
fi
detach
if wait_for 90 link_is "$local_target" >/dev/null; then
    pass "after adapter start the link follows a detach"
else
    fail "link after adapter start" "link $(link)"
fi
attach "$work/main"
wait_for 150 link_is "$external" >/dev/null
aw_cmd uninstall >"$work/uninstall.jsonl" 2>&1
code=$?
after=$(snapshot)
if ((code == 0)) && [[ $before == "$after" && ! -e $aw_file ]]; then
    pass "adapter uninstall restores every setting"
else
    fail "adapter uninstall" "exit $code: $(cat "$work/uninstall.jsonl")
$(diff <(echo "$before") <(echo "$after"))"
fi
aw_cmd setup --answers "$work/answers.json" >"$work/setup.jsonl" 2>&1
code=$?
if ((code == 0)) && grep -q '"outcome":"done"' "$work/setup.jsonl" && job_loaded &&
    link_is "$external" && [[ $(go env GOCACHE) == "$HOME/dev-cache/"* ]]; then
    pass "adapter setup sets up again from Agent Watch's answers"
else
    fail "adapter setup" "code $code, link $(link), GOCACHE $(go env GOCACHE): $(cat "$work/setup.jsonl")"
fi
fi

if want 8; then
# 8. Interrupted init, resumed: kill -9 at several points, then re-run.
for delay in 0.02 0.05 0.1 0.2 0.4; do
    rollback "before init killed after ${delay}s"
    # The binary itself, not the dc function: killing a function's subshell
    # would leave the real process running.
    dev-cache init --enable go-build,go-mod,tart,uv --yes >>"$(output init-killed)" 2>&1 &
    pid=$!
    sleep "$delay"
    kill -9 "$pid" 2>/dev/null
    wait "$pid" 2>/dev/null
    killed=$? # 137: the kill landed mid-run; 0: init had already finished
    if out=$(dc init --enable go-build,go-mod,tart,uv --yes 2>&1) && kept doctor dc doctor; then
        pass "init killed after ${delay}s resumes (exit $killed)"
    else
        fail "init killed after ${delay}s" "$out
$(dc doctor 2>&1 | tail -5)"
    fi
done

# 9. Full rollback restores unset as unset.
detach
rollback "at the end"
fi

summary
