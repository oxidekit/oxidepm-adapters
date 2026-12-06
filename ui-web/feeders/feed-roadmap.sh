#!/bin/sh

export LC_ALL=C
name=${1:-}
interval=${2:-60}
case "$name" in
    [!a-zA-Z0-9]*|*[!a-zA-Z0-9_-]*) name= ;;
esac
case "$interval" in
    *[!0-9]*) interval=0 ;;
esac
if [ "$#" -gt 2 ] || [ -z "$name" ] || [ "${#name}" -gt 64 ] ||
    ! [ "$interval" -gt 0 ] 2>/dev/null; then
    echo "usage: feed-roadmap.sh NAME [interval-seconds]" >&2
    exit 2
fi

home=${OXIDEPM_HOME:-${HOME:?set OXIDEPM_HOME or HOME}/.oxidepm}
sources=$home/adapters/state/ui-web/sources
umask 077
mkdir -p -m 700 -- "$sources" || exit 1

tmp=
cleanup() {
    if [ -n "$tmp" ]; then
        rm -f -- "$tmp"
    fi
}
trap cleanup 0
trap 'exit 1' HUP INT TERM

read_page() {
    reply=$(oxidepm --json ledger export "$name" --format json "$@") || return 1
    printf '%s\n' "$reply" | jq -ecs --arg name "$name" '
        def id: type == "string" and test("\\A[A-Za-z0-9][A-Za-z0-9_-]{0,63}\\z");
        select(length == 1) | .[0].result |
        select(type == "object" and .schema_version == 1 and .name == $name and
            (.rows | type == "array" and length <= 100 and all(.[]; .id | id)) and
            has("next_after") and
            (.next_after == null or
                ((.next_after | id) and .next_after == .rows[-1].id)))
    '
}

merge_page() {
    printf '%s\n%s\n' "$1" "$2" | jq -ecs '
        def metadata: del(.rows, .next_after, .generated_at);
        .[0] as $first | .[1] as $next |
        select(($first | metadata) == ($next | metadata) and ($next.rows | length > 0)) |
        $first | .rows += $next.rows | .next_after = $next.next_after |
        select((.rows | map(.id) | unique | length) == (.rows | length))
    '
}

publish() {
    data=$(read_page) || return 1
    while :; do
        # Leave room for the trailing newline.
        [ "${#data}" -lt 196608 ] || return 1
        cursor=$(printf '%s\n' "$data" | jq -r '.next_after // ""') || return 1
        [ -n "$cursor" ] || break
        page=$(read_page --after "$cursor") || return 1
        data=$(merge_page "$data" "$page") || return 1
    done

    tmp=$(mktemp -- "$sources/.roadmap-$name.XXXXXX") || return 1
    printf '%s\n' "$data" > "$tmp" &&
        chmod 600 -- "$tmp" &&
        mv -fT -- "$tmp" "$sources/roadmap-$name.json"
}

failures=0
while :; do
    if publish; then
        failures=0
    else
        cleanup
        failures=$((failures + 1))
        if [ "$failures" -eq 3 ]; then
            echo "feed-roadmap: could not publish the ledger export after three attempts" >&2
            exit 1
        fi
    fi
    tmp=
    sleep "$interval" || exit 1
done
