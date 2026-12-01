# Second Brain for OMP

[Русский (primary README)](README.md)

Second Brain is a project-scoped memory extension for OMP development and operations sessions. An agent can look up a runbook in approved Markdown files, cite an exact revision, and resume work from a local SQLite journal after a restart. It can remember a decision and its reason, the test that covers a regression, or the next check for an incident whose outcome is still unknown.

**Search is local; reading a result may not be.** `brain_read` sends the entire approved file, including its metadata, to the model selected in OMP. Switching providers does not narrow the project's access. Keep secrets and other people's personal data out of project memory. Past approval is never permission to carry out another operation.

## Set up one project

You need OMP, Bun, and Rust with Cargo. The documented setup was tested on macOS arm64 with OMP 19.4.0 and Bun 1.4.4. Python and an existing GitMark index are not required. Since `0.1.0-rc.4`, no model allowlist is needed; old `models` fields are ignored. Run the following in one Bash shell, starting in the plugin repository or unpacked source archive.

### 1. Build the search worker

```bash
export PLUGIN_DIR="$(pwd -P)"
cargo build --locked --release --manifest-path "$PLUGIN_DIR/native/Cargo.toml"
test -x "$PLUGIN_DIR/native/target/release/brain-kb-worker"
```

Choose two existing directories: the project from which you run `omp`, and a knowledge base containing `runbook.md`. For a smoke test, the Markdown file can contain:

```markdown
---
status: active
title: Verify a restored backup
---
# Verify a restored backup
After restoring the backup, open the control file and compare its SHA-256 digest.
```

### 2. Approve a specific revision for the project

```bash
read -r -p 'Project directory: ' WORKTREE
read -r -p 'Directory containing runbook.md: ' KB_ROOT
export WORKTREE KB_ROOT
```

This writes a private binding for the physical project path and the SHA-256 of the file's exact bytes. It refuses to overwrite an existing policy.

```bash
POLICY=$(bun - <<'JS'
import { mkdirSync, readFileSync, realpathSync, writeFileSync } from 'node:fs';
import { dirname, basename, join } from 'node:path';
import { homedir } from 'node:os';
import { createHash } from 'node:crypto';
import { projectPolicy } from './binding.ts';
process.umask(0o077);
const work = realpathSync(process.env.WORKTREE), kb = realpathSync(process.env.KB_ROOT);
const policy = projectPolicy(work), key = basename(policy, '.json');
const state = join(homedir(), '.local', 'share', 'omp-second-brain', key);
const file = 'runbook.md', source = join(kb, file);
if (realpathSync(source) !== source) throw Error('Choose a file without symlinks');
const hash = createHash('sha256').update(readFileSync(source)).digest('hex');
for (const dir of [dirname(policy), state]) mkdirSync(dir, {recursive:true, mode:0o700});
writeFileSync(policy, JSON.stringify({project:'my-project', worktrees:[work],
  kbRoot:kb, stateDir:realpathSync(state),
  files:{[file]:hash}}, null, 2), {flag:'wx', mode:0o600});
console.log(policy);
JS
)
```

You must own the policy file (`0600`), its parent directory (`0700`), and the state directory (`0700`). Keep state outside the project and the knowledge base. If a note changes, review the new revision, update its approved hash, and start a new OMP session. Recomputing hashes automatically on startup would silently approve unreviewed content.

### 3. Check the binding

```bash
cd "$WORKTREE"
export OMP_BRAIN_BINDING="${POLICY:?Create the binding first}"
"$PLUGIN_DIR/launch" --no-extensions
```

Enter `/brain status`. For a fresh setup, expect `project: my-project`, `selected: null`, and an empty `open` list. Ask: “How do we verify a restored backup? Find the runbook with `brain_context` and check its revision with `brain_read`.” With the sample above, the answer should cite `runbook.md` and mention the SHA-256 comparison. Exit OMP before the next step.

### 4. Enable discovery for ordinary `omp` sessions

From the project directory, create a loader with a relative import. Keep the plugin at the referenced location. The loader contains no key, model name, or knowledge-base path.

```bash
bun - <<'JS'
import { mkdirSync, writeFileSync } from 'node:fs';
import { relative, resolve } from 'node:path';
const dir = resolve('.omp/extensions');
mkdirSync(dir, {recursive:true});
const src = relative(dir, resolve(process.env.PLUGIN_DIR, 'extension.ts'));
writeFileSync(resolve(dir, 'second-brain.ts'),
  `export { default } from ${JSON.stringify('./' + src)};\n`, {flag:'wx'});
JS
unset OMP_BRAIN_BINDING
omp
```

`/brain status` should show the same project without `-e`. By default, OMP looks under `~/.config/omp/second-brain/projects/` using the SHA-256 of the physical working-directory path. If `/brain` is missing, check `pwd -P`, the loader file, and whether you started a new session. For an access denial, check the project path and policy permissions. For a rejected note, check its revision hash.

## Search and cross-session memory

`brain_context` returns up to five documents. Its 2,048-byte budget covers the serialized document objects, not the entire model context. `line` is the start of the section; `offset` is the start of the excerpt in the full text, in UTF-16 code units. `excerpt: true` means the text is incomplete. If `requiresRead: true`, a nearby warning may be missing. Before applying a procedure, use `brain_read` with `type: source` and the returned `id` and `revision`. When `stale: true`, verify the procedure is still current.

For **conversation memory**, add `"conversationMemory": true` to the private policy and start a new session. Without it, conversation facts are not saved. No slash command is needed to remember a fact or ask about it later. The agent can call `brain_remember` during its ordinary turn with a short, exact quote. User statements remain user reports, not independently verified facts. For a successful `bun test`, `cargo test`, or `pytest` run, the agent can save the command without its terminal output. There is no background model call after a reply, on a timer, or at shutdown.

Preserve the detail the next engineer needs. A developer may need to know why a handler preserves event order and which test checks it. An operator may need “rollback started in staging; outcome unknown; check the service version.” Starting a rollback is not evidence that it succeeded. Check the current state before acting.

On a later turn the extension retrieves up to five lexical matches from the project's records. The agent can use `brain_recall` for past decisions or recent unfinished work. Markdown references on checkpoints are checked again. If two tasks match, the agent can ask which one you mean. Subagents can search and read approved runbooks, but only the main session manages the project journal. A delegated brief is not stored as the user's words, and a subagent's runbook search does not return the parent's checkpoint.

The journal lives at `stateDir/second-brain/PROJECT/journal.db`. Recalled excerpts may reach the selected model provider. The plugin does not copy the whole conversation. “Do not remember” pauses conversation memory for the rest of the session; it does not erase older records or OMP's transcript.

### Manual journal commands

| Task | Action |
| --- | --- |
| Start a task | `/brain new`. The request does not appear in the saved list until it has an entry. |
| Save an evidence-backed checkpoint | The agent calls `brain_checkpoint`. Summary, next step, and any nonempty external ID must be exact quotes from approved sources. Reconcile unknown external outcomes before retrying. |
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
bun test binding.test.ts kb.test.ts journal.test.ts
python3 tools/test_check_release.py -q
python3 tools/check_release.py --git-history --private-denylist "$PRIVATE_DENYLIST"
```

`PRIVATE_DENYLIST` points to your private file of strings that must not appear in the distribution. The audit checks reachable Git history and the actual `npm pack` archive against reviewed source. The package contains source code, not a local binary, access policies, or notes. Pattern checks supplement human review. The npm package is private (`private: true`); the project does not grant a general redistribution license.
