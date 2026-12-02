#!/usr/bin/env bash
source /proof/common.sh

configure 1 1 <<'EOF'
[retry.unreal]
max_attempts = 3
backoff_seconds = 1
backoff_max_seconds = 1
jitter_percent = 0
EOF
start_daemon
install_guard
wait_for 5000 'the one-slot pool' public_matches '.slots.build.limit == 1'

preset=/proof/unreal-conflict.retry
pattern=$(sed -n '/^pattern=/{s/^pattern=//;p;q;}' "$preset")
[[ -n $pattern ]] || fail 'retry preset has no conflict pattern'
cat > retry-job.sh <<'EOF'
set -euo pipefail
attempt=1
if [[ -f attempts ]]; then
    attempt=$(($(< attempts) + 1))
fi
printf '%s\n' "$attempt" > attempts
if ((attempt <= 2)); then
    printf '%s\n' "$1" >&2
    exit 1
fi
EOF
guard-run --project build --class build --retry unreal --retry-preset "$preset" \
    --max-wait 12 --no-fail-open -- bash retry-job.sh "$pattern"
[[ $(< attempts) == 3 ]] || fail 'the fixture did not succeed on its third attempt'
wait_for 5000 'all three attempt records' jq -es 'length >= 3' "$jobs" >/dev/null
jq -es '
    length == 3 and map(.attempt) == [1, 2, 3]
    and (map(.job_id) | unique) == [.[0].id]
    and map(.outcome) == ["retry_backoff", "retry_backoff", "done"]
    and map(.exit_code) == [1, 1, 0]
' "$jobs" >/dev/null || fail 'the job log did not record two conflict retries followed by success'
