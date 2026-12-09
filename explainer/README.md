# Explainer

Explainer builds evidence bundles, gives local adapter advice, and can ask a local model, or
Anthropic's Claude API if you turn it on, to suggest what to check next.
It runs as an optional OxidePM service on Linux (x86_64 and aarch64 with glibc). The model is
off by default, and the default settings never send anything off the machine.

## Enable and configure

After importing the adapter, review the displayed permissions and accept the displayed
fingerprint.

```sh
oxidepm adapter enable explainer --accept FINGERPRINT
oxidepm explain status
```

The outbound network permission requires explicit consent. `--yes` is refused. Once the
adapter is enabled, edit `<OXIDEPM_HOME>/adapters/state/explainer/config.toml` to turn on the
model. `oxidepm explain status` prints the actual path and shows the current settings, counters
and daily budget. The service reads your changes on the next command. Edit the file directly
to change settings.

All keys are optional. The values below are the defaults.

```toml
[provider]
enabled = false
kind = "chat-completions"             # or "anthropic-messages", see Remote provider
endpoint = "http://127.0.0.1:8091/v1/chat/completions"
model = "local"
timeout_secs = 30                     # 1 to 120
max_output_tokens = 400               # 16 to 1000, remote provider up to 4000
confirm_remote = ""                   # remote provider only
price_in_micro_usd_per_mtok = 0       # remote provider only
price_out_micro_usd_per_mtok = 0      # remote provider only
effort = "low"                        # remote provider only: low, medium or high

[budget]
daily_calls = 20                      # at most 1000
daily_tokens = 100000                 # at most 10000000
per_item_cooldown_secs = 600          # 0 to 86400
monthly_micro_usd = 5000000           # remote spending per UTC month, at most 50000000
```

For a local quick start, run a server that speaks the chat completions protocol, such as
`llama-server`.

```sh
llama-server -m /path/to/model.gguf --host 127.0.0.1 --port 8091
```

In the `[provider]` section set `enabled = true` and set `model` if your server requires a
particular model name. The default endpoint points to that port.

## What the grant allows

Explainer reads and writes its own state directory. The grant allows outbound connections and
lists the loopback names and `api.anthropic.com`. It also passes one environment variable,
`OXIDEPM_EXPLAINER_API_KEY`, from the daemon to the adapter. With the `chat-completions` kind
the adapter connects only to the loopback address and port in its configuration. It connects
to `api.anthropic.com` only when you turn on the remote provider. The kernel does not enforce
the host list in the grant.

The endpoint must be an HTTP or HTTPS URL with a literal loopback address (`127.0.0.0/8` or
`::1`) or `localhost`, and a path that starts with `/v1/`. It may use an explicit port or the
scheme's default port. User names, passwords, query strings and fragments are refused. The
client resolves `localhost` to the two loopback addresses locally, bypasses proxies, refuses
redirects and reads at most 64 KiB of a reply.

## Remote provider

Explainer can send bundles to Anthropic's Claude API at `api.anthropic.com`. This is off by
default. Nothing is sent there until you set every key below and start the daemon with the
API key in its environment.

```toml
[provider]
enabled = true
kind = "anthropic-messages"
endpoint = "https://api.anthropic.com/v1/messages"
model = "claude-haiku-5-5"
confirm_remote = "api.anthropic.com"
price_in_micro_usd_per_mtok = 100000     # 0.10 USD per million input tokens
price_out_micro_usd_per_mtok = 500000    # 0.50 USD per million output tokens

[budget]
monthly_micro_usd = 5000000              # 5 USD per UTC month
```

`claude-opus-5-5` is the stronger choice, at `price_in_micro_usd_per_mtok = 4000000` and
`price_out_micro_usd_per_mtok = 20000000`. The adapter has no built-in prices. Copy them from
the provider's current price list. They are what the spending cap is counted in.

The settings are refused when any of these is missing or wrong:

- `endpoint` must be `https`, on the default port, with the path `/v1/messages`, and its host
  must be in the adapter's manifest host list. User names, passwords, query strings and
  fragments are refused.
- `confirm_remote` must be the exact host name of the endpoint, typed out. It is your consent
  to send bundles to that host.
- `model` must be set. There is no default remote model.
- Both prices must be 1 to 1000000000.

### The API key

The key is read only from the environment variable `OXIDEPM_EXPLAINER_API_KEY`. The manifest
lists the variable, so the daemon passes it to this adapter and to no other. Keep the key in a
password store and start the daemon with it, for example:

```sh
OXIDEPM_EXPLAINER_API_KEY="$(pass oxidepm/explainer-api-key)" oxidepmd
```

The variable must be in the daemon's environment before the daemon starts. A daemon started by
a service manager needs it in that service's environment. Restart the daemon after you change
the key.

The settings file has no place for a key. A `key` entry in it is refused as unknown. The file
sits in the adapter's state directory, which is easy to copy into backups and bug reports. The
environment of the daemon is not. The adapter reads the variable at each call. The key goes
only into the `x-api-key` request header. It never appears in an error, a log line or a reply.
`oxidepm explain status` says only whether the key is set. Without a usable key a run fails with
`no usable API key` before any budget is reserved or any connection is made.

### What is sent

Each call is one `POST https://api.anthropic.com/v1/messages` with the headers `x-api-key`,
`anthropic-version: 2026-10-21` and `content-type: application/json`. The body has five
fields: `model`, `max_tokens` (your `max_output_tokens`), `system` (the fixed system prompt),
`messages` with one user message, the compact bundle JSON described in What is sent, and
`output_config` with your `effort`. No sampling settings, tools or streaming are requested.
Use `oxidepm explain run BUNDLE_ID --dry-run` to see the body size and the destination without
sending.

The client ignores proxy settings, never follows redirects, reads at most 64 KiB of a reply and
has connection and total deadlines. A reply that stopped because the model declined, or because
it reached `max_output_tokens`, is an error and is never used as an answer. Otherwise the text
blocks of the reply go through the same checks as a local answer.

The model thinks before it answers, and that thinking counts against `max_output_tokens`. The
default `effort = "low"` keeps it short. If replies stop with the output limit, raise
`max_output_tokens`, up to 4000. A higher `effort`, `"medium"` or `"high"`, makes the model
think longer, so raise `max_output_tokens` along with it. Every request carries the effort, so
choose a model that accepts it.

The adapter checks the host list itself. The kernel does not enforce it: the sandbox allows
outbound connections but does not limit them to the listed hosts. A kernel rule for this, such
as an outbound port rule or a local proxy, would be a separate change in OxidePM's core and is
not promised here.

### Spending cap

`monthly_micro_usd` is the most remote calls may cost in one UTC calendar month, in millionths
of a US dollar. The default is 5000000 (5 USD) and the most is 50000000 (50 USD). Zero refuses
every remote call. The daily call and token limits apply to remote calls too.

Before each call the worst case is reserved: one input token for every byte of the system
prompt and bundle, plus 64, at the input price, and `max_output_tokens` at the output price,
rounded up to the next millionth of a dollar. The call is refused when the month's spend plus
this reservation would pass the cap. When the reply reports its usage, the real cost replaces
the reservation. A reply without usage, and a failed call, keep the full reservation. The month's
spend is stored in `<state>/budget.json` with the month it belongs to. `oxidepm explain status`
shows the spend, the cap and the month.

## What is sent

A bundle is one JSON document of at most 32 KiB, described by
`schemas/evidence-bundle.schema.json`. The model receives a fixed system prompt and the compact
bundle JSON as its user message. The example below shows a bundle with a single disk reading.

```json
{
  "schema_version": 1,
  "bundle_id": "b-94d4be6a1e049daa",
  "created": 2000,
  "truncated": false,
  "dropped_items": 0,
  "scrubbed": 0,
  "items": [
    {
      "id": "disk:worker",
      "kind": "disk",
      "app": "worker",
      "severity": "warning",
      "first_seen": 1000,
      "last_seen": 2000,
      "facts": {"numbers": {"value": 9}, "enums": {}, "ages": {"open_secs": 1}},
      "evidence_ids": ["disk:1"]
    }
  ],
  "machine": {"load_centi": null, "mem_used_pct": null, "swap_used_pct": null, "disk_free_mib": 80},
  "history": []
}
```

| Part | Content |
| --- | --- |
| `bundle_id` | `b-` and 16 hex digits, a digest of the rest of the bundle |
| `created`, `truncated`, `dropped_items`, `scrubbed` | Time in milliseconds, whether anything was left out, and how many items or fields were left out or replaced |
| `items` | Up to 64 items: `id`, `kind`, `app`, `severity`, `transition`, `first_seen`, `last_seen`, `facts`, `evidence_ids` |
| `facts` | Up to 16 each of `numbers` (counts and readings), `enums` (short lowercase words) and `ages` (seconds) |
| `machine` | Load in hundredths, memory and swap used percent, disk free MiB; each may be empty |
| `history` | Up to 32 earlier verdicts (`resolved` or `wrong`) by item id |

Never included: log lines, text written by an app, environment values, command lines and
paths. Sentinel's free-text detail is not copied. The builder has no field that could carry
them.

Every string is a token of `A-Z a-z 0-9 _ . : -` and at most 64 characters. Fact keys are
lowercase tokens of at most 32 characters. Enum values are lowercase tokens of at most 24
characters. A name that does not fit becomes a stable hashed label (`h-` and 16 hex digits)
so related items still match each other. A fact key that does not fit is dropped. An enum value
that does not fit becomes `other`. Each replacement counts in `scrubbed`.

When a bundle would pass the size cap, the builder keeps items in order of severity, then
most recent, and sets `truncated` with the number of items left out in `dropped_items`.
Evidence ids beyond 16 per item and verdicts beyond 32 are also cut and set `truncated`.

## Storage

`BundleStore` writes `<state>/bundles/<id>.json` and a `manifest.json` with the SHA-256, size
and time of each bundle. The directory is created owner-only and is refused if other users can
write to it. Files are written with an atomic rename. The newest 128 bundles are kept.

Bundle reads check the exact ID format, file size, manifest checksum and bundle schema.
The reader refuses links and checks the bundle ID against its content. The advisor reads
a recent snapshot under a shared lock. Original mount IDs are kept in separate,
owner-only state for the feedback command to print.

## Building from sentinel

Pass the item list from sentinel's JSON result. Feedback becomes a bundle verdict. You can
also pass a machine readings object with `--machine`. The JSON arguments for a bundle build
may total up to 100 KiB.

```sh
items=$(oxidepm sentinel items --json | jq -c '.result')
oxidepm explain bundle build --items "$items"
```

The command prints the stored bundle id. Use `oxidepm explain bundle add BUNDLE_JSON` to store
an existing bundle whose id matches its content. `oxidepm explain bundles` lists stored ids.
Use `oxidepm explain run BUNDLE_ID --dry-run` to preview the request body size and destination.
A preview makes zero calls and spends zero budget.

## Using explanations

Pass the Sentinel items you want Explainer to use, then ask for a suggestion about one item.

```sh
items=$(oxidepm sentinel items --json | jq -c '.result')
oxidepm explain item crash_loop:7 --items "$items"
oxidepm explain for crash_loop:7
```

Add `--async` to `explain item` to return the bundle id as soon as the job is queued.
The service runs up to four background jobs at once and refuses extra jobs with
`busy, try again`. Jobs use the settings in effect when queued and have a deadline of
the provider timeout plus five seconds. A service shutdown drops unfinished jobs and
their budget reservations still count. Dry runs make no model calls and queue no jobs.
The [follow-up script](../examples/explainer/follow-up.sh) can run from a timer to ask
about open critical items. The explainer never touches alerts.

Explanations are suggestions for a person to check. They carry the label
“Model suggestion, unverified.” Use `explain wrong` to record that a suggestion was
wrong. It prints the Sentinel commands you can run separately to mark the associated
items. Mount IDs that were hashed in earlier or imported bundles may be unavailable.

```sh
oxidepm explain wrong EXPLANATION_ID
```

The daily digest counts Sentinel items, feedback and recent transitions even when
the model is off. Use `--since` to set the transition window from `1h` to `30d`. The
default is `24h`. An enabled provider may also attach a suggestion about the open
items, within the same budget. Keep the combined arguments under the daemon’s 128 KiB relay limit.

```sh
sent=$(oxidepm sentinel sent --json | jq -c '.result')
oxidepm explain daily --items "$items" --sent "$sent" --since 24h
```

## Advice

Use `oxidepm advise list-kb` to see the compiled rules and their thresholds.
`oxidepm advise` checks up to 128 recent retained Explainer bundles. Pass audit
decision records and Sentinel sent records as arguments to include them.

```sh
audit=$(oxidepm --json audit --actor human --op restart --since 3d --tail 50)
oxidepm advise --audit "$audit"

sent=$(oxidepm --json sentinel sent)
oxidepm --json advise --audit "$audit" --sent "$sent"
```

Both arguments together may contain up to 100 KiB of JSON. Reduce `--tail` to
fit busy audit histories. Audit input accepts one JSON record per line or a JSON
array. Sentinel input accepts the `sent` JSON reply or its result array. If the
sent history is too large, pass a smaller array of its records. Advice counts
only the supplied audit records, so a short tail can miss an otherwise
qualifying pattern.

Watch is suggested for at least 10 allowed human restart requests for one app in
three days. Audit decisions record permission to proceed. Advice excludes dry
runs, denied requests and result rows, and counts each audit sequence once per
valid target app. The count measures requests, including those that later fail.

Notifier is suggested for at least three distinct `NEW` crash-loop items for one
app in seven days. Exporter Prometheus is suggested for at least five distinct
`NEW` unhealthy items for one app in seven days. These rules use the first-seen
time and deduplicate an item across sent records and retained bundles.
Sentinel identifies apps as `app:<id>`. Bundles that lack a typed transition
cannot satisfy a `NEW` rule. Every rule excludes future evidence and requires
at least one valid evidence ID from the counted events.

The command requires a human actor. It reads the supplied records and local
bundles without consulting the model or writing adapter state. Replies show up to
16 suggestions, sorted by adapter, rule ID and app. Each suggestion gives the count,
threshold, window, evidence total and up to 16 evidence IDs. JSON replies also count
invalid input rows and suggestions omitted from the bounded reply. A malformed
input envelope or an unreadable retained store gets a short error. The authoring
guide describes the supported patterns. [Advice rules](kb/AUTHORING.md)

## What it can not do

Explainer reads evidence bundles without accessing app logs. The protocol declares a
read-only, opted-in host grant. The adapter makes zero host calls and takes zero actions on
apps. Treat every result as a suggestion for a person to check.

## Model output and budget

**What comes back.** The text must be exactly one JSON object with the keys `severity`,
`summary`, `evidence_ids`, `confidence`, `suggested_next_check` and `recipient`, described by
`schemas/explainer-output.schema.json`. Text before or after the object, code fences, a second
object, repeated or unknown keys, values outside their limits and evidence ids that are not in
the bundle are all dropped. So is a summary or suggested check that contains a control
character, a newline, a backtick, `$(`, `&&`, `||`, `;`, `|`, `>` or `<`. A kept answer is
stored as plain JSON text, linked to its bundle id and displayed with the label
“Model suggestion, unverified.” Use `oxidepm explain list` or
`oxidepm explain show EXPLANATION_ID` to see stored suggestions. Both `list` and `bundles`
return up to 16 entries at a time and print the cursor for `--after ID` when more are available.
`oxidepm explain verify` checks the explanation journal and the stored bundle checksums.

Unusable text is asked for once more with the same prompt. After a second failure nothing is
stored and the rejection is counted in `<state>/stats.json`, with the calls made, the answers
accepted, the provider errors and the reasons for skipping.

**Budget.** `<state>/budget.json` counts the calls and estimated tokens of the current UTC day,
and the money spent on remote calls in the current UTC month.
A call is counted before it is made, under a file lock, so two processes cannot pass the cap
together. The real usage replaces the estimate when the server reports it. The same set of
items is explained at most once per cooldown. An explanation is kept per bundle id, so asking
again for the same bundle costs nothing. A bundle with no items is never sent. Only one synchronous
model run may be in progress at a time.

## Reference

See the [Explainer reference](../docs/recipes/explainer.md) and the
[Run an agent fleet safely](../docs/recipes/agent-fleet.md) walkthrough for a
short command summary and worked example.
