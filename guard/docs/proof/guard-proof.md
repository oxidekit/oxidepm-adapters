# Guard container proof results

Two consecutive clean runs on 2026-12-02 passed all 17 scheduled scenarios on Linux x86_64.

- Adapters commit `c35a42bd7c73e2755954632e5943a0019d5ca766`
- Core commit `a83b420484239361a34dcfeda703ab441e896db6`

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
| `sudoers` | SKIPPED | SKIPPED |
| `negative-ai` | PASS | PASS |
| `negative-protected` | PASS | PASS |
| `negative-crash` | PASS | PASS |
| `negative-grant` | PASS | PASS |

The sudoers check is reserved for a separate proof. The shared host ran the
native x86_64 suite. It skipped aarch64 emulation to limit host load.

Only the three btrfs scenarios used privileged Docker. They mounted one
disposable loop image at a time with private propagation. Guard and the
daemon ran as the ordinary proof user. After both runs, `losetup -a` and
`findmnt` confirmed that the proof attachments and mounts were gone.

Golden replays cover machine-pressure flapping. The container tests check
threshold entry and recovery with the host's pressure readings.
