import { Database } from 'bun:sqlite';
import { afterEach, describe, expect, test } from 'bun:test';
import { createHash } from 'node:crypto';
import { spawn } from 'node:child_process';
import {
  appendFileSync, chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync,
  readFileSync, realpathSync, rmSync, symlinkSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import type { Binding, Entry, Journal, Put } from './contracts';
import { JournalError, journalPath, openJournal, readRevocationLog, revocationLogPath } from './journal';
import { runBackup, runRestore, main, type Manifest } from './journal-cli';

const sha = (value: string) => createHash('sha256').update(value).digest('hex');

// contracts.ts adds this optional trusted-client argument in parallel.
type JournalWithRead = Journal & {
  put(request: string, session: string, input: Put, readVersion?: number): Entry;
};
const roots: string[] = [];

function tempRoot(): string {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'sb-journal-')));
  chmodSync(root, 0o700);
  roots.push(root);
  return root;
}

afterEach(() => {
  while (roots.length) rmSync(roots.pop()!, { recursive: true, force: true });
});

function binding(stateDir: string, project = 'proj-a', kbRoot = join(stateDir, 'kb'), files: Record<string, string> = {}): Binding {
  mkdirSync(kbRoot, { recursive: true, mode: 0o700 });
  return { project, worktrees: [stateDir], stateDir, kbRoot, files };
}

function source(kbRoot: string, name: string, text: string): string {
  const path = join(kbRoot, name);
  mkdirSync(dirname(path), { recursive: true, mode: 0o700 });
  writeFileSync(path, text);
  return sha(text);
}

function put(expected: number, operation: string, extra: Partial<Put> = {}): Put {
  return {
    kind: 'checkpoint', key: 'k', outcome: 'observed', summary: 'summary', next: 'next',
    refs: [], externalId: '', expected, operation, ...extra,
  };
}

function code(fn: () => unknown): string {
  try { fn(); return 'none'; } catch (error) { return error instanceof JournalError ? error.code : 'unexpected'; }
}

function must<T>(value: T | null): T {
  if (value === null) throw new Error('expected a value');
  return value;
}

function counts(stateDir: string, project = 'proj-a') {
  const db = new Database(journalPath(binding(stateDir, project)), { readonly: true });
  const n = (table: string) => Number((db.query(`SELECT count(*) AS n FROM ${table}`).get() as Record<string, unknown>).n);
  const result = { revisions: n('revisions'), events: n('events'), operations: n('operations'), revocations: n('revocations') };
  db.close();
  return result;
}

function journalDir(target: Binding): string {
  const dir = dirname(journalPath(target));
  mkdirSync(dir, { recursive: true, mode: 0o700 });
  return dir;
}

function installLog(from: string, target: Binding) {
  const to = revocationLogPath(target);
  copyFileSync(from, to);
  chmodSync(to, 0o600);
}

function logHead(path: string): string {
  return sha(readFileSync(path));
}

function restoreWithLog(
  target: Binding, from: string, out: string, revocations: string,
  extra: { manifest?: string; evidence?: string } = {},
) {
  return runRestore(target, { from, out, revocations, head: logHead(revocations), ...extra });
}

function failure(fn: () => unknown): { code: string; message: string } {
  try { fn(); return { code: 'none', message: '' }; } catch (error) {
    return {
      code: error instanceof JournalError ? error.code : 'unexpected',
      message: error instanceof Error ? error.message : '',
    };
  }
}

function restoreTarget(target: Binding): string {
  return join(journalDir(target), 'journal.db');
}

describe('journal contract', () => {
  test('project experience survives reopening, stays isolated, and disappears on retraction', () => {
    const b={...binding(tempRoot()),conversationMemory:true};
    const first=openJournal(b);
    const item=put(0,'operation',{kind:'memory',key:'format',summary:'Отчёты проекта храним в Markdown',next:'',externalId:'user'});
    first.put('first','session-1',item);first.close();
    const next=openJournal(b),other=openJournal({...b,project:'separate'});
    try {
      expect(next.recall('В каком формате отчёты?').map(r=>r.summary)).toEqual([item.summary]);
      expect(other.recall('Markdown')).toEqual([]);
      expect(next.recall('несвязанная тема')).toEqual([]);
      next.retract('first','format',1,'session-2','forget');
      expect(next.recall('Markdown')).toEqual([]);expect(next.recall('')).toEqual([]);
    } finally {next.close();other.close();}
  });
  test('put, read, list, requests and revisions persist across reopen', () => {
    const state = tempRoot();
    const b = binding(state);
    const journal = openJournal(b);
    const first = journal.put('req-1', 'sess-1', put(0, 'op-1'));
    expect(first).toEqual({
      kind: 'checkpoint', key: 'k', version: 1, request: 'req-1', session: 'sess-1',
      outcome: 'observed', summary: 'summary', next: 'next', refs: [], externalId: '',
    });
    const second = journal.put('req-1', 'sess-1', put(1, 'op-2', {
      kind: 'candidate', outcome: 'unknown', summary: 'later', next: 'verify',
      refs: [{ id: 'notes/a.md', revision: 'r1' }], externalId: 'job-42',
    }));
    expect(second.version).toBe(2);
    expect(journal.read('req-1', 'k')).toEqual(second);
    expect(journal.list('req-1')).toEqual([second]);
    expect(journal.requests()).toEqual(['req-1']);
    expect(journal.read('req-1', 'missing')).toBeNull();
    journal.close();
    expect(counts(state)).toEqual({ revisions: 2, events: 2, operations: 2, revocations: 0 });

    const reopened = openJournal(b);
    expect(reopened.read('req-1', 'k')).toEqual(second);
    reopened.close();
  });

  test('stale expected is rejected and leaves no revision or event', () => {
    const state = tempRoot();
    const journal = openJournal(binding(state));
    journal.put('req-1', 'sess-1', put(0, 'op-1'));
    journal.put('req-1', 'sess-1', put(1, 'op-2'));
    expect(code(() => journal.put('req-1', 'sess-1', put(1, 'op-stale')))).toBe('revision_conflict');
    expect(code(() => journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-stale'))).toBe('revision_conflict');
    expect(journal.read('req-1', 'k')!.version).toBe(2);
    expect(existsSync(revocationLogPath(binding(state)))).toBe(false);
    journal.close();
    expect(counts(state)).toEqual({ revisions: 2, events: 2, operations: 2, revocations: 0 });
  });

  test('lost-response retry replays before CAS and rejects changed content', () => {
    const state = tempRoot();
    const journal = openJournal(binding(state));
    const original = journal.put('req-1', 'sess-1', put(0, 'op-1'));
    expect(journal.put('req-1', 'sess-1', put(0, 'op-1'))).toEqual(original);
    expect(counts(state)).toEqual({ revisions: 1, events: 1, operations: 1, revocations: 0 });

    const second = journal.put('req-1', 'sess-1', put(1, 'op-2'));
    expect(second.version).toBe(2);
    expect(journal.put('req-1', 'sess-1', put(0, 'op-1'))).toEqual(original);
    expect(journal.read('req-1', 'k')!.version).toBe(2);

    expect(code(() => journal.put('req-1', 'sess-1', put(0, 'op-1', { summary: 'changed' })))).toBe('operation_conflict');
    expect(code(() => journal.put('req-1', 'sess-1', put(1, 'op-1')))).toBe('operation_conflict');
    journal.close();
    expect(counts(state)).toEqual({ revisions: 2, events: 2, operations: 2, revocations: 0 });
  });

  test('session readVersion is checked after idempotent replay but before CAS', () => {
    const state = tempRoot();
    const journal = openJournal(binding(state)) as JournalWithRead;
    journal.put('req-1', 'sess-1', put(0, 'op-1'), 0);
    const second = journal.put('req-1', 'sess-1', put(1, 'op-2'), 1);
    expect(second.version).toBe(2);

    // A lost response on a replacement is replayed even when a fresh session read 0.
    expect(journal.put('req-1', 'fresh-session', put(1, 'op-2'), 0)).toEqual(second);
    expect(journal.read('req-1', 'k')!.version).toBe(2);

    // A different operation does not replay and a stale CAS still conflicts without readVersion.
    expect(code(() => journal.put('req-1', 'sess-1', put(1, 'op-3')))).toBe('revision_conflict');
    expect(code(() => journal.put('req-1', 'sess-1', put(2, 'op-4'), 1))).toBe('revision_conflict');
    expect(journal.read('req-1', 'k')!.version).toBe(2);

    expect(journal.put('req-1', 'sess-1', put(2, 'op-5'), 2).version).toBe(3);
    journal.close();
    expect(counts(state)).toEqual({ revisions: 3, events: 3, operations: 3, revocations: 0 });
  });

  test('an already-open read reconciles a logged retraction whose transaction did not commit', () => {
    const state = tempRoot();
    const journal = openJournal(binding(state));
    journal.put('task-1', 'sess-1', put(0, 'op-1'));
    const at = new Date().toISOString();
    const hash = sha(JSON.stringify(['task-1', 'k', 1, 'revoke-crash', at, '']));
    writeFileSync(revocationLogPath(binding(state)), `${JSON.stringify({
      seq: 1, project: 'proj-a', request: 'task-1', key: 'k', version: 1,
      operation: 'revoke-crash', at, prevHash: '', hash,
    })}\n`, { mode: 0o600 });
    expect(journal.read('task-1', 'k')).toBeNull();
    expect(journal.requests()).toEqual([]);
    expect(counts(state)).toEqual({ revisions: 2, events: 2, operations: 1, revocations: 1 });
    journal.close();
  });

  test('distinct requests do not share keys or operation keys', () => {
    const journal = openJournal(binding(tempRoot()));
    const a = journal.put('req-a', 'sess-a', put(0, 'same-operation'));
    const b = journal.put('req-b', 'sess-b', put(0, 'same-operation'));
    expect(a.request).toBe('req-a');
    expect(b.request).toBe('req-b');
    expect(a.version).toBe(1);
    expect(b.version).toBe(1);
    expect(journal.requests()).toEqual(['req-a', 'req-b']);
    expect(journal.list('req-a')).toEqual([a]);
    expect(journal.list('req-b')).toEqual([b]);
    expect(journal.read('req-b', 'k')).toEqual(b);
    journal.close();
  });

  test('retraction is final and blocks old retries, reads and exports', () => {
    const state = tempRoot();
    const journal = openJournal(binding(state));
    const original = journal.put('req-1', 'sess-1', put(0, 'op-1', {
      refs: [{ id: 'notes/a.md', revision: 'r1' }],
    }));
    journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-1');
    expect(journal.read('req-1', 'k')).toBeNull();
    expect(journal.list('req-1')).toEqual([]);
    expect(journal.requests()).toEqual([]);
    expect(code(() => journal.put('req-1', 'sess-1', put(0, 'op-1', { refs: [{ id: 'notes/a.md', revision: 'r1' }] })))).toBe('retracted');
    expect(code(() => journal.put('req-1', 'sess-1', put(0, 'op-new')))).toBe('retracted');
    expect(code(() => journal.put('req-1', 'sess-1', put(2, 'op-new-2')))).toBe('retracted');
    journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-1');
    expect(code(() => journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-2'))).toBe('retracted');
    expect(original.version).toBe(1);
    journal.close();
    expect(counts(state)).toEqual({ revisions: 2, events: 2, operations: 1, revocations: 1 });
    expect(readFileSync(revocationLogPath(binding(state)), 'utf8').trim().split('\n')).toHaveLength(1);

    const reopened = openJournal(binding(state));
    expect(reopened.read('req-1', 'k')).toBeNull();
    reopened.close();

    const other = openJournal(binding(state, 'proj-b'));
    expect(other.put('req-1', 'sess-1', put(0, 'op-1')).version).toBe(1);
    other.close();
  });

  test('a legacy backup still restores; the upgraded journal preserves provenance through a second backup',()=>{
    const root=tempRoot(),b=binding(join(root,'state')); const initial=openJournal(b);
    const old=initial.put('r','s',put(0,'first'));initial.close();
    const db=new Database(journalPath(b));db.run('ALTER TABLE revisions DROP COLUMN provenance');db.run('PRAGMA user_version=1');db.close();
    const empty=join(root,'log');writeFileSync(empty,'',{mode:0o600});const archive=join(root,'old.db');runBackup(b,archive);
    const target={...binding(join(root,'target')),conversationMemory:true};runRestore(target,{from:archive,out:restoreTarget(target),revocations:empty,head:logHead(empty)});
    const migrated=openJournal(target);expect(migrated.read('r','k')).toEqual(old);
    const provenance={basis:'agent-hypothesis' as const,source:'Tests failed: bun test queue.test.ts',receipt:sha('receipt')};
    const claim=put(0,'second',{kind:'memory',key:'finding',summary:'Possible race in queue',outcome:'unknown',provenance,externalId:'48172'});
    const saved=migrated.put('r','s',claim);expect(migrated.read('r','finding')?.provenance).toEqual(provenance);
    expect(migrated.recall('48172')[0]?.key).toBe('finding');expect(migrated.recall('failed')[0]?.key).toBe('finding');
    expect(code(()=>migrated.put('r','s',{...claim,provenance:{...provenance,receipt:sha('other')}}))).toBe('operation_conflict');migrated.close();
    const copy=join(root,'new.db');runBackup(target,copy);const final=binding(join(root,'final'));runRestore(final,{from:copy,out:restoreTarget(final),revocations:empty,head:logHead(empty)});
    const restored=openJournal(final);try{expect(restored.read('r','finding')).toEqual(saved);}finally{restored.close();}
  });
  test('foreign schema and project mismatch are refused', () => {
    const state = tempRoot();
    const dir = join(state, 'second-brain', 'proj-a');
    mkdirSync(dir, { recursive: true, mode: 0o700 });
    const file = join(dir, 'journal.db');
    const foreign = new Database(file);
    foreign.run('PRAGMA user_version = 9');
    foreign.close();
    expect(code(() => openJournal(binding(state)))).toBe('storage_unavailable');
    unlinkSync(file);
    const unknown = new Database(file);
    unknown.run('CREATE TABLE other(x)');
    unknown.close();
    expect(code(() => openJournal(binding(state)))).toBe('storage_unavailable');
    unlinkSync(file);

    const journal = openJournal(binding(state));
    journal.put('req-1', 'sess-1', put(0, 'op-1'));
    journal.close();
    const otherDir = join(state, 'second-brain', 'proj-b');
    mkdirSync(otherDir, { recursive: true, mode: 0o700 });
    copyFileSync(file, join(otherDir, 'journal.db'));
    expect(code(() => openJournal(binding(state, 'proj-b')))).toBe('binding_unavailable');
  });
});

describe('competing writers', () => {
  test('three processes serialize versions without lost updates', async () => {
    const worker = fileURLToPath(new URL('./journal.race-worker.ts', import.meta.url));
    const state = tempRoot();
    const rounds = 10;
    const writers = 3;
    const run = (index: number) => {
      const { promise, resolve, reject } = Promise.withResolvers<{ code: number | null; stdout: string; stderr: string }>();
      const child = spawn(process.execPath, [worker, state, 'race', String(index), String(rounds)], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      let stdout = '';
      let stderr = '';
      child.stdout.on('data', (chunk: Buffer) => { stdout += chunk.toString(); });
      child.stderr.on('data', (chunk: Buffer) => { stderr += chunk.toString(); });
      child.on('error', reject);
      child.on('close', (exitCode) => resolve({ code: exitCode, stdout, stderr }));
      return promise;
    };
    const results = await Promise.all(Array.from({ length: writers }, (_, index) => run(index)));
    for (const result of results) {
      expect(result.stderr).toBe('');
      expect(result.code).toBe(0);
    }
    const versions = results.flatMap((result) => JSON.parse(result.stdout.trim()) as number[]);
    expect(versions).toHaveLength(writers * rounds);
    expect([...versions].sort((a, b) => a - b)).toEqual(Array.from({ length: writers * rounds }, (_, index) => index + 1));
    expect(counts(state, 'race')).toEqual({
      revisions: writers * rounds, events: writers * rounds, operations: writers * rounds, revocations: 0,
    });
    const journal = openJournal(binding(state, 'race'));
    expect(journal.read('race', 'k')!.version).toBe(writers * rounds);
    journal.close();
  }, 30000);
});

describe('backup and restore', () => {
  test('verified backup restores live entries, refs and checkpoint evidence', () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# approved\n\nStep one.\n');
    const b = binding(state, 'proj-a', kb, { 'notes/a.md': approved });
    const journal = openJournal(b);
    const checkpoint = journal.put('task-1', 'sess-1', put(0, 'cp-1', {
      kind: 'checkpoint', outcome: 'unknown', refs: [{ id: 'notes/a.md', revision: approved }], externalId: 'job-42',
    }));
    const candidate = journal.put('task-1', 'sess-1', put(0, 'cand-1', {
      key: 'candidate-1', kind: 'candidate', refs: [{ id: 'notes/a.md', revision: approved }],
    }));
    journal.put('task-2', 'sess-2', put(0, 'other-1', { key: 'checkpoint-1', summary: 'second request' }));
    journal.close();

    const backup = join(state, 'backup.db');
    const report = runBackup(b, backup);
    expect(report.ok).toBe(true);
    expect(report.live).toBe(3);
    expect(report.evidenceFiles).toBe(1);
    expect(report.revocations).toBeNull();
    expect(report.revocationHead).toBe(sha(''));
    const manifest = JSON.parse(readFileSync(`${backup}.manifest.json`, 'utf8')) as Manifest;
    expect(manifest.project).toBe('proj-a');
    expect(manifest.live).toHaveLength(3);
    expect(manifest.evidence[0].id).toBe('notes/a.md');
    expect(readFileSync(join(`${backup}.evidence`, manifest.evidence[0].path), 'utf8')).toBe('# approved\n\nStep one.\n');

    const emptyLog = join(state, 'empty.log');
    writeFileSync(emptyLog, '', { mode: 0o600 });
    const fresh = binding(tempRoot(), 'proj-a', join(roots[roots.length - 1], 'kb'), { 'notes/a.md': approved });
    const out = restoreTarget(fresh);
    expect(code(() => runRestore(fresh, {
      from: backup, out, revocations: join(state, 'missing.log'), head: sha(''),
    }))).toBe('revocation_log_unavailable');
    expect(existsSync(out)).toBe(false);
    expect(logHead(emptyLog)).toBe(report.revocationHead);
    const restored = restoreWithLog(fresh, backup, out, emptyLog);
    expect(restored.ok).toBe(true);
    expect(restored.live).toBe(3);
    expect(restored.appliedRevocations).toBe(0);
    installLog(emptyLog, fresh);
    const opened = openJournal(fresh);
    const readCheckpoint = must(opened.read('task-1', 'k'));
    expect(readCheckpoint).toEqual(checkpoint);
    expect(readCheckpoint.refs).toEqual([{ id: 'notes/a.md', revision: approved }]);
    expect(readCheckpoint.externalId).toBe('job-42');
    expect(opened.read('task-1', 'candidate-1')).toEqual(candidate);
    expect(opened.requests()).toEqual(['task-1', 'task-2']);
    expect(opened.list('task-2')).toHaveLength(1);
    opened.close();
    expect(code(() => restoreWithLog(fresh, backup, out, emptyLog))).toBe('storage_unavailable');
  });

  test('backup refuses a hash revision that is not the approved bytes', () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# approved\n');
    const b = binding(state, 'proj-a', kb, { 'notes/a.md': approved });
    const journal = openJournal(b);
    journal.put('task-1', 'sess-1', put(0, 'cp-1', {
      refs: [{ id: 'notes/a.md', revision: sha('other revision') }],
    }));
    journal.close();
    const backup = join(state, 'backup.db');
    const mismatch = failure(() => runBackup(b, backup));
    expect(mismatch.code).toBe('validation_error');
    expect(mismatch.message).not.toContain('notes/a.md');
    expect(existsSync(backup)).toBe(false);
    expect(existsSync(`${backup}.manifest.json`)).toBe(false);
    expect(existsSync(`${backup}.evidence`)).toBe(false);

    const opaqueState = tempRoot();
    const opaqueKb = join(opaqueState, 'kb');
    const opaqueHash = source(opaqueKb, 'notes/a.md', '# opaque\n');
    const opaque = binding(opaqueState, 'proj-a', opaqueKb, { 'notes/a.md': opaqueHash });
    const opaqueJournal = openJournal(opaque);
    opaqueJournal.put('task-1', 'sess-1', put(0, 'cp-1', {
      refs: [{ id: 'notes/a.md', revision: 'rev-1' }],
    }));
    opaqueJournal.close();
    expect(code(() => runBackup(opaque, join(opaqueState, 'backup.db')))).toBe('validation_error');
  });

  test('backup is a consistent snapshot while the journal stays open', () => {
    const state = tempRoot();
    const b = binding(state);
    const journal = openJournal(b);
    const entry = journal.put('task-1', 'sess-1', put(0, 'cp-1'));
    const backup = join(state, 'open-backup.db');
    const report = runBackup(b, backup);
    expect(report.live).toBe(1);
    expect(report.sha256).toMatch(/^[a-f0-9]{64}$/);
    journal.retract('task-1', 'k', 1, 'sess-1', 'revoke-open');
    journal.close();

    const fresh = binding(tempRoot());
    const out = restoreTarget(fresh);
    const log = join(state, 'open.log');
    writeFileSync(log, readFileSync(revocationLogPath(b)), { mode: 0o600 });
    const restored = restoreWithLog(fresh, backup, out, log);
    expect(restored.appliedRevocations).toBe(1);
    installLog(log, fresh);
    const opened = openJournal(fresh);
    expect(opened.read('task-1', 'k')).toBeNull();
    opened.close();
    expect(entry.version).toBe(1);
  });

  test('an old backup opened against the authoritative log does not resurrect', () => {
    const state = tempRoot();
    const b = binding(state);
    const journal = openJournal(b);
    journal.put('task-1', 'sess-1', put(0, 'cp-1'));
    journal.put('task-1', 'sess-1', put(0, 'cand-1', { key: 'candidate-1', kind: 'candidate' }));
    journal.close();
    const backup = join(state, 'old.db');
    runBackup(b, backup);
    const current = openJournal(b);
    current.retract('task-1', 'candidate-1', 1, 'sess-1', 'revoke-late');
    current.close();

    const fresh = binding(tempRoot(), 'proj-a');
    const dir = journalDir(fresh);
    copyFileSync(backup, join(dir, 'journal.db'));
    copyFileSync(revocationLogPath(b), join(dir, 'revocations.log'));
    chmodSync(join(dir, 'revocations.log'), 0o600);
    const opened = openJournal(fresh);
    expect(opened.read('task-1', 'candidate-1')).toBeNull();
    expect(opened.list('task-1').map((entry) => entry.key)).toEqual(['k']);
    expect(opened.requests()).toEqual(['task-1']);
    opened.close();
    expect(readRevocationLog(revocationLogPath(fresh), 'proj-a').seq).toBe(1);
  });

  test('restore refuses unavailable, tampered or non-covering revocation history', () => {
    const state = tempRoot();
    const b = binding(state);
    const journal = openJournal(b);
    journal.put('task-1', 'sess-1', put(0, 'cp-1'));
    journal.retract('task-1', 'k', 1, 'sess-1', 'revoke-1');
    journal.close();
    const backup = join(state, 'backup.db');
    const report = runBackup(b, backup);
    expect(report.watermark.seq).toBe(1);
    expect(report.revocations).toBe(revocationLogPath(b));
    expect(report.revocationHead).toBe(logHead(revocationLogPath(b)));

    const fresh = binding(tempRoot());
    const out = restoreTarget(fresh);
    expect(code(() => runRestore(fresh, {
      from: backup, out, revocations: join(state, 'missing.log'), head: sha(''),
    }))).toBe('revocation_log_unavailable');
    expect(existsSync(out)).toBe(false);

    const empty = join(state, 'empty.log');
    writeFileSync(empty, '', { mode: 0o600 });
    expect(code(() => restoreWithLog(fresh, backup, out, empty))).toBe('revocation_log_unavailable');
    expect(existsSync(out)).toBe(false);

    const tampered = join(state, 'tampered.log');
    const lines = readFileSync(revocationLogPath(b), 'utf8').trim().split('\n');
    writeFileSync(tampered, `${lines[0].replace(/"hash":"[a-f0-9]{8}/, '"hash":"00000000')}\n`, { mode: 0o600 });
    expect(code(() => restoreWithLog(fresh, backup, out, tampered))).toBe('revocation_log_unavailable');
    expect(existsSync(out)).toBe(false);

    const current = join(state, 'current.log');
    writeFileSync(current, readFileSync(revocationLogPath(b)), { mode: 0o600 });
    expect(code(() => runRestore(fresh, {
      from: backup, out, revocations: current, head: sha('stale head'),
    }))).toBe('revocation_log_unavailable');
    expect(existsSync(out)).toBe(false);
  });

  test('revocation after backup is replayed and does not resurrect the entry', () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# source\n');
    const b = binding(state, 'proj-a', kb, { 'notes/a.md': approved });
    const journal = openJournal(b);
    journal.put('task-1', 'sess-1', put(0, 'cp-1', { refs: [{ id: 'notes/a.md', revision: approved }] }));
    journal.put('task-1', 'sess-1', put(0, 'cand-1', { key: 'candidate-1', kind: 'candidate' }));
    journal.close();
    const backup = join(state, 'backup.db');
    runBackup(b, backup);
    expect(existsSync(revocationLogPath(b))).toBe(false);

    const live = openJournal(b);
    live.retract('task-1', 'candidate-1', 1, 'sess-1', 'revoke-after-backup');
    expect(live.read('task-1', 'candidate-1')).toBeNull();
    live.close();
    expect(readRevocationLog(revocationLogPath(b), 'proj-a').seq).toBe(1);

    const fresh = binding(tempRoot(), 'proj-a', join(roots[roots.length - 1], 'kb'), { 'notes/a.md': approved });
    const out = restoreTarget(fresh);
    const restored = restoreWithLog(fresh, backup, out, revocationLogPath(b));
    expect(restored.appliedRevocations).toBe(1);
    expect(restored.watermark.seq).toBe(1);
    installLog(revocationLogPath(b), fresh);
    const opened = openJournal(fresh);
    expect(opened.read('task-1', 'candidate-1')).toBeNull();
    expect(must(opened.read('task-1', 'k')).refs).toEqual([{ id: 'notes/a.md', revision: approved }]);
    expect(opened.requests()).toEqual(['task-1']);
    opened.close();
  });

  test('failed evidence append leaves the entry live and restore refuses missing evidence', () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# evidence\n');
    const b = binding(state, 'proj-a', kb, { 'notes/a.md': approved });
    const journal = openJournal(b);
    journal.put('task-1', 'sess-1', put(0, 'cp-1', { refs: [{ id: 'notes/a.md', revision: approved }] }));
    const log = revocationLogPath(b);
    journal.close();
    const backup = join(state, 'backup.db');
    runBackup(b, backup);

    const opened = openJournal(b);
    mkdirSync(log, { mode: 0o700 });
    expect(code(() => opened.retract('task-1', 'k', 1, 'sess-1', 'revoke-1'))).toBe('revocation_log_unavailable');
    expect(code(() => opened.read('task-1', 'k'))).toBe('revocation_log_unavailable');
    opened.close();
    rmSync(log, { recursive: true, force: true });
    writeFileSync(log, '', { mode: 0o600 });
    const reopened = openJournal(b);
    expect(reopened.read('task-1', 'k')!.version).toBe(1);
    reopened.close();
    expect(counts(state)).toEqual({ revisions: 1, events: 1, operations: 1, revocations: 0 });

    const fresh = binding(tempRoot(), 'proj-a', join(roots[roots.length - 1], 'kb'), { 'notes/a.md': approved });
    const out = restoreTarget(fresh);
    const emptyLog = join(state, 'empty.log');
    writeFileSync(emptyLog, '', { mode: 0o600 });
    expect(code(() => restoreWithLog(fresh, backup, out, emptyLog, {
      evidence: join(state, 'no-evidence'),
    }))).toBe('storage_unavailable');
    expect(existsSync(out)).toBe(false);
  });

  test('restore verifies approved evidence hashes, project and manifest integrity', () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# approved\n');
    const b = binding(state, 'proj-a', kb, { 'notes/a.md': approved });
    const journal = openJournal(b);
    journal.put('task-1', 'sess-1', put(0, 'cp-1', { refs: [{ id: 'notes/a.md', revision: approved }] }));
    journal.close();
    const backup = join(state, 'backup.db');
    runBackup(b, backup);
    const manifest = JSON.parse(readFileSync(`${backup}.manifest.json`, 'utf8')) as Manifest;
    const evidenceCopy = join(state, 'evidence-copy');
    cpSync(`${backup}.evidence`, evidenceCopy, { recursive: true });
    writeFileSync(join(evidenceCopy, manifest.evidence[0].path), '# tampered\n');
    const emptyLog = join(state, 'empty.log');
    writeFileSync(emptyLog, '', { mode: 0o600 });

    const fresh = binding(tempRoot(), 'proj-a', join(roots[roots.length - 1], 'kb'), { 'notes/a.md': approved });
    const out = restoreTarget(fresh);
    expect(code(() => restoreWithLog(fresh, backup, out, emptyLog, { evidence: evidenceCopy }))).toBe('storage_unavailable');
    expect(existsSync(out)).toBe(false);

    const linkDir = join(state, 'evidence-link');
    cpSync(`${backup}.evidence`, linkDir, { recursive: true });
    const linkPath = join(linkDir, manifest.evidence[0].path);
    unlinkSync(linkPath);
    symlinkSync(join(`${backup}.evidence`, manifest.evidence[0].path), linkPath);
    expect(code(() => restoreWithLog(fresh, backup, out, emptyLog, { evidence: linkDir }))).toBe('storage_unavailable');
    expect(existsSync(out)).toBe(false);

    const wrongProject = binding(tempRoot(), 'proj-b', kb, { 'notes/a.md': approved });
    expect(code(() => restoreWithLog(wrongProject, backup, restoreTarget(wrongProject), emptyLog))).toBe('binding_unavailable');

    const wrongApproval = binding(tempRoot(), 'proj-a', join(roots[roots.length - 1], 'kb'), { 'notes/a.md': sha('other') });
    expect(code(() => restoreWithLog(wrongApproval, backup, restoreTarget(wrongApproval), emptyLog))).toBe('binding_unavailable');

    const tamperedBackup = join(state, 'tampered.db');
    copyFileSync(backup, tamperedBackup);
    writeFileSync(`${tamperedBackup}.manifest.json`, JSON.stringify({ ...manifest, file: { ...manifest.file, bytes: 1 } }));
    expect(code(() => restoreWithLog(fresh, tamperedBackup, out, emptyLog))).toBe('storage_unavailable');
    expect(existsSync(out)).toBe(false);
  });
});

describe('maintenance CLI', () => {
  test('backup and restore subcommands work with an operator policy', () => {
    const root = tempRoot();
    const state = join(root, 'state');
    const kb = join(root, 'kb');
    const work = join(root, 'work');
    const policyDir = join(root, 'policy');
    for (const dir of [state, kb, work, policyDir]) mkdirSync(dir, { mode: 0o700 });
    const approved = source(kb, 'notes/a.md', '# note\n');
    const journal = openJournal(binding(state, 'proj-a', kb, { 'notes/a.md': approved }));
    journal.put('task-1', 'sess-1', put(0, 'cp-1', { refs: [{ id: 'notes/a.md', revision: approved }] }));
    journal.close();
    const policy = join(policyDir, 'binding.json');
    writeFileSync(policy, JSON.stringify({
      project: 'proj-a',
      worktrees: [realpathSync(work)],
      stateDir: realpathSync(state),
      kbRoot: realpathSync(kb),
      files: { 'notes/a.md': approved },
    }), { mode: 0o600 });
    chmodSync(policy, 0o600);

    const backup = join(root, 'cli-backup.db');
    expect(main(['backup', '--policy', policy, '--out', backup])).toBe(0);
    expect(existsSync(backup)).toBe(true);
    expect(main(['backup', '--policy', policy, '--out', backup])).toBe(1);
    const emptyLog = join(root, 'empty.log');
    writeFileSync(emptyLog, '', { mode: 0o600 });
    const emptyHead = logHead(emptyLog);
    const failedOut = join(root, 'failed.db');
    expect(main(['restore', '--policy', policy, '--from', backup, '--out', failedOut,
      '--revocations', join(root, 'missing.log'), '--head', sha('')])).toBe(1);
    expect(existsSync(failedOut)).toBe(false);
    expect(main(['restore', '--policy', policy, '--from', backup, '--out', failedOut,
      '--revocations', emptyLog])).toBe(1);
    expect(existsSync(failedOut)).toBe(false);
    expect(main(['restore', '--policy', policy, '--from', backup, '--out', join(root, 'restored.db'),
      '--revocations', emptyLog, '--head', emptyHead])).toBe(0);
    expect(existsSync(join(root, 'restored.db'))).toBe(true);
  });
});
