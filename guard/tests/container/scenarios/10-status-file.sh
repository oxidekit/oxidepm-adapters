#!/usr/bin/env bash
source /proof/common.sh

configure 1 1 <<'EOF'
[usage.writers]
notify_levels = [75]
EOF
start_daemon
install_guard
hold maintenance 'Scheduled maintenance' 120
guard_result 0 usage set writers=80 >/dev/null
acquire 0 batch >/dev/null
acquire 10 checks >/dev/null
wait_for 5000 'a populated status file' public_matches '
    .schema_version == 1 and (.holds | length) == 1
    and (.gate.running | length) == 1 and (.gate.queue | length) == 1
    and .usage.meters.writers.percent == 80
'

GUARD_STATUS_FILE="$public" guard-status-schema-test supplied_status_file_matches_the_schema \
    --exact --ignored --nocapture
