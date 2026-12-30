Second Brain for Pi and OMP
===========================

[Русский](README.md)

Second Brain gives Pi and OMP agents the same project memory. A resident Rust
worker indexes Markdown, answers searches, prepares excerpts and owns the
SQLite journal. TypeScript adapters connect tools and host events.

**Search is local; reading a result may not be.** `brain_read` sends the whole
file, including metadata, to the model selected in Pi or OMP. Provider routing and
retention are configured outside this project. Do not put secrets or other
people's personal data into shared memory.

## Shared memory without role gates

There is no file approval list, no revoke command, no required `status:
active`, and no main-agent-only journal. Any connected agent or subagent can
search, read, create, revise, retract and restore records in the same store.
The Rust CLI exposes the same operations.

SHA-256 is a content identifier, not a permission. Search never needs a hash.
`brain_read` with a revision asks for those exact bytes; it does not ask
whether an earlier session approved them. A file whose bytes or status
changed remains readable.

Plain Markdown works without frontmatter. `node_type`, `description`, `tags`,
`aliases`, `stale_after`, `status` and `trust` are optional metadata. Their
absence never closes a file. When `status` is absent, the hit's `status` field
is an empty string. It is not replaced with a fabricated `active` label.

Access to the connected store is the whole permission. It does not grant OS
access, access to arbitrary filesystem paths, or permission to perform an
action described by a document. Path handling still rejects traversal and
symlink escapes.

## Retrieval contract

`brain_context` returns the search packet and the selected checkpoint. It asks
for up to five ranked documents. The `results` budget is 2,048 bytes of
serialized hit objects, not the whole model context. The packet carries:

- `results`: hits with `id`, `revision`, `heading`, `line`, `offset`, `trust`,
  `status`, `stale`, `excerpt`, `requiresRead` and `body`.
- `bytes`: serialized size of the included hits.
- `omitted`: candidates left out by the budget.
- `generation`: the completed index generation used for the answer.
- `evaluatedAt`: the wall-clock time used for query-time stale evaluation.
- `refresh`: the index update performed before this search, including
  `changed`, `generation`, `watched` and `watchFailed`.
- `project`, `request`, `checkpoint`, `query` and `notice` on the
  `brain_context` response.

`line` is the start of the section. `offset` is the start of the excerpt in
the full text, counted in UTF-16 code units. `excerpt: true` means `body` is
incomplete. `requiresRead: true` means the warning near the match may not fit
in the excerpt; read the source before applying the procedure.

Search reads one completed index generation in one short transaction. The
packet never mixes two generations. `brain_context` refreshes the resident
index before every search: the first call performs an authoritative startup
sync; later calls apply coalesced file events and fall back to a full refresh
on rescans, overflow, watcher loss or ignore-file changes. The `refresh` object
reports `changed`, the completed `generation`, and `watched`/`watchFailed`.
When the watcher is unavailable, the resident process still performs a full
refresh no more than once per second and marks `watchFailed: true`.

The standalone `gitmark search` command never rebuilds the index; it exits 1
when the index is missing or has an old schema. `gitmark index` remains the
explicit sync command for CLI-only use: it hashes changed files and updates the
persistent index in one writer transaction, with a shared five-second busy
deadline.

A read without `revision` returns the current file bytes. A read with a
revision serves the indexed bytes for that exact revision, even after an
external edit. If that revision is no longer indexed and the current file has
a different digest, the read fails with `revision_unavailable`. It never
substitutes the latest text under an old revision.

### Filtering, stale flags and stat order

`--type`, `--status`, `--service` and `--scope` are applied before each FTS
channel's candidate limit. A matching document is found even when more than 60
higher-ranked plans would otherwise fill that channel. This is an intentional
quality improvement over the upstream candidate limit. It is not a claim of
generic parity.

`stale` is evaluated at query time against `stale_after`, and the packet exposes
the evaluation clock as `evaluatedAt`. The index stores the timestamp and the
content generation separately; elapsed time alone does not create a new
generation.

`stat` sorts type counts by count descending, then type name ascending, so ties
are deterministic.

CLI discovery now applies the same connected-store scope as the engine: a
Markdown file symlink that resolves outside the root is skipped, not read.

## What reaches the model provider

Every attached agent shares the same records. A record written by one agent is
visible to the others. Retrieved excerpts and `brain_read` output go to the
selected model provider. Switching providers does not narrow access to the
store.

Capture checks are separate from read access. Automatic capture is skipped on
a sensitive turn or for the rest of that agent session after a request not to
remember; the paused state survives a worker restart. Other agents and reads
are unaffected. The `brain_remember` tool
requires a current user quote or a host observation receipt. The `secrets`
command reports masked findings and exits 1 when it finds something. None of
these checks hides an existing file or journal record. A secret that already
reached memory remains readable by every attached agent and can leave with a
provider request. Pattern checks cannot find every secret.

## Install in upstream Pi

Tested with Pi 1.12.0 and Node 22. From the plugin checkout, with `WORKTREE` and `KB_ROOT` pointing to existing directories:

```bash
cargo build --locked --release --manifest-path native/Cargo.toml
PLUGIN_DIR="$(pwd -P)"
"$PLUGIN_DIR/native/target/release/gitmark" brain init "$WORKTREE" "$KB_ROOT" \
  --memory --pi-extension "$PLUGIN_DIR/pi-extension.ts"
cd "$WORKTREE" && pi
```

Trust the project before loading `.pi/extensions/second-brain.ts`. Check `/brain status`. For an existing OMP binding, skip init and run `pi -e "$PLUGIN_DIR/pi-extension.ts"` in the bound directory. `PI_BRAIN_BINDING` takes precedence over `OMP_BRAIN_BINDING`; configured worktrees must match the working directory. Do not load both entry points. Remove the loader or omit `-e` to disable Pi integration without deleting data.

- Runtime recall and context searches combine literal results with a second channel of related terms. The best direct hit stays first. The standalone GitMark search is unchanged. Add project terminology to the built-in English/Russian concepts with `export PI_BRAIN_CONCEPTS='[["aurora","polar","север"]]'` (up to 256 groups of 2–16 alphanumeric words, 2–64 characters each).
- Optional `PI_BRAIN_VECTORS=/absolute/path/terms.vec` loads a local UTF-8 word2vec text file with a `count dimensions` header (2–1024 dimensions; first 50,000 rows or 16 million coordinates, whichever comes first). Up to six neighbors of the mean of up to 12 normalized query word vectors with cosine similarity ≥ 0.65 expand the query. This is word-level retrieval, not sentence embeddings. No downloads or embedding service. Invalid vectors fall back to FTS and concept groups.
- `/brain preview` reports channels, ages, selection/skip reasons and last/total turn bytes without printing prompts or notes. The transient block is limited to 2,048 UTF-8 bytes per model call including the header. This block reaches the model but is not appended to Pi session history. Set `PI_BRAIN_RECALL=manual` to skip automatic journal lookup and checkpoint reference checks at turn start. Explicit search, capture with `--memory` and opt-out handling are independent. `/brain leave` detaches the task, not explicit reads. Worker restart restores selection and opt-out but not old evidence.
- Only `--memory` enables automatic capture. A `Remember: …` line saves an exact short quote; RPC (including BB) requires separate confirmation in the frontend. Recognized checks, CI results and source edits are recorded as observations without raw logs or diffs. Sensitive turns, indirect prompts and detached tasks do not auto-save. “Do not remember” pauses writes for this session. See the [autocapture guide](docs/pi-memory-autocapture.md) for decisions, pending tasks, diagnostics and trust limits.
- `brain_remember {}` stores the sole current observation; supply `receipt` if ambiguous. Use `quote` for exact direct user text or `receipt` for a verbatim observation. A `brain_checkpoint` with just `summary` and `next` works when the summary matches current evidence. Defaults include unknown outcome, a retry key and the version last read; read the checkpoint before updating.
- Repeated observations or notes with identical evidence and basis reuse the original record in the same transaction and request. Pass → fail → pass remains three events. No destructive merging across requests, paraphrases or existing journal history.

Run `node tools/pi-smoke.mjs /path/to/node_modules/@earendil-works/pi-coding-agent` after building to test the real loader and worker with temporary data, without a provider.

Pi prioritizes the selected task’s checkpoint and suppresses versions still visible in successful tool responses. In a new session, `continue` restores a unique recent pending checkpoint if there is one. `/brain usage` counts read Markdown revisions subsequently cited in verified checkpoints, not displays. Test observations describe past runs, not the current checkout. In immutable jobs only, set `PI_BRAIN_REVISION` to the tested full commit SHA. Repeated independent evidence for that revision updates `confirmations` and `lastConfirmed`; replaying an RPC does not.

For a mutable decision, pass an exact direct user `quote`, `decision: "build/package_manager"`, `expected: 0` and an operation UUID to `brain_remember`. Before replacing it, call `brain_read` with `{"type":"entry","request":"project-decisions","key":"build/package_manager"}` and use its version as `expected`. Compare both values on conflict; reuse the same operation UUID on timeout.

From a checkout, run `bun tools/handoff-eval.ts --memory` for the 200-task corpus and `bun bench/perf/turn-overhead.ts 20000` for a broad-match stress test. The optional local fragment encoder is an experimental source-only adapter, not enabled by the package.

## Install in OMP

Requirements: Rust with Cargo to build the binaries. The OMP adapter runs in
OMP's Bun host. The standalone `gitmark` binary needs neither Python nor Bun
at runtime. The code targets macOS and Linux; Windows is not supported.

From this checkout:

```bash
export PLUGIN_DIR="$(pwd -P)"
cargo build --locked --release --manifest-path native/Cargo.toml
cargo install --locked --path native --bin gitmark
GITMARK="$PLUGIN_DIR/native/target/release/gitmark"
```

The build produces `native/target/release/gitmark` and
`native/target/release/brain-kb-worker`. The OMP adapter spawns that exact
worker path, so build inside the package before starting OMP.

Choose an existing project directory and an existing notes directory. `init`
writes the private binding and, with `--extension`, a project loader:

```bash
read -r -p 'Project directory: ' WORKTREE
read -r -p 'Notes directory: ' KB_ROOT
BINDING=$("$GITMARK" brain init "$WORKTREE" "$KB_ROOT" --memory --extension "$PLUGIN_DIR/extension.ts")
```

Omit `--memory` for runbook-only capture. Reads still work for every attached
agent. The binding file is created with mode `0600`; the state directory uses
`0700`. Both default to the home directory and should stay outside the
checkout and the notes directory.

Start OMP from the project:

```bash
cd "$WORKTREE" && omp
```

The loader is `.omp/extensions/second-brain.ts`. If you need to pin a specific
binding, set `OMP_BRAIN_BINDING` to the printed path. The packaged `launch`
script requires that variable and starts OMP with `-e extension.ts`. The
packaged `setup.ts` and `journal-cli.ts` are optional Bun-host wrappers around
the same native commands.

The loader imports the extension by an absolute path. If you move the plugin
checkout, update that import and restart OMP. The binding also stores absolute
KB and state paths; update those paths when moving the data.

To disable the plugin, remove the loader, unset `OMP_BRAIN_BINDING`, and
restart OMP without `-e`. Notes and journal data stay on disk.

## Claude Code plugin layer

The repository ships local Claude Code plugin files: `.claude-plugin/plugin.json`
and `.claude-plugin/marketplace.json`, commands `/kb`, `/kb-map`, `/doc`,
`/onto-doc`, `/ship`, and skills `kb-search`, `kb-curate`, `dev-flow` with the
bundled ontology reference. The marketplace name is `ontoship-rust`; the plugin
name stays `gitmark`, and the command names stay unchanged.

The text layer calls the Rust `gitmark` binary on PATH. No Python engine or
wrapper script is bundled. Publication and global plugin installation are
separate decisions. Attribution is in [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES).
Pinned-snapshot hashes are in `tools/upstream/ontoship/PROVENANCE.md` in the
repository checkout; the `tools/` tree is not included in the npm payload.

## Standalone GitMark CLI

`gitmark` uses one shared index at `.gitmark/index.db` under the knowledge
base root. `--root` may be absolute or relative; without it the command looks
for a Git root. The command surface is implemented in Rust.

| Command | Behaviour |
| --- | --- |
| `gitmark index` | Build or incrementally update the index. |
| `gitmark search QUERY` | Ranked hits. `-k N` defaults to 8; `--json`, `--type`, `--status`, `--service` and `--scope all\|live\|history` are available. |
| `gitmark query COND...` | Query frontmatter directly from Markdown. Use `key=value`, `key!=value`, `key~substring`, `key>value`, `key<value`, `key>=value`, `key<=value`, `key?`, `!key`, and `\|` for alternatives. `--fields` defaults to `path,type,title,status`; `--count-by` and `--json` are available. |
| `gitmark map` | Write a self-contained HTML tree, document view and link graph. `-o` selects the output; the default is `docs/docs-map.html`. |
| `gitmark serve` | Serve the map on `127.0.0.1`, port 8799 by default; `-p` changes the port. Ctrl-C exits 0. |
| `gitmark stat` | Show index statistics. An absent index prints a hint and exits 0. |
| `gitmark lint [PATHS...]` | Check ontology invariants. `--strict` exits 1 on errors; `--json` and `--baseline REF` are available. A baseline exits 1 only when findings grew, 2 when it cannot compare. |
| `gitmark health [--json]` | Print the knowledge-base scorecard. |
| `gitmark toc [--write]` | Check or rebuild `gitmark:toc` blocks. Without `--write`, exits 1 when blocks are stale. |
| `gitmark secrets [FILES...]` | Report masked token, key and password shapes. Exits 1 when it finds any. |
| `gitmark attrs [--write]` | Check or append the `merge=union` lines to `.gitattributes`. Without `--write`, exits 1 when lines are missing. |
| `gitmark version` | Print the GitMark version. |

Examples:

```bash
"$GITMARK" --root "$KB_ROOT" index
"$GITMARK" --root "$KB_ROOT" search "staging rollback" -k 8 --json
"$GITMARK" --root "$KB_ROOT" query node_type=runbook status=active --fields path,title
"$GITMARK" --root "$KB_ROOT" map -o "$KB_ROOT/docs-map.html"
"$GITMARK" --root "$KB_ROOT" lint --strict
```

Malformed frontmatter never hides a document. The document stays searchable
with fallback metadata. `gitmark index` and `gitmark stat` write
`frontmatter: PATH: reason` lines to stderr and keep the normal summary on
stdout. The index statistics payload exposes `diagnosticCount` plus at most 100
detailed diagnostic entries.

## Journal and backup

The resident journal lives at `stateDir/second-brain/PROJECT/journal.db` and
keeps schema version 2. `revocations.log` is the append-only retraction chain.
The journal is independent from the search index because entries cannot be
rebuilt from Markdown.

The tools are available to every agent:

| Tool | Purpose |
| --- | --- |
| `brain_context` | Ranked Markdown plus the selected checkpoint. |
| `brain_read` | Read a source by path and optional revision, or read a journal entry. |
| `brain_recall` | Search shared history; an empty query returns recent records. |
| `brain_remember` | Save a user quote or a sourced finding. |
| `brain_checkpoint` | Save the outcome and next check for the selected request. |
| `brain_propose` | Save a sourced candidate without editing its source document. |

`brain_remember` takes either `quote` or `note`, not both. A note needs exactly
one of `userEvidence` or a host `receipt`. A quote must appear in the current
input. The extension does not ask the model for a background summary after the
answer.

`brain_checkpoint` takes `summary`, `next`, `outcome` (`unknown` or
`observed`), an operation UUID, and either up to four `refs` or one piece of
current-turn evidence. With `refs`, `summary` must appear verbatim in the cited
revision. `next` is a plan and may be a paraphrase; `externalId` is optional
and defaults to empty. `observed` is accepted only when a terminal tool receipt
confirms the result. Read the current checkpoint first: use `expected: 0` for
creation or the version just read for replacement. Retry a lost response with
the same operation UUID.

Checkpoint reads carry `refsStatus` (`none`, `verified` or `unavailable`) and,
when a source moved, `unavailableRefs`. A changed source is reported, not hidden.

Journal writes check the expected version. A concurrent writer gets
`revision_conflict` instead of silently overwriting the other entry. Operation
identities make a retry idempotent. A retracted entry stays retracted after an
old backup is restored.

The `/brain` command supports `status`, `new`, `use REQUEST`, `leave`, `list`,
`retract KEY VERSION`, and `export`. Export writes a `0600` JSON file into the
state directory.

Maintenance commands use a binding from `--config FILE` (or its `--policy`
alias), then `OMP_BRAIN_BINDING`, then the project configuration for the
current directory:

```bash
umask 077
BACKUP_DIR=$(mktemp -d)
"$GITMARK" brain backup --config "$BINDING" --out "$BACKUP_DIR/brain.db"
"$GITMARK" brain integrity --config "$BINDING"
"$GITMARK" brain export --config "$BINDING" --request "$REQUEST"
```

A backup writes the database, `brain.db.manifest.json`, and
`brain.db.evidence/` at new paths. It refuses existing paths. The backup is
complete: if a required historical revision cannot be included, the command
fails instead of writing an incomplete manifest.

Restore prepares a new database for the same project:

```bash
"$GITMARK" brain restore --config "$RESTORE_BINDING" \
  --from "$NEW_BACKUP" --out "$NEW_DB" \
  --revocations "$CURRENT_REVOCATIONS" --head "$CONFIRMED_HEAD"
```

`--manifest` and `--evidence` override the default paths next to `--from`.
`--head` must be the SHA-256 of the authoritative `revocations.log` bytes.
Restore verifies the backup hash and manifest, the evidence directory and the
log hash, then reapplies later retractions. It refuses an existing target. Do
not replace a lost log with an empty file. Place the restored database at
`stateDir/second-brain/PROJECT/journal.db`, put the confirmed log beside it,
and check a checkpoint in a new session before resuming work.

The low-level commands are `requests`, `recall [--query]`, `list --request`,
`read --request --key`, `export [--request]`, `put --request --session
--input JSON [--expected N]`, and `retract --request --key --expected N
--session --operation UUID`. `gitmark brain config-path WORKTREE` prints the
binding path; `gitmark brain config PATH` prints the binding JSON.

## Rust performance acceptance

The [reproducible benchmark](bench/README.md) includes the synthetic corpus generator,
pinned Python oracle, tests and [accepted measurements](bench/perf/EVIDENCE.md).
On an Apple M1 Pro, 1,000 documents / 10,000 sections / 46 queries gave:

| Scenario | Rust p95 | Target |
| --- | ---: | ---: |
| Resident search with excerpts | 18.05 ms | 20 ms |
| Standalone CLI search | 43.99 ms | 50 ms |
| Eight warmed agent processes | 18.94 ms | twice the single-process p95 |

The accepted run matched 46/46 result packets, 40/40 source reads and 46/46 CLI
ordered-ID lists against the pinned reference. Rust CLI p95 was 4.66 times faster
than Python CLI. Peak search RSS was 16.88 MiB for native packets versus 19.92 MiB
for Python rows; CLI peaks were 17.98 and 24.47 MiB respectively. These boundaries
are different: the Python resident baseline does not prepare packets. This is a
synthetic, single-machine result, not a Linux performance or production-quality claim.

## Historical measurements

The tables below were measured on the **prior implementation**: the Python
engine and its Rust search worker, before the full Rust OntoShip cutover.
They are retained as history and do not describe the current build. Use the
Rust performance acceptance section above for the current implementation.

Each cell is p50 / p95 latency in milliseconds. The private corpus had 30
working notes, 16 questions and 48 timed calls per implementation. The
synthetic corpora had 50 notes (500 sections) and 1,000 notes (10,000
sections), with 46 questions and 138 timed calls each. Each question had one
warm-up and three timed calls. Measurements ran on an Apple M1 Pro under
macOS with Bun 1.4.4, without flushing the OS cache or invoking a model. The
harness was not distributed with the plugin.

### Ranked retrieval, prior implementation

| Implementation | 30 notes | 50 notes | 1,000 notes | Complete hits¹ |
| --- | ---: | ---: | ---: | ---: |
| Second Brain, prior Rust search worker | 16.7 / 28.4 | 19.5 / 24.2 | 312.8 / 355.8 | 12 / 40 / 40 |
| Second Brain, prior Python engine | 27.0 / 35.4 | 16.0 / 21.3 | 245.3 / 291.8 | 12 / 40 / 40 |
| Stock GitMark, resident Python | 17.8 / 22.0 | 4.09 / 8.15 | 7.83 / 30.2 | 12 / 40 / 40 |
| Stock GitMark, standalone CLI | 204.7 / 258.5 | 162.4 / 211.3 | 154.8 / 183.4 | 12 / 40 / 40 |
| Pilot GitMark, resident Python | 17.1 / 23.9 | 4.43 / 8.30 | 7.72 / 31.6 | 11 / 40 / 40 |
| Pilot GitMark, standalone CLI | 158.6 / 180.2 | 143.3 / 305.2 | 152.4 / 206.4 | 11 / 40 / 40 |
| QMD SDK, BM25 | 0.306 / 0.537 | 0.196 / 0.319 | 0.453 / 1.07 | 0 / 18 / 18 |
| Direct FTS5, Bun | 0.389 / 0.476 | 0.054 / 0.126 | 0.096 / 0.735 | 0 / 18 / 18 |
| Direct FTS5, Rust via Node-API | 0.681 / 1.10 | 0.048 / 0.119 | 0.064 / 0.736 | 0 / 18 / 18 |
| FTS5 with OR, lexical only | 0.836 / 1.79 | 0.175 / 0.269 | 0.215 / 1.86 | 8 / 40 / 40 |
| FTS5 + sqlite-vec, LSA with rank fusion | 0.863 / 1.64 | 0.276 / 0.437 | 0.347 / 2.13 | 10 / 40 / 39 |

¹ A complete hit means all required files appeared in the first five results.
The denominators are 16, 40 and 40 answerable questions respectively. Each
synthetic corpus also had six questions expected to produce no answer. A file
hit does not establish that the excerpt contains the answer.

The implementations did different amounts of work. Second Brain rechecked
source hashes and packaged up to 2,048 bytes of documents. Pilot adapters
packaged prepared data without rechecking each file per query; the GitMark
pilot also used different file names and indexed metadata. Stock GitMark
queried a prepared index without building a Second Brain evidence packet. CLI
rows include interpreter startup per query. Index construction was excluded
from the table.

In that prior run, the Rust worker and the Python engine returned identical
packets in all 64 paired calls on the working corpus. On 1,000 notes, the
first result including open and indexing took 1.77 s in Rust and 7.32 s in
Python. Python had lower warm p95 on that corpus. QMD and direct FTS5 often
answered in under a millisecond but missed the target file on all 16 working
questions with these settings. Adding `sqlite-vec` to lexical OR raised
complete hits from 8 to 10 on the working corpus, but reduced them from 40 to
39 on the larger synthetic corpus.

### Text and structural search, prior implementation

| Implementation | 30 notes | 50 notes | 1,000 notes | Complete hits¹ |
| --- | ---: | ---: | ---: | ---: |
| `omp grep`, whole question | 133.3 / 147.5 | 124.5 / 152.7 | 227.1 / 262.2 | 0 / 18 / 18 |
| `omp grep`, question keywords | 123.0 / 152.2 | 124.7 / 149.0 | 212.2 / 254.1 | 2 / 15 / 12 |
| `rg`, whole question | 8.39 / 21.2 | 10.4 / 21.6 | 120.0 / 145.1 | 0 / 18 / 18 |
| `rg`, question keywords | 6.28 / 15.7 | 8.46 / 19.0 | 121.3 / 143.3 | 2 / 15 / 12 |
| `ast-grep`, question as AST pattern | 17.9 / 24.8 | 7.10 / 14.9 | 119.5 / 139.6 | 2 / 0 / 0 |
| `ast-grep`, keywords in Markdown nodes | 85.4 / 95.2 | 23.5 / 51.9 | 424.9 / 455.3 | 2 / 15 / 12 |

These times are for command execution only. `omp grep` runs as a CLI; `rg` and
`ast-grep` are OMP shell built-ins. The hit check takes the first five paths in
sorted order, not relevance order. Keyword mode uses up to three long,
meaningful words from the question, without gold-answer hints. AST patterns
match structure rather than literal text.

The full Rust measurements, exact build hashes, rejected earlier runs and
methodology changes are documented in [benchmark evidence](bench/perf/EVIDENCE.md).

## Verification from a Git checkout

Run from the repository root. Tests, audit scripts and upstream snapshots are
not included in the packed plugin.

```bash
cargo fmt --manifest-path native/Cargo.toml -- --check
cargo test --locked --manifest-path native/Cargo.toml
cargo build --locked --release --manifest-path native/Cargo.toml
bun test binding.test.ts kb.test.ts journal.test.ts setup.test.ts rpc.test.ts extension.test.ts
bun test bench/perf
bun tools/handoff-eval.ts
python3 tools/test_check_release.py -q
python3 tools/check_release.py --git-history --private-denylist "$PRIVATE_DENYLIST"
```

The release audit calls `npm pack`, compares the archive with an explicit
production allowlist, and rejects unexpected files, test trees, oracle
snapshots, symlinks, binaries, secret-like literals and private strings. The
CI matrix runs format, Rust tests, a release build, the Bun adapter tests and
the release self-test on Ubuntu and macOS.

The npm payload contains the production Rust source tree, Cargo manifests, the
thin TypeScript adapters, the command/skill/manifest layer and the docs. It
excludes `native/tests`, `tools`, `bench` and build output. Build the binaries locally; the package does not
ship them.

`handoff-eval.ts` compares journal and runbook retrieval with a plain
`HANDOFF.md` baseline on public synthetic data. It is a smoke check, not a
production quality claim.

The project is [MIT licensed](LICENSE). Upstream attribution is in
[THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES); pinned snapshot hashes are under
`tools/upstream` in the repository checkout, not in the npm payload.
