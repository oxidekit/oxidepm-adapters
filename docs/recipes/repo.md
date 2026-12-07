# Repo reference

OxidePM runs on Linux (x86_64 and aarch64). Full details live in the
[Repo README](../../repo/README.md).

## Purpose

`repo` runs report-only frozen-path and line-ceiling checks on local Git
repositories, creates and verifies SHA-256-checked Git bundles for hand-off
between machines, and polls read-only CI status for configured hosts using a
`0600` token file inside `$STATE`.

## Grant

- **Host:** `read` level on `opted-in` apps (`admission = false`).
- **Events / env / sockets:** none.
- **Filesystem:** reads `$STATE`, `/etc/{resolv.conf,hosts,nsswitch.conf,host.conf,gai.conf}`,
  and any canonical local repository paths you add to your imported manifest;
  writes `$STATE` only.
- **Network:** `outbound` (`api.github.com` in the shipped manifest). Outbound
  destination hosts are checked by the adapter's host allow-list and are
  not enforced per host by the Linux kernel sandbox; proxies and redirects are
  refused by the adapter.
- **Spawn:** named allowlist (`git` only). Requires enforcement of `fs_read`,
  `fs_write`, and `spawn`.

## Config (`<OXIDEPM_HOME>/adapters/state/repo/repo.toml`)

- `[[repo]]`: `name`, `path` (canonical absolute path), optional `base`,
  `frozen` globs, `ceilings` (`{ glob, max_lines }`), `total_max_lines`,
  `author_allow`, `date_min`, `date_max`, `max_bundle_bytes`, `bundle_gates`.
- `[repo.ci]`: `provider = "github"`, `base_url`, `allowed_hosts`,
  `repository`, `token_file` (relative `0600` path inside `$STATE`),
  `timeout_secs`, `max_failure_lines`, `max_line_bytes`, `max_response_bytes`.
- `[handoff]`: `dir` (owner-only directory, e.g. under `$STATE`).

## Verbs

Manifest verb: `repo` (`oxidepm repo frozen NAME [--range A..B] | size NAME | bundle create|verify ... | ci NAME --branch BRANCH [--run ID] [--json]`).

```sh test
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
work="$(pwd -P)/repo-ref"
mkdir -p "$work/src" "$work/pkg"
git -C "$work/src" init -q -b main
printf 'hello\n' > "$work/src/README.md"
git -C "$work/src" add .
GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.test \
GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.test \
    git -C "$work/src" commit -q -m "initial"
git clone -q "$work/src" "$work/dst"
printf 'line\n' > "$work/src/app.txt"
git -C "$work/src" add .
GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.test \
GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.test \
    git -C "$work/src" commit -q -m "add app"

jq --arg src "$(realpath "$work/src")" --arg dst "$(realpath "$work/dst")" '
    .permissions.fs.read += [$src, $dst] |
    .permissions.network.hosts += ["127.0.0.1"]
' "$adapters_dir/repo.manifest.json" > "$work/pkg/manifest.json"
cp /usr/local/bin/oxidepm-repo "$work/pkg/oxidepm-repo"
chmod 0755 "$work/pkg/oxidepm-repo"
tar --format=gnu -czf "$work/repo.tar.gz" -C "$work/pkg" manifest.json oxidepm-repo
digest=$(sha256sum "$work/repo.tar.gz" | awk '{print $1}')
oxidepm adapter import "$work/repo.tar.gz" --sha256 "$digest" >/dev/null
fp=$(oxidepm --json adapter info repo | jq -er '.fingerprint')
oxidepm adapter enable repo --accept "$fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info repo | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done

state="$OXIDEPM_HOME/adapters/state/repo"
mkdir -p "$state/handoff" "$state/tokens"
chmod 0700 "$state" "$state/handoff" "$state/tokens"
printf 'REF_CI_TOKEN_0001\n' > "$state/tokens/ci.token"
chmod 0600 "$state/tokens/ci.token"
cat > "$state/repo.toml" <<EOF
[[repo]]
name = "example"
path = "$(realpath "$work/src")"
frozen = ["LICENSE"]
author_allow = ["fixture@example.test"]

[repo.ci]
provider = "github"
base_url = "${CI_BASE_URL:?Set CI_BASE_URL}"
allowed_hosts = ["127.0.0.1"]
repository = "acme/widget"
token_file = "tokens/ci.token"

[handoff]
dir = "$state/handoff"
EOF
chmod 0600 "$state/repo.toml"

oxidepm --json repo frozen example --range HEAD^..HEAD --json | jq -r '.result.ok'
oxidepm --json repo size example --json | jq -r '.result.total_lines'
oxidepm --json repo bundle create example --range HEAD^..main --out change.bundle | jq -r '.result.code'
sed -i "s|$(realpath "$work/src")|$(realpath "$work/dst")|" "$state/repo.toml"
oxidepm --json repo bundle verify example change.bundle | jq -r '.result.code'
oxidepm --json repo ci example --branch main --json | jq -r '.result | "\(.conclusion) \(.untrusted_remote_text)"'
```

```expect
true
2
OK
OK
failure true
```

## Limits

- `frozen` and `size` are report-only (exit `0` even on failed verdicts).
- `repo ci` is human-only, probes and refuses write-scoped tokens
  (`WRITE_TOKEN_REFUSED`), and marks remote CI output as untrusted text
  (`untrusted_remote_text: true`, `alert_echo: false`).
- Review-snapshot Git push publishing is not built in this cut.
