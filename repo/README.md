# Repository observations

This optional adapter library compares branch and tag refs supplied as a
protocol v0 smart-HTTP upload-pack advertisement. Input is limited to 4 MiB
and 5,000 refs. An annotated tag and its peeled ID form one ref. Findings
are sorted by ref name and describe an addition, deletion, or move.
Ancestry requires commit objects.

Use one observer per source and supply times from a monotonic clock. The
first observation waits for explicit acceptance. Repeated fresh observations
refresh the timestamp and keep the same observation ID. Failed or stale
observations leave the accepted snapshot intact.

The push guard checks for the exact required `pushInsteadOf` entries in a
supplied Git config snapshot. It supports simple sections, quoted subsections,
values and comments. Includes and unsupported syntax make the snapshot
unverified. Finding a line confirms its presence in the snapshot. An effective
push URL can also depend on other configuration.

The library takes byte and string inputs. Transport, scheduling and Git
configuration discovery are separate integrations.
