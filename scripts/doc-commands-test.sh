#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 ]]; then
    echo "Usage: $0 <Guard proof image>" >&2
    echo 'To build the image and run the recipe, use scripts/guard-container-test.sh --recipe <results-directory>.' >&2
    exit 2
fi

lane=${OXIDEPM_DOCKER_LANE:-guard}
if ! (LC_ALL=C; [[ $lane =~ ^[a-z0-9][a-z0-9-]*$ ]]); then
    echo 'OXIDEPM_DOCKER_LANE must start with a lowercase letter or digit and contain only lowercase letters, digits, and hyphens.' >&2
    exit 2
fi

root=$(cd -- "$(dirname -- "$0")/.." && pwd)
recipe=$root/docs/recipes/guard.md

# Split literals so this list can also be scanned as source.
markers='co-''authored|clau''de|anthro''pic|co''dex|gemi''ni|\bgl''m\b|open''ai|chat''gpt|\bgp''t-|generated'' (by|with)|\bll''m\b'
private_names='ice''root|heart''wood|oxide''kit|block''chain|cos''mos|valida''tors|implementation'' log|revie''wer|oxidepm-''notes|security'' review|ne''o\b|trace-''agent'
private_labels='\bdesign\b|devia''tion|\brow[[:space:]]+[0-9]+\b|\b[A-Z](\.[0-9]+|[0-9]{2,})\b'
private_labels+='|\b(ledger[._-]left''overs?|left''overs?[._-][[:alnum:]]+)\b|\bleft''overs?[[:space:]]*:'
task_ids='\b(AD|AU|BM|CH|CR|FL|FZ|GD|K|LX|OM|RU|RX|SC|SEC|SX|WS|WV)-?[0-9]{2,}[a-z]*\b'
if grep -inE "$markers|$private_names|$private_labels|$task_ids" "$recipe"; then
    echo 'FAIL wording scan' >&2
    exit 1
else
    result=$?
    if [[ $result != 1 ]]; then
        echo 'FAIL wording scan could not read the recipe' >&2
        exit 1
    fi
fi
echo 'PASS wording scan'

umask 077
work=$(mktemp -d)
container_name=oxd-$lane-${work##*.}
trap 'rm -rf -- "$work"' EXIT
mkdir -m 0755 "$work/blocks"

# Track all fences so examples inside a non-test fence cannot become commands.
if ! awk -v output="$work/blocks" '
    match($0, /^(```+|~~~+)/) {
        marker = substr($0, 1, RLENGTH)
        info = substr($0, RLENGTH + 1)
        gsub(/^[[:space:]]+|[[:space:]]+$/, "", info)
        if (fence == "") {
            fence = marker
            if (info == "sh test") {
                block = sprintf("%s/block-%08d.sh", output, NR)
                print "" > block
                count++
            }
            next
        }
        if (substr(fence, 1, 1) == substr(marker, 1, 1) &&
            length(marker) >= length(fence) && info == "") {
            if (block != "") close(block)
            fence = block = ""
            next
        }
    }
    block != "" { print > block }
    END { if (fence != "" || count == 0) exit 1 }
' "$recipe"; then
    echo 'FAIL command extraction (missing test blocks or unclosed fence)' >&2
    exit 1
fi

cat > "$work/blocks/run.sh" <<'RUNNER'
#!/usr/bin/env bash
set -euo pipefail
export PROOF_WORK
PROOF_WORK=$(mktemp -d "$HOME/doc-commands.XXXXXXXX")
source /proof/common.sh

blocks=(/doc-commands/block-*.sh)
block_index=0
finish() {
    local result=$? line
    trap - EXIT
    cleanup
    if ((block_index < ${#blocks[@]})); then
        line=${blocks[block_index]##*-}
        printf '\nFAIL block at line %d\n' "$((10#${line%.sh}))"
        if [[ -s $PROOF_WORK/failure ]]; then
            cat "$PROOF_WORK/failure"
        fi
        if [[ -f $PROOF_WORK/daemon.log ]]; then
            tail -20 "$PROOF_WORK/daemon.log"
        fi
        block_index=$((block_index + 1))
        for block in "${blocks[@]:block_index}"; do
            line=${block##*-}
            printf 'FAIL block at line %d (earlier block failed)\n' "$((10#${line%.sh}))"
        done
        exit 1
    fi
    exit "$result"
}
trap finish EXIT

export GUARD_ARCHIVE=/proof/guard.tar.gz
GUARD_ARCHIVE_SHA256=$(sha256sum "$GUARD_ARCHIVE")
export GUARD_ARCHIVE_SHA256=${GUARD_ARCHIVE_SHA256%% *}
start_daemon

for block in "${blocks[@]}"; do
    source "$block"
    line=${block##*-}
    printf '\nPASS block at line %d\n' "$((10#${line%.sh}))"
    block_index=$((block_index + 1))
done
RUNNER
chmod a+r "$work/blocks/"*.sh

# Supply the confirmation to a real terminal, only inside the disposable container.
if ! printf 'approve\n' |
    docker run --rm --name "$container_name" --label "oxidepm.lane=$lane" \
        --init --interactive --pull never --network none \
        --mount "type=bind,src=$work/blocks,dst=/doc-commands,readonly" \
        --entrypoint timeout "$1" --kill-after=5s 180s \
        script -qefc 'bash /doc-commands/run.sh' /dev/null > "$work/transcript" 2>&1; then
    cat "$work/transcript" >&2
    echo 'FAIL recipe replay' >&2
    exit 1
fi
blocks=("$work/blocks"/block-*.sh)
tr -d '\r' < "$work/transcript" | awk -v expected="${#blocks[@]}" '
    /^PASS block at line [0-9]+$/ { print; passed++ }
    END {
        if (passed != expected) {
            printf "FAIL recipe replay (%d of %d block results)\n", passed, expected
            exit 1
        }
    }
'
