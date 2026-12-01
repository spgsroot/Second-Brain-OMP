import { Database } from 'bun:sqlite';
import { createHash } from 'node:crypto';
import {
  chmodSync, closeSync, constants, existsSync, fsyncSync, linkSync, lstatSync, mkdirSync,
  openSync, readFileSync, realpathSync, rmSync, unlinkSync, writeFileSync,
} from 'node:fs';
import { basename, dirname, join, resolve, sep } from 'node:path';
import { parseArgs } from 'node:util';
import { bind } from './binding';
import type { Binding, Entry, Ref } from './contracts';
import {
  JOURNAL_SCHEMA_VERSION, JournalError, allRevocations, entryDigest, journalPath,
  liveEntries, parseRevocationLog, readMeta, reconcileRevocations,
  revocationLogPath, type RevocationLog,
} from './journal';

const HEX = /^[a-f0-9]{64}$/;
const HASH_ZERO = '';

export type EvidenceItem = {
  id: string; revisions: string[]; path: string; bytes: number; sha256: string;
};
export type ManifestLive = {
  request: string; key: string; version: number; digest: string; refs: Ref[];
};
export type Manifest = {
  format: 1;
  project: string;
  schema: 1 | 2;
  createdAt: string;
  file: { name: string; bytes: number; sha256: string };
  watermark: { seq: number; hash: string };
  counts: { revisions: number; live: number; operations: number; events: number; revocations: number };
  live: ManifestLive[];
  evidence: EvidenceItem[];
};

export type BackupReport = {
  ok: true; action: 'backup'; backup: string; manifest: string; evidence: string;
  project: string; watermark: { seq: number; hash: string };
  revocations: string | null; revocationHead: string;
  live: number; revisions: number; evidenceFiles: number; sha256: string;
};
export type RestoreReport = {
  ok: true; action: 'restore'; restored: string; project: string;
  watermark: { seq: number; hash: string }; appliedRevocations: number;
  live: number; revisions: number; evidenceFiles: number; evidenceRefs: number;
};
const sha = (value: string | Uint8Array) => createHash('sha256').update(value).digest('hex');

function fail(code: ConstructorParameters<typeof JournalError>[0], message: string): never {
  throw new JournalError(code, message);
}

function assertAbsent(path: string, label: string) {
  try { lstatSync(path); } catch { return; }
  fail('storage_unavailable', `${label} already exists`);
}

function privateDestination(path: string) {
  const parent=realpathSync(dirname(path)), s=lstatSync(parent);
  if (!s.isDirectory() || s.uid!==process.getuid?.() || (s.mode & 0o077)) {
    fail('storage_unavailable', 'backup and restore require a private output directory');
  }
}

function writePrivateFile(path: string, data: string | Uint8Array) {
  const fd = openSync(path, constants.O_WRONLY | constants.O_CREAT | constants.O_EXCL | constants.O_NOFOLLOW, 0o600);
  try {
    writeFileSync(fd, data);
    fsyncSync(fd);
  } finally {
    try { closeSync(fd); } catch { /* fd already closed */ }
  }
}

function fsyncParent(path: string) {
  let fd: number | undefined;
  try {
    fd = openSync(dirname(path), constants.O_RDONLY);
    fsyncSync(fd);
  } catch { /* directory fsync is best effort */ } finally {
    if (fd !== undefined) { try { closeSync(fd); } catch { /* already closed */ } }
  }
}

function openReadonly(file: string): Database {
  if (!existsSync(file)) fail('storage_unavailable', 'journal file is unavailable');
  const db = new Database(file, { readonly: true });
  db.run('PRAGMA busy_timeout = 5000');
  return db;
}

function tableRows(db: Database, sql: string): Record<string, unknown>[] {
  return db.query(sql).all() as Record<string, unknown>[];
}

function assertIntegrity(db: Database) {
  const values = tableRows(db, 'PRAGMA integrity_check').map((row) => String(Object.values(row)[0]));
  if (values.length !== 1 || values[0] !== 'ok') fail('storage_unavailable', 'database integrity check failed');
}

function schemaVersion(db: Database): number {
  const row = tableRows(db, 'PRAGMA user_version')[0];
  return row ? Number(Object.values(row)[0]) : 0;
}

function count(db: Database, table: 'revisions' | 'operations' | 'events' | 'revocations'): number {
  const row = tableRows(db, `SELECT count(*) AS n FROM ${table}`)[0];
  return row ? Number(row.n) : 0;
}

type Snapshot = {
  project: string;
  schema: Manifest['schema'];
  live: Entry[];
  watermark: { seq: number; hash: string };
  counts: Manifest['counts'];
};

function inspectSnapshot(db: Database, expectedProject: string): Snapshot {
  const schema = schemaVersion(db);
  if (schema !== 1 && schema !== JOURNAL_SCHEMA_VERSION) fail('storage_unavailable', 'backup schema version is not supported');
  const project = readMeta(db, 'project');
  if (!project) fail('storage_unavailable', 'backup project is missing');
  if (project !== expectedProject) fail('binding_unavailable', 'backup project does not match binding');
  const seq = Number(readMeta(db, 'revocation_seq') ?? '0');
  const hash = readMeta(db, 'revocation_hash') ?? '';
  if (!Number.isSafeInteger(seq) || seq < 0 || (seq === 0 ? hash !== HASH_ZERO : !HEX.test(hash))) {
    fail('storage_unavailable', 'backup revocation watermark is invalid');
  }
  const live = liveEntries(db);
  return {
    schema,
    project,
    live,
    watermark: { seq, hash },
    counts: {
      revisions: count(db, 'revisions'),
      live: live.length,
      operations: count(db, 'operations'),
      events: count(db, 'events'),
      revocations: count(db, 'revocations'),
    },
  };
}

function manifestLive(live: Entry[]): ManifestLive[] {
  return live.map((entry) => ({
    request: entry.request, key: entry.key, version: entry.version,
    digest: entryDigest(entry), refs: entry.refs,
  }));
}

function assertLogCovers(log: RevocationLog, watermark: { seq: number; hash: string }) {
  if (watermark.seq === 0) {
    if (watermark.hash !== HASH_ZERO) fail('revocation_log_unavailable', 'revocation watermark is invalid');
    return;
  }
  const anchor = log.entries[watermark.seq - 1];
  if (!anchor || anchor.hash !== watermark.hash) {
    fail('revocation_log_unavailable', 'revocation log does not cover the backup watermark');
  }
}

function approvedSource(binding: Binding, refId: string): { bytes: Buffer; sha256: string } {
  const approved = binding.files?.[refId];
  if (typeof approved !== 'string' || !HEX.test(approved)) {
    fail('validation_error', 'source is not approved for backup');
  }
  if (!refId.endsWith('.md') || refId.split('/').some((part) => !part || part === '..' || part.startsWith('.'))) {
    fail('validation_error', 'source is not an approved Markdown path');
  }
  const root = realpathSync(binding.kbRoot);
  const source = resolve(root, refId);
  if (!source.startsWith(root + sep)) fail('validation_error', 'source is outside the knowledge base');
  let real: string;
  try { real = realpathSync(source); } catch { return fail('validation_error', 'source is unavailable'); }
  if (!real.startsWith(root + sep)) fail('validation_error', 'source is outside the knowledge base');
  const bytes = readFileSync(real);
  const digest = sha(bytes);
  if (digest !== approved) fail('validation_error', 'source does not match the approved revision');
  return { bytes, sha256: digest };
}

function collectEvidence(binding: Binding, live: Entry[], evidenceDir: string): EvidenceItem[] {
  const wanted = new Map<string, Set<string>>();
  for (const entry of live) {
    for (const ref of entry.refs) {
      const set = wanted.get(ref.id) ?? new Set<string>();
      set.add(ref.revision);
      wanted.set(ref.id, set);
    }
  }
  if (wanted.size === 0) {
    try { mkdirSync(evidenceDir, { recursive: false, mode: 0o700 }); } catch { fail('storage_unavailable', 'evidence directory is unavailable'); }
    return [];
  }
  try { mkdirSync(evidenceDir, { recursive: false, mode: 0o700 }); } catch { fail('storage_unavailable', 'evidence directory is unavailable'); }
  const items: EvidenceItem[] = [];
  const ids = [...wanted.keys()].sort();
  try {
    for (const [index, refId] of ids.entries()) {
      const source = approvedSource(binding, refId);
      const revisions = [...(wanted.get(refId) ?? [])].sort();
      if (revisions.some((revision) => !HEX.test(revision) || revision !== source.sha256)) {
        fail('validation_error', 'source revision is not the approved content hash');
      }
      const name = `${String(index).padStart(4, '0')}.md`;
      const path = join(evidenceDir, name);
      writePrivateFile(path, source.bytes);
      items.push({
        id: refId, revisions,
        path: name, bytes: source.bytes.length, sha256: source.sha256,
      });
    }
  } catch (error) {
    rmSync(evidenceDir, { recursive: true, force: true });
    throw error;
  }
  return items;
}

export function runBackup(binding: Binding, out: string, options: { revocations?: string } = {}): BackupReport {
  privateDestination(out);
  const dbFile = journalPath(binding);
  if (!existsSync(dbFile)) fail('storage_unavailable', 'journal file is unavailable');
  const manifestFile = `${out}.manifest.json`;
  const evidenceDir = `${out}.evidence`;
  const stamp = `${process.pid}-${Date.now()}`;
  const tmpDb = `${out}.tmp-${stamp}`;
  const tmpManifest = `${manifestFile}.tmp-${stamp}`;
  for (const [path, label] of [[out, 'backup'], [manifestFile, 'manifest'], [evidenceDir, 'evidence directory']] as const) {
    assertAbsent(path, label);
  }
  const logPath = options.revocations ?? revocationLogPath(binding);
  let snapshot: Database | undefined;
  let tmpDbCreated = false;
  let tmpManifestCreated = false;
  let manifestLinked = false;
  let dbLinked = false;
  let evidenceCreated = false;
  try {
    const liveDb = openReadonly(dbFile);
    try {
      assertIntegrity(liveDb);
      liveDb.query('VACUUM INTO ?').run(tmpDb);
    } finally { liveDb.close(); }
    tmpDbCreated = true;
    chmodSync(tmpDb, 0o600);

    snapshot = openReadonly(tmpDb);
    assertIntegrity(snapshot);
    const info = inspectSnapshot(snapshot, binding.project);
    const evidence = collectEvidence(binding, info.live, evidenceDir);
    evidenceCreated = true;
    const logPresent = existsSync(logPath);
    if (!logPresent && info.watermark.seq !== 0) fail('revocation_log_unavailable', 'revocation log is unavailable');
    let logBytes: Buffer;
    try {
      logBytes = logPresent ? readFileSync(logPath) : Buffer.alloc(0);
    } catch {
      return fail('revocation_log_unavailable', 'revocation log is unavailable');
    }
    const log = parseRevocationLog(logBytes.toString('utf8'), binding.project);
    assertLogCovers(log, info.watermark);
    snapshot.close();
    snapshot = undefined;

    // shortcut: hashes the snapshot in memory; stream when local journal DBs grow large.
    const bytes = readFileSync(tmpDb);
    const digest = sha(bytes);
    const manifest: Manifest = {
      format: 1,
      project: info.project,
      schema: info.schema,
      createdAt: new Date().toISOString(),
      file: { name: basename(out), bytes: bytes.length, sha256: digest },
      watermark: info.watermark,
      counts: info.counts,
      live: manifestLive(info.live),
      evidence,
    };
    writePrivateFile(tmpManifest, `${JSON.stringify(manifest, null, 2)}\n`);
    tmpManifestCreated = true;
    linkSync(tmpManifest, manifestFile);
    manifestLinked = true;
    linkSync(tmpDb, out);
    dbLinked = true;
    fsyncParent(out);
    unlinkSync(tmpManifest);
    tmpManifestCreated = false;
    unlinkSync(tmpDb);
    tmpDbCreated = false;
    return {
      ok: true, action: 'backup', backup: out, manifest: manifestFile, evidence: evidenceDir,
      project: info.project, watermark: info.watermark,
      revocations: logPresent ? logPath : null, revocationHead: sha(logBytes),
      live: info.live.length, revisions: info.counts.revisions,
      evidenceFiles: evidence.length, sha256: digest,
    };
  } catch (error) {
    snapshot?.close();
    if (dbLinked) { try { unlinkSync(out); } catch { /* cleanup */ } }
    if (manifestLinked) { try { unlinkSync(manifestFile); } catch { /* cleanup */ } }
    if (tmpDbCreated) { try { unlinkSync(tmpDb); } catch { /* cleanup */ } }
    if (tmpManifestCreated) { try { unlinkSync(tmpManifest); } catch { /* cleanup */ } }
    if (evidenceCreated) rmSync(evidenceDir, { recursive: true, force: true });
    if (error instanceof JournalError) throw error;
    throw new JournalError('storage_unavailable', 'backup failed');
  }
}

function requireText(value: unknown, field: string): string {
  if (typeof value !== 'string' || !value) fail('validation_error', `${field} is invalid`);
  return value;
}

function parseManifest(raw: string): Manifest {
  let parsed: unknown;
  try { parsed = JSON.parse(raw); } catch { return fail('validation_error', 'manifest is invalid'); }
  if (!parsed || typeof parsed !== 'object') fail('validation_error', 'manifest is invalid');
  const m = parsed as Record<string, unknown>;
  if (m.format !== 1 || (m.schema !== 1 && m.schema !== JOURNAL_SCHEMA_VERSION)) fail('validation_error', 'manifest version is not supported');
  const project = requireText(m.project, 'manifest project');
  const createdAt = requireText(m.createdAt, 'manifest createdAt');
  const file = m.file && typeof m.file === 'object' ? m.file as Record<string, unknown> : fail('validation_error', 'manifest file is invalid');
  const watermark = m.watermark && typeof m.watermark === 'object' ? m.watermark as Record<string, unknown> : fail('validation_error', 'manifest watermark is invalid');
  const counts = m.counts && typeof m.counts === 'object' ? m.counts as Record<string, unknown> : fail('validation_error', 'manifest counts is invalid');
  const fileBytes = Number(file.bytes);
  const fileSha = requireText(file.sha256, 'manifest sha256');
  if (!Number.isSafeInteger(fileBytes) || fileBytes < 0 || !HEX.test(fileSha)) fail('validation_error', 'manifest file is invalid');
  const seq = Number(watermark.seq);
  const hash = typeof watermark.hash === 'string' ? watermark.hash : fail('validation_error', 'manifest watermark is invalid');
  if (!Number.isSafeInteger(seq) || seq < 0 || (seq === 0 ? hash !== HASH_ZERO : !HEX.test(hash))) {
    fail('validation_error', 'manifest watermark is invalid');
  }
  const countValue = (value: unknown): number => {
    const n = Number(value);
    if (!Number.isSafeInteger(n) || n < 0) fail('validation_error', 'manifest counts is invalid');
    return n;
  };
  if (!Array.isArray(m.live) || !Array.isArray(m.evidence)) fail('validation_error', 'manifest lists are invalid');
  const live = m.live.map((item): ManifestLive => {
    if (!item || typeof item !== 'object') return fail('validation_error', 'manifest entry is invalid');
    const value = item as Record<string, unknown>;
    const version = Number(value.version);
    const digest = requireText(value.digest, 'manifest digest');
    if (!Number.isSafeInteger(version) || version < 1 || !HEX.test(digest) || !Array.isArray(value.refs)) {
      fail('validation_error', 'manifest entry is invalid');
    }
    const refs = value.refs.map((ref): Ref => {
      if (!ref || typeof ref !== 'object') return fail('validation_error', 'manifest ref is invalid');
      const r = ref as Record<string, unknown>;
      return { id: requireText(r.id, 'manifest ref id'), revision: requireText(r.revision, 'manifest ref revision') };
    });
    return {
      request: requireText(value.request, 'manifest request'),
      key: requireText(value.key, 'manifest key'),
      version, digest, refs,
    };
  });
  const evidence = m.evidence.map((item): EvidenceItem => {
    if (!item || typeof item !== 'object') return fail('validation_error', 'manifest evidence is invalid');
    const value = item as Record<string, unknown>;
    const revisions = Array.isArray(value.revisions) ? value.revisions.map((r) => requireText(r, 'manifest revision')) : fail('validation_error', 'manifest evidence is invalid');
    const path = requireText(value.path, 'manifest evidence path');
    const bytes = Number(value.bytes);
    const digest = requireText(value.sha256, 'manifest evidence sha256');
    if (!/^\d{4}\.md$/.test(path) || !Number.isSafeInteger(bytes) || bytes < 0 || !HEX.test(digest)) {
      fail('validation_error', 'manifest evidence is invalid');
    }
    return { id: requireText(value.id, 'manifest evidence id'), revisions, path, bytes, sha256: digest };
  });
  return {
    format: 1, project, schema: m.schema, createdAt,
    file: { name: requireText(file.name, 'manifest file name'), bytes: fileBytes, sha256: fileSha },
    watermark: { seq, hash },
    counts: {
      revisions: countValue(counts.revisions), live: countValue(counts.live),
      operations: countValue(counts.operations), events: countValue(counts.events),
      revocations: countValue(counts.revocations),
    },
    live, evidence,
  };
}

function assertManifestMatchesSnapshot(manifest: Manifest, snapshot: Snapshot) {
  if (manifest.schema !== snapshot.schema) fail('storage_unavailable', 'manifest schema does not match backup');
  if (manifest.project !== snapshot.project) fail('binding_unavailable', 'manifest project does not match backup');
  if (manifest.watermark.seq !== snapshot.watermark.seq || manifest.watermark.hash !== snapshot.watermark.hash) {
    fail('storage_unavailable', 'manifest watermark does not match backup');
  }
  if (manifest.counts.revisions !== snapshot.counts.revisions || manifest.counts.live !== snapshot.counts.live ||
      manifest.counts.operations !== snapshot.counts.operations || manifest.counts.events !== snapshot.counts.events ||
      manifest.counts.revocations !== snapshot.counts.revocations) {
    fail('storage_unavailable', 'manifest counts do not match backup');
  }
  const expected = new Map(manifest.live.map((item) => [`${item.request}\u0000${item.key}`, item]));
  const actual = new Map(snapshot.live.map((item) => [`${item.request}\u0000${item.key}`, item]));
  if (expected.size !== actual.size) fail('storage_unavailable', 'manifest entries do not match backup');
  for (const [key, item] of expected) {
    const entry = actual.get(key);
    if (!entry || entry.version !== item.version || entryDigest(entry) !== item.digest) {
      fail('storage_unavailable', 'manifest entries do not match backup');
    }
  }
}

function verifyEvidence(binding: Binding, manifest: Manifest, evidenceDir: string) {
  const byId = new Map<string, EvidenceItem>();
  if (manifest.evidence.length > 0) {
    let dir;
    try { dir = lstatSync(evidenceDir); } catch { return fail('storage_unavailable', 'backed-up evidence is unavailable'); }
    if (!dir.isDirectory() || dir.isSymbolicLink()) fail('storage_unavailable', 'backed-up evidence directory is not a regular directory');
  }
  for (const item of manifest.evidence) {
    if (byId.has(item.id)) fail('validation_error', 'manifest evidence is duplicated');
    const approved = binding.files?.[item.id];
    if (typeof approved !== 'string' || approved !== item.sha256 ||
        item.revisions.some((revision) => !HEX.test(revision) || revision !== item.sha256)) {
      fail('binding_unavailable', 'source evidence is not approved with the backed-up revision');
    }
    const path = join(evidenceDir, item.path);
    let file;
    try { file = lstatSync(path); } catch { return fail('storage_unavailable', 'backed-up evidence is unavailable'); }
    if (!file.isFile() || file.isSymbolicLink()) fail('storage_unavailable', 'backed-up evidence is not a regular file');
    const bytes = readFileSync(path);
    if (bytes.length !== item.bytes || sha(bytes) !== item.sha256) {
      fail('storage_unavailable', 'backed-up evidence does not match its hash');
    }
    byId.set(item.id, item);
  }
  for (const entry of manifest.live) {
    for (const ref of entry.refs) {
      const item = byId.get(ref.id);
      if (!item || !item.revisions.includes(ref.revision)) {
        fail('storage_unavailable', 'backed-up evidence is missing');
      }
    }
  }
}

function assertRevocationsMatch(db: Database, log: RevocationLog) {
  const rows = allRevocations(db);
  if (rows.length !== log.seq) fail('storage_unavailable', 'restored revocations do not match the log');
  for (const [index, row] of rows.entries()) {
    const entry = log.entries[index];
    if (!entry || row.seq !== entry.seq || row.hash !== entry.hash || row.prevHash !== entry.prevHash ||
        row.request !== entry.request || row.key !== entry.key || row.version !== entry.version) {
      fail('storage_unavailable', 'restored revocations do not match the log');
    }
  }
}

function expectedLive(manifest: Manifest, log: RevocationLog): ManifestLive[] {
  const revoked = new Set<string>();
  for (const entry of log.entries) if (entry.seq > manifest.watermark.seq) revoked.add(`${entry.request}\u0000${entry.key}`);
  return manifest.live.filter((item) => !revoked.has(`${item.request}\u0000${item.key}`));
}

function assertRestoredLive(db: Database, manifest: Manifest, log: RevocationLog) {
  const expected = new Map(expectedLive(manifest, log).map((item) => [`${item.request}\u0000${item.key}`, item]));
  const actual = liveEntries(db);
  if (expected.size !== actual.length) fail('storage_unavailable', 'restored entries do not match the manifest');
  const revokedAnywhere = new Set(log.entries.map((entry) => `${entry.request}\u0000${entry.key}`));
  for (const entry of actual) {
    const item = expected.get(`${entry.request}\u0000${entry.key}`);
    if (!item || revokedAnywhere.has(`${entry.request}\u0000${entry.key}`) ||
        entry.version !== item.version || entryDigest(entry) !== item.digest) {
      fail('storage_unavailable', 'restored entries do not match the manifest');
    }
  }
}

export function runRestore(binding: Binding, options: {
  from: string; out: string; revocations: string; head: string; manifest?: string; evidence?: string;
}): RestoreReport {
  const { from, out, revocations } = options;
  privateDestination(out);
  if (!HEX.test(options.head)) fail('validation_error', '--head must be the SHA-256 of the authoritative log bytes');
  const manifestFile = options.manifest ?? `${from}.manifest.json`;
  const evidenceDir = options.evidence ?? `${from}.evidence`;
  for (const [path, label] of [[from, 'backup'], [manifestFile, 'manifest']] as const) {
    if (!existsSync(path)) fail('storage_unavailable', `${label} is unavailable`);
  }
  if (!existsSync(revocations)) fail('revocation_log_unavailable', 'revocation log is unavailable');
  for (const [path, label] of [[out, 'restore target'], [`${out}-wal`, 'restore target wal'], [`${out}-shm`, 'restore target shm']] as const) {
    assertAbsent(path, label);
  }
  const manifest = parseManifest(readFileSync(manifestFile, 'utf8'));
  if (manifest.project !== binding.project) fail('binding_unavailable', 'backup project does not match binding');
  const bytes = readFileSync(from);
  if (bytes.length !== manifest.file.bytes || sha(bytes) !== manifest.file.sha256) {
    fail('storage_unavailable', 'backup does not match its manifest hash');
  }
  const source = openReadonly(from);
  try {
    assertIntegrity(source);
    assertManifestMatchesSnapshot(manifest, inspectSnapshot(source, binding.project));
  } finally { source.close(); }
  if (manifest.evidence.length > 0 && !existsSync(evidenceDir)) fail('storage_unavailable', 'backed-up evidence is unavailable');
  verifyEvidence(binding, manifest, evidenceDir);
  let logBytes: Buffer;
  try {
    logBytes = readFileSync(revocations);
  } catch {
    return fail('revocation_log_unavailable', 'revocation log is unavailable');
  }
  // --head is the operator-confirmed SHA-256 of the exact authoritative log bytes.
  // This proves content identity, not independent freshness; freshness comes from the
  // operator's out-of-band source. A stale prefix still cannot pass the backup watermark.
  if (sha(logBytes) !== options.head) {
    fail('revocation_log_unavailable', 'revocation log does not match the confirmed head');
  }
  const log = parseRevocationLog(logBytes.toString('utf8'), binding.project);
  assertLogCovers(log, manifest.watermark);

  const stamp = `${process.pid}-${Date.now()}`;
  const tmp = `${out}.tmp-${stamp}`;
  let restored: Database | undefined;
  let linked = false;
  let tmpCreated = false;
  try {
    writePrivateFile(tmp, bytes);
    tmpCreated = true;
    restored = new Database(tmp);
    restored.run('PRAGMA busy_timeout = 5000');
    restored.run('PRAGMA journal_mode = DELETE');
    if (schemaVersion(restored) !== manifest.schema) fail('storage_unavailable', 'restored schema does not match backup');
    const applied = reconcileRevocations(restored, log, binding.project, 'restore');
    assertIntegrity(restored);
    assertRevocationsMatch(restored, log);
    assertRestoredLive(restored, manifest, log);
    const restoredLive = liveEntries(restored);
    const live = restoredLive.length;
    const evidenceRefs = restoredLive.reduce((sum, entry) => sum + entry.refs.length, 0);
    const revisions = count(restored, 'revisions');
    restored.close();
    restored = undefined;
    const fd = openSync(tmp, constants.O_RDONLY);
    try { fsyncSync(fd); } finally { closeSync(fd); }
    linkSync(tmp, out);
    linked = true;
    fsyncParent(out);
    unlinkSync(tmp);
    tmpCreated = false;
    return {
      ok: true, action: 'restore', restored: out, project: manifest.project,
      watermark: log.seq === 0 ? { seq: 0, hash: HASH_ZERO } : { seq: log.seq, hash: log.hash },
      appliedRevocations: applied, live, revisions,
      evidenceFiles: manifest.evidence.length, evidenceRefs,
    };
  } catch (error) {
    restored?.close();
    if (linked) { try { unlinkSync(out); } catch { /* cleanup */ } }
    if (tmpCreated) { try { unlinkSync(tmp); } catch { /* cleanup */ } }
    if (error instanceof JournalError) throw error;
    throw new JournalError('storage_unavailable', 'restore failed');
  }
}

export function main(argv: string[]): number {
  try {
    const [command, ...rest] = argv;
    const { values } = parseArgs({
      args: rest,
      options: {
        policy: { type: 'string' }, out: { type: 'string' }, from: { type: 'string' },
        manifest: { type: 'string' }, evidence: { type: 'string' },
        revocations: { type: 'string' }, head: { type: 'string' },
      },
      allowPositionals: false,
      strict: true,
    });
    if (!values.policy) fail('validation_error', '--policy is required');
    let binding: Binding;
    try { binding = bind(values.policy).binding; } catch { return fail('binding_unavailable', 'binding unavailable'); }
    let report: BackupReport | RestoreReport;
    if (command === 'backup') {
      if (!values.out) fail('validation_error', '--out is required');
      report = runBackup(binding, values.out, { revocations: values.revocations });
    } else if (command === 'restore') {
      if (!values.out || !values.from || !values.revocations || !values.head) {
        fail('validation_error', 'restore requires --from, --out, --revocations and --head');
      }
      report = runRestore(binding, {
        from: values.from, out: values.out, revocations: values.revocations, head: values.head,
        manifest: values.manifest, evidence: values.evidence,
      });
    } else {
      fail('validation_error', 'command must be backup or restore');
    }
    process.stdout.write(`${JSON.stringify(report, null, 2)}\n`);
    return 0;
  } catch (error) {
    const known = error instanceof JournalError ? error : new JournalError('storage_unavailable', 'maintenance command failed');
    process.stderr.write(`error: ${known.code}: ${known.message}\n`);
    return 1;
  }
}

if (import.meta.main) process.exit(main(process.argv.slice(2)));
