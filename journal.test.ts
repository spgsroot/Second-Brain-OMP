import {afterEach, describe, expect, test} from 'bun:test';
import {createHash} from 'node:crypto';
import {spawn} from 'node:child_process';
import {
  chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, mkdtempSync,
  readFileSync, realpathSync, rmSync, symlinkSync, writeFileSync,
} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import type {Binding, Entry, Put} from './contracts';
import {JournalError, openJournal, type JournalClient} from './journal';
import {main, runBackup, runRestore, type BackupReport} from './journal-cli';

const sha = (value: string) => createHash('sha256').update(value).digest('hex');
const roots: string[] = [];

function tempRoot(): string {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'sb-journal-')));
  chmodSync(root, 0o700);
  roots.push(root);
  return root;
}

afterEach(() => {
  while (roots.length) rmSync(roots.pop()!, {recursive: true, force: true});
});

function privateDir(path: string) {
  mkdirSync(path, {recursive: true, mode: 0o700});
  chmodSync(path, 0o700);
}

function binding(stateDir: string, project = 'proj-a', kbRoot = join(stateDir, 'kb')): Binding {
  privateDir(stateDir);
  privateDir(kbRoot);
  return {project, worktrees: [stateDir], stateDir, kbRoot};
}

function source(kbRoot: string, name: string, text: string): string {
  const path = join(kbRoot, name);
  privateDir(join(path, '..'));
  writeFileSync(path, text);
  return sha(text);
}

function journalFile(stateDir: string, project = 'proj-a'): string {
  const dir = join(stateDir, 'second-brain', project);
  privateDir(dir);
  return join(dir, 'journal.db');
}

function logFile(stateDir: string, project = 'proj-a'): string {
  return join(stateDir, 'second-brain', project, 'revocations.log');
}

function put(expected: number, operation: string, extra: Partial<Put> = {}): Put {
  return {
    kind: 'checkpoint', key: 'k', outcome: 'observed', summary: 'summary', next: 'next',
    refs: [], externalId: '', expected, operation, ...extra,
  };
}

async function withJournal<T>(target: Binding, fn: (journal: JournalClient) => Promise<T>): Promise<T> {
  const journal = await openJournal(target);
  try { return await fn(journal); }
  finally { await journal.close(); }
}

async function code(fn: () => Promise<unknown>): Promise<string> {
  try { await fn(); return 'none'; }
  catch (error) { return error instanceof JournalError ? error.code : 'unexpected'; }
}

function must<T>(value: T | null): T {
  if (value === null) throw new Error('expected a value');
  return value;
}

async function counts(journal: JournalClient) {
  const report = await journal.integrity();
  return {
    revisions: report.revisions, events: report.events,
    operations: report.operations, revocations: report.revocations,
  };
}

function installLog(from: string, target: Binding) {
  copyFileSync(from, logFile(target.stateDir, target.project));
  chmodSync(logFile(target.stateDir, target.project), 0o600);
}

function logHead(path: string): string {
  return sha(readFileSync(path, 'utf8'));
}

function restoreWithLog(
  target: Binding, from: string, out: string, revocations: string,
  extra: {manifest?: string; evidence?: string} = {},
) {
  return runRestore(target, {from, out, revocations, head: logHead(revocations), ...extra});
}

function restoreTarget(target: Binding): string {
  return journalFile(target.stateDir, target.project);
}

type Manifest = {
  format: number; project: string; schema: number; createdAt: string;
  file: {name: string; bytes: number; sha256: string};
  watermark: {seq: number; hash: string};
  counts: {revisions: number; live: number; operations: number; events: number; revocations: number};
  live: {request: string; key: string; version: number; digest: string; refs: {id: string; revision: string}[]}[];
  evidence: {id: string; revisions: string[]; path: string; bytes: number; sha256: string}[];
};

function manifest(path: string): Manifest {
  return JSON.parse(readFileSync(`${path}.manifest.json`, 'utf8')) as Manifest;
}

describe('journal contract through the Rust bridge', () => {
  test('project experience survives reopening, stays isolated, and disappears on retraction', async () => {
    const b = {...binding(tempRoot()), conversationMemory: true};
    await withJournal(b, async journal => {
      const item = put(0, 'operation', {
        kind: 'memory', key: 'format',
        summary: 'Отчёты проекта храним в Markdown', next: '', externalId: 'user',
      });
      await journal.put('first', 'session-1', item);
    });
    const next = await openJournal(b);
    const other = await openJournal({...b, project: 'separate'});
    try {
      expect((await next.recall('В каком формате отчёты?')).map(r => r.summary))
        .toEqual(['Отчёты проекта храним в Markdown']);
      expect(await other.recall('Markdown')).toEqual([]);
      expect(await next.recall('несвязанная тема')).toEqual([]);
      await next.retract('first', 'format', 1, 'session-2', 'forget');
      expect(await next.recall('Markdown')).toEqual([]);
      expect(await next.recall('')).toEqual([]);
    } finally {
      await next.close();
      await other.close();
    }
  });

  test('put, read, list, requests and revisions persist across reopen', async () => {
    const state = tempRoot();
    const b = binding(state);
    let second!: Entry;
    await withJournal(b, async journal => {
      const first = await journal.put('req-1', 'sess-1', put(0, 'op-1'));
      expect(first).toEqual({
        kind: 'checkpoint', key: 'k', version: 1, request: 'req-1', session: 'sess-1',
        outcome: 'observed', summary: 'summary', next: 'next', refs: [], externalId: '',
      });
      second = await journal.put('req-1', 'sess-1', put(1, 'op-2', {
        kind: 'candidate', outcome: 'unknown', summary: 'later', next: 'verify',
        refs: [{id: 'notes/a.md', revision: 'r1'}], externalId: 'job-42',
      }));
      expect(second.version).toBe(2);
      expect(await journal.read('req-1', 'k')).toEqual(second);
      expect(await journal.list('req-1')).toEqual([second]);
      expect(await journal.requests()).toEqual(['req-1']);
      expect(await journal.read('req-1', 'missing')).toBeNull();
      expect(await counts(journal)).toEqual({revisions: 2, events: 2, operations: 2, revocations: 0});
    });
    const reopened = await openJournal(b);
    try {
      expect(await reopened.read('req-1', 'k')).toEqual(second);
    } finally { await reopened.close(); }
  });

  test('stale expected is rejected and leaves no revision or event', async () => {
    const b = binding(tempRoot());
    await withJournal(b, async journal => {
      await journal.put('req-1', 'sess-1', put(0, 'op-1'));
      await journal.put('req-1', 'sess-1', put(1, 'op-2'));
      expect(await code(() => journal.put('req-1', 'sess-1', put(1, 'op-stale'))))
        .toBe('revision_conflict');
      expect(await code(() => journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-stale')))
        .toBe('revision_conflict');
      expect((await journal.read('req-1', 'k'))!.version).toBe(2);
      expect((await journal.integrity()).watermark.seq).toBe(0);
      expect(await counts(journal)).toEqual({revisions: 2, events: 2, operations: 2, revocations: 0});
    });
  });

  test('lost-response retry replays before CAS and rejects changed content', async () => {
    const state = tempRoot();
    const b = binding(state);
    await withJournal(b, async journal => {
      const original = await journal.put('req-1', 'sess-1', put(0, 'op-1'));
      expect(await journal.put('req-1', 'sess-1', put(0, 'op-1'))).toEqual(original);
      expect(await counts(journal)).toEqual({revisions: 1, events: 1, operations: 1, revocations: 0});
      const second = await journal.put('req-1', 'sess-1', put(1, 'op-2'));
      expect(second.version).toBe(2);
      expect(await journal.put('req-1', 'sess-1', put(0, 'op-1'))).toEqual(original);
      expect((await journal.read('req-1', 'k'))!.version).toBe(2);
      expect(await code(() => journal.put('req-1', 'sess-1', put(0, 'op-1', {summary: 'changed'}))))
        .toBe('operation_conflict');
      expect(await code(() => journal.put('req-1', 'sess-1', put(1, 'op-1'))))
        .toBe('operation_conflict');
    });
    expect(await withJournal(b, journal => counts(journal)))
      .toEqual({revisions: 2, events: 2, operations: 2, revocations: 0});
  });

  test('session readVersion is checked after idempotent replay but before CAS', async () => {
    const b = binding(tempRoot());
    await withJournal(b, async journal => {
      await journal.put('req-1', 'sess-1', put(0, 'op-1'), 0);
      const second = await journal.put('req-1', 'sess-1', put(1, 'op-2'), 1);
      expect(second.version).toBe(2);
      expect(await journal.put('req-1', 'fresh-session', put(1, 'op-2'), 0)).toEqual(second);
      expect((await journal.read('req-1', 'k'))!.version).toBe(2);
      expect(await code(() => journal.put('req-1', 'sess-1', put(1, 'op-3'))))
        .toBe('revision_conflict');
      expect(await code(() => journal.put('req-1', 'sess-1', put(2, 'op-4'), 1)))
        .toBe('revision_conflict');
      expect((await journal.put('req-1', 'sess-1', put(2, 'op-5'), 2)).version).toBe(3);
    });
  });

  test('an already-open journal reconciles a retraction from another handle', async () => {
    const b = binding(tempRoot());
    const writer = await openJournal(b);
    const reader = await openJournal(b);
    try {
      await writer.put('task-1', 'sess-1', put(0, 'op-1'));
      expect((await reader.read('task-1', 'k'))!.version).toBe(1);
      await writer.retract('task-1', 'k', 1, 'sess-2', 'revoke-crash');
      expect(await reader.read('task-1', 'k')).toBeNull();
      expect(await reader.requests()).toEqual([]);
    } finally {
      await writer.close();
      await reader.close();
    }
  });

  test('distinct requests do not share keys or operation keys', async () => {
    await withJournal(binding(tempRoot()), async journal => {
      const a = await journal.put('req-a', 'sess-a', put(0, 'same-operation'));
      const b = await journal.put('req-b', 'sess-b', put(0, 'same-operation'));
      expect(a.request).toBe('req-a');
      expect(b.request).toBe('req-b');
      expect(a.version).toBe(1);
      expect(b.version).toBe(1);
      expect(await journal.requests()).toEqual(['req-a', 'req-b']);
      expect(await journal.list('req-a')).toEqual([a]);
      expect(await journal.list('req-b')).toEqual([b]);
      expect(await journal.read('req-b', 'k')).toEqual(b);
    });
  });

  test('retraction is final and blocks old retries, reads and exports', async () => {
    const state = tempRoot();
    const b = binding(state);
    await withJournal(b, async journal => {
      const original = await journal.put('req-1', 'sess-1', put(0, 'op-1', {
        refs: [{id: 'notes/a.md', revision: 'r1'}],
      }));
      await journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-1');
      expect(await journal.read('req-1', 'k')).toBeNull();
      expect(await journal.list('req-1')).toEqual([]);
      expect(await journal.requests()).toEqual([]);
      expect(await code(() => journal.put('req-1', 'sess-1', put(0, 'op-1', {
        refs: [{id: 'notes/a.md', revision: 'r1'}],
      })))).toBe('retracted');
      expect(await code(() => journal.put('req-1', 'sess-1', put(0, 'op-new'))))
        .toBe('retracted');
      expect(await code(() => journal.put('req-1', 'sess-1', put(2, 'op-new-2'))))
        .toBe('retracted');
      await journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-1');
      expect(await code(() => journal.retract('req-1', 'k', 1, 'sess-1', 'revoke-2')))
        .toBe('retracted');
      expect(original.version).toBe(1);
      expect(await counts(journal)).toEqual({revisions: 2, events: 2, operations: 1, revocations: 1});
      expect((await journal.integrity()).watermark.seq).toBe(1);
      expect((await journal.export('req-1') as {entries: unknown[]}).entries).toEqual([]);
      expect((await journal.exportAll() as {entries: unknown[]}).entries).toEqual([]);
    });
    const reopened = await openJournal(b);
    try { expect(await reopened.read('req-1', 'k')).toBeNull(); }
    finally { await reopened.close(); }
  });
});

describe('backup and restore through the native bridge', () => {
  test('verified backup restores live entries, refs and checkpoint evidence', async () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# approved\n\nStep one.\n');
    const b = binding(state, 'proj-a', kb);
    let checkpoint!: Entry;
    let candidate!: Entry;
    let report!: BackupReport;
    await withJournal(b, async journal => {
      checkpoint = await journal.put('task-1', 'sess-1', put(0, 'cp-1', {
        kind: 'checkpoint', outcome: 'unknown', summary: 'checkpoint', next: 'verify',
        refs: [{id: 'notes/a.md', revision: approved}], externalId: 'job-42',
      }));
      candidate = await journal.put('task-1', 'sess-1', put(0, 'cand-1', {
        key: 'candidate-1', kind: 'candidate', refs: [{id: 'notes/a.md', revision: approved}],
      }));
      await journal.put('task-2', 'sess-2', put(0, 'other-1', {
        key: 'checkpoint-1', summary: 'second request',
      }));
      report = await journal.backup(join(state, 'backup.db'));
    });
    expect(report.ok).toBe(true);
    expect(report.live).toBe(3);
    expect(report.evidenceFiles).toBe(1);
    expect(report.revocations).toBeNull();
    expect(report.revocationHead).toBe(sha(''));
    const info = manifest(join(state, 'backup.db'));
    expect(info.project).toBe('proj-a');
    expect(info.live).toHaveLength(3);
    expect(info.evidence[0].id).toBe('notes/a.md');
    expect(readFileSync(join(state, 'backup.db.evidence', info.evidence[0].path), 'utf8'))
      .toBe('# approved\n\nStep one.\n');

    const target = binding(tempRoot());
    const empty = join(state, 'empty.log');
    writeFileSync(empty, '', {mode: 0o600});
    const missing = await code(() => runRestore(target, {
      from: join(state, 'backup.db'), out: restoreTarget(target),
      revocations: join(state, 'missing.log'), head: sha(''),
    }));
    expect(missing).toBe('revocation_log_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);
    const restored = await restoreWithLog(target, join(state, 'backup.db'), restoreTarget(target), empty);
    expect(restored.ok).toBe(true);
    expect(restored.live).toBe(3);
    expect(restored.appliedRevocations).toBe(0);
    installLog(empty, target);
    const opened = await openJournal(target);
    try {
      const readCheckpoint = must(await opened.read('task-1', 'k'));
      expect(readCheckpoint).toEqual(checkpoint);
      expect(readCheckpoint.refs).toEqual([{id: 'notes/a.md', revision: approved}]);
      expect(readCheckpoint.externalId).toBe('job-42');
      expect(await opened.read('task-1', 'candidate-1')).toEqual(candidate);
      expect(await opened.requests()).toEqual(['task-1', 'task-2']);
      expect(await opened.list('task-2')).toHaveLength(1);
    } finally { await opened.close(); }
    expect(await code(() => restoreWithLog(target, join(state, 'backup.db'), restoreTarget(target), empty)))
      .toBe('storage_unavailable');
  });

  test('backup fails without artifacts when evidence is incomplete', async () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    source(kb, 'notes/a.md', '# current\n');
    const missing = 'a'.repeat(64);
    const b = binding(state, 'proj-a', kb);
    await withJournal(b, async journal => {
      await journal.put('task-1', 'sess-1', put(0, 'cp-1', {
        kind: 'checkpoint', refs: [{id: 'notes/a.md', revision: missing}],
      }));
      const backupFile = join(state, 'backup.db');
      expect(await code(() => journal.backup(backupFile))).toBe('validation_error');
      expect(existsSync(backupFile)).toBe(false);
      expect(existsSync(`${backupFile}.manifest.json`)).toBe(false);
      expect(existsSync(`${backupFile}.evidence`)).toBe(false);
    });
  });

  test('backup is consistent while the journal stays open and does not resurrect', async () => {
    const state = tempRoot();
    const b = binding(state);
    const backupFile = join(state, 'open-backup.db');
    let entry!: Entry;
    await withJournal(b, async journal => {
      entry = await journal.put('task-1', 'sess-1', put(0, 'cp-1'));
      const report = await journal.backup(backupFile);
      expect(report.live).toBe(1);
      expect(report.sha256).toMatch(/^[a-f0-9]{64}$/);
      await journal.retract('task-1', 'k', 1, 'sess-1', 'revoke-open');
    });
    const target = binding(tempRoot());
    const log = join(state, 'open.log');
    copyFileSync(logFile(state, 'proj-a'), log);
    chmodSync(log, 0o600);
    const restored = await restoreWithLog(target, backupFile, restoreTarget(target), log);
    expect(restored.appliedRevocations).toBe(1);
    installLog(log, target);
    const opened = await openJournal(target);
    try { expect(await opened.read('task-1', 'k')).toBeNull(); }
    finally { await opened.close(); }
    expect(entry.version).toBe(1);
  });

  test('restore refuses unavailable, tampered or non-covering revocation history', async () => {
    const state = tempRoot();
    const b = binding(state);
    await withJournal(b, async journal => {
      await journal.put('task-1', 'sess-1', put(0, 'cp-1'));
      await journal.retract('task-1', 'k', 1, 'sess-1', 'revoke-1');
    });
    const backup = join(state, 'backup.db');
    const report = await runBackup(b, backup);
    expect(report.watermark.seq).toBe(1);
    expect(report.revocations).toBe(logFile(state, 'proj-a'));
    expect(report.revocationHead).toBe(logHead(logFile(state, 'proj-a')));

    const target = binding(tempRoot());
    expect(await code(() => runRestore(target, {
      from: backup, out: restoreTarget(target),
      revocations: join(state, 'missing.log'), head: sha(''),
    }))).toBe('revocation_log_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);

    const empty = join(state, 'empty.log');
    writeFileSync(empty, '', {mode: 0o600});
    expect(await code(() => restoreWithLog(target, backup, restoreTarget(target), empty)))
      .toBe('revocation_log_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);

    const tampered = join(state, 'tampered.log');
    const line = readFileSync(logFile(state, 'proj-a'), 'utf8').trim().split('\n')[0];
    const hashStart = line.indexOf('"hash":"') + 8;
    const replacement = line[hashStart] === '0' ? '1' : '0';
    writeFileSync(tampered, `${line.slice(0, hashStart)}${replacement}${line.slice(hashStart + 1)}\n`, {mode: 0o600});
    expect(await code(() => restoreWithLog(target, backup, restoreTarget(target), tampered)))
      .toBe('revocation_log_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);

    const current = join(state, 'current.log');
    writeFileSync(current, readFileSync(logFile(state, 'proj-a')), {mode: 0o600});
    expect(await code(() => runRestore(target, {
      from: backup, out: restoreTarget(target), revocations: current, head: sha('stale head'),
    }))).toBe('revocation_log_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);
  });

  test('restore verifies evidence hashes, project and manifest integrity', async () => {
    const state = tempRoot();
    const kb = join(state, 'kb');
    const approved = source(kb, 'notes/a.md', '# approved\n');
    const b = binding(state, 'proj-a', kb);
    await withJournal(b, async journal => {
      await journal.put('task-1', 'sess-1', put(0, 'cp-1', {
        refs: [{id: 'notes/a.md', revision: approved}],
      }));
    });
    const backup = join(state, 'backup.db');
    await runBackup(b, backup);
    const info = manifest(backup);
    const evidenceCopy = join(state, 'evidence-copy');
    cpSync(`${backup}.evidence`, evidenceCopy, {recursive: true});
    writeFileSync(join(evidenceCopy, info.evidence[0]!.path), '# tampered\n');
    const empty = join(state, 'empty.log');
    writeFileSync(empty, '', {mode: 0o600});

    const target = binding(tempRoot());
    expect(await code(() => restoreWithLog(target, backup, restoreTarget(target), empty, {evidence: evidenceCopy})))
      .toBe('storage_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);

    const linkDir = join(state, 'evidence-link');
    cpSync(`${backup}.evidence`, linkDir, {recursive: true});
    const linkPath = join(linkDir, info.evidence[0]!.path);
    rmSync(linkPath);
    symlinkSync(join(`${backup}.evidence`, info.evidence[0]!.path), linkPath);
    expect(await code(() => restoreWithLog(target, backup, restoreTarget(target), empty, {evidence: linkDir})))
      .toBe('storage_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);

    const wrongProject = binding(tempRoot(), 'proj-b');
    expect(await code(() => restoreWithLog(wrongProject, backup, restoreTarget(wrongProject), empty)))
      .toBe('binding_unavailable');

    const tamperedManifest = join(state, 'tampered.manifest.json');
    writeFileSync(tamperedManifest, JSON.stringify({
      ...info, counts: {...info.counts, live: info.counts.live + 1},
    }));
    expect(await code(() => restoreWithLog(target, backup, restoreTarget(target), empty, {
      manifest: tamperedManifest,
    }))).toBe('storage_unavailable');
    expect(existsSync(restoreTarget(target))).toBe(false);
  });
});

describe('competing writers', () => {
  test('three processes serialize versions without lost updates', async () => {
    const worker = fileURLToPath(new URL('./journal.race-worker.ts', import.meta.url));
    const state = tempRoot();
    const rounds = 10;
    const writers = 3;
    const run = (index: number) => {
      const {promise, resolve, reject} = Promise.withResolvers<{code: number | null; stdout: string; stderr: string}>();
      const child = spawn(process.execPath, [worker, state, 'race', String(index), String(rounds)], {
        stdio: ['ignore', 'pipe', 'pipe'],
      });
      let stdout = '';
      let stderr = '';
      child.stdout.on('data', (chunk: Buffer) => { stdout += chunk.toString(); });
      child.stderr.on('data', (chunk: Buffer) => { stderr += chunk.toString(); });
      child.on('error', reject);
      child.on('close', exitCode => resolve({code: exitCode, stdout, stderr}));
      return promise;
    };
    const results = await Promise.all(Array.from({length: writers}, (_, index) => run(index)));
    for (const result of results) {
      expect(result.stderr).toBe('');
      expect(result.code).toBe(0);
    }
    const versions = results.flatMap(result => JSON.parse(result.stdout.trim()) as number[]);
    expect(versions).toHaveLength(writers * rounds);
    expect([...versions].sort((a, b) => a - b))
      .toEqual(Array.from({length: writers * rounds}, (_, index) => index + 1));
    const b = binding(state, 'race', state);
    const journal = await openJournal(b);
    try {
      expect(await counts(journal)).toEqual({
        revisions: writers * rounds, events: writers * rounds,
        operations: writers * rounds, revocations: 0,
      });
      expect((await journal.read('race', 'k'))!.version).toBe(writers * rounds);
    } finally { await journal.close(); }
  }, 30_000);
});

describe('maintenance CLI', () => {
  test('backup and restore subcommands work with an operator policy', async () => {
    const root = tempRoot();
    const state = join(root, 'state');
    const kb = join(root, 'kb');
    const work = join(root, 'work');
    const policyDir = join(root, 'policy');
    for (const dir of [state, kb, work, policyDir]) privateDir(dir);
    const approved = source(kb, 'notes/a.md', '# note\n');
    const b = binding(state, 'proj-a', kb);
    const journal = await openJournal(b);
    try {
      await journal.put('task-1', 'sess-1', put(0, 'cp-1', {
        refs: [{id: 'notes/a.md', revision: approved}],
      }));
    } finally { await journal.close(); }
    const policy = join(policyDir, 'binding.json');
    writeFileSync(policy, JSON.stringify({
      project: 'proj-a',
      worktrees: [realpathSync(work)],
      stateDir: realpathSync(state),
      kbRoot: realpathSync(kb),
    }), {mode: 0o600});
    chmodSync(policy, 0o600);

    const backup = join(root, 'cli-backup.db');
    expect(await main(['backup', '--policy', policy, '--out', backup])).toBe(0);
    expect(existsSync(backup)).toBe(true);
    expect(await main(['backup', '--policy', policy, '--out', backup])).toBe(1);
    const empty = join(root, 'empty.log');
    writeFileSync(empty, '', {mode: 0o600});
    const failedOut = join(root, 'failed.db');
    expect(await main(['restore', '--policy', policy, '--from', backup, '--out', failedOut,
      '--revocations', join(root, 'missing.log'), '--head', sha('')])).toBe(1);
    expect(existsSync(failedOut)).toBe(false);
    expect(await main(['restore', '--policy', policy, '--from', backup, '--out', failedOut,
      '--revocations', empty])).toBe(1);
    expect(existsSync(failedOut)).toBe(false);
    expect(await main(['restore', '--policy', policy, '--from', backup, '--out', join(root, 'restored.db'),
      '--revocations', empty, '--head', logHead(empty)])).toBe(0);
    expect(existsSync(join(root, 'restored.db'))).toBe(true);
  });
});
