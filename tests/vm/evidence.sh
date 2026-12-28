#!/usr/bin/env bash
# What a run in the VM leaves behind for the case that a scenario fails: the
# VM is deleted after it. guest.sh sources this file; scripts/vm-test.sh runs
# it with `collect`, to get the files out before the delete.
#
# Everything is written to the VM's internal disk. The test volume and the
# folder shared with the host are both under /Volumes, which the LaunchAgent
# watches: a write there could wake it.

evidence_name=vmtest-evidence

# A tar of the evidence on stdout: this folder, both logs and the state of
# dev-cache, and the output files of the scenarios. `tart exec` may run this
# as root, and guest.sh may still run or be stuck.
if [[ ${1:-} == collect && ${BASH_SOURCE[0]} == "$0" ]]; then
    cd "/Users/$(stat -f %Su /dev/console)" || exit 1
    {
        find "$evidence_name" "Library/Application Support/dev-cache" -type f -print0
        find Library/Logs -maxdepth 1 -name 'dev-cache*' -type f -print0
        find vmtest -maxdepth 1 -type f ! -name '*.sparseimage' -size -20000k -print0
    } 2>/dev/null | tar --null -T - -cf -
    exit
fi

evidence="$HOME/$evidence_name"
mkdir -p "$evidence/out"

# note <text>: a line in steps.log, under the clock of dev-cache's own log.
note() { echo "$(date '+%s %T') $*" >>"$evidence/steps.log"; }

# output <name>: the file for the output of a command of this scenario.
output() { echo "$evidence/out/${unit:-setup}-$1.log"; }

# kept <name> <command...>: runs it with its output in that file, and tells
# how long it took.
kept() {
    local name=$1 from=$SECONDS code
    shift
    note "$name: begins"
    "$@" >>"$(output "$name")" 2>&1
    code=$?
    note "$name: exit $code after $((SECONDS - from))s"
    ((SECONDS - from < 10)) || echo "  $name took $((SECONDS - from))s"
    return "$code"
}

busiest() { # busiest <n>
    ps -Ao %cpu=,ucomm= -r | awk -v n="$1" '$2 != "ps" && $2 != "awk" && c < n { c++; $1 = int($1) "%"; printf "%s%s", (c > 1 ? ", " : ""), $0 }'
}

# within <seconds> <command...>: a command that may meet a silent volume. One
# that does not end is left behind.
within() {
    local limit=$(($1 * 10)) pid i
    shift
    "$@" &
    pid=$!
    for ((i = 0; i < limit; i++)); do
        kill -0 "$pid" 2>/dev/null || return 0
        sleep 0.1
    done
    echo "no answer within $((limit / 10))s: $*"
    kill -9 "$pid" 2>/dev/null
}

# moment <title> <text>: the state at a failure, in a folder of its own.
# Later scenarios change it, and reuse the output files.
moments=0
moment() {
    local dir
    moments=$((moments + 1))
    dir="$evidence/fail-$moments"
    mkdir -p "$dir/output"
    note "FAIL $1 (see fail-$moments)"
    # First, before a run of the LaunchAgent changes it.
    cp -R "$HOME/Library/Application Support/dev-cache" "$dir/state" 2>/dev/null
    find "$HOME/vmtest" -maxdepth 1 -type f ! -name '*.sparseimage' -size -2000k -exec cp {} "$dir/output/" \;
    {
        echo "$1: $2"
        echo
        echo "at $(date '+%s %F %T'), scenario ${unit:-setup}"
        echo "link: $(readlink "$HOME/dev-cache" 2>&1)"
        echo "load: $(sysctl -n vm.loadavg); $(sysctl -n vm.swapusage)"
        memory_pressure -Q | tail -1
        echo
        mount
        echo
        # -n: as last known, without asking a volume that may be silent.
        df -k -n
        echo
        ps -Ao pid,ppid,%cpu,time,etime,stat,command -r | head -40
        echo
        tail -40 "$HOME/Library/Logs/dev-cache.log"
        echo
        within 10 go env
    } >"$dir/moment.txt" 2>&1
}

# answer <volume|internal> <file>: how long the disk took, in milliseconds,
# or that it is silent. The internal disk gets a small write; the volume only
# a read past the cache, since a write could wake the LaunchAgent. No second
# question is asked while one waits.
answer() {
    local said="$evidence/.$1" waiting
    waiting=$(cat "$said.pid" 2>/dev/null)
    if [[ -n $waiting ]] && kill -0 "$waiting" 2>/dev/null; then
        echo "still-silent"
        return
    fi
    rm -f "$said"
    perl -MTime::HiRes=time -MIO::Handle -e '
        my ($disk, $file) = @ARGV;
        my $from = time;
        my $ok = open(my $h, $disk eq "volume" ? "<" : ">", $file);
        if ($ok && $disk eq "volume") { fcntl($h, 48, 1); $ok = defined(sysread($h, my $read, 4096)); } # 48: F_NOCACHE
        elsif ($ok) { $ok = syswrite($h, "x" x 4096) && $h->sync; }
        printf "%s\n", $ok ? sprintf("%.0fms", (time - $from) * 1000) : "error($!)";
    ' "$1" "$2" >"$said" 2>&1 &
    echo $! >"$said.pid"
    for _ in $(seq 1 30); do
        [[ -s $said ]] && break
        sleep 0.1
    done
    if [[ -s $said ]]; then
        cat "$said"
    else
        echo "silent-for-3s"
        # It must not keep the volume open. One that macOS blocks survives.
        kill -9 "$(cat "$said.pid")"
    fi
}

# moved <target>: notes that the link moved, and whether dev-cache's log has
# that move. Without this, a link moved by anything else reads like a move of
# dev-cache's own. A move back within a second is not seen.
moved() {
    local at
    at=$(stat -f %m "$HOME/dev-cache" 2>/dev/null || date +%s)
    # The program logs right after the move, the test may move it by hand.
    sleep 1
    if awk -v at="$at" -v to="$1" '$3 == "flipped" && $NF == to && $1 >= at && $1 <= at + 5 { found = 1 } END { exit !found }' "$HOME/Library/Logs/dev-cache.log" 2>/dev/null; then
        note "link moved at $at to $1, by dev-cache"
    else
        note "link moved at $at to ${1:-nothing}; dev-cache's log has no such move"
    fi
}

# sample: a line every few seconds until guest.sh ends. It asks the volume
# only while the link is on it: an eject moves the link first, and must then
# find nothing open there.
sample() {
    local link volume last
    last=$(readlink "$HOME/dev-cache" 2>/dev/null)
    while kill -0 $$ 2>/dev/null; do
        link=$(readlink "$HOME/dev-cache" 2>/dev/null)
        volume=off
        [[ $link != /Volumes/* ]] || volume=$(answer volume /Volumes/devcache/.dev-cache-volume)
        echo "$(date '+%s %T') load $(sysctl -n vm.loadavg | awk '{print $2}'); link ${link:-none}; volume $volume; internal $(answer internal "$evidence/.written"); $(busiest 3)"
        for _ in 1 2 3 4 5 6; do
            link=$(readlink "$HOME/dev-cache" 2>/dev/null)
            [[ $link == "$last" ]] || moved "$link"
            last=$link
            sleep 1
        done
    done >>"$evidence/samples.log" 2>&1
}
