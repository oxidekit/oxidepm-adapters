# Guard container proof results

Two consecutive clean runs on 2026-12-05 passed all 18 scenarios on Linux x86_64.

- Adapters commit `615fa9f0820a9a3f85361f1fb17e856fa3fb46a0`
- Core commit `54bbd7c79fa31166fce0d012f1960327d9229f91`

| Scenario | First run | Second run |
| --- | --- | --- |
| `install` | PASS | PASS |
| `floors` | PASS | PASS |
| `holds` | PASS | PASS |
| `gate-fairness` | PASS | PASS |
| `gate-retry` | PASS | PASS |
| `yield` | PASS | PASS |
| `restart` | PASS | PASS |
| `usage` | PASS | PASS |
| `override` | PASS | PASS |
| `status-file` | PASS | PASS |
| `ledger-btrfs` | PASS | PASS |
| `space-btrfs` | PASS | PASS |
| `clean-btrfs` | PASS | PASS |
| `sudoers` | PASS | PASS |
| `negative-ai` | PASS | PASS |
| `negative-protected` | PASS | PASS |
| `negative-crash` | PASS | PASS |
| `negative-grant` | PASS | PASS |

The shared host ran the native x86_64 suite. It skipped aarch64 emulation
to limit host load.

The four btrfs scenarios used privileged Docker. They mounted one disposable
loop image at a time with private propagation. Guard and the daemon ran
under ordinary test accounts.

The sudoers scenario verified all three invocations were missing before
the temporary rule was installed. The generated file passed lint and
`visudo -cf`. The helper then checked and ran all three invocations,
its output matched direct reads from the read-only fixture, and Guard
displayed all three reports.

After both runs, `losetup -a` and `findmnt` confirmed that the proof
attachments and mounts were gone.

Golden replays cover machine-pressure flapping. The container tests check
threshold entry and recovery with the host's pressure readings.
