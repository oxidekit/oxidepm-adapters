no_record() {
    printf '%s\n' 'not stopped (no valid pid record)'
    exit 0
}

[ -f "$record" ] && [ "$(realpath -m -- "$record")" = "$record" ] || no_record
line=$(head -c 129 -- "$record" && printf .) || no_record
# The sentinel preserves the line ending for the byte and line count checks.
line=${line%.}
[ "${#line}" -le 128 ] && [ "$(env LC_ALL=C wc -c < "$record")" -eq "${#line}" ] || no_record
newline='
'
line=${line%"$newline"}
case "$line" in *"$newline"*) no_record ;; esac
set -f
set -- $line
[ "$#" -eq 3 ] || no_record
for number do
    case "$number" in ''|*[!0-9]*|0*) no_record ;; esac
done
pid=$1 pgid=$2 ticks=$3
[ "$pid" -gt 1 ] 2>/dev/null && [ "$pid" -le 2147483647 ] 2>/dev/null || no_record
[ "$pgid" -gt 1 ] 2>/dev/null && [ "$pgid" -le 2147483647 ] 2>/dev/null || no_record

same_process() {
    stat=$(cat "/proc/$pid/stat" 2>/dev/null) || return 1
    # The comm field may contain spaces or closing parentheses.
    rest=${stat##*) }
    [ "$rest" != "$stat" ] || return 1
    set -- $rest
    [ "$#" -ge 20 ] && [ "$3" = "$pgid" ] && [ "${20}" = "$ticks" ]
}

same_process || no_record
env kill -TERM -- "-$pgid" || exit 1
for delay in 1 2 3 4 5; do
    if ! env kill -0 -- "-$pgid" 2>/dev/null; then
        printf 'stopped\n'
        exit 0
    fi
    sleep 1 || exit 1
done
if env kill -0 -- "-$pgid" 2>/dev/null; then
    # The PID must still identify the same process before escalation.
    same_process && env kill -KILL -- "-$pgid" || exit 1
fi
printf 'stopped\n'
