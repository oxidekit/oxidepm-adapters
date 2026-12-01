# Explainer: evidence bundles

This crate defines the evidence bundle, the only input an optional explanation model is ever
shown, and the code that builds, stores and reads it. It also holds the model layer: a provider
interface, a client for a model server on this machine, strict checks on what comes back and a
daily budget (see "Model layer"). It is a library. It has no manifest, no permissions and no
service, and it is not part of the release bundle.

## What a model is ever shown

A bundle is one JSON document of at most 32 KiB, described by
`schemas/evidence-bundle.schema.json`.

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

A reader gets a bundle only through `BundleStore::read`, which accepts only ids of the exact
bundle form, refuses links, bounds the bytes read, checks the manifest checksum, rejects unknown
fields and validates the whole bundle again, including that the id matches the content.
Validation does not trust the writer.

## Building from sentinel

`RawItem::from_sentinel` takes a sentinel item and its transition and keeps its id, kind,
severity, reading, ages and evidence ids. `Builder` takes the items, machine numbers and
earlier feedback, and returns a bundle.

## Model layer

Explanations are optional and off until `enabled = true` is set in `<state>/config.toml`.

**What is sent.** One request per bundle: a fixed system prompt (`src/prompt.rs`, at most 1,200
bytes) and, as the user message, the bundle's compact JSON and nothing else. The request is
built from a bundle alone, so no log line, path or other text can reach the model.

**What comes back.** The text must be exactly one JSON object with the keys `severity`,
`summary`, `evidence_ids`, `confidence`, `suggested_next_check` and `recipient`, described by
`schemas/explainer-output.schema.json`. Text before or after the object, code fences, a second
object, repeated or unknown keys, values outside their limits and evidence ids that are not in
the bundle are all dropped. So is a summary or suggested check that contains a control
character, a newline, a backtick, `$(`, `&&`, `||`, `;`, `|`, `>` or `<`. A kept answer is
stored as plain JSON text, labelled "model suggestion, unverified", and linked to its bundle id.
It is never run: this crate has no client that can act on a host.

Unusable text is asked for once more with the same prompt. After a second failure nothing is
stored and the rejection is counted in `<state>/stats.json`, with the calls made, the answers
accepted, the provider errors and the reasons for skipping.

**Budget.** `<state>/budget.json` counts the calls and estimated tokens of the current UTC day.
A call is counted before it is made, under a file lock, so two processes cannot pass the cap
together; the real usage replaces the estimate when the server reports it. The same set of items
is explained at most once per cooldown. An explanation is kept per bundle id, so asking again
for the same bundle costs nothing. A bundle with no items is never sent.

**Settings.** All keys are optional and unknown keys are refused.

```toml
[provider]
enabled = false                      # explanations are off until this is true
kind = "openai-compatible"           # the only kind
endpoint = "http://127.0.0.1:8091/v1/chat/completions"
model = "local"
timeout_secs = 30                    # 1 to 120
max_output_tokens = 400              # 16 to 1000

[budget]
daily_calls = 20                     # at most 1000
daily_tokens = 100000                # at most 10000000
per_item_cooldown_secs = 600         # 0 to 86400
```

**Loopback only.** In this release the endpoint must be `http` or `https` with a literal
loopback address (`127.0.0.0/8` or `::1`) or the name `localhost`, an explicit or default port,
a path that starts with `/v1/`, and no user name, password, query or fragment. Any other host
is refused with "remote model endpoints are not enabled in this release". The name `localhost`
is taken as the two loopback addresses without asking a resolver. The client sends no proxy
traffic, never follows a redirect and reads at most 64 KiB of a reply. The host list is checked
by the adapter, not enforced by the kernel.

**Local model quick start.** Run any server that speaks the OpenAI chat completions protocol on
this machine, for example a llama.cpp style server on `127.0.0.1:8091`:

```sh
llama-server -m /path/to/model.gguf --host 127.0.0.1 --port 8091
```

Then write `enabled = true` in `<state>/config.toml`. The default endpoint already points there.
