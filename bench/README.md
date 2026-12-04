# Reproduce the Rust search benchmark

This checkout contains the benchmark runner, deterministic invented corpus, Python
reference adapter and immutable measurement reports. It does not contain real notes,
indexes, journal databases, profiler dumps or prebuilt executables. Python is used
only for comparison; the production CLI and memory worker remain Rust-only.

The accepted result and its limitations are in [perf/EVIDENCE.md](perf/EVIDENCE.md).
The benchmark code is covered by `bun test bench/perf` and is excluded from the npm
plugin payload along with the upstream test snapshots.

## Requirements

Use macOS or Linux, Bun, Rust/Cargo and Python 3.9 or later with PyYAML. The published
measurement used Bun 1.4.4, Python 3.9.6 and Rust 1.98.1 on an Apple M1 Pro. Peak RSS
measurement uses macOS `/usr/bin/time -l`; Linux runs omit that phase.

If Python needs an isolated environment:

```bash
VENV="$(mktemp -d)"
python3 -m venv "$VENV"
"$VENV/bin/python" -m pip install PyYAML
export PYTHON="$VENV/bin/python"
```

Run the following commands from the **repository root**, after other builds have
finished. All corpus and database writes go to private temporary directories, which
are removed on completion unless `--keep` is requested.

## Build and small verification

```bash
cargo build --locked --release --manifest-path native/Cargo.toml
bun test bench/perf
bun bench/perf/compare.ts --docs 50 --reps 2 --cli-reps 1 --concurrency 8 \
  --reference python-packet --no-profile --out /tmp/second-brain-smoke.json
```

The default variants are the current native packet worker, resident Python rows,
Python CLI and Rust CLI. `--worker` and `--cli` override the checkout's release
binaries; `PYTHON` selects the Python interpreter. The Python baseline is the
hash-checked source under `tools/upstream/ontoship`, not a globally installed GitMark.
The small verification must finish with `complete: true`, no errors and 46/46 CLI
ordered-ID comparisons. With the reference oracle, packet parity must be 46/46 and
source-read parity 40/40. A 50-document run is not the 1,000-document acceptance run.

## Full acceptance measurement

```bash
bun bench/perf/compare.ts --docs 1000 --reps 5 --cli-reps 3 --concurrency 8 \
  --variants current-native,rows,python-cli,rust-cli --reference python-packet \
  --worker native/target/release/brain-kb-worker --new-protocol \
  --cli native/target/release/gitmark --incremental --no-profile \
  --out /tmp/second-brain-acceptance.json
```

Do not overwrite the checked-in reports. A run writes `complete: false` checkpoints
between phases and a final report with all requested phases. `complete: true` means
the phases and quality checks completed; it does **not** by itself prove the latency
or noise requirements. Check the [acceptance table](perf/EVIDENCE.md#acceptance-criteria)
and require `noise.comparable: true` as well. `--force-noisy` is for diagnosis only
and can never produce accepted timing evidence.

No network service or model is queried. The runner creates independent native and
Python indexes, checks ordered IDs and source revisions, and performs 32 same-size
64 KiB edits plus 64 unique journal writes/reads on a separate temporary store.

## Focused measurements and profiling

```bash
bun bench/perf/compare.ts --docs 50 --reps 3 --variants current-native,rows \
  --worker native/target/release/brain-kb-worker --new-protocol \
  --out /tmp/second-brain-focused.json
```

Focused runs omit concurrency and explicit refresh unless those flags are supplied.
`--profile` profiles the pinned Python search implementation; `--sample` samples the
current native worker on macOS. Reports retain aggregate timings and function names,
not private query text or raw profiler dumps.

The obsolete frozen-Rust comparison is optional, not part of acceptance and not
shipped as a binary. Explicitly selecting `--variants frozen` requires
`BRAIN_FROZEN_WORKER` to name the historical binary with SHA-256
`7b2f23477219a3ac41ea496f7e40f352cf30d0a419c6d1344c3241e455ab9589`.
The Python oracle and ordinary acceptance command do not require it.

## Source layout

- `perf/compare.ts`, `perf/lib.ts`: measurements, quality checks and statistics.
- `perf/*.test.ts`: benchmark contract tests.
- `scale/generator.ts`: deterministic corpus and 46 labels.
- `matrix/pinned.ts`: upstream revision and source hash verification.
- `gitmark/worker.py`: resident Python rows protocol.
- `baselines/kb_worker.py`, `baselines/kb_adapter.ts`: the legacy Python packet
  oracle and excerpt formatter, retained only for differential checks. Its old
  approval logic is not production policy; every benchmark source is deliberately
  eligible for both implementations.
- `perf/profile_gitmark.py`: optional Python profiler.

The repository's MIT license covers this benchmark code. Upstream GitMark attribution
and its license are retained under `tools/upstream/ontoship` and in
[THIRD_PARTY_NOTICES](../THIRD_PARTY_NOTICES).
