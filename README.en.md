# Second Brain for OMP

[Русский (primary README)](README.md)

Second Brain is a project-scoped memory extension for OMP development and operations sessions. An agent can look up a runbook in approved Markdown files, cite an exact revision, and resume work from a local SQLite journal after a restart. It can remember a decision and its reason, the test that covers a regression, or the next check for an incident whose outcome is still unknown.

**Search is local; reading a result may not be.** `brain_read` sends the entire approved file, including its metadata, to the model selected in OMP. Switching providers does not narrow the project's access. Keep secrets and other people's personal data out of project memory. Past approval is never permission to carry out another operation.

## Set up one project

This is an OMP extension. The journal requires OMP and Bun; Rust with Cargo is needed only for Markdown retrieval. Live OMP sessions were tested on macOS arm64 with OMP 19.4.0 and Bun 1.4.4. The Rust worker, journal, project setup and retrieval were also tested in a Linux arm64 container. The repository includes an [Ubuntu/macOS test matrix](.github/workflows/test.yml). Windows is not supported.

Start in the plugin checkout. Choose two existing directories: the project and the KB. `init` creates the private policy and project loader, with no approved notes. Omit `--memory` for runbook-only access.

```bash
export PLUGIN_DIR="$(pwd -P)"
read -r -p 'Project directory: ' WORKTREE
read -r -p 'Notes directory: ' KB_ROOT
POLICY=$(bun setup.ts init "$WORKTREE" "$KB_ROOT" --memory)
```

For Markdown retrieval, build the worker and approve a revision. `runbook.md` below is an existing note with `status: active` in its YAML frontmatter. `review` shows the entire file and the digest of those exact bytes. Inspect it, then paste the digest; `approve` refuses a changed file.

```bash
cargo build --locked --release --manifest-path native/Cargo.toml
bun setup.ts review "$WORKTREE" runbook.md
read -r -p 'SHA-256 of reviewed bytes: ' HASH
bun setup.ts approve "$WORKTREE" runbook.md "$HASH"
cd "$WORKTREE" && omp
```

`/brain status` shows the binding. Use `bun "$PLUGIN_DIR/setup.ts" revoke "$WORKTREE" runbook.md` to withdraw a note, even after deleting it. Review and approve changed bytes explicitly. File approval changes take effect at the next turn without restarting OMP. A different project, state directory, or memory policy requires a new session. Keep the policy (`0600`), its parent and state directory (`0700`) outside the checkout and KB.

## Search and cross-session memory

`brain_context` returns up to five documents. Its 2,048-byte budget covers the serialized document objects, not the entire model context. `line` is the start of the section; `offset` is the start of the excerpt in the full text, in UTF-16 code units. `excerpt: true` means the text is incomplete. If `requiresRead: true`, a nearby warning may be missing. Before applying a procedure, use `brain_read` with `type: source` and the returned `id` and `revision`. When `stale: true`, verify the procedure is still current.

With conversation memory enabled, `brain_remember` accepts a user quote (`quote`) or an engineering finding (`note`) grounded in the current turn. Supply either an exact `userEvidence` excerpt or a host-issued observation `receipt`. Supported observations: reading project source, `bun test`, `pytest`, `cargo test`, and `gh run view ID --json databaseId,status,conclusion`. No complete source files or terminal output are stored. A paraphrase or causal inference is labeled an agent hypothesis; a failed test alone is not proof of a race.

Preserve the detail the next engineer needs. A developer may need to know why a handler preserves event order and which test checks it. An operator may need “rollback started in staging; outcome unknown; check the service version.” Starting a rollback is not evidence that it succeeded. Check the current state before acting.

On a later turn the extension retrieves up to five lexical matches from the project's records. The agent can use `brain_recall` for past decisions or recent unfinished work. Markdown references on checkpoints are checked again. If two tasks match, the agent can ask which one you mean. Subagents can search and read approved runbooks, but only the main session manages the project journal. A delegated brief is not stored as the user's words, and a subagent's runbook search does not return the parent's checkpoint.

The journal lives at `stateDir/second-brain/PROJECT/journal.db`. Recalled excerpts may reach the selected model provider. The plugin does not copy the whole conversation. “Do not remember” pauses conversation memory for the rest of the session; it does not erase older records or OMP's transcript.

Relevant historical records and their sources are shown before the answer. A sensitive turn skips conversation-memory search and writes without removing the memory instructions from the system prefix. “Don't save the draft yet” refers to the draft; “do not remember” and “don't save this to memory” pause memory for the session. Pattern checks cannot detect every secret.

### Manual journal commands

| Task | Action |
| --- | --- |
| Start a task | `/brain new`. The request does not appear in the saved list until it has an entry. |
| Save a checkpoint | Give `brain_checkpoint` a current `receipt` or `userEvidence` and a proposed next check. Use `outcome: unknown` for unresolved external work. An operational `observed` outcome requires the exact terminal tool observation. For a runbook-backed checkpoint, use `refs` and approved excerpts as before. |
| Resume a particular request | Find its UUID using `/brain status`, then `/brain use UUID`. Read the latest checkpoint using `brain_read` with `type: entry` and `key: checkpoint`. |
| Correct an entry | Read its current version first. Use `expected: 0` for creation or the version just read for replacement. If the response is lost, retry the same payload with the same operation UUID. |
| Review or retract a lesson | `brain_propose` saves a candidate for human review, not a rule. `/brain list` displays keys and versions; `/brain retract KEY VERSION` retracts an entry. The owner edits the actual runbook. |
| Leave a task | `/brain leave` clears the selection. “Do not remember” and «не запоминай» in a message, even in a quotation, also clear it. Neither erases the transcript. |

`/brain export` writes a private JSON file containing the selected request's live entries after checking their references. Retraction cannot recall an answer already shown, an export, or an old backup. Configure provider routing and retention separately.

## Backup, restore, and removal

After the first journal entry, create a backup at a new path in a private directory:

```bash
umask 077
BACKUP_DIR=$(mktemp -d)
NEW_BACKUP="$BACKUP_DIR/brain.db"
bun "$PLUGIN_DIR/journal-cli.ts" backup --policy "$POLICY" --out "$NEW_BACKUP"
```

Keep the database, its `.manifest.json`, and the `.evidence` directory together. Separately retain the project's current `revocations.log` and an independently confirmed SHA-256 of its bytes. The backup's own hash cannot account for later retractions.

For restore, prepare a new private policy for the **same project** (`RESTORE_POLICY`), a new database path in a private directory (`NEW_DB`), the current revocation log (`CURRENT_REVOCATIONS`), and its confirmed digest (`CONFIRMED_HEAD`):

```bash
bun "$PLUGIN_DIR/journal-cli.ts" restore --policy "$RESTORE_POLICY" \
  --from "$NEW_BACKUP" --out "$NEW_DB" \
  --revocations "$CURRENT_REVOCATIONS" --head "$CONFIRMED_HEAD"
```

Do not replace a lost log with an empty file. Place the restored database at `stateDir/second-brain/PROJECT/journal.db` with the confirmed `revocations.log` beside it. Restore the evidence files at their original relative paths under a separate KB root; leave the active Markdown files alone. In a new session, check that the checkpoint opens and references the intended revision. To disable the plugin, remove the project loader you created, unset `OMP_BRAIN_BINDING`, and restart OMP without `-e`. Notes and journal data remain on disk.

## Retrieval benchmarks

Each cell is **p50 / p95 latency in milliseconds**. The private corpus comprised 30 working notes, 16 questions, and 48 timed calls per implementation. The synthetic corpora contained 50 notes (500 sections) and 1,000 notes (10,000 sections), with 46 questions and 138 timed calls each. Each question had one warm-up and three timed calls. Measurements ran on an Apple M1 Pro under macOS with Bun 1.4.4, without flushing the OS cache or invoking a model. The labeled benchmark harness is not distributed with the plugin.

### Ranked retrieval

| Implementation | 30 notes | 50 notes | 1,000 notes | Complete hits¹ |
| --- | ---: | ---: | ---: | ---: |
| Second Brain, Rust (current) | 16.7 / 28.4 | 19.5 / 24.2 | 312.8 / 355.8 | 12 / 40 / 40 |
| Second Brain, Python (previous) | 27.0 / 35.4 | 16.0 / 21.3 | 245.3 / 291.8 | 12 / 40 / 40 |
| Stock GitMark, resident Python | 17.8 / 22.0 | 4.09 / 8.15 | 7.83 / 30.2 | 12 / 40 / 40 |
| Stock GitMark, standalone CLI | 204.7 / 258.5 | 162.4 / 211.3 | 154.8 / 183.4 | 12 / 40 / 40 |
| Pilot GitMark, resident Python | 17.1 / 23.9 | 4.43 / 8.30 | 7.72 / 31.6 | 11 / 40 / 40 |
| Pilot GitMark, standalone CLI | 158.6 / 180.2 | 143.3 / 305.2 | 152.4 / 206.4 | 11 / 40 / 40 |
| QMD SDK, BM25 | 0.306 / 0.537 | 0.196 / 0.319 | 0.453 / 1.07 | 0 / 18 / 18 |
| Direct FTS5, Bun | 0.389 / 0.476 | 0.054 / 0.126 | 0.096 / 0.735 | 0 / 18 / 18 |
| Direct FTS5, Rust via Node-API | 0.681 / 1.10 | 0.048 / 0.119 | 0.064 / 0.736 | 0 / 18 / 18 |
| FTS5 with OR, lexical only | 0.836 / 1.79 | 0.175 / 0.269 | 0.215 / 1.86 | 8 / 40 / 40 |
| FTS5 + sqlite-vec, LSA with rank fusion | 0.863 / 1.64 | 0.276 / 0.437 | 0.347 / 2.13 | 10 / 40 / 39 |

¹ A complete hit means **all required files appeared in the first five results**. The denominators are 16, 40, and 40 answerable questions respectively. Each synthetic corpus also had six questions expected to produce no answer; those were scored separately. A file hit does not establish that the excerpt contains the answer.

The implementations do different amounts of work. Second Brain rechecks source hashes and packages up to 2,048 bytes of documents. Pilot adapters package prepared data without rechecking each file per query; the GitMark pilot also uses different file names and indexed metadata. Stock GitMark queries a prepared index without building a Second Brain evidence packet. CLI rows include interpreter startup per query. Index construction is excluded from the table.

On the working corpus the Rust port and previous Python implementation returned identical packets in all 64 paired calls. On 1,000 notes, the **first result including open and indexing** took 1.77 s in Rust and 7.32 s in Python. Python had lower warm p95 on that corpus. QMD and direct FTS5 often answered in under a millisecond but missed the target file on all 16 working questions with these settings. Adding `sqlite-vec` to lexical OR raised complete hits from 8 to 10 on the working corpus, but reduced them from 40 to 39 on the larger synthetic corpus.

### Text and structural search

| Implementation | 30 notes | 50 notes | 1,000 notes | Complete hits¹ |
| --- | ---: | ---: | ---: | ---: |
| `omp grep`, whole question | 133.3 / 147.5 | 124.5 / 152.7 | 227.1 / 262.2 | 0 / 18 / 18 |
| `omp grep`, question keywords | 123.0 / 152.2 | 124.7 / 149.0 | 212.2 / 254.1 | 2 / 15 / 12 |
| `rg`, whole question | 8.39 / 21.2 | 10.4 / 21.6 | 120.0 / 145.1 | 0 / 18 / 18 |
| `rg`, question keywords | 6.28 / 15.7 | 8.46 / 19.0 | 121.3 / 143.3 | 2 / 15 / 12 |
| `ast-grep`, question as AST pattern | 17.9 / 24.8 | 7.10 / 14.9 | 119.5 / 139.6 | 2 / 0 / 0 |
| `ast-grep`, keywords in Markdown nodes | 85.4 / 95.2 | 23.5 / 51.9 | 424.9 / 455.3 | 2 / 15 / 12 |

These times are for command execution only. `omp grep` runs as a CLI; `rg` and `ast-grep` are OMP shell built-ins. The hit check takes the first five paths in sorted order, not relevance order. Keyword mode uses up to three long, meaningful words from the question, without gold-answer hints. AST patterns match structure rather than literal text. These are controls for finding known terms or shapes, not measures of agent answer quality.

## Verification from a Git checkout

Run from the plugin root. Tests and audit scripts are not included in the packed plugin.

```bash
cargo fmt --manifest-path native/Cargo.toml -- --check
cargo test --locked --manifest-path native/Cargo.toml
cargo build --locked --release --manifest-path native/Cargo.toml
bun test binding.test.ts kb.test.ts journal.test.ts privacy.test.ts observations.test.ts setup.test.ts
bun tools/handoff-eval.ts
python3 tools/test_check_release.py -q
python3 tools/check_release.py --git-history --private-denylist "$PRIVATE_DENYLIST"
```

`handoff-eval.ts` compares journal and runbook retrieval with a plain `HANDOFF.md` baseline. All three passed 7/7 public synthetic queries: the right entry with the next check and outcome, both entries on an ambiguous query, or no match. This does not establish superiority on production tasks. `PRIVATE_DENYLIST` points to your private list of excluded strings. The source archive contains neither a local database nor operator notes. The project is [MIT licensed](LICENSE); see [THIRD_PARTY_NOTICES](THIRD_PARTY_NOTICES) for upstream material.
