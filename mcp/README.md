# OxidePM MCP Adapter (`oxidepm-mcp`)

The `mcp` adapter runs a read-only Model Context Protocol (MCP) server over standard input and output (`oxidepm mcp`). It exposes OxidePM daemon health, sandbox status, process status and metrics, redacted process configuration, scrubbed logs, survivor job inspection, adapter security checks, and adapter-owned Approval Inbox operations to MCP clients over newline-delimited JSON-RPC 2.0.

## Security model

The `mcp` adapter is designed for safe unattended use by automated clients:

- **Explicit AI session policy (`ai_driven: true`):** `oxidepmd` allows `OXIDEPM_ACTOR=ai:<label>` callers (and callers connected to `agent.sock`) to open `oxidepm mcp` because the manifest declares `ai_driven: true` with read-only host access (`host.level = "read"`, `host.admission = false`).
- **Pure-class sandbox:** `network = none`, `spawn = none`, `fs.read = []`, `fs.write = []`, `env_pass = []`, `events = []`, and `requires_enforcement = ["fs_read", "fs_write", "network", "spawn"]`. On Linux, Landlock and seccomp enforce every restriction, and `oxidepm adapter enable mcp --yes` succeeds without granting write or network permissions.
- **No secret reveal:** `oxidepm_show` and `oxidepm_describe` always return daemon-redacted views (`<redacted>` / `<set>`). `oxidepm_logs` always requests non-following snapshots scrubbed by the daemon and strips ANSI escape sequences and control characters.
- **Audit attribution:** Every host RPC carries the session caller identity (`end_user`) and is logged in OxidePM's audit trail under `adapter:mcp`.
- **Bounded stdio framing:** Incoming JSON-RPC lines are capped at 256 KiB; oversized or malformed lines return JSON-RPC errors without terminating the session, and stderr diagnostics stay in the daemon's adapter log so stdout remains strictly JSON-RPC 2.0.

## Quick setup

Build, package, import by pinned SHA-256, and enable from source (with `../oxidepm` checked out beside this repository):

```sh
cargo build --release -p oxidepm-adapter-mcp -p oxidepm-adapter-bundle
target/release/oxidepm-adapter-bundle --out target/mcp-bundle \
    --target x86_64-unknown-linux-gnu --url-base https://example.org/adapters --sequence 1 \
    mcp:target/release/oxidepm-mcp

# The archive is named after the version in mcp/manifest.json.
# Import it using its digest from target/mcp-bundle/SHA256SUMS, then enable:
oxidepm adapter import ./target/mcp-bundle/mcp-<version>.tar.gz --sha256 <digest>
oxidepm adapter enable mcp --yes
```

Verify the installed adapter and its enforced sandbox restrictions:

```sh
oxidepm adapter info mcp
```

## Client configuration

Always pass `OXIDEPM_ACTOR=ai:<label>` so OxidePM attributes the session to the connecting client.

### Desktop / IDE MCP clients (`mcpServers` JSON)

```json
{
  "mcpServers": {
    "oxidepm": {
      "command": "oxidepm",
      "args": ["mcp"],
      "env": {
        "OXIDEPM_ACTOR": "ai:assistant"
      }
    }
  }
}
```

### CLI MCP clients (TOML)

```toml
[mcp_servers.oxidepm]
command = "oxidepm"
args = ["mcp"]

[mcp_servers.oxidepm.env]
OXIDEPM_ACTOR = "ai:assistant"
```

### Container or strict isolation setup (`agent.sock`)

For stronger isolation, bind-mount only `agent.sock` (not `daemon.sock`) into the client's container or namespace and point `OXIDEPM_SOCKET` at it:

```json
{
  "mcpServers": {
    "oxidepm": {
      "command": "oxidepm",
      "args": ["mcp"],
      "env": {
        "OXIDEPM_ACTOR": "ai:assistant",
        "OXIDEPM_SOCKET": "/path/to/agent.sock"
      }
    }
  }
}
```

## Tools reference

All tools return structured JSON inside MCP text content blocks and map daemon refusals to structured tool errors (`isError: true`).

| Tool | Read-only | Purpose |
|---|---|---|
| `oxidepm_daemon_status` | Yes | Daemon version, PID, phase, features, audit status, agent socket state, sandbox capabilities, adapter summary, and warnings |
| `oxidepm_doctor` | Yes | Holistic health and security check across daemon, sandbox, audit log, apps, orphan survivors, and adapters |
| `oxidepm_status` | Yes | Managed processes merged with live CPU, RSS memory, process counts, output freshness, holds, health, and policy markers (`name`, `tag`, `state` filters) |
| `oxidepm_show` | Yes | Detailed redacted specification and runtime state for one app by name or numeric ID |
| `oxidepm_describe` | Yes | Resolved command, arguments, cwd, runtime, redacted env keys, and reload spec for one app |
| `oxidepm_logs` | Yes | Non-following scrubbed log snapshot (`lines`: 1..2000 default 100, `stream`: `both` \| `stdout` \| `stderr`) |
| `oxidepm_reap_list` | Yes | List recorded orphan/survivor job groups without sending any signal |
| `oxidepm_adapter_list` | Yes | List installed adapters with parsed manifest summaries, trust, state, crash/strike counts, and yank status |
| `oxidepm_adapter_info` | Yes | Full record for one adapter with parsed `manifest`, `grant`, and `enforced` objects |
| `oxidepm_adapter_check` | Yes | Deterministic security and health audit across all adapters (or one named adapter), checking failed/degraded states, yanked releases, crashes/strikes, unenforced sandbox items, high-privilege grants, and runtime dependencies |
| `oxidepm_adapter_propose` | Proposal | Pre-flight validate an adapter change (`import`, `enable`, `disable`, `remove`, `rollback`), file a digest-bound Approval Inbox request, and return exact human CLI commands |
| `oxidepm_approval_request` | Proposal | Submit a general approval request to the human Approval Inbox |
| `oxidepm_approval_list` | Yes | List approvals requested by `adapter:mcp` (or addressed to handler `mcp`) |
| `oxidepm_approval_show` | Yes | Show one approval owned by `adapter:mcp` by `apr_<32 hex>` ID |
| `oxidepm_approval_cancel` | Cancel | Cancel a pending approval owned by `adapter:mcp` |
| `oxidepm_audit_tail` | Yes | Read bounded recent entries from `audit.jsonl` or `audit-security.jsonl` via the daemon (`limit` 1..500, optional `app`, `actor`, `op`, `since`, `security` filters) |
| `oxidepm_audit_verify` | Yes | Verify the hash chain of retained `audit.jsonl` or `audit-security.jsonl` files via the daemon (optional `security` and `expect_head` checkpoint prefix) |

## Resources reference

| URI / Template | MIME Type | Contents |
|---|---|---|
| `oxidepm://daemon/status` | `application/json` | Daemon health, audit status, and sandbox capabilities |
| `oxidepm://apps` | `application/json` | Merged status and live metrics for all registered apps |
| `oxidepm://adapters` | `application/json` | Installed adapters list with parsed manifest summaries |
| `oxidepm://doctor` | `application/json` | Holistic health and security report |
| `oxidepm://apps/{name}` | `application/json` | Combined redacted `show` and `describe` details for one app |
| `oxidepm://adapters/{name}` | `application/json` | Full adapter details combined with `oxidepm_adapter_check` findings |

## Why mutations stay on the CLI and Approval Inbox

Process lifecycle mutations (`start`, `stop`, `restart`, `delete`, `flush`), adapter management (`import`, `enable`, `disable`, `remove`, `rollback`), builds, and remote deploys intentionally remain outside the MCP server's permissions:

1. Granting `lifecycle`, `admin`, or `admission` host privileges to an MCP server would disqualify it from OxidePM's `ai_driven` session boundary and allow silent privilege escalation if an untrusted log line or prompt influenced a tool call.
2. Instead, MCP clients inspect live state with read-only tools and bridge proposed changes to a person via `oxidepm_adapter_propose` and `oxidepm_approval_request`.
3. An adapter proposal records a SHA-256 digest-bound entry in the daemon's Approval Inbox and returns the commands (`oxidepm approvals show <id>`, `oxidepm approvals approve <id>`, and the adapter command itself) for a person to check and run at a terminal. A general request returns only the `show` and `approve` commands, and carries a digest only when the client supplies one. Approving a request does not run anything by itself.
