#!/usr/bin/env bash
set -euo pipefail
umask 077

phase=${1:-baseline}
case "$phase" in
    baseline|btrfs|sudoers|negative) ;;
    *) echo "Unknown proof phase: $phase" >&2; exit 2 ;;
esac
proof_user=proof
if [[ $phase == sudoers ]]; then
    proof_user=guardproof
fi
work=$(mktemp -d "/home/$proof_user/guard.XXXXXXXX")
if [[ $phase == btrfs || $phase == sudoers ]]; then
    chmod 0711 "$work" /proof-work
    touch /proof-work/loops
    chmod 0644 /proof-work/loops
fi

scenario_pid=
stop_scenario() {
    if [[ -n $scenario_pid ]]; then
        # timeout forwards the signal to the scenario and its children.
        kill -TERM "$scenario_pid" 2>/dev/null || :
        wait "$scenario_pid" || :
    fi
    exit "$1"
}
trap 'stop_scenario 130' INT
trap 'stop_scenario 143' TERM

rc=0
for scenario in /proof/scenarios/[0-9][0-9]-*.sh; do
    basename=${scenario##*/}
    number=${basename%%-*}
    case "$phase/$number" in
        baseline/0[1-9]|baseline/10|btrfs/1[1-3]|sudoers/14|negative/1[5-8]) ;;
        *) continue ;;
    esac
    name=${basename#*-}
    name=${name%.sh}
    export PROOF_WORK=$work/$name
    mkdir "$PROOF_WORK"
    if [[ $phase == btrfs || $phase == sudoers ]]; then
        chown "$proof_user:$proof_user" "$PROOF_WORK"
    fi
    timeout --kill-after=15s 75s bash "$scenario" > "$PROOF_WORK/scenario.log" 2>&1 &
    scenario_pid=$!
    code=0
    wait "$scenario_pid" || code=$?
    scenario_pid=
    if ((code == 0)); then
        sed 's/^/    /' "$PROOF_WORK/scenario.log" >&2
        printf '\n' >&2
        printf 'PASS %s\n' "$name"
    else
        reason="scenario exited $code"
        if [[ -s $PROOF_WORK/failure ]]; then
            reason=$(< "$PROOF_WORK/failure")
        fi
        for log in "$PROOF_WORK/scenario.log" "$PROOF_WORK/daemon.log" \
            "$PROOF_WORK/home/audit/audit-security.jsonl" \
            "$PROOF_WORK/home/adapters/state/guard/clean-jobs.json" \
            "$PROOF_WORK/home/adapters/state/guard/jobs.jsonl" \
            "$PROOF_WORK/home/adapter-logs/guard/stderr.log"; do
            if [[ -s $log ]]; then
                printf '    %s\n' "${log#"$PROOF_WORK"/}" >&2
                sed 's/^/    /' "$log" >&2
                printf '\n' >&2
            fi
        done
        printf 'FAIL %s: %s\n' "$name" "$reason"
        rc=1
        if [[ $phase != baseline ]]; then
            break
        fi
    fi
done
exit "$rc"
