#!/usr/bin/env bash
set -euo pipefail
umask 077

work=$(mktemp -d "$HOME/guard.XXXXXXXX")
rc=0
for scenario in /proof/scenarios/[0-9][0-9]-*.sh; do
    basename=${scenario##*/}
    name=${basename#*-}
    name=${name%.sh}
    export PROOF_WORK=$work/$name
    mkdir "$PROOF_WORK"
    if timeout --kill-after=5s 75s bash "$scenario" > "$PROOF_WORK/scenario.log" 2>&1; then
        sed 's/^/    /' "$PROOF_WORK/scenario.log" >&2
        printf 'PASS %s\n' "$name"
    else
        code=$?
        reason="scenario exited $code"
        if [[ -s $PROOF_WORK/failure ]]; then
            reason=$(< "$PROOF_WORK/failure")
        fi
        for log in "$PROOF_WORK/scenario.log" "$PROOF_WORK/daemon.log" \
            "$PROOF_WORK/home/adapters/state/guard/jobs.jsonl" \
            "$PROOF_WORK/home/adapter-logs/guard/stderr.log"; do
            if [[ -s $log ]]; then
                printf '    %s\n' "${log#"$PROOF_WORK"/}" >&2
                sed 's/^/    /' "$log" >&2
            fi
        done
        printf 'FAIL %s: %s\n' "$name" "$reason"
        rc=1
    fi
done
exit "$rc"
