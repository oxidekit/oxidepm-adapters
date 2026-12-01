#!/bin/sh

interval=${1:-15}
case "$interval" in
    *[!0-9]*) interval=0 ;;
esac
if [ "$#" -gt 1 ] || ! [ "$interval" -gt 0 ] 2>/dev/null; then
    echo "usage: feed-guard.sh [interval-seconds]" >&2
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

publish() {
    reply=$(oxidepm --json guard status) || return 1
    tmp=$(mktemp -- "$sources/.machine.XXXXXX") || return 1
    printf '%s\n' "$reply" | jq -e -s '
        select(length == 1) | .[0].result |
        select(type == "object" and
            (.schema_version | type == "number" and . >= 2 and floor == .) and
            (.state | type == "string") and (.metrics | type == "object"))
    ' > "$tmp" &&
        chmod 600 -- "$tmp" &&
        mv -fT -- "$tmp" "$sources/machine.json"
}

failures=0
while :; do
    if publish; then
        failures=0
    else
        cleanup
        tmp=
        failures=$((failures + 1))
        if [ "$failures" -eq 3 ]; then
            echo "feed-guard: could not publish Guard status after three attempts" >&2
            exit 1
        fi
    fi
    tmp=
    sleep "$interval" || exit 1
done
