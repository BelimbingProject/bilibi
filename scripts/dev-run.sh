#!/usr/bin/env bash
# Local launcher plumbing.
# Used on the first launch and every watched rebuild. Cargo's own diagnostics
# remain visible, plus explicit wall-clock timing including failed compilations.
#
# On a change cargo-watch kills the whole process group of the running copy of
# this script (SIGTERM, then SIGKILL before it starts the next copy). The app is
# owned by dev-process.py outside that group and keeps serving during builds.
# Each copy records what it is doing in $state, and the next
# copy reads it to explain the restart. A run that ends on its own (a failed
# step, or a successful start) leaves cargo-watch idle until the next change.
# The process owner reports an unexpected app exit even during a failed build.
# The process owner clears $state on launch.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$root"
# cargo-watch starts this script from its own Cargo environment.
# shellcheck source=scripts/lib/prerequisites.sh
source "$root/scripts/lib/prerequisites.sh"
clear_stale_jobserver
state="$root/.local/dev-run.state"
mkdir -p "$root/.local"
case $(cat "$state" 2>/dev/null || true) in
    serve) echo 'Files changed (for example after git pull): rebuilding Bilibi. The current app keeps serving until the build succeeds, then it restarts by itself.' ;;
    build) echo 'Files changed during the build: starting the build again.' ;;
    ended) echo 'Files changed: building and starting Bilibi again.' ;;
esac
echo build > "$state"
retry='Fix the error and save a file to try again, or press Ctrl-C and run ./bilibi start again.'
# Ctrl-C: cargo-watch passes SIGINT on and exits; stop quietly.
trap 'exit 130' INT
trap 'python3 scripts/dev-status.py fail' ERR
not_running() {
    echo ended > "$state"
    echo "Bilibi is not running: $1"
}
build_failed() {
    echo ended > "$state"
    if python3 scripts/dev-process.py running; then
        echo "Bilibi is still running the previous build: $1"
    else
        not_running "$1"
    fi
}
# Run one step; if it fails, say which and how to recover.
step() {
    local phase=$1 what=$2 result=0
    shift 2
    python3 scripts/dev-status.py run "$phase" "$@" || result=$?
    if [[ $result != 0 ]]; then
        build_failed "$what failed (see above). $retry"
        exit "$result"
    fi
}
step discovery 'module discovery' python3 scripts/discover-modules.py
# Stylesheet and scripts are served from disk in development, so this step
# alone makes a style edit visible. It also refreshes the inputs Tailwind scans.
step css 'the asset build' ./scripts/dev-assets.sh
binary="$root/target/debug/bilibi-web"
before=$(stat -c '%d:%i:%s:%Y' "$binary" 2>/dev/null || true)
result=0
CARGO_TERM_COLOR=$([[ -n ${NO_COLOR-} ]] && echo never || echo always) \
    python3 scripts/dev-status.py run build ./bilibi cargo build -p bilibi-web --timings || result=$?
if [[ $result != 0 ]]; then
    build_failed "the Rust build failed (see above). $retry"
    exit "$result"
fi
after=$(stat -c '%d:%i:%s:%Y' "$binary" 2>/dev/null || true)
# An asset change leaves the binary as it was. Keep the running app, which
# reads the new files on its next request, instead of restarting it.
if [[ -n $before && $before == "$after" ]] && python3 scripts/dev-process.py running; then
    echo serve > "$state"
    echo 'Assets changed: the app serves the new stylesheet and scripts from disk, no restart needed.'
    exit 0
fi
# Only a successful build may replace the old app. Stop it before migrations:
# a new schema may be incompatible with the old code. The seed stays launch-only.
python3 scripts/dev-process.py stop
step migrate 'the database migration' "$binary" migrate
step authz 'the built-in role update' "$binary" authz-reconcile
# The public hostname names tenant 1's public site; the first setup also
# turns the site on, and later starts leave on or off as staff set it.
public_on=()
if [[ -e "$root/.local/dev/seed-needed" ]]; then
    step seed 'the development account setup' "$root/target/debug/bilibi-web" seed --at-startup
    public_on=(--on)
    rm -f "$root/.local/dev/seed-needed"
fi
if [[ -n ${BILIBI_DEV_PUBLIC_HOST:-} ]]; then
    step public 'the public site hostname' "$root/target/debug/bilibi-web" public-hostname \
        --tenant 1 --hostname "$BILIBI_DEV_PUBLIC_HOST" "${public_on[@]}"
fi
python3 scripts/dev-status.py start
# A stop by name (pkill -f "target/debug/bilibi-web run", pkill bilibi-web,
# killall bilibi-web, kill $(pgrep -x bilibi-web)) reaches every process whose
# name or command line matches, so an agent stopping its own test server that
# way also stopped the developer's app. Serve a copy named bilibi-dev from
# .local/dev instead: neither its process name nor its command line matches.
# A hard link is instant and a rebuild writes a new file, so the link never
# serves a stale build; fall back to a copy where linking fails. Remove the old
# link first: after a change that rebuilt nothing it already is the same file.
dev_bin="$root/.local/dev/bilibi-dev"
mkdir -p "$root/.local/dev"
rm -f "$dev_bin"
ln "$root/target/debug/bilibi-web" "$dev_bin" 2>/dev/null \
    || cp "$root/target/debug/bilibi-web" "$dev_bin"
echo serve > "$state"
step start 'starting the app' python3 scripts/dev-process.py start
