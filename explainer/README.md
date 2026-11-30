# Explainer: evidence bundles

This crate defines the evidence bundle, the only input an optional explanation model is ever
shown, and the code that builds, stores and reads it. It is a library. It has no manifest, no
permissions, no network code and no model calls, and it is not part of the release bundle.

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
