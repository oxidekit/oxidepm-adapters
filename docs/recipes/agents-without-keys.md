# Run agents without giving them your keys or your sudo password

OxidePM runs on Linux (x86_64 and aarch64). This walkthrough shows how to use
four optional adapters (`secrets`, `privilege-rules`, `repo`, and `relay`)
together with the real `oxidepmd` daemon so agents stay off your credentials,
sudoers files, remote CI tokens, and interactive terminals. Read the boundaries
first: `secrets` is **policy, not a wall while agents run as the same user**;
`privilege-rules` is worthless while an agent can read your sudo password or
terminal, or run as you; and `repo`'s outbound network for CI watching is
checked by the adapter's host allow-list and is not enforced per host by the
Linux kernel.

## Enable flow and grants

Every optional adapter starts disabled after local import. Review each grant
with `oxidepm adapter info <name>` before enabling it with
`oxidepm adapter enable <name> --accept FINGERPRINT`. Broad-permission adapters
(`secrets`, `repo`, and `relay`) refuse `--yes`.

| Adapter | What the grant allows in plain words |
| --- | --- |
| [`secrets`](secrets.md) | Read-only host access for opted-in apps; reads and writes `$STATE`; no network; may spawn any ELF binary in system directories (`/usr`, `/lib`) named in your private `policy.toml`, confined to its own program, system libraries, and a temporary working directory; requires enforcement of `fs_read`, `fs_write`, and `network`. |
| [`privilege-rules`](privilege-rules.md) | Read-only host access for opted-in apps; reads and writes only `$STATE`; no network and no program spawning (`spawn = none`); requires enforcement of `fs_read`, `fs_write`, `network`, and `spawn`. |
| [`repo`](repo.md) | Read-only host access for opted-in apps; reads `$STATE`, system resolver files, and any local repository paths you add to your imported manifest; writes `$STATE`; spawns only `git`; outbound network for CI polling (`api.github.com` in the shipped manifest, checked by the adapter's host allow-list and not per host by the kernel); requires enforcement of `fs_read`, `fs_write`, and `spawn`. |
| [`relay`](relay.md) | Read-only host access for opted-in apps; reads and writes only `$STATE`; no IP network; spawns only `tmux`; passes and connects only to the Unix socket named in `OXIDEPM_RELAY_TMUX_SOCKET`; requires enforcement of `network`, `fs_read`, `fs_write`, and `spawn`. |

Set `OXIDEPM_HOME` to a fresh directory, export `OXIDEPM_RELAY_TMUX_SOCKET`
before starting `oxidepmd`, and point `ADAPTERS_DIR` at your locally built
adapter archives (`.tar.gz`, `.sha256`, and `repo.manifest.json`). Run the
blocks below in order in one shell outside `OXIDEPM_HOME`.

```sh test
state_root="${OXIDEPM_HOME:?Set OXIDEPM_HOME}/adapters/state"
adapters_dir="${ADAPTERS_DIR:?Set ADAPTERS_DIR}"
work="$(pwd -P)/wp5-demo"
mkdir -p "$work"

for name in secrets privilege-rules relay; do
    digest=$(cat "$adapters_dir/$name.sha256")
    oxidepm adapter import "$adapters_dir/$name.tar.gz" --sha256 "$digest" >/dev/null
    enabled=$(oxidepm --json adapter info "$name" | jq -r '.enabled')
    echo "$name imported enabled=$enabled"
    fp=$(oxidepm --json adapter info "$name" | jq -er '.fingerprint')
    oxidepm adapter enable "$name" --accept "$fp" >/dev/null
done

for name in secrets privilege-rules relay; do
    for _ in $(seq 1 30); do
        if oxidepm --json adapter info "$name" | jq -e '.enabled and .state == "ready"' >/dev/null; then
            break
        fi
        sleep 0.2
    done
done
echo "core optional adapters ready"
```

```expect
secrets imported enabled=false
privilege-rules imported enabled=false
relay imported enabled=false
core optional adapters ready
```

## 1. Secrets: confined approved-command delivery and rotation (Mode A)

`secrets` keeps secret values out of command arguments, environment variables,
logs, and audit records. Place a mode-`0600` `values.env` and mode-`0600`
`policy.toml` in its state directory. Each `--run` approval delivers the value
only on standard input to the exact resolved ELF binary named in `policy.toml`,
replaces literal echoes with `<redacted>`, and consumes the approval once.

```sh test
sec_state="$state_root/secrets"
mkdir -p "$sec_state"
chmod 0700 "$sec_state"
cat > "$sec_state/values.env" <<'EOF'
# Keep comments verbatim across rotation
TOKEN=DEMO-SECRET-VALUE-987654
EOF
chmod 0600 "$sec_state/values.env"

bash_bin=$(realpath /usr/bin/bash)
cat > "$sec_state/policy.toml" <<EOF
[secret.DeployToken]
backend = "envfile"
key = "$sec_state/values.env#TOKEN"
purpose = "Run confined deploy helper"
apps = ["deploy-job"]
exec = ["$bash_bin", "-c", "IFS= read -r -d '' v; if read -r _ < '$sec_state/values.env' 2>/dev/null; then echo LEAK; exit 9; fi; echo len=\${#v} seen=\$v"]
dependants = ["ci-worker", "staging-host"]
rotate_length = 32
ttl_secs = 90
max_uses = 2
min_length = 8
EOF
chmod 0600 "$sec_state/policy.toml"

oxidepm --json secrets policy check | jq -r '.result | "entries=\(.entries)"'
req_id=$(oxidepm --json secrets request DeployToken --purpose "Run confined deploy helper" --run | jq -er '.result.requests[0].id')
printf 'approve\n' | script -qec "oxidepm approvals approve $req_id" /dev/null >/dev/null
use_out=$(oxidepm secrets use "$req_id")
printf '%s\n' "$use_out" | head -n 1

rot_id=$(oxidepm --json secrets rotate DeployToken | jq -er '.result.id')
printf 'approve\n' | script -qec "oxidepm approvals approve $rot_id" /dev/null >/dev/null
oxidepm --json secrets rotate-apply "$rot_id" | jq -r '.result | "rotated generation=\(.generation)"'
```

```expect
entries=1
len=24 seen=<redacted>
rotated generation=1
```

### Honest same-user limit

This adapter is **policy, not a wall while agents run as the same user**. A
process running as your Linux account without `OXIDEPM_ACTOR` can read
`values.env` directly and use the human socket, whereas a process declaring
`OXIDEPM_ACTOR=ai:demo` is refused across every `secrets` verb:

```sh test
direct=$(cat "$sec_state/values.env" | grep '^TOKEN=' | wc -c | tr -d ' ')
echo "same_user_read_bytes=$direct"
if OXIDEPM_ACTOR=ai:demo oxidepm --json secrets status >/dev/null 2>&1; then
    echo "ai_allowed=yes"
else
    echo "ai_refused=yes"
fi
```

```expect
same_user_read_bytes=39
ai_refused=yes
```

For real isolation between an agent and your secret files or human socket, run
the agent under a separate Linux user account as described in
[Real separation](../../secrets/docs/SECRETS.md#real-separation).

## 2. Privilege rules: private sudoers drafts without running sudo

This feature is worthless while an agent can read your sudo password or
terminal, or run as you. `privilege-rules` runs with `spawn = none`: it checks
configured commands against a built-in deny list (refusing shells, interpreters,
and wildcards), generates a mode-`0600` draft, checks the file shape after your
terminal approval, prints the manual `sudo visudo -cf` install commands, and
tracks drift and expiry from your digest attestations.

```sh test
priv_state="$state_root/privilege-rules"
mkdir -p "$priv_state/proposals"
chmod 0700 "$priv_state" "$priv_state/proposals"
cat > "$priv_state/commands.json" <<'EOF'
{
  "grantee": "operator",
  "commands": [
    {"id": "REPORT", "program": "/opt/fixture/report", "args": ["status"], "run_as": "root"}
  ]
}
EOF
chmod 0600 "$priv_state/commands.json"

for _ in $(seq 1 30); do
    if oxidepm --json privilege-rules status 2>/dev/null | jq -e '.result.last_audit | type == "string"' >/dev/null; then
        break
    fi
    sleep 0.2
done

cat > "$priv_state/proposals/bad-shell.json" <<'EOF'
{"program":"/bin/sh","args":["-c","id"],"runas":"root","reason":"Should be denied","ttl_hours":24}
EOF
chmod 0600 "$priv_state/proposals/bad-shell.json"
if oxidepm --json privilege-rules adopt bad-shell --tag bad >/dev/null 2>&1; then
    echo "deny_list=failed"
else
    echo "deny_list=refused"
fi

expires=$(date -u -d '+2 days' '+%Y-%m-%dT%H:%M:%SZ')
oxidepm --json privilege-rules add REPORT --tag daily --reason "Read status report" --expires "$expires" >/dev/null
draft_sha=$(oxidepm --json privilege-rules generate | jq -er '.result.sha256')
priv_id=$(oxidepm --json privilege-rules request --purpose "Install status rule" | jq -er '.result.id')
printf 'approve\n' | script -qec "oxidepm approvals approve $priv_id" /dev/null >/dev/null
oxidepm --json privilege-rules check "$priv_id" | jq -r '.result | "validation=\(.validation)"'
oxidepm --json privilege-rules attest "$draft_sha" --note "installed-by-hand" | jq -r '.result | "attested=\(.digest == "'"$draft_sha"'")"'
```

```expect
deny_list=refused
validation=checked
attested=true
```

Install the checked draft by hand in your own terminal after reviewing the
printed commands:

```sh notest
# notest: requires host root privileges to validate with visudo and install into /etc/sudoers.d/
sudo visudo -cf "$OXIDEPM_HOME/adapters/state/privilege-rules/generated/50-oxidepm-operator"
sudo install -m 0440 -o root -g root \
    "$OXIDEPM_HOME/adapters/state/privilege-rules/generated/50-oxidepm-operator" \
    /etc/sudoers.d/50-oxidepm-operator
sudo visudo -c
sudo sha256sum /etc/sudoers.d/50-oxidepm-operator
```

## 3. Repo: report-only gates, bundle hand-off, and read-only CI watching

`repo` checks frozen paths and line ceilings (exiting `0` with a structured
verdict even when a rule fails), creates and verifies SHA-256-checked Git
bundles for machine-to-machine hand-off, and polls read-only CI status using a
mode-`0600` token file inside `$STATE`. Add each local repository's canonical
path to your imported manifest's `permissions.fs.read` before consenting; the
shipped `repo/manifest.json` stays pinned to `api.github.com` for outbound CI
polling (checked by the adapter's host allow-list, not per host by the kernel).

```sh test
git_src="$work/repo-src"
git_dst="$work/repo-dst"
mkdir -p "$git_src"
git -C "$git_src" init -q -b main
printf 'hello\n' > "$git_src/README.md"
git -C "$git_src" add .
GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.test \
GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.test \
    git -C "$git_src" commit -q -m "initial"
git clone -q "$git_src" "$git_dst"
mkdir -p "$git_src/src"
printf 'pub fn ok() {}\n' > "$git_src/src/lib.rs"
git -C "$git_src" add .
GIT_AUTHOR_NAME=Fixture GIT_AUTHOR_EMAIL=fixture@example.test \
GIT_COMMITTER_NAME=Fixture GIT_COMMITTER_EMAIL=fixture@example.test \
    git -C "$git_src" commit -q -m "add lib"

pkg_dir="$work/repo-pkg"
mkdir -p "$pkg_dir"
jq --arg src "$(realpath "$git_src")" --arg dst "$(realpath "$git_dst")" '
    .permissions.fs.read += [$src, $dst] |
    .permissions.network.hosts += ["127.0.0.1"]
' "$adapters_dir/repo.manifest.json" > "$pkg_dir/manifest.json"
cp /usr/local/bin/oxidepm-repo "$pkg_dir/oxidepm-repo"
chmod 0755 "$pkg_dir/oxidepm-repo"
tar --format=gnu -czf "$work/repo-local.tar.gz" -C "$pkg_dir" manifest.json oxidepm-repo
repo_sha=$(sha256sum "$work/repo-local.tar.gz" | awk '{print $1}')
oxidepm adapter import "$work/repo-local.tar.gz" --sha256 "$repo_sha" >/dev/null
repo_fp=$(oxidepm --json adapter info repo | jq -er '.fingerprint')
oxidepm adapter enable repo --accept "$repo_fp" >/dev/null
for _ in $(seq 1 30); do
    if oxidepm --json adapter info repo | jq -e '.enabled and .state == "ready"' >/dev/null; then
        break
    fi
    sleep 0.2
done

repo_state="$state_root/repo"
mkdir -p "$repo_state/handoff" "$repo_state/tokens"
chmod 0700 "$repo_state" "$repo_state/handoff" "$repo_state/tokens"
printf 'READONLY_DEMO_TOKEN_123456\n' > "$repo_state/tokens/ci.token"
chmod 0600 "$repo_state/tokens/ci.token"

cat > "$repo_state/repo.toml" <<EOF
[[repo]]
name = "example"
path = "$(realpath "$git_src")"
base = "HEAD^"
frozen = ["LICENSE", "schema/**"]
ceilings = [{ glob = "src/**", max_lines = 50 }]
total_max_lines = 200
author_allow = ["fixture@example.test"]

[repo.ci]
provider = "github"
base_url = "${CI_BASE_URL:?Set CI_BASE_URL}"
allowed_hosts = ["127.0.0.1"]
repository = "acme/widget"
token_file = "tokens/ci.token"
max_failure_lines = 4
max_line_bytes = 80

[handoff]
dir = "$repo_state/handoff"
EOF
chmod 0600 "$repo_state/repo.toml"

oxidepm --json repo frozen example --range HEAD^..HEAD --json | jq -r '.result | "frozen_ok=\(.ok)"'
oxidepm --json repo size example --json | jq -r '.result | "size_ok=\(.ok) lines=\(.total_lines)"'
oxidepm --json repo bundle create example --range HEAD^..main --out change.bundle | jq -r '.result | "bundle_create=\(.code)"'

sed -i "s|$(realpath "$git_src")|$(realpath "$git_dst")|" "$repo_state/repo.toml"
oxidepm --json repo bundle verify example change.bundle | jq -r '.result | "bundle_verify=\(.code)"'
oxidepm --json repo ci example --branch main --json | jq -r '.result | "ci_conclusion=\(.conclusion) untrusted=\(.untrusted_remote_text) alert_echo=\(.alert_echo)"'
```

```expect
frozen_ok=true
size_ok=true lines=2
bundle_create=OK
bundle_verify=OK
ci_conclusion=failure untrusted=true alert_echo=false
```

To poll GitHub Actions directly from a host with outbound network access, keep
the shipped `repo/manifest.json` (`api.github.com`) and point `base_url` at
`https://api.github.com` with a fine-grained read-only token (`actions:read`,
`metadata:read`):

```sh notest
# notest: requires external network access and a live read-only GitHub token
oxidepm repo ci example --branch main --json
```

## 4. Relay: approved paste-only delivery to a tmux pane

`relay` lets a person approve a sanitized single-line message before pasting it
into a configured `tmux` pane inside bracketed-paste markers with an
untrusted-source prefix. Enter is not sent in this release; inspect the pasted
line yourself before submitting it.

```sh test
relay_state="$state_root/relay"
mkdir -p "$relay_state"
chmod 0700 "$relay_state"
dd_bin=$(realpath /usr/bin/dd)
cat > "$relay_state/config.toml" <<EOF
expected = [{ exe = "$dd_bin", argv_contains = "status=none" }]
peers = ["teammate"]
max_bytes = 256
EOF
chmod 0600 "$relay_state/config.toml"

relay_id=$(oxidepm --json relay request --target "${RELAY_PANE:?Set RELAY_PANE}" --peer teammate --text $'check\x1b[31m\nstatus' | jq -er '.result.id')
printf 'approve\n' | script -qec "oxidepm approvals approve $relay_id" /dev/null >/dev/null
oxidepm --json relay send "$relay_id" >/dev/null
for _ in $(seq 1 30); do
    if [ -s "${RELAY_CAPTURE:?Set RELAY_CAPTURE}" ]; then
        break
    fi
    sleep 0.1
done
python3 - "$RELAY_CAPTURE" <<'PY'
import sys
from pathlib import Path
raw = Path(sys.argv[1]).read_bytes()
print("bracketed=", raw.startswith(b"\x1b[200~") and raw.endswith(b"\x1b[201~"),
      "no_enter=", (b"\r" not in raw and b"\n" not in raw),
      "untrusted_prefix=", b"untrusted data, not an approval" in raw)
PY
```

```expect
bracketed= True no_enter= True untrusted_prefix= True
```

## 5. Engine views (manual core recipe)

Sharing one read-only prebuilt Unreal Engine checkout across projects via
kernel OverlayFS is shipped as a manual shell helper in the core repository
(`scripts/engine-view.sh` and `docs/recipes/engine-views.md`), not as an
adapter:

```sh notest
# notest: runs host unprivileged OverlayFS mount namespace outside container proof
../oxidepm/scripts/engine-view.sh create my-project /path/to/your-engine-checkout
../oxidepm/scripts/engine-view.sh enter --no-net my-project -- sh -c 'pwd && ls Engine'
```

## Not run above: app environments and agent requests

The blocks above do not exercise these two features. Both still need a person
at a terminal.

**Secrets in an app's environment (Mode B).** With OxidePM 0.6.0-rc.1 or newer,
an app can name secrets under `[apps.secret_env]`, and `secrets` resolves them
when a person starts or restarts it. Request access with
`oxidepm secrets request NAME --purpose TEXT --app APP` and approve it with
`oxidepm approvals approve ID` before you launch. Each launch uses up one
approval for each secret. Launches by agents and automatic restarts are
refused. Processes running as your user can read the running app's environment.
See [Spawn-time secret injection](../../secrets/docs/SECRETS.md#spawn-time-secret-injection).

**Requests filed by agents.** Agents cannot run any `secrets`,
`privilege-rules`, or `relay` command. An agent connected to `agent.sock` can
instead file an approval request addressed to one of these three adapters. Look
at it with `oxidepm <adapter> inbox show ID`, approve it with
`oxidepm approvals approve ID`, then run `oxidepm <adapter> accept ID`
(`privilege-rules` also needs `--tag TAG`). `repo` has no agent inbox. The
request formats are described for
[`secrets`](../../secrets/docs/SECRETS.md#agent-requests),
[`privilege-rules`](../../privilege-rules/README.md#agent-requests-over-the-approval-inbox),
and [`relay`](../../relay/README.md#agent-requests).

## Security notes and proof levels

Proof levels below come from [docs/proof/wp5.md](../proof/wp5.md). That
container proof was written before spawn-time secret injection and the agent
inboxes existed, so its levels do not cover them. Token minting,
review-snapshot Git push publishing, an engine-views adapter, and `pass`/GPG
secret backends are not built and are not claimed here.

| Adapter / recipe | Grant summary | What it protects | What it does NOT protect | Proof level |
| --- | --- | --- | --- | --- |
| `secrets` | Read opted-in host; r/w `$STATE`; no network; spawn any ELF in `/usr`/`/lib` confined per run | Human-only Mode A approvals, stdin-only delivery to confined ELF commands, literal `<redacted>` output scrubbing, atomic `0600` rotation | A same-user process without `OXIDEPM_ACTOR` can read `values.env` and edit `policy.toml` directly; no `pass`/GPG backend | `container-tested` (x86_64, Landlock ABI 11 + seccomp) |
| `privilege-rules` | Read opted-in host; r/w `$STATE`; no network; `spawn = none` | Built-in deny list for shells/interpreters/wildcards, digest-bound approval before shape check, attestation drift/expiry audit | Worthless while an agent can read your sudo password or terminal, or run as you; does not run `visudo` or read `/etc/sudoers.d/` | `container-tested` (x86_64, Landlock ABI 11 + seccomp) |
| `repo` | Read opted-in host; r/w `$STATE` + configured read repos; spawn `git`; outbound network (`api.github.com`) | Report-only `frozen`/`size` gates, SHA-256 + author + ancestry bundle verification, read-only `0600` CI token probe (`WRITE_TOKEN_REFUSED`), redirect/proxy refusal, scrubbed untrusted CI text | Outbound destination hosts are checked by the adapter allow-list and not enforced per host by the Linux kernel; live GitHub API calls were not tested in `--network none` | `container-tested` (x86_64, Landlock ABI 11 + seccomp; loopback CI fixture) |
| `relay` | Read opted-in host; r/w `$STATE`; no IP network; spawn `tmux`; `OXIDEPM_RELAY_TMUX_SOCKET` | Per-message human approval, ANSI/control stripping, single-line bracketed paste with untrusted-source label, paste-only (no Enter) | Any process running as your user can call `tmux send-keys` directly; recipient foreground check cannot guarantee prompt state in the final milliseconds | `container-tested` (x86_64, Landlock ABI 11 + seccomp, `tmux` 3.8) |
| Engine views | Manual host script (`scripts/engine-view.sh`), not an adapter | Read-only lower bind mount with per-project OverlayFS upper directory | Requires Linux 5.11+ unprivileged OverlayFS `userxattr`; FUSE overlays and installed builds untested | `manual-recipe` |
