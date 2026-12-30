#!/usr/bin/env bash
# The mounted-container gates for a Domain or Extension repository's CI. Run it
# from a Platform checkout with the container already mounted at
# apps/<domains|extensions>/<container>. See docs/domain-ci/README.md for the
# phase requirements and the build profile used by each workflow.
set -euo pipefail
root=$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")/.." && pwd -P)
cd "$root"
build=${DOMAIN_CI_BUILD:-release}
phase=${DOMAIN_CI_PHASE:-all}
case "$phase" in
  all|lint|build) ;;
  *) echo "DOMAIN_CI_PHASE must be all, lint or build (got ${phase})" >&2; exit 1 ;;
esac
if [[ "$phase" != lint ]]; then
  : "${DATABASE_URL:?DATABASE_URL must name an empty PostgreSQL 18 database}"
fi
case "$build" in
  check|release) ;;
  *) echo "DOMAIN_CI_BUILD must be check or release (got ${build})" >&2; exit 1 ;;
esac
# Debug info dominates compile and link time, and the boot checks do not read it.
if [[ "$build" == check ]]; then
  export CARGO_PROFILE_DEV_DEBUG="${CARGO_PROFILE_DEV_DEBUG:-0}"
fi
# Share build output across the composed workspace and any standalone walkthrough workspace.
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$root/target}"
step() { printf '\n== %s\n' "$*"; }
# The stylesheet is built once here, as ./bilibi does. Without it the UI crate
# builds it itself and recompiles, with every crate that uses it, whenever any
# file under apps changes, a mounted checkout included.
export BILIBI_DEV_CSS="${BILIBI_DEV_CSS:-$root/.local/dev/app.css}"

step 'Discovery, stylesheet and Cargo.lock'
python3 scripts/check.py prepare

# This proves the lock resolves and the mounted composition is pinnable.
step 'Pin the mounted composition'
python3 scripts/discover-modules.py --pin
cat .local/composition/manifest.txt

if [[ "$phase" != build ]]; then
  # The checks an author runs with ./bilibi check.
  step "Source rules, format and lint (profile: ${build})"
  python3 scripts/check.py rules lint
fi
if [[ "$phase" == lint ]]; then
  exit 0
fi

# Optional Cargo target arguments let a mounted CI build its own proof binaries
# with the app in one feature-unified build. Keep the app explicitly selected.
build_targets=(-p bilibi-web)
if (( $# )); then
  build_targets+=(--bin bilibi-web "$@")
fi

if [[ "$build" == release ]]; then
  # Clippy (--all-targets) already checks every workspace member including
  # disposable walkthrough fixtures; absent extra targets, release builds only the app.
  step 'Locked release build of the composed app'
  cargo build --release --locked "${build_targets[@]}"
  app="${CARGO_TARGET_DIR:-$root/target}/release/bilibi-web"
else
  # Clippy only typechecks. The boot checks need a binary, and a debug build
  # is enough on a pull request; main and tags still prove the release binary.
  step 'Debug build of the composed app for the boot checks'
  cargo build --locked "${build_targets[@]}"
  app="${CARGO_TARGET_DIR:-$root/target}/debug/bilibi-web"
fi
if [[ ! -x "$app" ]]; then
  echo "The gates did not produce an executable at ${app}" >&2
  exit 1
fi

# After the build, in its profile, so Cargo compiles only the tested crates again.
step 'Small tests of money and permission rules'
if [[ "$build" == release ]]; then
  python3 scripts/check.py test --release
else
  python3 scripts/check.py test
fi

step 'Browser write contracts are available to AI Connect'
"$app" page-writes

step 'Migrate a fresh database and apply the production seeds'
"$app" migrate
# This disposable boot uses HTTP loopback, so install it explicitly as Dev.
BILIBI_ENV=development "$app" seed-production

step 'Boot the composed app and load /'
port=${DOMAIN_CI_PORT:-3000}
BIND_ADDR="127.0.0.1:$port" APP_ORIGIN="http://localhost:$port" "$app" run &
server=$!
trap 'kill "$server" 2>/dev/null || true' EXIT
for _ in $(seq 1 60); do
    kill -0 "$server" 2>/dev/null || { echo 'The app exited during boot (module graph, contribution or migration refusal)' >&2; exit 1; }
    status=$(curl -s -o /dev/null -w '%{http_code}' -H "Host: localhost:$port" "http://127.0.0.1:$port/" || true)
    [[ $status =~ ^(200|30[1-8])$ ]] && break
    sleep 1
done
[[ $status =~ ^(200|30[1-8])$ ]] || { echo 'GET / never answered' >&2; exit 1; }
echo "GET / answered $status"
kill "$server"
wait "$server" || true
trap - EXIT

step 'Page budget: statements and size of every menu page'
python3 scripts/page-budget.py "$app"
