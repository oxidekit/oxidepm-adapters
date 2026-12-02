#!/usr/bin/env bash
source /proof/common.sh

configure 2 2 </dev/null
start_daemon
install_guard
wait_for 5000 'the two-slot pool' public_matches '.slots.build.limit == 2'

# Hold both slots until all other jobs have been admitted to the queue.
cat > job.sh <<'EOF'
set -euo pipefail
if [[ $1 == batch-1 || $1 == batch-2 ]]; then
    until [[ -f ready ]]; do sleep 0.05; done
fi
sleep 0.2
EOF

pids=()
finish_jobs() {
    if ((${#pids[@]})); then
        touch ready
        for pid in "${pids[@]}"; do
            wait "$pid" || :
        done
    fi
    cleanup
}
trap finish_jobs EXIT

launch() {
    local project=$1 job=$2
    guard-run --project "$project" --class build --label "$job" \
        --max-wait 20 --no-fail-open -- bash job.sh "$job" &
    pids+=("$!")
}

launch batch batch-1
launch batch batch-2
wait_for 6000 'both slots to be in use' public_matches '.slots.build.in_use == 2'
launch batch batch-3
launch batch batch-4
launch batch batch-5
wait_for 6000 'the batch backlog' public_matches '[.gate.queue[] | select(.project == "batch")] | length == 3'
launch checks checks-1
launch docs docs-1
wait_for 6000 'all three projects to queue' public_matches '
    .slots.build.in_use == 2
    and ([.gate.queue[].project] | sort) == ["batch", "batch", "batch", "checks", "docs"]
'
touch ready

failed=0
for pid in "${pids[@]}"; do
    wait "$pid" || failed=$((failed + 1))
done
pids=()
[[ $failed == 0 ]] || fail "$failed guard-run jobs failed"
wait_for 5000 'one finished record per wrapper job' jq -es 'length >= 7' "$jobs" >/dev/null
jq -es '
    (map(.label) | sort) == ["batch-1", "batch-2", "batch-3", "batch-4", "batch-5", "checks-1", "docs-1"]
    and all(.[]; .outcome == "done" and .exit_code == 0)
    and all(.[] | select(.project != "batch"); .queue_wait_ms < 8000)
    and ([.[] | select(.label != "batch-1" and .label != "batch-2")]
         | min_by(.granted_at).project != "batch")
' "$jobs" >/dev/null || fail 'the job log did not show seven successful jobs and timely minority grants'
