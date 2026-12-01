import { Database } from 'bun:sqlite';
import { createHash } from 'node:crypto';
import {
  chmodSync, closeSync, constants, existsSync, fsyncSync, lstatSync, mkdirSync,
  openSync, readFileSync, realpathSync, writeSync,
} from 'node:fs';
import { dirname, isAbsolute, join } from 'node:path';
import type { Binding, Entry, Journal, Put, Ref } from './contracts';

export const JOURNAL_SCHEMA_VERSION = 2;
const BUSY_TIMEOUT_MS = 5000;
const WRITE_ATTEMPTS = 4;
const ID = /^[^\x00-\x1f\x7f]{1,256}$/;
const PROJECT = /^[a-zA-Z0-9][\w.-]{0,79}$/;

export type JournalErrorCode =
  | 'validation_error' | 'revision_conflict' | 'operation_conflict' | 'retracted'
  | 'binding_unavailable' | 'storage_unavailable' | 'revocation_log_unavailable';

export class JournalError extends Error {
  constructor(readonly code: JournalErrorCode, message: string) {
    super(message);
    this.name = 'JournalError';
  }
}

// Independent append-only revocation chain. The log is the authoritative watermark
// for restore: a backup is usable only when its watermark is a prefix of this chain.
export type RevocationEntry = {
  seq: number; project: string; request: string; key: string; version: number;
  operation: string; at: string; prevHash: string; hash: string;
};
export type RevocationLog = { entries: RevocationEntry[]; seq: number; hash: string };

type Row = Record<string, unknown>;

const sha = (value: string) => createHash('sha256').update(value).digest('hex');
const now = () => new Date().toISOString();

function fail(code: JournalErrorCode, message: string): never {
  throw new JournalError(code, message);
}

function normalize(error: unknown): JournalError {
  if (error instanceof JournalError) return error;
  const e = error as { code?: string; message?: string };
  if (e?.code === 'SQLITE_BUSY' || e?.code === 'SQLITE_LOCKED') {
    return new JournalError('storage_unavailable', 'journal storage busy');
  }
  return new JournalError('storage_unavailable', 'journal storage unavailable');
}

function isBusy(error: unknown) {
  const e = error as { code?: string; message?: string };
  return e?.code === 'SQLITE_BUSY' || e?.code === 'SQLITE_LOCKED' ||
    /database is locked|database table is locked|SQLITE_BUSY/i.test(e?.message ?? '');
}

function sleep(ms: number) {
  Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);
}

function fsyncDirectory(path: string) {
  let fd: number | undefined;
  try {
    fd = openSync(path, constants.O_RDONLY);
    fsyncSync(fd);
  } catch { /* directory fsync is best effort */ } finally {
    if (fd !== undefined) { try { closeSync(fd); } catch { /* already closed */ } }
  }
}

function retryBusy<T>(fn: () => T): T {
  for (let attempt = 1; ; attempt++) {
    try { return fn(); }
    catch (error) {
      if (!isBusy(error) || attempt >= WRITE_ATTEMPTS) throw normalize(error);
      sleep(20 * attempt);
    }
  }
}

function writeTransaction<T>(db: Database, fn: () => T): T {
  return retryBusy(() => {
    db.run('BEGIN IMMEDIATE');
    try {
      const result = fn();
      db.run('COMMIT');
      return result;
    } catch (error) {
      if (db.inTransaction) db.run('ROLLBACK');
      throw error;
    }
  });
}

function text(value: unknown, field: string, max: number, empty = false): string {
  if (typeof value !== 'string' || (!empty && !value.length) || value.length > max || /[\x00-\x08\x0b\x0c\x0e-\x1f]/.test(value)) {
    return fail('validation_error', `${field} is invalid`);
  }
  return value;
}

function id(value: unknown, field: string): string {
  if (typeof value !== 'string' || !ID.test(value)) return fail('validation_error', `${field} is invalid`);
  return value;
}

function integer(value: unknown, field: string): number {
  if (!Number.isSafeInteger(value) || (value as number) < 0) return fail('validation_error', `${field} is invalid`);
  return value as number;
}

function refs(value: unknown): Ref[] {
  if (!Array.isArray(value) || value.length > 64) return fail('validation_error', 'refs is invalid');
  return value.map((ref) => {
    if (!ref || typeof ref !== 'object') return fail('validation_error', 'refs is invalid');
    const r = ref as Ref;
    return { id: text(r.id, 'ref id', 512), revision: text(r.revision, 'ref revision', 256) };
  });
}

function validatePut(input: Put): Put {
  if (!input || typeof input !== 'object') return fail('validation_error', 'entry is invalid');
  if (!['checkpoint','candidate','memory'].includes(input.kind)) return fail('validation_error', 'kind is invalid');
  if (input.outcome !== 'unknown' && input.outcome !== 'observed') return fail('validation_error', 'outcome is invalid');
  if(input.provenance && (input.kind==='candidate' || !Array.isArray(input.refs) || input.refs.length || (input.provenance.basis==='agent-hypothesis' && input.outcome==='observed')))return fail('validation_error','incompatible evidence');
  return {
    kind: input.kind,
    key: id(input.key, 'key'),
    outcome: input.outcome,
    summary: text(input.summary, 'summary', 20000, true),
    next: text(input.next, 'next', 2000, true),
    refs: refs(input.refs),
    externalId: input.externalId === '' ? '' : text(input.externalId, 'externalId', 512),
    ...(input.provenance && {provenance:{
      basis:['user-report','tool-observation','agent-hypothesis'].includes(input.provenance.basis) ? input.provenance.basis : fail('validation_error','invalid provenance'),
      source:text(input.provenance.source,'evidence',512), receipt:id(input.provenance.receipt,'receipt'),
      ...(input.provenance.callId ? {callId:id(input.provenance.callId,'tool call id')} : {}),
    }}),
    expected: integer(input.expected, 'expected'),
    operation: id(input.operation, 'operation'),
  };
}

// Hash covers the whole mutation payload, including expected. It is checked before CAS
// so a lost-response retry with the same payload replays instead of colliding.
function inputHash(input: Put): string {
  return sha(JSON.stringify([
    input.kind, input.key, input.outcome, input.summary, input.next,
    input.refs.map((r) => [r.id, r.revision]), input.externalId, input.expected,
    ...(input.provenance ? [input.provenance] : []),
  ]));
}

function revisionHash(request: string, key: string, version: number, operation: string, at: string, prev: string): string {
  return sha(JSON.stringify([request, key, version, operation, at, prev]));
}

function project(binding: Binding): string {
  if (!binding || typeof binding.project !== 'string' || !PROJECT.test(binding.project) ||
      typeof binding.stateDir !== 'string' || !isAbsolute(binding.stateDir)) {
    return fail('binding_unavailable', 'journal binding unavailable');
  }
  return binding.project;
}

function storageRoot(binding: Binding): string {
  const name = project(binding);
  let root: string;
  try { root = realpathSync(binding.stateDir); } catch { return fail('binding_unavailable', 'journal storage unavailable'); }
  try { if (!lstatSync(root).isDirectory()) throw new Error('not a directory'); } catch { return fail('binding_unavailable', 'journal storage unavailable'); }
  const base = join(root, 'second-brain');
  try {
    const s = lstatSync(base);
    if (!s.isDirectory() || s.isSymbolicLink() || s.uid !== process.getuid?.() || (s.mode & 0o077)) {
      fail('storage_unavailable', 'journal storage is not private');
    }
  } catch (error) {
    if (error instanceof JournalError) throw error;
  }
  return join(base, name);
}

export function journalPath(binding: Binding): string { return join(storageRoot(binding), 'journal.db'); }
export function revocationLogPath(binding: Binding): string { return join(storageRoot(binding), 'revocations.log'); }

function ensurePrivateDir(path: string) {
  try { mkdirSync(path, { recursive: true, mode: 0o700 }); } catch { fail('storage_unavailable', 'journal storage unavailable'); }
  let s;
  try { s = lstatSync(path); } catch { return fail('storage_unavailable', 'journal storage unavailable'); }
  if (!s.isDirectory() || s.isSymbolicLink() || s.uid !== process.getuid?.() || (s.mode & 0o077)) {
    fail('storage_unavailable', 'journal storage is not private');
  }
}

function checkPrivateFile(path: string) {
  let s;
  try { s = lstatSync(path); } catch (error) {
    if ((error as { code?: string }).code === 'ENOENT') return;
    return fail('storage_unavailable', 'journal storage unavailable');
  }
  // SQLite creates the file 0644 under umask; the private 0700 parent directory is the
  // boundary and openJournal tightens the mode. Reject only wrong type, symlink or owner.
  if (!s.isFile() || s.isSymbolicLink() || s.uid !== process.getuid?.()) {
    fail('storage_unavailable', 'journal file is not private');
  }
}

function meta(db: Database, key: string): string | null {
  const row = db.query('SELECT value FROM meta WHERE key = ?').get(key) as Row | null;
  return row ? String(row.value) : null;
}

function setMeta(db: Database, key: string, value: string) {
  db.query('INSERT INTO meta(key, value) VALUES (?, ?) ON CONFLICT(key) DO UPDATE SET value = excluded.value').run(key, value);
}

export function readMeta(db: Database, key: string): string | null { return meta(db, key); }

function userVersion(db: Database): number {
  const row = db.query('PRAGMA user_version').get() as Row;
  return Number(Object.values(row)[0]);
}

function tableCount(db: Database): number {
  const row = db.query("SELECT count(*) AS n FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'").get() as Row;
  return Number(row.n);
}

function verifyProject(db: Database, expected: string) {
  if (meta(db, 'project') !== expected) fail('binding_unavailable', 'journal project does not match binding');
  for (const name of ['revisions', 'operations', 'events', 'revocations', 'meta', 'head']) {
    const row = db.query("SELECT count(*) AS n FROM sqlite_master WHERE type IN ('table','view') AND name = ?").get(name) as Row;
    if (!Number(row.n)) fail('storage_unavailable', 'journal schema is incomplete');
  }
}

function createSchema(db: Database, expected: string) {
  db.run(`CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT NOT NULL) WITHOUT ROWID`);
  db.run(`CREATE TABLE revisions (
    request TEXT NOT NULL, key TEXT NOT NULL, version INTEGER NOT NULL,
    status TEXT NOT NULL CHECK (status IN ('live','retracted')),
    kind TEXT NOT NULL, outcome TEXT NOT NULL, summary TEXT NOT NULL, next_action TEXT NOT NULL,
    refs TEXT NOT NULL, external_id TEXT NOT NULL, session TEXT NOT NULL,
    operation TEXT NOT NULL, input_hash TEXT NOT NULL, created_at TEXT NOT NULL,
    provenance TEXT,
    PRIMARY KEY (request, key, version)
  ) WITHOUT ROWID`);
  db.run(`CREATE TABLE operations (
    request TEXT NOT NULL, operation TEXT NOT NULL, input_hash TEXT NOT NULL,
    key TEXT NOT NULL, version INTEGER NOT NULL, result TEXT NOT NULL, created_at TEXT NOT NULL,
    PRIMARY KEY (request, operation)
  ) WITHOUT ROWID`);
  db.run(`CREATE TABLE events (
    seq INTEGER PRIMARY KEY, request TEXT NOT NULL, key TEXT NOT NULL,
    operation TEXT NOT NULL, input_hash TEXT NOT NULL, version INTEGER NOT NULL,
    event TEXT NOT NULL, session TEXT NOT NULL, created_at TEXT NOT NULL
  )`);
  db.run(`CREATE INDEX events_request ON events(request, seq)`);
  db.run(`CREATE TABLE revocations (
    seq INTEGER PRIMARY KEY, request TEXT NOT NULL, key TEXT NOT NULL, version INTEGER NOT NULL,
    operation TEXT NOT NULL, revoked_at TEXT NOT NULL, prev_hash TEXT NOT NULL, hash TEXT NOT NULL
  )`);
  db.run(`CREATE VIEW head AS SELECT r.* FROM revisions r
    WHERE r.version = (SELECT MAX(m.version) FROM revisions m WHERE m.request = r.request AND m.key = r.key)`);
  db.query('INSERT INTO meta(key, value) VALUES (?, ?)').run('project', expected);
  db.query('INSERT INTO meta(key, value) VALUES (?, ?)').run('revocation_seq', '0');
  db.query('INSERT INTO meta(key, value) VALUES (?, ?)').run('revocation_hash', '');
  db.run(`PRAGMA user_version = ${JOURNAL_SCHEMA_VERSION}`);
}

function initSchema(db: Database, expected: string) {
  const version = userVersion(db);
  if (version === JOURNAL_SCHEMA_VERSION) return verifyProject(db, expected);
  if (version !== 0 && version !== 1) return fail('storage_unavailable', `journal schema version ${version} is not supported`);
  writeTransaction(db, () => {
    const current = userVersion(db);
    if (current === JOURNAL_SCHEMA_VERSION) return verifyProject(db, expected);
    if (current === 1) {
      verifyProject(db, expected);
      // Only the derived FTS layout changed; revisions and the revocation chain are untouched.
      db.run('DROP TRIGGER IF EXISTS memory_insert');
      db.run('DROP TABLE IF EXISTS memory_fts');
      db.run('ALTER TABLE revisions ADD COLUMN provenance TEXT');
      db.run(`PRAGMA user_version = ${JOURNAL_SCHEMA_VERSION}`);
      return;
    }
    if (current !== 0 || tableCount(db) !== 0) return fail('storage_unavailable', 'journal database is not recognized');
    createSchema(db, expected);
  });
}

export function readRevocationLog(path: string, expectedProject: string): RevocationLog {
  let raw: string;
  try {
    raw = readFileSync(path, 'utf8');
  } catch {
    return fail('revocation_log_unavailable', 'revocation log is unavailable');
  }
  return parseRevocationLog(raw, expectedProject);
}

export function parseRevocationLog(raw: string, expectedProject: string): RevocationLog {
  const entries: RevocationEntry[] = [];
  let previous = '';
  for (const line of raw.split('\n')) {
    if (!line) continue;
    let parsed: unknown;
    try { parsed = JSON.parse(line); } catch { return fail('revocation_log_unavailable', 'revocation log is invalid'); }
    if (!parsed || typeof parsed !== 'object') return fail('revocation_log_unavailable', 'revocation log is invalid');
    const value = parsed as Record<string, unknown>; // line shape is validated field by field below
    if (value.project !== expectedProject ||
        !Number.isSafeInteger(value.seq) || value.seq !== entries.length + 1 ||
        typeof value.request !== 'string' || !value.request || typeof value.key !== 'string' || !value.key ||
        !Number.isSafeInteger(value.version) || (value.version as number) < 1 ||
        typeof value.operation !== 'string' || !value.operation ||
        typeof value.at !== 'string' || !value.at || value.prevHash !== previous ||
        typeof value.hash !== 'string' || !/^[a-f0-9]{64}$/.test(value.hash)) {
      return fail('revocation_log_unavailable', 'revocation log is invalid');
    }
    const expectedHash = revisionHash(value.request, value.key, value.version as number, value.operation, value.at, previous);
    if (expectedHash !== value.hash) return fail('revocation_log_unavailable', 'revocation log is invalid');
    entries.push({
      seq: value.seq as number, project: expectedProject, request: value.request, key: value.key,
      version: value.version as number, operation: value.operation, at: value.at, prevHash: previous, hash: value.hash,
    });
    previous = value.hash;
  }
  return { entries, seq: entries.length, hash: previous };
}

function readLogIfPresent(path: string, expectedProject: string, required: boolean): RevocationLog {
  if (!existsSync(path)) {
    if (required) return fail('revocation_log_unavailable', 'revocation log is unavailable');
    return { entries: [], seq: 0, hash: '' };
  }
  return readRevocationLog(path, expectedProject);
}

function appendRevocationLog(path: string, expectedProject: string, log: RevocationLog, request: string, key: string, version: number, operation: string): RevocationEntry {
  if (log.entries.some((e) => e.project !== expectedProject)) return fail('revocation_log_unavailable', 'revocation log is invalid');
  const entry: RevocationEntry = {
    seq: log.seq + 1, project: expectedProject, request, key, version, operation,
    at: now(), prevHash: log.hash, hash: '',
  };
  entry.hash = revisionHash(entry.request, entry.key, entry.version, entry.operation, entry.at, entry.prevHash);
  const line = `${JSON.stringify(entry)}\n`;
  const existed = existsSync(path);
  let fd: number;
  try {
    fd = openSync(path, constants.O_WRONLY | constants.O_APPEND | constants.O_CREAT | constants.O_NOFOLLOW, 0o600);
  } catch {
    return fail('revocation_log_unavailable', 'revocation log is unavailable');
  }
  try {
    writeSync(fd, line);
    fsyncSync(fd);
  } catch {
    return fail('revocation_log_unavailable', 'revocation log is unavailable');
  } finally {
    try { closeSync(fd); } catch { /* fd already closed */ }
  }
  if (!existed) fsyncDirectory(dirname(path));
  log.entries.push(entry);
  log.seq = entry.seq;
  log.hash = entry.hash;
  return entry;
}

function latest(db: Database, request: string, key: string): Row | undefined {
  return db.query('SELECT * FROM revisions WHERE request = ? AND key = ? ORDER BY version DESC LIMIT 1').get(request, key) as Row | undefined;
}

function toEntry(row: Row): Entry {
  // Columns are constrained by the journal schema; only the JSON refs need parsing.
  return {
    kind: String(row.kind) as Entry['kind'],
    key: String(row.key),
    version: Number(row.version),
    request: String(row.request),
    session: String(row.session),
    outcome: String(row.outcome) as Entry['outcome'],
    summary: String(row.summary),
    next: String(row.next_action),
    refs: JSON.parse(String(row.refs)) as Ref[],
    externalId: String(row.external_id),
    ...(typeof row.provenance==='string' ? {provenance:JSON.parse(row.provenance)} : {}),
  };
}

export function liveEntries(db: Database, request?: string): Entry[] {
  const rows = request === undefined
    ? db.query("SELECT * FROM head WHERE status = 'live' ORDER BY request, key").all()
    : db.query("SELECT * FROM head WHERE status = 'live' AND request = ? ORDER BY key").all(request);
  return (rows as Row[]).map(toEntry);
}

export function entryDigest(entry: Entry): string {
  return sha(JSON.stringify([
    entry.request, entry.key, entry.version, entry.kind, entry.session, entry.outcome,
    entry.summary, entry.next, entry.refs.map((r) => [r.id, r.revision]), entry.externalId,
    ...(entry.provenance ? [entry.provenance] : []),
  ]));
}

function applyTombstone(db: Database, entry: RevocationEntry, expectedProject: string, event: string) {
  if (entry.project !== expectedProject) fail('revocation_log_unavailable', 'revocation log is invalid');
  db.query(`INSERT INTO revocations(seq, request, key, version, operation, revoked_at, prev_hash, hash)
    VALUES (?, ?, ?, ?, ?, ?, ?, ?)`).run(
    entry.seq, entry.request, entry.key, entry.version, entry.operation, entry.at, entry.prevHash, entry.hash);
  const head = latest(db, entry.request, entry.key);
  if (head?.status === 'retracted') return;
  const version = head ? Number(head.version) + 1 : Math.max(1, entry.version);
  db.query(`INSERT INTO revisions(request, key, version, status, kind, outcome, summary, next_action,
      refs, external_id, session, operation, input_hash, created_at)
    VALUES (?, ?, ?, 'retracted', ?, ?, ?, ?, ?, ?, ?, ?, '', ?)`).run(
    entry.request, entry.key, version,
    head ? head.kind : 'checkpoint', head ? head.outcome : 'unknown',
    head ? head.summary : '', head ? head.next_action : '', head ? head.refs : '[]',
    head ? head.external_id : '', head ? head.session : '', entry.operation, entry.at);
  db.query(`INSERT INTO events(request, key, operation, input_hash, version, event, session, created_at)
    VALUES (?, ?, ?, '', ?, ?, '', ?)`).run(entry.request, entry.key, entry.operation, version, event, entry.at);
}

// Caller holds the write transaction. Applies the authoritative log tail after proving
// that the stored watermark is a prefix of the chain.
function reconcileInTransaction(db: Database, log: RevocationLog, expectedProject: string, event: string): number {
  const storedSeq = Number(meta(db, 'revocation_seq') ?? '0');
  const storedHash = meta(db, 'revocation_hash') ?? '';
  const rowCount = Number((db.query('SELECT count(*) AS n FROM revocations').get() as Row).n);
  const anchorRow = storedSeq > 0
    ? db.query('SELECT hash FROM revocations WHERE seq = ?').get(storedSeq) as Row | undefined
    : undefined;
  if (rowCount !== storedSeq || (storedSeq > 0 && anchorRow?.hash !== storedHash)) {
    return fail('storage_unavailable', 'journal revocation state is inconsistent');
  }
  if (log.seq < storedSeq) return fail('revocation_log_unavailable', 'revocation log is behind the journal');
  if (storedSeq > 0) {
    const anchor = log.entries[storedSeq - 1];
    if (!anchor || anchor.hash !== storedHash) return fail('revocation_log_unavailable', 'revocation log does not cover the journal');
  } else if (storedHash) {
    return fail('revocation_log_unavailable', 'revocation log does not cover the journal');
  }
  if (log.seq === storedSeq) {
    if (log.hash !== storedHash) return fail('revocation_log_unavailable', 'revocation log does not cover the journal');
    return 0;
  }
  const tail = log.entries.slice(storedSeq);
  for (const entry of tail) applyTombstone(db, entry, expectedProject, event);
  setMeta(db, 'revocation_seq', String(log.seq));
  setMeta(db, 'revocation_hash', log.hash);
  return tail.length;
}

export function reconcileRevocations(db: Database, log: RevocationLog, expectedProject: string, event = 'reconcile'): number {
  return writeTransaction(db, () => reconcileInTransaction(db, log, expectedProject, event));
}

function loadAndReconcile(db: Database, path: string, expectedProject: string, event: string): RevocationLog {
  const storedSeq = Number(meta(db, 'revocation_seq') ?? '0');
  const log = readLogIfPresent(path, expectedProject, storedSeq > 0);
  reconcileInTransaction(db, log, expectedProject, event);
  return log;
}

export function allRevocations(db: Database): RevocationEntry[] {
  return (db.query('SELECT * FROM revocations ORDER BY seq').all() as Row[]).map((row) => ({
    seq: Number(row.seq), project: meta(db, 'project') ?? '', request: row.request, key: row.key,
    version: Number(row.version), operation: row.operation, at: row.revoked_at,
    prevHash: row.prev_hash, hash: row.hash,
  }));
}

// Derived local index; the journal head, never FTS, determines whether a hit is still live.
function indexMemory(db: Database) {
  if (db.query("SELECT 1 FROM sqlite_master WHERE name='memory_fts'").get()) return;
  writeTransaction(db, () => {
    if (db.query("SELECT 1 FROM sqlite_master WHERE name='memory_fts'").get()) return;
    db.run('CREATE VIRTUAL TABLE memory_fts USING fts5(summary, next_action, external_id, evidence, request UNINDEXED, key UNINDEXED)');
    db.run("INSERT INTO memory_fts SELECT summary,next_action,external_id,json_extract(provenance,'$.source'),request,key FROM head WHERE kind IN ('memory','checkpoint') AND status='live'");
    db.run(`CREATE TRIGGER memory_insert AFTER INSERT ON revisions WHEN NEW.kind IN ('memory','checkpoint') BEGIN
      DELETE FROM memory_fts WHERE NEW.version>1 AND request=NEW.request AND key=NEW.key;
      INSERT INTO memory_fts SELECT NEW.summary,NEW.next_action,NEW.external_id,json_extract(NEW.provenance,'$.source'),NEW.request,NEW.key WHERE NEW.status='live'; END`);
  });
}

export function openJournal(binding: Binding): Journal {
  const file = journalPath(binding);
  const name = project(binding);
  ensurePrivateDir(dirname(file));
  checkPrivateFile(file);
  let db: Database;
  try {
    db = new Database(file, { create: true });
  } catch {
    return fail('storage_unavailable', 'journal storage unavailable');
  }
  const logPath = revocationLogPath(binding);
  try {
    chmodSync(file, 0o600);
    for (const suffix of ['-wal', '-shm']) {
      const path = file + suffix;
      if (existsSync(path)) chmodSync(path, 0o600);
    }
    db.run(`PRAGMA busy_timeout = ${BUSY_TIMEOUT_MS}`);
    // Concurrent first opens upgrade the same DB to WAL; SQLite can return BUSY without waiting.
    retryBusy(() => db.run('PRAGMA journal_mode = WAL'));
    db.run('PRAGMA synchronous = FULL');
    initSchema(db, name);
    if (binding.conversationMemory === true) indexMemory(db);
    writeTransaction(db, () => { loadAndReconcile(db, logPath, name, 'reconcile'); });
  } catch (error) {
    try { db.close(); } catch { /* open failed */ }
    throw normalize(error);
  }

  let closed = false;
  const guard = () => { if (closed) fail('storage_unavailable', 'journal is closed'); };
  // A retraction logs and fsyncs before its DB commit. If the commit failed or the
  // process died between the two, an already-open read must reconcile the log first
  // instead of flashing the entry back as live.
  // shortcut: rereads the whole revocation log on each read; cache a verified head when logs grow.
  const ensureAuthority = () => {
    for (let attempt = 0; attempt < 2; attempt++) {
      const storedSeq = Number(meta(db, 'revocation_seq') ?? '0');
      const storedHash = meta(db, 'revocation_hash') ?? '';
      const log = readLogIfPresent(logPath, name, storedSeq > 0);
      if (log.seq === storedSeq) {
        if (log.hash !== storedHash) fail('revocation_log_unavailable', 'revocation log does not cover the journal');
        return;
      }
      if (log.seq < storedSeq) fail('revocation_log_unavailable', 'revocation log is behind the journal');
      try {
        writeTransaction(db, () => { reconcileInTransaction(db, log, name, 'reconcile'); });
        return;
      } catch (error) {
        if (attempt === 0 && error instanceof JournalError && error.code === 'revocation_log_unavailable') continue;
        throw error;
      }
    }
    fail('revocation_log_unavailable', 'revocation log does not cover the journal');
  };

  return {
    requests(): string[] {
      guard();
      try {
        ensureAuthority();
        return (db.query("SELECT DISTINCT request FROM head WHERE status = 'live' ORDER BY request").all() as Row[])
          .map((row) => String(row.request));
      } catch (error) { throw normalize(error); }
    },
    recall(query: string): Entry[] {
      guard();
      if (binding.conversationMemory !== true) fail('binding_unavailable','Conversation memory disabled');
      ensureAuthority();
      const terms = [...new Set(query.toLowerCase().match(/[\p{L}\p{N}]+/gu) ?? [])]
        .filter(t => t.length >= 2 && !/^(?:the|and|for|was|with|what|как|это|что|для|или|наш|про|мы|вы|по|на|из|от)$/u.test(t)).slice(0,32);
      if (!terms.length && query.trim()) return [];
      const rows = terms.length ? db.query(`SELECT h.* FROM memory_fts f JOIN head h ON h.request=f.request AND h.key=f.key
        WHERE memory_fts MATCH ? AND h.kind IN ('memory','checkpoint') AND h.status='live' ORDER BY rank,h.created_at DESC LIMIT 5`)
        .all(terms.map(t=>'"'+(t.length>5?t.slice(0,-2):t)+'"*').join(' OR ')) :
        db.query("SELECT * FROM head WHERE kind IN ('memory','checkpoint') AND status='live' ORDER BY created_at DESC LIMIT 5").all();
      return (rows as Row[]).map(toEntry);
    },
    list(request: string): Entry[] {
      guard();
      const req = id(request, 'request');
      try {
        ensureAuthority();
        return liveEntries(db, req);
      } catch (error) { throw normalize(error); }
    },
    read(request: string, key: string): Entry | null {
      guard();
      const req = id(request, 'request');
      const k = id(key, 'key');
      try {
        ensureAuthority();
        const head = latest(db, req, k);
        return head && head.status === 'live' ? toEntry(head) : null;
      } catch (error) { throw normalize(error); }
    },
    put(request: string, session: string, input: Put, readVersion?: number): Entry {
      guard();
      const req = id(request, 'request');
      const ses = id(session, 'session');
      const value = validatePut(input);
      const read = readVersion === undefined ? undefined : integer(readVersion, 'readVersion');
      const hash = inputHash(value);
      try {
        return writeTransaction(db, () => {
          loadAndReconcile(db, logPath, name, 'reconcile');
          const existing = db.query('SELECT * FROM operations WHERE request = ? AND operation = ?').get(req, value.operation) as Row | null;
          if (existing) {
            if (existing.input_hash !== hash) return fail('operation_conflict', 'operation key was used with different content');
            const head = latest(db, req, value.key);
            if (head?.status === 'retracted') return fail('retracted', 'entry is retracted');
            return JSON.parse(String(existing.result)) as Entry;
          }
          // The session read version is a trusted-client guard, not part of the idempotency
          // payload: replay above wins so a lost-response retry still returns its prior result.
          if (read !== undefined && read !== value.expected) {
            return fail('revision_conflict', 'session did not read the expected version');
          }
          const head = latest(db, req, value.key);
          if (head?.status === 'retracted') return fail('retracted', 'entry is retracted');
          const current = head ? Number(head.version) : 0;
          if (value.expected !== current) return fail('revision_conflict', 'expected version is stale');
          const version = current + 1;
          const at = now();
          const entry: Entry = {
            kind: value.kind, key: value.key, version, request: req, session: ses,
            outcome: value.outcome, summary: value.summary, next: value.next,
            refs: value.refs, externalId: value.externalId,
            ...(value.provenance && {provenance:value.provenance}),
          };
          db.query(`INSERT INTO revisions(request, key, version, status, kind, outcome, summary, next_action,
              refs, external_id, session, operation, input_hash, created_at, provenance)
            VALUES (?, ?, ?, 'live', ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)`).run(
            req, value.key, version, value.kind, value.outcome, value.summary, value.next,
            JSON.stringify(value.refs), value.externalId, ses, value.operation, hash, at, value.provenance ? JSON.stringify(value.provenance) : null);
          db.query(`INSERT INTO events(request, key, operation, input_hash, version, event, session, created_at)
            VALUES (?, ?, ?, ?, ?, 'put', ?, ?)`).run(req, value.key, value.operation, hash, version, ses, at);
          db.query(`INSERT INTO operations(request, operation, input_hash, key, version, result, created_at)
            VALUES (?, ?, ?, ?, ?, ?, ?)`).run(req, value.operation, hash, value.key, version, JSON.stringify(entry), at);
          return entry;
        });
      } catch (error) { throw normalize(error); }
    },
    retract(request: string, key: string, expected: number, session: string, operation: string): void {
      guard();
      const req = id(request, 'request');
      const k = id(key, 'key');
      const version = integer(expected, 'expected');
      const ses = id(session, 'session');
      const op = id(operation, 'operation');
      try {
        writeTransaction(db, () => {
          const log = loadAndReconcile(db, logPath, name, 'reconcile');
          const head = latest(db, req, k);
          if (!head) return fail('revision_conflict', 'entry does not exist');
          if (head.status === 'retracted') {
            if (head.operation === op) return;
            return fail('retracted', 'entry is retracted');
          }
          if (Number(head.version) !== version) return fail('revision_conflict', 'expected version is stale');
          // The authoritative revocation log is appended and fsynced before commit, so a
          // confirmed retraction can always be replayed into an older backup.
          const entry = appendRevocationLog(logPath, name, log, req, k, version, op);
          const nextVersion = version + 1;
          const at = now();
          db.query(`INSERT INTO revisions(request, key, version, status, kind, outcome, summary, next_action,
              refs, external_id, session, operation, input_hash, created_at)
            VALUES (?, ?, ?, 'retracted', ?, ?, ?, ?, ?, ?, ?, ?, '', ?)`).run(
            req, k, nextVersion, head.kind, head.outcome, head.summary, head.next_action,
            head.refs, head.external_id, ses, op, at);
          db.query(`INSERT INTO events(request, key, operation, input_hash, version, event, session, created_at)
            VALUES (?, ?, ?, '', ?, 'retract', ?, ?)`).run(req, k, op, nextVersion, ses, at);
          db.query(`INSERT INTO revocations(seq, request, key, version, operation, revoked_at, prev_hash, hash)
            VALUES (?, ?, ?, ?, ?, ?, ?, ?)`).run(
            entry.seq, req, k, version, op, entry.at, entry.prevHash, entry.hash);
          setMeta(db, 'revocation_seq', String(entry.seq));
          setMeta(db, 'revocation_hash', entry.hash);
        });
      } catch (error) { throw normalize(error); }
    },
    close(): void {
      if (closed) return;
      closed = true;
      try { db.close(); } catch { /* already closed */ }
    },
  };
}
