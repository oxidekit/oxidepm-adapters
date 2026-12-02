#!/bin/sh
# Run from a timer with jq installed. The alert itself never waits for this script.
set -eu

snapshot=$(oxidepm sentinel items --json)
ITEMS=$(printf '%s\n' "$snapshot" | jq -ce '
    .result | if type == "array" then . else error("expected a Sentinel item list") end
')
ids=$(printf '%s\n' "$ITEMS" | jq -er '
    map(select(.feedback == null and .severity == "critical") | .id) | unique | join("\n")
')

printf '%s\n' "$ids" | (
    failed=0
    while IFS= read -r id; do
        [ -n "$id" ] || continue
        existing=$(oxidepm explain for "$id" --json)
        if printf '%s\n' "$existing" | jq -e '.result.found == false' >/dev/null; then
            oxidepm explain item "$id" --items "$ITEMS" --async || failed=1
        fi
    done
    exit "$failed"
)
