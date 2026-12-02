#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 1 || -z $1 ]]; then
    echo 'Usage: spool-manifest.sh OXIDEPM_HOME' >&2
    exit 1
fi
if ! command -v jq >/dev/null; then
    echo 'spool-manifest.sh requires jq' >&2
    exit 1
fi

manifest_dir=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd -P)
IFS= read -r -d '' spool < <(realpath -ez -- "$1/adapters/state/sentinel/alerts")
if [[ ! -d $spool || $spool == *[[:cntrl:]]* ]]; then
    echo 'The canonical Sentinel spool path must be a directory without control characters' >&2
    exit 1
fi
exec jq --arg spool "$spool" '.permissions.fs.read += [$spool]' "$manifest_dir/manifest.json"
