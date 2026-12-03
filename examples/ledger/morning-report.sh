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

mismatches=0
after=
verify_pages=0
while :; do
    if [ "$verify_pages" -ge 100 ]; then
        printf '%s\n' 'Artifact verification exceeded 100 pages.' >&2
        exit 1
    fi
    verify_pages=$((verify_pages + 1))

    set -- --root "$root"
    if [ -n "$after" ]; then
        set -- "$@" --after "$after"
    fi
    verify_code=0
    oxidepm --json artifacts verify "$@" > "$staging/verify" || verify_code=$?
    case "$verify_code" in
        0|1|4) ;;
        *) exit "$verify_code" ;;
    esac

    jq -ces --arg root "$root" --arg after "$after" \
        --argjson code "$verify_code" --argjson total "$mismatches" '
        def valid_cursor:
            if type == "string" then
                length > 0 and utf8bytelength <= 1024 and index("\u0000") == null
                and (split("/") | all(.[]; . != "" and . != "." and . != ".."))
            else false end;

        if length == 1 then .[0].result else error("expected one verification reply") end
        | if type != "object" or .root != $root or (.complete | type) != "boolean"
             or (has("chain_error") | not)
          then error("invalid artifact verification result") else . end
        | if .chain_error != null then error("artifact manifest chain check failed") else . end
        | .mismatch_count as $count
        # Keep the sum within the integer range that jq can represent exactly.
        | if ($count | type) != "number" or ($count | tostring | test("^[0-9]+$") | not)
             or $count > (9007199254740991 - $total)
          then error("invalid artifact mismatch count") else . end
        | (if $count > 0 then 4 elif .complete then 0 else 1 end) as $expected
        | if $code != $expected then error("inconsistent artifact verification exit status") else . end
        | if .complete then
              if .next_after == null then . else error("unexpected artifact verification cursor") end
          elif (.next_after | valid_cursor) and .next_after > $after then .
          else error("artifact verification did not return a usable advancing cursor") end
        | {total: ($total + $count), next_after}
    ' "$staging/verify" > "$staging/verify-page"

    mismatches=$(jq -er '.total' "$staging/verify-page")
    # Keep any trailing newlines in the cursor through command substitution.
    after=$(jq -er '(.next_after // "") + "."' "$staging/verify-page")
    after=${after%.}
    [ -n "$after" ] || break
done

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
