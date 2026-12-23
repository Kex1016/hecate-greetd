#!/usr/bin/env bash
# attic.sh snapshot <file>: record the store paths there are before a build.
# attic.sh push <file>:     push every store path that appeared since then to CakeOS's Attic
#                           cache (ATTIC_ENDPOINT, ATTIC_CACHE, ATTIC_TOKEN).
#
# The cache is the one CakeOS machines already pull from (Kex1016/cakeos
# modules/cakeos/cakeos-cache.json), so whatever CI built here (the crane dependency builds
# included, which no system closure holds) is a download for the next run, `nix develop` and
# a local build. Paths cache.nixos.org already has are left out by attic itself.
set -euo pipefail

store_paths() { find /nix/store -mindepth 1 -maxdepth 1 ! -name '*.drv' ! -name '*.lock' ! -name '.*' | sort; }

case "$1" in
snapshot)
    store_paths > "$2"
    ;;
push)
    if [ -z "${ATTIC_TOKEN:-}" ]; then
        echo "::notice title=No ATTIC_TOKEN::built, but nothing was pushed to the cache."
        exit 0
    fi
    new=$(mktemp)
    store_paths | comm -13 "$2" - | while read -r path; do
        # Only complete, registered paths (a failed build can leave a directory behind).
        nix-store --check-validity "$path" 2> /dev/null && echo "$path"
    done > "$new"
    echo "$(wc -l < "$new") new store paths."
    [ -s "$new" ] || exit 0
    attic=$(nix build --no-link --print-out-paths --inputs-from . nixpkgs#attic-client)
    # The token only lives in this step's environment and the client's config on the runner.
    "$attic/bin/attic" login --set-default ci "$ATTIC_ENDPOINT" "$ATTIC_TOKEN" > /dev/null
    # The cache is a convenience, not a gate: a push that times out (os error 110 when many
    # runners upload at once) is retried with fewer parallel uploads (attic skips what already
    # arrived), then left as a warning so a green build stays green.
    for jobs in 4 2 1; do
        if "$attic/bin/attic" push --jobs "$jobs" --stdin "ci:$ATTIC_CACHE" < "$new"; then
            exit 0
        fi
        echo "push with $jobs parallel uploads failed"
        [ "$jobs" = 1 ] || sleep 30
    done
    echo "::warning title=Cache push failed::built, but not everything reached the cache."
    ;;
*)
    echo "usage: $0 snapshot|push <file>" >&2
    exit 2
    ;;
esac
