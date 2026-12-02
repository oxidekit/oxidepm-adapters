#!/bin/sh
# Run from the bound Artifacts root. Requires jq and GNU coreutils.
set -eu
umask 077

if [ "$#" -ne 4 ]; then
    printf '%s\n' "Usage: $0 LEDGER_STATE LEDGER ARTIFACT_ROOT QUESTIONS_JSON" >&2
    exit 2
fi
state=$1
ledger=$2
root=$3
questions=$4

feeds=$state/feeds/report
mkdir -p -- "$feeds"
staging=$(mktemp -d "$feeds/.refresh.XXXXXXXX")
trap 'rm -rf -- "$staging"' EXIT
trap 'exit 1' HUP INT TERM

oxidepm --json sentinel items > "$staging/sentinel"
jq -ce '.result | if type == "array" then . else error("expected a Sentinel item list") end' \
    "$staging/sentinel" > "$staging/sentinel-items.json"

start=$((($(date +%s) - 86400) * 1000))
added=0
after=
while :; do
    set -- --root "$root"
    if [ -n "$after" ]; then
        set -- "$@" --after "$after"
    fi
    oxidepm --json artifacts list "$@" > "$staging/list"
    page=$(jq -er --argjson start "$start" \
        '.result.rows | map(select(.created >= $start)) | length' "$staging/list")
    added=$((added + page))
    after=$(jq -r '.result.next_after // empty' "$staging/list")
    [ -n "$after" ] || break
done

oxidepm --json artifacts quarantine list --root "$root" > "$staging/quarantine"
quarantined=$(jq -er '.result.plans | map(.files) | add // 0' "$staging/quarantine")

verify_code=0
oxidepm --json artifacts verify --root "$root" > "$staging/verify" || verify_code=$?
case "$verify_code" in
    0|4) ;;
    *) exit "$verify_code" ;;
esac
mismatches=$(jq -er '.result | select(.complete and .chain_error == null) | .mismatch_count' \
    "$staging/verify")
jq -cn --argjson added "$added" --argjson quarantined "$quarantined" \
    --argjson verify_mismatches "$mismatches" \
    '{added: $added, quarantined: $quarantined, verify_mismatches: $verify_mismatches}' \
    > "$staging/artifacts.json"

jq -ce 'if (.open | type) == "array" then . else error("expected an open question list") end' \
    "$questions" > "$staging/questions.json"

for file in sentinel-items.json artifacts.json questions.json; do
    mv -T -- "$staging/$file" "$feeds/$file"
done

oxidepm ledger report "$ledger" --since 24h --format md
