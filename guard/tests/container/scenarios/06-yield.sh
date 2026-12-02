#!/usr/bin/env bash
source /proof/common.sh

configure 3 3 </dev/null
start_daemon
install_guard
wait_for 5000 'the three-slot pool' public_matches '.slots.build.limit == 3'

guard_result 0 yield start priority --slots 1 >/dev/null
first=$(acquire 0 batch)
second=$(acquire 10 batch)
assert_json 'the second batch ticket must wait for the priority project' "$second" '
    .state == "queued" and .reason == "yield_for_priority"
'
acquire 0 priority >/dev/null

guard_result 0 yield off >/dev/null
wait_for 5000 'the waiting batch ticket to receive a grant' public_matches \
    --arg first "$(jq -er .ticket <<< "$first")" --arg second "$(jq -er .ticket <<< "$second")" '
    .yields == [] and .gate.queue == [] and .slots.build.in_use == 3
    and ([.gate.running[] | select(.project == "batch") | .ticket] | sort) == [$first, $second]
'
