#!/usr/bin/env bash
# Used by .github/workflows/publish.yml. Two modes, run as separate workflow steps:
#   crate-publish.sh dry     <crate>   cargo publish --dry-run. Holds no crates.io token.
#   crate-publish.sh publish <crate>   cargo publish --no-verify, then waits for crates.io to serve it.
# The dry run builds and verifies the package, so the publish step skips that second build.
# A crate whose $VERSION is already on crates.io is skipped in both modes.
set -euo pipefail

mode="${1:?mode: dry or publish}"
crate="${2:?crate name}"
version="${VERSION:?VERSION is not set}"
ua="planloop-release (https://github.com/shipyard-media/planloop)"

published() {
  [ "$(curl -s -o /dev/null -w '%{http_code}' -A "$ua" \
    "https://crates.io/api/v1/crates/$1/$version")" = "200" ]
}

wait_for_index() {
  for _ in $(seq 1 60); do
    if published "$1"; then
      # Give the sparse index a moment to catch up with the API.
      sleep 30
      echo "$1 $version is on crates.io."
      return 0
    fi
    sleep 10
  done
  echo "::error::$1 $version did not appear on crates.io within 10 minutes."
  return 1
}

case "$mode" in
  dry | publish) ;;
  *)
    echo "unknown mode: $mode" >&2
    exit 2
    ;;
esac

# Checked before the already-published skip, so a dry run with a token always fails.
if [ "$mode" = dry ] && [ -n "${CARGO_REGISTRY_TOKEN:-}" ]; then
  echo "::error::The dry run must not have the crates.io token."
  exit 1
fi

if published "$crate"; then
  echo "$crate $version is already on crates.io; skipping."
  exit 0
fi

case "$mode" in
  dry)
    echo "== dry run: $crate"
    cargo publish -p "$crate" --locked --dry-run
    ;;
  publish)
    echo "== publish: $crate"
    cargo publish -p "$crate" --locked --no-verify
    wait_for_index "$crate"
    ;;
  *)
    echo "unknown mode: $mode" >&2
    exit 2
    ;;
esac
