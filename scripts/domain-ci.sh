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

check_walkthroughs() {
  local shopt_nullglob
  shopt_nullglob=$(shopt -p nullglob || true)
  shopt -s nullglob
  local manifests=(apps/domains/*/fixtures/walkthrough/Cargo.toml apps/extensions/*/fixtures/walkthrough/Cargo.toml)
  eval "$shopt_nullglob"
  if [[ ${#manifests[@]} -eq 0 ]]; then
    return 0
  fi

  local entries
  entries=$(python3 - "${manifests[@]}" <<'PY'
import json, subprocess, sys, tomllib
from pathlib import Path

meta = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--no-deps", "--format-version", "1"], text=True
))
members = set(meta["workspace_members"])
member_manifests = {
    Path(pkg["manifest_path"]).resolve()
    for pkg in meta["packages"]
    if pkg["id"] in members
}

for raw in sys.argv[1:]:
    manifest = Path(raw)
    if manifest.resolve() in member_manifests:
        print(f"{raw}\tmember")
    elif "workspace" in tomllib.loads(manifest.read_text()):
        print(f"{raw}\tworkspace")
    else:
        print(f"{raw}\tunreachable")
PY
  )

  local manifest kind dir
  while IFS=$'\t' read -r manifest kind; do
    [[ -n "$manifest" ]] || continue
    case "$kind" in
      member)
        # Already format-checked and clippy-checked by the root workspace pass above.
        ;;
      workspace)
        dir=$(dirname "$manifest")
        step "Format and lint walkthrough workspace (${manifest})"
        cargo fmt --manifest-path "$manifest" --all -- --check
        if [[ -f "$dir/Cargo.lock" ]]; then
          cargo clippy --manifest-path "$manifest" --workspace --all-targets --locked -- -D warnings
        else
          # Seed from the composed Platform Cargo.lock so Cargo keeps the pinned
          # dependency versions; --locked cannot be used because the root lockfile
          # includes packages outside the walkthrough workspace.
          (
            lockfile="$dir/Cargo.lock"
            trap 'rm -f "$lockfile"' EXIT
            cp "$root/Cargo.lock" "$lockfile"
            cargo clippy --manifest-path "$manifest" --workspace --all-targets -- -D warnings
          )
        fi
        ;;
      *)
        echo "${manifest} is neither a [workspace] root nor a member of the root workspace" >&2
        exit 1
        ;;
    esac
  done <<< "$entries"
}

step 'Discovery refuses any container shape the Platform does not accept'
python3 scripts/discover-modules.py
python3 scripts/discover-modules.py --check

step 'CSS compiles reproducibly and Platform utilities cover the mounted container'
./scripts/build-assets.sh --check --output "$BILIBI_DEV_CSS"

# --locked cannot add the mounted crates to Cargo.lock; plain metadata does, and
# --pin then proves the lock resolves and the mounted composition is pinnable.
step 'Resolve the mounted composition into Cargo.lock and pin it'
cargo metadata --format-version 1 >/dev/null
python3 scripts/discover-modules.py --pin
cat .local/composition/manifest.txt

step 'Only hosts reach the process pool (ADR 38)'
python3 scripts/db-hosts.py

step 'Money is rounded only by the shared rule (ADR 48)'
python3 scripts/money-rounding.py --mounted

step "A business date is the company's day"
python3 scripts/company-day.py --mounted

if [[ "$phase" != build ]]; then
  step "Format and lint every workspace member (profile: ${build})"
  cargo fmt --all -- --check
  cargo clippy --workspace --all-targets --locked -- -D warnings
  check_walkthroughs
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
    [[ $status =~ ^(200|30[1-8])$ ]] && { echo "GET / answered $status"; exit 0; }
    sleep 1
done
echo 'GET / never answered' >&2
exit 1
