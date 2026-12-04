// Maintenance CLI for the native journal.  Backup and restore are executed by
// the resident Rust worker through the same journal RPC envelope as normal
// operations; no journal storage code remains in TypeScript.

import {chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {parseArgs} from 'node:util';
import type {Binding} from './contracts';
import {
  JournalError, openJournal, type BackupReport, type JournalClient,
  type RestoreOptions, type RestoreReport,
} from './journal';

export type {BackupReport, RestoreOptions, RestoreReport} from './journal';

function fail(code: ConstructorParameters<typeof JournalError>[0], message: string): never {
  throw new JournalError(code, message);
}

// The operator supplies the binding path; native runtime_open performs the
// semantic validation.  There is deliberately no files/approval map here.
function policyBinding(path: string): Binding {
  let parsed: unknown;
  try { parsed = JSON.parse(readFileSync(path, 'utf8')); }
  catch { return fail('binding_unavailable', 'binding unavailable'); }
  if (!parsed || typeof parsed !== 'object' || Array.isArray(parsed)) {
    return fail('binding_unavailable', 'binding unavailable');
  }
  const binding = parsed as Partial<Binding>;
  if (typeof binding.project !== 'string' || typeof binding.stateDir !== 'string' ||
      typeof binding.kbRoot !== 'string') {
    return fail('binding_unavailable', 'binding unavailable');
  }
  return binding as Binding;
}

export async function runBackup(
  binding: Binding,
  out: string,
  options: {revocations?: string} = {},
): Promise<BackupReport> {
  const journal = await openJournal(binding);
  try { return await journal.backup(out, options); }
  finally { await journal.close(); }
}

export async function runRestore(binding: Binding, options: RestoreOptions): Promise<RestoreReport> {
  // Restore writes a new database that may not be open anywhere.  A private
  // scratch binding gives the worker a project identity without opening the
  // eventual target path.
  const scratch = realpathSync(mkdtempSync(join(tmpdir(), 'sb-journal-restore-')));
  chmodSync(scratch, 0o700);
  const scratchKb = join(scratch, 'kb');
  mkdirSync(scratchKb, {mode: 0o700});
  const scratchBinding: Binding = {
    ...binding, stateDir: scratch, kbRoot: scratchKb,
    worktrees: [scratch], conversationMemory: false,
  };
  let journal: JournalClient | undefined;
  try {
    journal = await openJournal(scratchBinding);
    return await journal.restore(options);
  } finally {
    try { await journal?.close(); }
    finally { rmSync(scratch, {recursive: true, force: true}); }
  }
}

export async function main(argv: string[]): Promise<number> {
  try {
    const [command, ...rest] = argv;
    const {values} = parseArgs({
      args: rest,
      options: {
        policy: {type: 'string'}, out: {type: 'string'}, from: {type: 'string'},
        manifest: {type: 'string'}, evidence: {type: 'string'},
        revocations: {type: 'string'}, head: {type: 'string'},
      },
      allowPositionals: false,
      strict: true,
    });
    if (!values.policy) fail('validation_error', '--policy is required');
    let binding: Binding;
    try { binding = policyBinding(values.policy); }
    catch { return fail('binding_unavailable', 'binding unavailable'); }
    let report: BackupReport | RestoreReport;
    if (command === 'backup') {
      if (!values.out) fail('validation_error', '--out is required');
      report = await runBackup(binding, values.out, {revocations: values.revocations});
    } else if (command === 'restore') {
      if (!values.out || !values.from || !values.revocations || !values.head) {
        fail('validation_error', 'restore requires --from, --out, --revocations and --head');
      }
      report = await runRestore(binding, {
        from: values.from, out: values.out, revocations: values.revocations, head: values.head,
        manifest: values.manifest, evidence: values.evidence,
      });
    } else {
      fail('validation_error', 'command must be backup or restore');
    }
    process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    return 0;
  } catch (error) {
    const known = error instanceof JournalError
      ? error
      : new JournalError('storage_unavailable', 'maintenance command failed');
    process.stderr.write(`error: ${known.code}: ${known.message}\n`);
    return 1;
  }
}

if (import.meta.main) process.exitCode = await main(process.argv.slice(2));
