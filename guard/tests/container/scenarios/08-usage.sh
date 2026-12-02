#!/usr/bin/env bash
source /proof/common.sh

configure 0 2 <<'EOF'
[usage.writers]
stop_writers_level = 95
stop_writers_tag = "build"
margin_points = 3
EOF
start_daemon
install_guard
register_app writer build
reading=$(guard_result 0 usage set writers=98)
reason=$(jq -er '.automatic_holds[] | select(.tag == "build").reason' <<< "$reading")
wait_for 5000 'the usage hold to reach writer' app_matches writer --arg reason "$reason" '.hold_reason == $reason'
start_app writer
app_matches writer --arg reason "$reason" '.state == "waiting" and .pid == null and .hold_reason == $reason' ||
    fail 'the usage hold did not park the start'

guard_result 0 usage set writers=90 >/dev/null
wait_for 5000 'writer to start after the lower reading' is_running writer
wait_for 5000 'the cleared usage hold in the public snapshot' public_matches '
    .usage.meters.writers.percent == 90 and .holds == []
'
