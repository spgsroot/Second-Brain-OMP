# Rust performance acceptance

The accepted report is [acceptance-warm-1000.json](acceptance-warm-1000.json),
recorded on 2026-12-04 at 20:32:32 UTC. It completed every requested phase with no
quality errors and `noise.comparable: true`. This report supersedes the earlier
small-case status and failed or methodologically different 1,000-document runs.

## Acceptance criteria

Fixed corpus: 1,000 documents, 10,000 sections, 1,792,350 UTF-8 bytes; 46 queries
(40 positive, six negative). Apple M1 Pro, ten CPUs, macOS arm64, Bun 1.4.4,
Python 3.9.6, Rust 1.98.1. Values below come directly from the accepted JSON.

| Scenario | Rust result | Criterion | Outcome |
| --- | ---: | --- | --- |
| Resident packet search p95 | 18.05 ms | at most 20 ms | Pass |
| Resident packet versus Python rows p95 | 18.05 / 38.85 ms | at least 20% lower | Pass, 53.53% lower; boundaries differ |
| Standalone CLI search p95 | 43.99 ms | at most 50 ms | Pass |
| Rust versus Python CLI p95 | 43.99 / 204.91 ms | at least twice as fast | Pass, 4.66 times |
| Eight warmed processes p95 | 18.94 ms | at most twice single-process p95 | Pass, ratio 1.049 |
| Refresh and search after a 64 KiB edit p95 | 47.94 ms | at most 100 ms, excluding event wait | Pass |
| External edit write-to-visible maximum | 110.84 ms | at most 1 second | Pass, includes polling/event delivery |
| Journal put / read p95 | 0.442 / 0.146 ms | at most 10 ms each | Pass |
| Native full index | 1,054.86 ms | faster than Python and no slower than recorded pre-optimization Rust | Python 3,522.62 ms; earlier Rust 1,649.35 ms |

Index timings are single observations, not percentile distributions. The earlier
Rust comparison is [final-1000.json](final-1000.json), with the identical corpus
hash. Its indexing work preceded the final optimizations; it is not acceptance
proof for its failed search/CLI thresholds.

| Search-process peak RSS | Rust | Python |
| --- | ---: | ---: |
| Native packet / resident Python rows | 16.88 MiB | 19.92 MiB |
| Standalone CLI | 17.98 MiB | 24.47 MiB |

Peak RSS comes from separate fresh-process runs of all 46 queries through
`/usr/bin/time -l`, excluding index construction. The eight processes together
used 133.72 MiB at the post-query RSS snapshot. `warmed[].memoryBytes` is also a
post-query snapshot, **not** a peak; use `peakMemory[].peakRssBytes` for peak claims.

## Quality and measured boundaries

- 46/46 native result packets matched the Python oracle field-for-field, including
  excerpts and UTF-16 offsets; 40/40 source reads matched by exact text hash.
- 46/46 CLI ordered-ID lists matched. The CLI comparison does not claim that every
  serialized presentation field was compared by this runner.
- Every variant found all expected documents on all 40 positive queries, found all
  45 expected document hits, and returned no result for all six negative queries.
- Repeated ordered IDs were stable. The largest native packet contained 2,045 bytes
  of serialized result objects under the 2,048-byte budget.
- Native packets include `evaluatedAt`; the legacy oracle does not. This envelope
  field is explicitly excluded from parity, rather than fabricated for the oracle.
- The resident Python baseline returns rows; it does not assemble packets. The
  Python packet oracle is quality-only and has no comparable warm latency here.
  The reported 53.53% difference must not be relabeled as packet-to-packet speedup.
- All corpus documents are eligible for the legacy oracle. Removal of approval
  lists and role restrictions is tested by the Rust runtime contracts, not by
  pretending the legacy oracle permits those new operations.

The native packet and Python rows each have 230 timed queries (five repetitions
per label after one untimed call). CLI has 138 per implementation (three per label
after an untimed full pass), including process launch, index open, search and JSON
output. Implementations alternate; no query-result cache replaces search.

Concurrency uses eight independent processes sharing one native WAL index, with at
most eight requests in flight. Each process warms each assigned query before five
measured repetitions. All 46 labels are covered exactly once per repetition across
the workers: 230 measurements total. This is not a single server handling eight
clients, and it is not cold-start latency.

The runtime phase first expands a document to exactly 65,536 bytes, then measures
32 same-size edits, verifying the current revision and full source after each edit.
`refreshAndSearch` times the request that observes the edit; `writeToVisible` also
includes OS event delivery and the polling interval. The latter is not a direct
measurement of OS delivery alone. Journal measurements use 64 distinct keys and
operations, so successful replays are not counted as new writes.

## Provenance

Production source commit: `b82a4d38c23f71590a8d267f3fa1bbe035832bb7`.
The benchmark publication changes paths/default selection and adds an explicit
methodology label; it does not change this measured production build.

| Artifact | SHA-256 |
| --- | --- |
| Accepted JSON, unchanged bytes | `554663c7d4e354b33001a5080dadeca2f71b6d64b1498e3c0c33d1b16eed6510` |
| Native worker | `305fe868d3e69a4628d40dd77a455b19f5ac534eaffac4886cc50d16ea1f9eb9` |
| Rust CLI | `655e331f23dbeaad02475299fc29bc152ea96f3ffb2891d06613e43fea7d79f5` |
| Corpus | `e7ae4b39f652eee7679dd755ceab2229d9c381831dc2f9eaf8aa018c934e8252` |
| Labels | `494ba754ea41d20151cac70d006271fac165142cdeb80252469d7841bca3f391` |
| Pinned GitMark source | `5eb453400fd47622ecc61e3232b036e5c861e50d6421237e6708aee1968abe3f` |

Upstream: [vakovalskii/ontoship](https://github.com/vakovalskii/ontoship), revision
`cb5de9a4bb6b30654e04777fa2461bf39f9433db`. The snapshot and license are committed
under `tools/upstream/ontoship`; the runner verifies its source hash before use.
Rebuilding with a different compiler/platform may change executable hashes.

The accepted JSON is an immutable historical record. Its original `pilot/...` paths
refer to the pre-publication layout, now `bench/...` inside this repository; its
`second-brain/native/...` invocation paths now start with `native/...`. Embedded
`reportedBaseline` values are historical context, not inputs to accepted results.
The frozen-Rust binary metadata is retained in the JSON but that variant was not
selected, timed or used as the quality oracle. No compiled binary is published.

## Methodology changes and rejected evidence

All archived reports retain their original `brain-perf/1` schema and original
numbers. Schema version alone is insufficient to identify measurement methodology.
The accepted record is distinguished by `concurrency[].warmupPerQuery: 1`,
`measuredRepeatsPerQuery: 5`, `noise.maxLoad`, `noise.violations`, `peakMemory`, and
32 boundary-sized runtime edits. New runs also emit the explicit `methodology`
label `warmed-per-query-concurrency/whole-run-noise/peak-rss/64k-updates`.

| Archived report | Why it is not the accepted result |
| --- | --- |
| [final-1000.json](final-1000.json) | Earlier implementation; packet p95 30.04 ms and CLI p95 55.45 ms missed targets; old concurrency and noise methodology. |
| [final-acceptance-1000.json](final-acceptance-1000.json) | CLI p95 54.72 ms missed 50 ms; no whole-run noise sampling and no per-query concurrency warmup. |
| [final-clean-acceptance-1000.json](final-clean-acceptance-1000.json) | Numerical single-worker thresholds passed, but compiler processes appeared during the run: `noise.comparable: false`. |
| [final-verified-1000.json](final-verified-1000.json) | Clean host but concurrency p95 133.05 ms failed. It measured each assigned query once without matching the single-worker per-query warmup. |
| [acceptance-warm-1000.json](acceptance-warm-1000.json) | Accepted: aligned warmup/repetitions, complete phases, quality parity, all measured thresholds and whole-run noise checks passed. |

The accepted run sampled load 80 times: start 5.42, maximum 7.83 on ten CPUs;
no compiler-process violations. The runner rejects builds/high load at startup,
samples load during execution, and records compiler/high-load violations at phase
boundaries. It does not claim to detect every transient scheduler pause.
`complete: true` is phase/quality completion, not a blanket performance PASS:
latency, memory and `noise.comparable` must be checked separately.

## What changed in the implementation

- A persistent shared SQLite index replaces per-session rebuilt indexes. Search
  reads one completed generation in a short transaction. File events update only
  affected documents; authoritative sync remains available for reconciliation.
- Ranking preserves all search channels, filters before candidate limits, and
  deterministic ties. It streams numeric BM25 candidates, retains boundary ties,
  then resolves paths and bodies only where needed. It still allocates numeric
  candidates proportional to matches; the measured memory covers this corpus.
- Compiled snippet regexes are reused within one packet, not across result queries.
- Authoritative sync merges FTS5 segments inside the writer transaction. The dirty-
  path watcher update does not perform that compaction.
- Standalone row searches use bounded SQLite mmap to reduce cold connection page
  copying; the ordinary resident packet path was not changed to use mmap.
- Concurrent first-time WAL setup uses deadline-bounded retry for SQLite's lock
  upgrade, which can bypass its busy handler. Existing WAL readers still open while
  a writer is active. The Linux race passed 50 consecutive checks after the fix.

## Reproduction and limits

Use the commands in [../README.md](../README.md). Run small checks before the full
measurement, on a host without competing builds. The exact accepted report was
recorded before repository relocation; publishing it does not claim a new timing
measurement. Benchmark tests and a relocated small smoke verify packaging.

The final production change passed Clippy and 53 focused Rust tests on both macOS
and Linux. The runtime tests cover shared main/subagent access, revisions and writer
coexistence; the benchmark does not replace journal recovery/security tests. The
benchmark tests and build were checked after its final timing-methodology change.
Linux functional checks do not establish Linux performance. These synthetic labels
do not prove production answer quality, arbitrary corpus scaling, or performance
under sustained competing host work. No live memory store was migrated or switched.
