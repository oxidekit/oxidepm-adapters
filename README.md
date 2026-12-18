<div align="center">

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/logo-dark.svg">
  <img src="docs/assets/readme/logo-light.svg" alt="OxidePM logo" width="64" height="64">
</picture>

<h1>OxidePM adapters</h1>

<h3>Separate programs that add runtimes, tooling and integrations to OxidePM.</h3>

<p>OxidePM is a process manager for Linux, written in Rust.</p>

<p>
  <a href="https://oxidepm.com/">Website</a> &nbsp;·&nbsp;
  <a href="https://oxidepm.com/docs/">Docs</a> &nbsp;·&nbsp;
  <a href="https://oxidepm.com/adapters/">Adapter catalogue</a> &nbsp;·&nbsp;
  <a href="https://github.com/oxidekit/oxidepm">OxidePM core</a> &nbsp;·&nbsp;
  <a href="https://github.com/oxidekit/oxidepm/blob/prod/SECURITY.md">Security</a>
</p>

<p>
  <a href="https://github.com/oxidekit/oxidepm/releases/latest"><img alt="Latest stable OxidePM release" src="https://img.shields.io/github/v/release/oxidekit/oxidepm?label=OxidePM"></a>
  <a href="https://github.com/oxidekit/oxidepm/releases"><img alt="Latest OxidePM pre-release" src="https://img.shields.io/github/v/release/oxidekit/oxidepm?include_prereleases&label=pre-release"></a>
  <a href="https://github.com/oxidekit/oxidepm-adapters/actions/workflows/ci.yml"><img alt="CI status" src="https://img.shields.io/github/actions/workflow/status/oxidekit/oxidepm-adapters/ci.yml?branch=main&label=CI"></a>
  <img alt="Licence: Apache-2.0" src="https://img.shields.io/badge/license-Apache--2.0-blue">
  <img alt="Linux x86_64 and aarch64" src="https://img.shields.io/badge/Linux-x86__64%20%7C%20aarch64-informational">
</p>

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/assets/readme/tui-dark.svg">
  <img src="docs/assets/readme/tui-light.svg" alt="The ui-tui adapter: the OxidePM Monitor dashboard showing the log of an app" width="720">
</picture>

<sub>The terminal dashboard of the <code>ui-tui</code> adapter showing live process status and logs.</sub>

</div>

<p align="center">
  <a href="#released-and-bundled-adapters">Released adapters</a> ·
  <a href="#preview-adapters">Preview adapters</a> ·
  <a href="#tests">Tests</a> ·
  <a href="#the-notifier">Notifier</a> ·
  <a href="#the-prometheus-exporter">Prometheus exporter</a> ·
  <a href="#the-web-api">Web API</a> ·
  <a href="#the-terminal-dashboard">Dashboard</a> ·
  <a href="#the-runtime-adapters">Runtimes</a> ·
  <a href="#release-bundles">Release bundles</a>
</p>

OxidePM adapters are separate programs that `oxidepmd` starts, supervises and talks to over the
adapter protocol (JSON lines on stdin and stdout). OxidePM runs on Linux only (x86_64 and aarch64, glibc).

The adapters here fall into two groups. Thirteen are **released and bundled**: they ship in the
release archive of OxidePM and are listed in the catalogue. The rest are **previews**: they are
in this repository and build from source, but they are not in the release bundle and not in the
catalogue. See [Released and bundled adapters](#released-and-bundled-adapters) and
[Preview adapters](#preview-adapters).

Install and enable an adapter from an OxidePM release with `oxidepm adapter import --bundled <name> --enable`.
Review the permissions and confirm the grant at the prompt. Bundled imports work offline using
the release checksums. For source builds, check out the core repository next to this one as
`../oxidepm` so Cargo can resolve the shared crates. Building needs Rust 1.94 or later.

## Released and bundled adapters

These are in the release bundle (`oxidepm adapter import --bundled <name>`).

| Directory | What |
|---|---|
| `notifier/` | the `notifier` adapter: Telegram, Discord, Slack and webhook notifications, and the `oxidepm notify` verb |
| `exporter-prometheus/` | the `exporter-prometheus` adapter: `GET /metrics` for Prometheus |
| `ui-web/` | the `ui-web` adapter: the REST API, WebSocket, and local dashboard panels (see the [view reference](docs/recipes/view.md)), and the `oxidepm web` verb |
| `ui-tui/` | the `ui-tui` adapter: the terminal dashboard, the `oxidepm monit` session verb |
| `runtime-node/` | the `runtime-node` adapter: the `node`, `npm`, `pnpm` and `yarn` runtimes |
| `runtime-python/` | the `runtime-python` adapter: the `python` runtime |
| `runtime-go/` | the `runtime-go` adapter: the `go` runtime |
| `runtime-rust/` | the `runtime-rust` adapter: the `rust` and `cargo` runtimes |
| `watch/` | Restarts opted-in apps when their files change |
| `check/` | Checks project readiness and applies optional fixes |
| `init/` | Generates OxidePM project configuration |
| `git-start/` | Clones or updates a Git checkout and prepares it for launch |
| `deploy/` | Deploys and inspects remote Git checkouts over SSH |

Not adapters: `sdk/` (`oxidepm-adapter-sdk`) is the library the adapters share: the main loop of an adapter (handshake, `ping`, events, relayed verbs, `shutdown`, and the session socket of a verb that owns the terminal), `bundle/` builds adapter archives, a catalog and
`SHA256SUMS`, and `runtime-testkit/` is what the integration tests of the runtime adapters share.

## Preview adapters

These are in the repository and build from source. They are not in the release bundle, not in the
catalogue, and `oxidepm adapter import --bundled <name>` does not find them. Treat them as previews:
behaviour and options can change. The grant is what `oxidepm adapter info <name>` shows before you
accept it; this table summarises each manifest.

| Directory | What it does | Grant |
|---|---|---|
| [`guard/`](guard/) | Monitors load, memory, swap and disk space, schedules participating builds by slot and priority, and holds future starts by tag. It reports lane disk usage and btrfs space and supports approval-gated cleanup. | Reads daemon status and lifecycle events for opted-in apps and manages their launch holds. Reads its state directory, procfs metrics and btrfs counters. The default package writes only its state directory, with no network or program spawning. |
| [`sentinel/`](sentinel/) | A service that tracks app health and host measurements by rules, including live app log rules, a login-loop breaker, keyring lock checks, canary detection, and a local would-publish ledger. Commands: `oxidepm sentinel status`, `items`, `sent`, `stats`, `bar`, `resolve`, `wrong`, `attach`, `canary`. See the [Sentinel reference](docs/recipes/sentinel.md). | Lifecycle access to the daemon for opted-in apps, with admission control; lifecycle, log, and approval events (the log grant needs OxidePM 0.5.0-rc.4 or later and its own consent); reads its state directory, `/proc/loadavg` and `/proc/meminfo`; writes its state directory; optional `OXIDEPM_SESSION_BUS` socket; no network; starts no programs. |
| [`sentinel-scan/`](sentinel-scan/) | A service that monitors configured Git repositories for remote changes, pushes, commit-diff leaks, and canary file matches. Command: `oxidepm sentinel-scan`. | Read access to the daemon for opted-in apps; reads `$STATE` and configured repository paths; writes `$STATE`; no network; starts no programs (`spawn = none`); requires enforcement of `network`, `fs_read`, `fs_write`, and `spawn`. |
| [`explainer/`](explainer/) | A service that builds structured evidence bundles, gives threshold-grounded adapter advice, computes daily digests, and can ask an optional local loopback model, or Anthropic's Claude API when you turn it on, for suggestions (model off by default). Commands: `oxidepm explain`, `oxidepm advise`. See the [Explainer reference](docs/recipes/explainer.md). | Read access to the daemon for opted-in apps (makes zero host calls); reads and writes its state directory; outbound network allowed (the adapter client restricts connections to loopback endpoints, and to `api.anthropic.com` when the remote provider is on); passes `OXIDEPM_EXPLAINER_API_KEY` from the daemon; starts no programs. |
| [`ledger/`](ledger/) | A service that keeps named roadmaps (rows with progress, decisions, live feeders, exports, morning reports, and evidence) in an append-only local journal, with stage sign-off through the approval inbox. Command: `oxidepm ledger`. See the [Ledger reference](docs/recipes/ledger.md). | Read access to the daemon for opted-in apps; reads and writes its state directory; no network; starts no programs. |
| [`artifacts/`](artifacts/) | A tool that hashes files into manifests under bound local roots, keeps a protected-paths list, applies approval-gated quarantine and restore, and judges test run results. Command: `oxidepm artifacts`. See the [Artifacts reference](docs/recipes/artifacts.md). | Read access to the daemon for opted-in apps; reads and writes its state directory and the working directory you run it from; no network; starts no programs. |
| [`mcp/`](mcp/) | A read-only Model Context Protocol (MCP) stdio server for inspecting daemon/sandbox health, apps, scrubbed logs, orphan survivors, adapters, and adapter security audits, and filing digest-bound Approval Inbox proposals. Command: `oxidepm mcp`. See [mcp/README.md](mcp/README.md). | `ai_driven` pure-class session tool: read-only access to the daemon for all apps (no admission); no network; no files outside its state directory; starts no programs; requires OS enforcement of `fs_read`, `fs_write`, `network`, and `spawn`. |
| [`secrets/`](secrets/) | Checks secret policy, manages human-only Mode A approvals, delivers a secret on standard input to one confined ELF command, and rotates state-local envfiles. Policy, not a wall while agents run as the same user. Command: `oxidepm secrets`. See the [Secrets reference](docs/recipes/secrets.md). | Read-only host access for opted-in apps; reads and writes `$STATE`; no network; may spawn any system ELF binary (`/usr`, `/lib`) named in private `policy.toml` (confined separately per run); requires enforcement of `fs_read`, `fs_write`, and `network`. |
| [`repo/`](repo/) | Report-only frozen-path and line-ceiling checks, SHA-256 Git bundle hand-off, and read-only CI status watching. Command: `oxidepm repo`. See the [Repo reference](docs/recipes/repo.md). | Read-only host access for opted-in apps; reads `$STATE`, system resolver files, and configured repository paths; writes `$STATE`; spawns only `git`; outbound network (`api.github.com` in shipped manifest, checked by the adapter allow-list and not per host by the kernel); requires enforcement of `fs_read`, `fs_write`, and `spawn`. |
| [`privilege-rules/`](privilege-rules/) | Drafts private `NOPASSWD: NOEXEC:` sudoers rules for operator-selected fixed commands, applies a built-in deny list, requires approval before printing manual `sudo visudo -cf` steps, and audits drift/expiry from attestations. Command: `oxidepm privilege-rules`. See the [Privilege rules reference](docs/recipes/privilege-rules.md). | Read-only host access for opted-in apps; reads and writes `$STATE` only; no network; starts no programs (`spawn = none`); requires enforcement of `fs_read`, `fs_write`, `network`, and `spawn`. |
| [`relay/`](relay/) | Approval-gated, paste-only delivery of sanitized single-line messages into a configured `tmux` pane inside bracketed-paste markers (no Enter). Command: `oxidepm relay`. See the [Relay reference](docs/recipes/relay.md). | Read-only host access for opted-in apps; reads and writes `$STATE` only; no IP network; spawns only `tmux`; passes and connects only to `OXIDEPM_RELAY_TMUX_SOCKET`; requires enforcement of `network`, `fs_read`, `fs_write`, and `spawn`. |
| [`runs/`](runs/) | A tool that runs a program under a wall-time cap and a declared money cap, one active run per campaign, and appends each run to a local record. Commands: `oxidepm runs`, `oxidepm runs-exec` (a dangerous-tier verb). | Read access to the daemon for opted-in apps; reads any file; writes its state directory and the directory you run it in; may start any program; no network |
| [`runs-remote/`](runs-remote/) | A tool that plans and applies approval-gated remote Git deploys, docs publishes, and device launches over SSH, and inspects remote checkouts. Command: `oxidepm runs-remote`. | Read access to the daemon for opted-in apps; reads any file; writes `$STATE`; outbound network; passes and connects `SSH_AUTH_SOCK`; spawns only `ssh`, `rsync`, and `curl`. |
| [`runs-upgrade/`](runs-upgrade/) | A tool that performs approval-gated rolling upgrades of opted-in apps one instance at a time with health gates and rollback. Command: `oxidepm runs-upgrade`. | Lifecycle access to the daemon for opted-in apps; reads any file; writes `$STATE` and `$CWD`; no network; starts no programs (`spawn = none`); requires enforcement of `network` and `fs_write`. |
| [`runs-matrix/`](runs-matrix/) | A preview library (`oxidepm-adapter-runs-matrix`) that plans and judges container smoke matrices against a caller-supplied backend (not a standalone adapter binary). | Library crate (no adapter manifest or daemon grant). |
| [`unreal/`](unreal/) | A tool and runtime that run Unreal Engine build tools, commandlets and packaged games with standard flags, a time limit and a JSON result. Tested against stand-in programs only, not a real engine install. Command: `oxidepm unreal`. | Read access to the daemon for all apps; reads any file; writes the directory you run it in and its state directory; may start any program; no network; requires enforcement of `network` and `fs_write`. |

`runs` and `unreal` start programs and read widely, so read their grants carefully before you enable them.

Follow [Keep a shared build machine healthy](docs/recipes/guard.md) in order to try Guard in a fresh OxidePM home.
Follow [Run an agent fleet safely](docs/recipes/agent-fleet.md) to try Sentinel, Explainer, Ledger, Artifacts, and the Web dashboard panels together, or read the short reference pages for [Sentinel](docs/recipes/sentinel.md), [Explainer](docs/recipes/explainer.md), [Ledger](docs/recipes/ledger.md), [Artifacts](docs/recipes/artifacts.md), and [View](docs/recipes/view.md).
Follow [Run agents without giving them your keys or your sudo password](docs/recipes/agents-without-keys.md) to try Secrets, Privilege rules, Repo, and Relay together, or read the short reference pages for [Secrets](docs/recipes/secrets.md), [Repo](docs/recipes/repo.md), [Privilege rules](docs/recipes/privilege-rules.md), and [Relay](docs/recipes/relay.md).

<a id="try-a-preview-adapter-from-source"></a>

<details>
<summary><b>Try a preview adapter from source</b></summary>

You need the core repository checked out next to this one as `../oxidepm`. OxidePM 0.5.0 and newer
meet the minimum daemon version that each preview adapter declares in its `manifest.json`.
Build the adapter, package it, import the archive and enable it after you review the grant.
For example, with `guard`:

```sh
cargo build --release -p oxidepm-adapter-guard -p oxidepm-adapter-bundle
target/release/oxidepm-adapter-bundle --out target/guard-bundle \
    --target x86_64-unknown-linux-gnu --url-base https://example.org/adapters --sequence 1 \
    guard:target/release/oxidepm-guard
oxidepm adapter import ./target/guard-bundle/guard-<version>.tar.gz --sha256 <digest>
oxidepm adapter info guard
oxidepm adapter enable guard --accept <fingerprint>
```

The `--allow-reserved-name` flag is only for names that core reserves for signed adapters, such as `watch`; the preview adapters do not need it.
The archive is named after the version in `guard/manifest.json`.
Take the digest from `target/guard-bundle/SHA256SUMS` and the fingerprint from the output of
`adapter info`. Each adapter has its own README with its configuration; `guard` and `sentinel`
read an optional `config.toml` from their state directory, so write it before you enable them.
Use `aarch64-unknown-linux-gnu` for an ARM64 host. Use a throwaway `OXIDEPM_HOME` while you try them.

</details>

## Tests

`cargo test` runs the unit tests and the integration tests. The integration tests build and start
the real `oxidepmd` and `oxidepm` of the OxidePM checkout (`../oxidepm`, or `OXIDEPM_CORE_DIR`;
their target directory is `OXIDEPM_CORE_TARGET_DIR`, by default the target directory of that
checkout), package and import adapters from release-style bundles or by their pinned hashes,
enable them, and drive them with the daemon's own lifecycle events. Every test uses a private home.

### Watch and view container proof

Run `scripts/container-wp3a-test.sh <private-work-directory> <cargo-target-directory>` on
x86_64 Linux with Docker, Rust, Python 3 and Landlock ABI 9 or later. Check out OxidePM
alongside this repository as `../oxidepm` and commit the source you want to test.
The runner builds locked release binaries and tests the pinned adapter packages as an
unprivileged user in fresh Debian containers with loopback networking. It checks crash
notifications and recovery, login breaker isolation, keyring approval, redaction, dashboard
authentication and process controls. It also runs the dashboard smoke test when Chromium
can be installed, and tests aarch64 when QEMU is registered. The runner prints the path
to `wp3a-results.json` with the revisions, sandbox capabilities and scenario outcomes.

### Explainer, ledger, artifacts and panels container proof

Run `scripts/container-wp3-test.sh <private-work-directory> <cargo-target-directory>` on
x86_64 Linux with Docker, Rust, Python 3, `jq` and Landlock ABI 9 or later (run
`scripts/container-wp3-test.sh --selftest` to validate the scripts and rules without Docker).
Check out OxidePM alongside this repository as `../oxidepm`. The runner builds locked release
binaries, packages the local adapter archives, and runs the scenarios in a fresh Debian
container with `--network none` as an unprivileged user: Explainer against an in-container
loopback mock model server, Advisor on fixture audit records, Ledger journal/exports/feeders/stage
sign-off/morning report, Artifacts manifests/protected paths/quarantine/restore, the Judge
verdict rules, and the Web dashboard roadmap and presence panels. It copies out
`wp3-result.json` and `wp3-features.json` and runs `oxidepm artifacts judge` against
`scripts/wp3-judge.toml` to judge the run itself; when `docker buildx` and `qemu-aarch64`
are enabled it also runs aarch64 (otherwise it prints `aarch64: SKIPPED (no emulation available)`).
What this proves: **container-tested: the behaviours above ran in a fresh Linux container with
the real daemon**. What this does not prove: no real model, no real remote host, and no real
keyring.

### Secrets, repo, privilege-rules and relay container proof

Run `scripts/container-wp5-test.sh <private-work-directory> <cargo-target-directory>` on
x86_64 Linux with Docker, Rust, Python 3, `jq` and Landlock ABI 9 or later (run
`scripts/container-wp5-test.sh --selftest` to validate the scripts, rules and README command
references without Docker). Check out OxidePM alongside this repository as `../oxidepm`.
The runner builds locked release binaries, packages local adapter archives with `SHA256SUMS`,
and runs seven scenarios as an unprivileged user in a fresh Debian container with `--network none`:
disabled-by-default import and consent checks, `secrets` Mode A approval/confined execution/rotation,
the same-user limit demonstration, `repo` report-only gates and bundle hand-off, `repo ci` against
an in-container loopback stand-in, `privilege-rules` drafts/approvals/attestation/audit, and `relay`
paste-only delivery against a real throwaway `tmux` server. It writes `wp5-result.json` and
`wp5-features.json` and judges the run with `oxidepm artifacts judge` against
`scripts/wp5-judge.toml`. See [docs/proof/wp5.md](docs/proof/wp5.md) for the full proof table,
what is not proven, and items that are parked or deferred.

## The notifier

<details>
<summary>Configuration for Telegram, Discord, Slack and webhook notifications</summary>

Import and enable it with `oxidepm adapter import --bundled notifier --enable`. Its configuration is
`config.toml` in its state directory (`oxidepm notify status` prints the path):

```toml
events = ["crash", "restart"]   # empty or absent: every event
min_severity = "warning"        # info | warning | critical
timeout_secs = 10               # per request, 1 to 60

[telegram]
bot_token_env = "OXIDEPM_TELEGRAM_TOKEN"   # read from the daemon's environment; or bot_token = "..."
chat_id = "-100123456789"

[discord]
webhook_url = "https://discord.com/api/webhooks/..."

[slack]
webhook_url = "https://hooks.slack.com/services/..."

[webhook]
url = "https://example.org/alerts"
secret = "..."   # signs every request: X-OxidePM-Timestamp and X-OxidePM-Signature: v1=HMAC-SHA256(secret, "<timestamp>.<body>")
```

A file that does not parse is an error that `oxidepm notify status` shows; it is never replaced, and
nothing is sent until it is fixed. The file is read again when it changes.

</details>

## The Prometheus exporter

<details>
<summary>Scrape configuration, metrics and access rules</summary>

`exporter-prometheus` is a service with read access to the daemon. It listens on `127.0.0.1:9616`
and, on each scrape, asks the daemon for the status of the apps (`host.request` `Status`; at most
one question a second, however many scrapers there are). Import and enable it with
`oxidepm adapter import --bundled exporter-prometheus --enable`.

```yaml
# prometheus.yml
scrape_configs:
  - job_name: oxidepm
    static_configs: [{ targets: ["127.0.0.1:9616"] }]
    # with a key (below):
    # authorization: { credentials: "the key" }
```

Metrics: `oxidepm_up` (1 when the daemon answered), `oxidepm_processes_total`, and per app, with the
labels `name`, `id` and `mode`, `oxidepm_process_up`, `oxidepm_process_uptime_seconds`,
`oxidepm_process_restarts_total`, `oxidepm_process_memory_bytes` and `oxidepm_process_cpu_percent`.
Label values are escaped. If the daemon cannot be asked (it is stopped, busy, or refused the
request) the answer is HTTP 503 with only `oxidepm_up 0`, never an empty list that looks healthy.

Optional `config.toml` in the adapter's state directory, read when the adapter starts (disable and
enable it again after a change):

```toml
listen = "127.0.0.1:9616"       # an IP address and a port; the default
key = "at least 16 characters"  # required for any address that is not loopback
```

* An address that is not loopback (`0.0.0.0` included) without a `key` is refused: the adapter
  listens nowhere and `adapter info` shows why. With a key, every request needs
  `Authorization: Bearer <key>`; so does a loopback bind that has a key.
* Without a key (loopback only) the `Host` header must be `localhost` or a loopback address with the
  port that is bound, so a web page whose name was re-pointed at `127.0.0.1` cannot read the metrics.
* Nothing but `/metrics` exists. There is no TLS: put a proxy in front for anything but a trusted network.
* The sandbox lets the adapter bind the ports its manifest lists (`network.listen`), which is `9616`
  as shipped. Another port needs a build whose manifest lists it, and a new consent at `enable`.

</details>

## The web API

<details>
<summary>Keys, scope, rate limits and configuration</summary>

`ui-web` is a service with the `lifecycle` level and the scope `opted-in`. It listens on
`127.0.0.1:9615` and answers REST and WebSocket requests by asking the daemon (`host.request`) as the
actor `adapter:ui-web`. The daemon's policy and audit log apply to every call. Import and enable it
with `oxidepm adapter import --bundled ui-web --enable`.

* **A key on every request, loopback included.** Without one, any web page the person visits could
  send POST and DELETE requests to `http://127.0.0.1:9615`. The first start makes a random key in
  `config.toml` (mode 0600, the previous file kept as `config.toml.bak`); `oxidepm web` prints it
  once, `oxidepm web new-key` replaces it (the old one stops working at once) and prints the new
  one. The key travels in the `X-API-Key` header. A browser WebSocket cannot set a header, so it
  may offer the subprotocols `oxidepm.v1` and `oxidepm-key.<key>` (never the URL). Only
  `/api/health`, which answers `{"ok":true}`, needs no key.
* **`Host` must be the bound address** (or `localhost` on a loopback bind, or a name listed in
  `allowed_hosts`), so a page whose name was re-pointed at 127.0.0.1 is refused. **`Origin` must be
  absent or the configured `origin`** on every request that changes something and on the WebSocket
  upgrade. The one configured origin gets CORS answers (a preflight needs no key); nobody else does.
* **Scope.** Only apps that list `ui-web` under `adapters` can be restarted, stopped or reloaded
  (the daemon refuses the others with 403 `E_POLICY_DENIED`); every app can be looked at.
* **No app creation, no delete, no flush** at the default level (`lifecycle`): `POST /api/processes`
  answers 403 with the reason, and the daemon refuses deletes. This is a change from the web server
  that was part of the core. An adapter given the `admin` level creates apps (an absolute `cwd`, a
  valid name, the `runtime` defaulting to `cmd`; nothing is guessed from the directory) and deletes
  them; `DELETE /api/processes/all` needs `{"confirm":"all"}` in the body or `?confirm=all`.
* **`/ws`** carries the daemon's `lifecycle` events (`{"type":"event","kind":"stopped","app":{...},
  "data":{...},"seq":N,...}`), including those made by the CLI or the supervisor, not only by this
  adapter. A client that reads too slowly gets `{"type":"lagged","missed":N}`. At most 16 streams.
* **Logs.** `GET /api/processes/@tag/logs?lines=N` returns the lines of every app with the tag (at most
  16 apps), each marked `[name]`.
* **Rate.** At most 20 requests a second go to the daemon (the daemon allows 50 and strikes an adapter
  that keeps asking over it); the list is asked for once a second however many clients poll it;
  more get 429. Request bodies are limited to 64 KiB, connections to 64.
* There is no `/metrics` (that is `exporter-prometheus`) and no TLS: put a proxy in front for anything
  but a trusted network, and list its host name in `allowed_hosts`.

```toml
# config.toml in the adapter's state directory (read when the adapter starts)
listen = "127.0.0.1:9615"          # an IP address and a port; the sandbox allows the ports of the manifest only
key = "..."                         # made on the first start
origin = "http://localhost:3000"    # optional: the one web page that may call the API
allowed_hosts = ["pm.example.org"]  # optional: names a proxy forwards in the Host header
```

`admin` cannot be requested at `enable` (a level can only be lowered from the manifest's), so the
shipped adapter never has it; an adapter build whose manifest asks for `admin` and an interactive
terminal at `enable` is the way to give it.

</details>

## The terminal dashboard

<details>
<summary>How the dashboard runs and its keys</summary>

`oxidepm monit` is a session verb of the `ui-tui` adapter. Import and enable it with
`oxidepm adapter import --bundled ui-tui --enable`.

The adapter is a tool, not a service: it is started when `oxidepm monit` is run and ends with it.
`oxidepm` hands its own terminal (standard input and output) to the daemon, which starts the adapter
under its sandbox with those two descriptors; the adapter speaks the adapter protocol over a socket
made for the session, so the terminal is free for the dashboard. It holds the `lifecycle` level for
all apps: it can list them, read their logs, and stop and restart them, as the actor `adapter:ui-tui`
(the daemon's policy and audit log apply; a protected app is refused and the refusal is shown). It has
no network, no files and starts no programs.

Keys: `Tab` and `Shift-Tab` switch between Processes, Details and Logs; the arrow keys (or `j` and `k`)
select an app, or scroll the log on the Logs tab, where `PageUp`, `PageDown`, `Home` and `End` also
work; `l` opens the log of the selected app; `s` and `r` ask `y/n` before they stop or restart it;
`q`, `Esc` and `Ctrl-C` leave. The list is asked for again every second, and so is the log while the
Logs tab is open. The answer of the daemon to a stop or restart, and any problem reaching it, is
shown on the bottom line. Whatever an app writes to its log is shown with control characters
replaced, so it cannot move the cursor or change the screen. The terminal is put back (main screen,
cursor, input mode) when the dashboard ends, fails or panics.

It needs a terminal for both input and output and takes no arguments.

</details>

## The runtime adapters

<details>
<summary>runtime-node, runtime-python, runtime-go and runtime-rust</summary>

A runtime adapter tells the daemon what to run for an app whose `runtime` it provides. It returns
data: the steps to run before the app starts (`runtime.prepare`), and the program, arguments and
directory to execute (`runtime.plan`). The daemon runs the steps and starts the app itself, in its
own process group, so the adapter has no network, starts nothing and reads none of your files. The
daemon runs only the programs the manifest lists in `provides.programs`.

Import and enable one with `oxidepm adapter import runtime-node --enable` once it is in the signed
index, or from the bundle of a release with `oxidepm adapter import --bundled --tag runtime
--enable --yes`.

### runtime-node

Provides `node`, `npm`, `pnpm` and `yarn`. `node` runs `node <script> <arguments>`, the script
being relative to the app's directory unless it is an absolute path. `npm`, `pnpm` and `yarn` run
the package script named by the command: `npm run <script> -- <arguments>` (the `--` keeps npm
from taking `--port 80` for an option of its own), `pnpm run <script> <arguments>` and `yarn run
<script> <arguments>`. There are no steps, so an app starts without waiting for a build. The
adapter does not look at the script or at `package.json`: a script that is not there is reported by
node or by the package tool when the app starts, in the app's own log.

### runtime-python

Provides `python`. The command is read like a shell would read it, so `app.py`, `-m uvicorn
app:app --host 0.0.0.0` and `'my script.py'` all work (a file name with a space has to be quoted),
and the app's arguments follow. The interpreter is the `venv` or `.venv` of the app's directory when
it has one, else `python3`, else `python`. The adapter cannot look at your files, so it has the
daemon run the system's Python for a moment, in the app's directory and without the app's own
environment, to say where the virtualenv is. The app is started with `PYTHONUNBUFFERED=1`, so
printed lines reach the log as they are printed.

### runtime-go

Provides `go`. The app is started with `go run <command> <arguments>` in the app's directory; the
command is the package (`.`) or the file (`main.go`). There are no steps: `go run` compiles when the
app starts. Integration tests use a stand-in `go` that records what it was given, so they do not
need the Go toolchain.

### runtime-rust

Provides `rust` and `cargo`; it asks the daemon to run `rustc` and `cargo`, and then the binary they
built (the daemon accepts that one program only when it is an executable file of its own user).
The builds run in the daemon with the app's environment, under a time limit, with the output kept
in `logs/<name>-build.log` and the last lines in the error.

* `rust`: one `.rs` file, compiled with `rustc -O` into `.oxidepm/bin/` of the app's directory and
  run from there.
* `cargo`: `cargo build --release` in the app's directory. The command names the binary to run (a
  workspace can have several), or is `.` for the project's own: the only binary of the package in
  the app's directory, or the one with the package's name, or the only binary of a workspace that
  has no package of its own. `cargo metadata --no-deps` says which binaries the project has and
  where its target directory is, so a workspace, a library with another name than the package and a
  `target-dir` in `.cargo/config.toml` work. A `CARGO_TARGET_DIR` in the app's own environment is
  refused, because the question to cargo is asked without the app's environment; use the
  configuration file.

</details>

## Development and deployment adapters

<details>
<summary>watch, check, init, git-start and deploy</summary>

Import and enable each adapter as needed, for example
`oxidepm adapter import --bundled watch --enable`.

- **watch** restarts an app after a change under a configured path. Add
  `[apps.adapters.watch]` to the app with optional `paths` (default `["."]`),
  `ignore` and `debounce_ms` (default 200).
- **check** adds `oxidepm check [TARGET]`. Use `--strict` to fail on warnings.
  `--fix` can install Node dependencies and create `.env` from a template.
  `--set-env KEY=VALUE` edits `.env`. The write options are limited to projects
  within the current directory. `oxidepm start TARGET --check` opts into preflight.
  The adapter checks for loopback listeners. It warns when sandbox restrictions prevent
  it from determining port availability.
- **init** adds `oxidepm init [DIR]`. It writes a new `oxidepm.config.toml` in the
  project and preserves existing configs. Use `oxidepm --dry-run init [DIR]` to preview.
- **git-start** adds `oxidepm git-start URL [--branch BRANCH]`. It writes checkouts
  under `adapters/state/git-start/clones/`. Use `--install` to install Node dependencies,
  `--allow-scripts` to allow install scripts, `--offline` to use an existing checkout, and
  `--no-start` to prepare it without launching. `--dry-run` prints the plan.
- **deploy** adds `oxidepm deploy HOST` and `oxidepm diff HOST`. Both use noninteractive
  SSH and require an existing known-hosts entry. Deploy pulls from `origin` on the
  remote branch unless `--branch` selects one. `--remote-bin` sets the remote OxidePM
  executable. Restart failures exit with status 3. Both verbs support `--dry-run`.
  The daemon may pass an agent socket through `SSH_AUTH_SOCK` on Linux with Landlock ABI 9 or later.

</details>

## Release bundles

<details>
<summary>Bundle tool, tags and importing an adapter built from source</summary>

OxidePM release archives carry the thirteen released adapters under `share/oxidepm/adapters`.
The preview adapters (`guard`, `sentinel`, `sentinel-scan`, `explainer` (service adapter), `ledger`, `artifacts`, `mcp`, `secrets`, `repo`, `privilege-rules`, `relay`, `runs`, `runs-remote`, `runs-upgrade`, `unreal`) and preview libraries (`runs-matrix`) are not part of them.
The bundle tool writes the archives, `index.json`, and `SHA256SUMS`. The CLI and
daemon verify the catalog and selected archives against `SHA256SUMS` on bundled import.
The release's `checksums.txt` covers the outer archive. A catalog intended for network
distribution needs a signature.

Use `--tag runtime` for the four runtimes, `--tag dev` for `watch`, `check`, and `init`,
`--tag deploy` for `git-start` and `deploy`, `--tag ui` for `ui-web` and `ui-tui`,
`--tag notifier` for `notifier`, or `--tag exporter` for `exporter-prometheus`.
The installer enables only the runtimes with `oxidepm adapter import --bundled --tag runtime --enable --yes`.
`--yes` applies only to pure adapters. To enable an adapter with broader permissions
without a terminal, import it first, review the grant, and use the printed
`oxidepm adapter enable <name> --accept <fingerprint>` command.

### Import an adapter built from source

Build the executable and package it for your machine. For example, on Linux x86_64:

```sh
cargo build --release -p oxidepm-adapter-watch -p oxidepm-adapter-bundle
target/release/oxidepm-adapter-bundle --out target/watch-bundle \
    --target x86_64-unknown-linux-gnu --url-base https://example.org/adapters --sequence 1 \
    watch:target/release/oxidepm-watch
```

The archive is named after the version in `watch/manifest.json`. Use its digest from
`target/watch-bundle/SHA256SUMS`:

```sh
oxidepm adapter import ./target/watch-bundle/watch-<version>.tar.gz --sha256 <digest> --allow-reserved-name --enable
```

The bundle builder takes a catalog URL even for archives you import locally.
The archives are the same bytes for the same inputs. The sequence number of an index must be higher
than that of the last one published, and the index is valid for 90 days (`--valid-days`).

</details>

## License

Licensed under the [Apache License, Version 2.0](LICENSE-APACHE).

Releases up to and including 0.5.0-rc.4 were also offered under the MIT License, and that still applies to copies of those releases.
