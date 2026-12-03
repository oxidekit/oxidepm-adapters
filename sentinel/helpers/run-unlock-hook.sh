#!/bin/sh
# Run approved keyring hooks from the operator's terminal.
set -u
umask 077

config_dir=${XDG_CONFIG_HOME:-"$HOME/.config"}/oxidepm-sentinel-hook
config=$config_dir/hooks.conf
done_list=$config_dir/done
ready=${OXIDEPM_HOME:-"$HOME/.oxidepm"}/adapters/state/sentinel/hooks/ready

if [ ! -t 0 ] || [ ! -t 1 ]; then
    printf '%s\n' 'The Sentinel unlock helper needs a terminal.' >&2
    exit 1
fi
if [ ! -r "$config" ]; then
    printf '%s\n' 'The Sentinel unlock helper needs a readable hooks.conf.' >&2
    exit 1
fi

exec 9>>"$done_list" || exit 1
if ! flock -n 9; then
    printf '%s\n' 'The Sentinel unlock helper could not lock its done list.' >&2
    exit 1
fi
sync -- "$config_dir" 9>&- || exit 1

handle_signal() {
    signal=$1
    name=${signal##*/}
    name=${name%.json}
    case "$name" in
        ''|*[!abcdefghijklmnopqrstuvwxyz0123456789-]*) return ;;
    esac
    [ "${#name}" -le 32 ] || return

    command=
    while IFS= read -r line || [ -n "$line" ]; do
        case "$line" in
            "$name="*) command=${line#*=}; break ;;
        esac
    done < "$config"
    [ -n "$command" ] || return

    approval=$(jq -ser --arg hook "$name" '
        select(length == 1) | .[0]
        | select(type == "object" and keys == ["approval", "consumed_at", "hook", "schema"])
        | select(.schema == 1 and .hook == $hook)
        | select(.consumed_at | type == "number" and . >= 0 and floor == .)
        | .approval | select(type == "string" and test("\\Aapr_[0-9a-f]{32}\\z"))
    ' "$signal" 2>/dev/null 9>&-) || return
    row=$(oxidepm --json approvals show "$approval" 2>/dev/null 9>&-) || return
    printf '%s\n' "$row" | jq -se --arg id "$approval" --arg hook "$name" '
        length == 1 and (.[0] | .id == $id and .state == "consumed"
            and .kind == "sentinel.keyring-unlock" and .subject == $hook
            and .requester == "adapter:sentinel")
    ' >/dev/null 2>&1 9>&- || return

    if grep -Fxq -- "$approval" "$done_list" 9>&-; then
        rm -f -- "$signal" 9>&-
        return
    else
        [ "$?" -eq 1 ] || exit 1
    fi

    # Claim it before execution so a helper restart cannot repeat the command.
    printf '%s\n' "$approval" >&9 && sync -d -- "$done_list" 9>&- || exit 1
    status=0
    timeout --foreground -k 1s 60s sh -c "$command" 9>&- || status=$?
    rm -f -- "$signal" 9>&-
    printf 'Sentinel unlock hook %s: approval %s, command exit %s\n' "$name" "$approval" "$status" >&2
}

while :; do
    for signal in "$ready"/*.json; do
        [ -f "$signal" ] && [ ! -L "$signal" ] || continue
        handle_signal "$signal"
    done
    sleep 3 9>&-
done
