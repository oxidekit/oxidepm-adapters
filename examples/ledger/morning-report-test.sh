#!/bin/sh
set -eu
umask 077

example=$(dirname "$0")/morning-report.sh
fixtures=$(mktemp -d "${TMPDIR:?set TMPDIR to a private temporary directory}/morning-report.XXXXXXXX")
trap 'rm -rf -- "$fixtures"' EXIT
trap 'exit 1' HUP INT TERM

mkdir "$fixtures/bin"
export PATH="$fixtures/bin:$PATH"
cat > "$fixtures/bin/oxidepm" <<'FAKE'
#!/bin/sh
set -eu

bad_args() {
    printf 'Unexpected command or arguments\n' >&2
    exit 99
}

case "$*" in
    '--json sentinel items')
        printf '%s\n' '{"result":[{"id":"new-item"}]}'
        ;;
    '--json artifacts list --root packages')
        printf '%s\n' '{"result":{"rows":[{"created":9007199254740991},{"created":0}],"next_after":null}}'
        ;;
    '--json artifacts quarantine list --root packages')
        printf '%s\n' '{"result":{"plans":[{"files":2},{"files":3}]}}'
        ;;
    '--json artifacts verify --root packages'|'--json artifacts verify --root packages --after '*)
        shift 5
        calls=$(cat "$FIXTURE/calls")
        calls=$((calls + 1))
        printf '%s\n' "$calls" > "$FIXTURE/calls"
        if [ "$calls" -eq 1 ]; then
            [ "$#" -eq 0 ] || bad_args
        else
            [ "$#" -eq 2 ] && [ "$1" = --after ] || bad_args
            if [ -f "$FIXTURE/keep-paging" ]; then
                expected=$(printf 'row-%03d' "$((calls - 1))")
            else
                expected=$(cat "$FIXTURE/$calls.after")
                expected=${expected%.}
            fi
            [ "$2" = "$expected" ] || bad_args
        fi
        if [ -f "$FIXTURE/keep-paging" ]; then
            [ "$calls" -le 101 ] || bad_args
            printf '{"result":{"root":"packages","complete":false,"chain_error":null,"mismatch_count":0,"next_after":"row-%03d"}}\n' "$calls"
            exit 1
        fi
        cat "$FIXTURE/$calls.json"
        exit "$(cat "$FIXTURE/$calls.status")"
        ;;
    'ledger report project --since 24h --format md')
        printf 'Report for project\n'
        ;;
    *) bad_args ;;
esac
FAKE
chmod +x "$fixtures/bin/oxidepm"

setup() {
    export FIXTURE="$fixtures/$1"
    export HOME="$FIXTURE/home" OXIDEPM_HOME="$FIXTURE/oxidepm"
    feeds="$FIXTURE/state/feeds/report"
    mkdir -p "$HOME" "$OXIDEPM_HOME" "$feeds"
    printf '0\n' > "$FIXTURE/calls"
    printf '%s\n' '{"open":[]}' > "$FIXTURE/questions.json"
    printf '%s\n' '[{"id":"old-item"}]' > "$FIXTURE/sentinel-items.json"
    printf '%s\n' '{"added":9,"quarantined":9,"verify_mismatches":9}' > "$FIXTURE/artifacts.json"
    printf '%s\n' '{"open":[{"id":"old-question"}]}' > "$FIXTURE/old-questions.json"
    cp "$FIXTURE/sentinel-items.json" "$FIXTURE/artifacts.json" "$feeds/"
    cp "$FIXTURE/old-questions.json" "$feeds/questions.json"
}

page() {
    number=$1 status=$2 complete=$3 count=$4 next_after=$5
    jq -cn --argjson page "$number" --argjson complete "$complete" \
        --argjson count "$count" --argjson next "$next_after" '
        (if $next == null then 0 else 1 end) as $matched
        | (if $page == 1 then "a-first" else "z-last" end) as $prefix
        | {result: {root:"packages", complete:$complete, chain_error:null, mismatch_count:$count,
                  next_after:$next, checked:($count + $matched), matched:$matched,
                  mismatches:[range($count) | {path:"\($prefix)-\(.)", status:"missing"}],
                  next_path:(if $complete then null else "z-last-0" end),
                  stop_reason:(if $complete then null else "time budget reached" end)}}
    ' > "$FIXTURE/$number.json"
    printf '%s\n' "$status" > "$FIXTURE/$number.status"
}

run_report() {
    "$example" "$FIXTURE/state" project packages "$FIXTURE/questions.json" \
        > "$FIXTURE/stdout" 2> "$FIXTURE/stderr"
}

expect_success() {
    if ! run_report; then
        cat "$FIXTURE/stderr" >&2
        printf '%s: report did not refresh\n' "${FIXTURE##*/}" >&2
        exit 1
    fi
    [ "$(cat "$FIXTURE/calls")" -eq "$1" ]
    [ "$(cat "$FIXTURE/stdout")" = 'Report for project' ]
    jq -e --argjson count "$2" \
        '. == {added:1, quarantined:5, verify_mismatches:$count}' "$feeds/artifacts.json" > /dev/null
    jq -e '. == [{"id":"new-item"}]' "$feeds/sentinel-items.json" > /dev/null
    cmp "$FIXTURE/questions.json" "$feeds/questions.json"
}

expect_failure() {
    if run_report; then
        printf '%s: unexpectedly refreshed the report\n' "${FIXTURE##*/}" >&2
        exit 1
    fi
    [ "$(cat "$FIXTURE/calls")" -eq "$1" ]
    [ ! -s "$FIXTURE/stdout" ]
    cmp "$FIXTURE/sentinel-items.json" "$feeds/sentinel-items.json"
    cmp "$FIXTURE/artifacts.json" "$feeds/artifacts.json"
    cmp "$FIXTURE/old-questions.json" "$feeds/questions.json"
}

case_fixture() {
    setup "$1"
    case "$1" in
        sums_mismatches_across_pages)
            page 1 4 false 2 '"dir/a * [row]\n"'
            page 2 4 true 3 null
            printf 'dir/a * [row]\n.' > "$FIXTURE/2.after"
            expect_success 2 5
            ;;
        completes_in_one_page)
            page 1 0 true 0 null
            expect_success 1 0
            ;;
        continues_after_an_incomplete_match)
            page 1 1 false 0 '"row-a"'
            page 2 4 true 1 null
            printf 'row-a.' > "$FIXTURE/2.after"
            expect_success 2 1
            ;;
        refuses_a_repeated_cursor|refuses_a_decreasing_cursor)
            page 1 1 false 0 '"row-b"'
            next='"row-b"'
            if [ "$1" = refuses_a_decreasing_cursor ]; then
                next='"row-a"'
            fi
            page 2 1 false 0 "$next"
            printf 'row-b.' > "$FIXTURE/2.after"
            expect_failure 2
            ;;
        refuses_more_than_the_page_limit)
            touch "$FIXTURE/keep-paging"
            expect_failure 100
            ;;
        *)
            status=4
            case "$1" in
                refuses_an_invalid_cursor) filter='.result.next_after = "../row"' ;;
                refuses_a_nontext_cursor) filter='.result.next_after = 7' ;;
                refuses_a_missing_cursor) filter='del(.result.next_after)' ;;
                refuses_a_page_without_progress)
                    filter='.result |= (.next_after = null | .checked = 0 | .matched = 0
                              | .mismatch_count = 0 | .mismatches = [])'
                    status=1
                    ;;
                refuses_a_wrong_root) filter='.result |= (.root = "other" | .complete = true | .next_after = null)' ;;
                refuses_a_nonboolean_completion) filter='.result.complete = "true"' ;;
                refuses_a_fractional_count) filter='.result |= (.mismatch_count = 1.5 | .complete = true | .next_after = null)' ;;
                refuses_a_count_that_rounds_to_an_integer)
                    filter='.result |= (.mismatch_count = 1.0000000000000000001 | .complete = true | .next_after = null)'
                    ;;
                refuses_an_unsafe_count) filter='.result |= (.mismatch_count = 9007199254740992 | .complete = true | .next_after = null)' ;;
                refuses_a_chain_error)
                    filter='.result |= (.chain_error = "invalid history" | .next_after = null
                              | .checked = 0 | .matched = 0 | .mismatch_count = 0
                              | .mismatches = [] | .next_path = null | .stop_reason = null)'
                    ;;
                refuses_a_missing_chain_status) filter='.result |= (del(.chain_error) | .complete = true | .next_after = null)' ;;
                refuses_a_command_failure) filter='.'; status=2 ;;
                refuses_a_read_error) filter='{error:"unable to read the manifest"}'; status=1 ;;
                refuses_an_inconsistent_exit_code) filter='.result |= (.complete = true | .next_after = null)'; status=0 ;;
                *) printf 'Unknown case: %s\n' "$1" >&2; exit 2 ;;
            esac
            page 1 "$status" false 1 '"row-a"'
            jq -c "$filter" "$FIXTURE/1.json" > "$FIXTURE/changed.json"
            mv "$FIXTURE/changed.json" "$FIXTURE/1.json"
            expect_failure 1
            ;;
    esac
    printf '%s passed\n' "$1"
}

if [ "$#" -eq 0 ]; then
    set -- sums_mismatches_across_pages completes_in_one_page continues_after_an_incomplete_match \
        refuses_an_invalid_cursor refuses_a_nontext_cursor refuses_a_missing_cursor \
        refuses_a_page_without_progress refuses_a_repeated_cursor refuses_a_decreasing_cursor \
        refuses_a_wrong_root refuses_a_nonboolean_completion refuses_a_fractional_count \
        refuses_a_count_that_rounds_to_an_integer \
        refuses_an_unsafe_count refuses_a_chain_error refuses_a_missing_chain_status \
        refuses_a_command_failure refuses_a_read_error refuses_an_inconsistent_exit_code \
        refuses_more_than_the_page_limit
fi
for fixture do
    case_fixture "$fixture"
done
