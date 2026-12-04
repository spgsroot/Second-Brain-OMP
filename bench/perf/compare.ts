// Fast, repeatable comparison for the native search port.
//
// Boundaries are measured separately:
//   - packet workers: the frozen legacy adapter or the direct native open/search/read/close protocol
//   - pinned GitMark resident: Python cmd_search rows (SQLite ranking and Python serialization)
//   - pinned GitMark CLI: one interpreter process per query (startup included)
// Every label is searched again on every repeat; no answer cache is added by the harness.
//
// The corpus comes from bench/scale/generator.ts and the pinned upstream snapshot in
// tools/upstream/ontoship. Output is aggregate-only: no query text, snippets,
// private paths or secrets.
//
// Usage (small case, seconds):
//   bun bench/perf/compare.ts
//   bun bench/perf/compare.ts --worker /path/to/new-brain-kb-worker --out bench/perf/evidence.json
//
// Focused current-native experiment (skips profile/incremental/concurrency by default):
//   bun bench/perf/compare.ts --docs 50 --reps 3 --variants current-native,python,python-cli \
//     --worker /path/to/new-brain-kb-worker --new-protocol --out bench/perf/focused.json
//
// The larger 1000-document run is for the parent after integration:
//   bun bench/perf/compare.ts --docs 1000 --reps 5 --concurrency 8
import { spawn, spawnSync, type ChildProcess } from 'node:child_process';
import { createHash } from 'node:crypto';
import {
  appendFileSync,
  chmodSync,
  existsSync,
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  renameSync,
  rmSync,
  statSync,
  unlinkSync,
  utimesSync,
  writeFileSync,
} from 'node:fs';
import { cpus, loadavg, tmpdir } from 'node:os';
import { basename, dirname, join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import type { Binding as ContractBinding, Kb } from '../../contracts';
import { openKb, type KbHit, type SearchPacket } from '../baselines/kb_adapter';
import {
  GITMARK_PY,
  GITMARK_PY_SHA256,
  ONTOSHIP_REPOSITORY,
  ONTOSHIP_REVISION,
  verifyGitmarkPy,
} from '../matrix/pinned';
import { generate, type GeneratedCorpus } from '../scale/generator';
import {
  assert,
  canonicalSha,
  compareCliOrdered,
  interleavedOrder,
  qualityFloor,
  scoreQuality,
  sha256,
  summarize,
  topIds,
  verifyPacket,
  type Quality,
  type Stats,
} from './lib';

const ROOT = fileURLToPath(new URL('../..', import.meta.url));
type Binding = ContractBinding & {files: Record<string, string>};
const PINNED = {
  repository: ONTOSHIP_REPOSITORY,
  revision: ONTOSHIP_REVISION,
  gitmarkSha256: GITMARK_PY_SHA256,
};
const GITMARK = GITMARK_PY;
const LEGACY_WORKER = join(ROOT, 'bench/baselines/kb_worker.py');
const FROZEN_WORKER = process.env.BRAIN_FROZEN_WORKER ?? join(ROOT, 'bench/perf/baselines/brain-kb-worker-7b2f2347');
const FROZEN_SHA256 = '7b2f23477219a3ac41ea496f7e40f352cf30d0a419c6d1344c3241e455ab9589';
const PYTHON = process.env.PYTHON ?? 'python3';
const GITMARK_ENV = { ...process.env, GITMARK_NO_GIT: '1' };
process.env.GITMARK_NO_GIT = '1';

type Options = {
  docs: number;
  reps: number;
  cliReps: number;
  concurrency: number;
  worker?: string;
  cli?: string;
  out: string;
  profile: boolean;
  sample: boolean;
  newProtocol: boolean;
  variants?: Set<string>;
  reference?: 'python-packet';
  focused: boolean;
  incremental: boolean;
  forceNoisy: boolean;
  keep: boolean;
};

const VARIANT_ALIASES: Record<string, string> = {
  frozen: 'frozen-rust',
  'frozen-rust': 'frozen-rust',
  new: 'supplied-new',
  'supplied-new': 'supplied-new',
  'current-native': 'supplied-new',
  python: 'python-packet',
  'python-packet': 'python-packet',
  rows: 'gitmark-rows',
  'gitmark-rows': 'gitmark-rows',
  'python-cli': 'gitmark-python-cli',
  'gitmark-python-cli': 'gitmark-python-cli',
  'rust-cli': 'gitmark-rust-cli',
  'gitmark-rust-cli': 'gitmark-rust-cli',
};

type ResidentSpec = { name: string; kind: 'legacy' | 'new' | 'python' | 'rows' };

export function residentSpecs(input: { newProtocol: boolean; supplied: boolean }): ResidentSpec[] {
  return [
    { name: 'frozen-rust', kind: 'legacy' },
    ...(input.supplied && !input.newProtocol ? [{ name: 'supplied-rust', kind: 'legacy' as const }] : []),
    ...(input.supplied && input.newProtocol ? [{ name: 'supplied-new', kind: 'new' as const }] : []),
    { name: 'python-packet', kind: 'python' },
    { name: 'gitmark-rows', kind: 'rows' },
  ];
}

function parseVariants(value: string): Set<string> {
  const variants = new Set<string>();
  for (const raw of value.split(',').map((item) => item.trim()).filter(Boolean)) {
    const name = VARIANT_ALIASES[raw];
    assert(name, `compare: unknown variant ${raw}`);
    variants.add(name);
  }
  assert(variants.size > 0, 'compare: --variants is empty');
  return variants;
}

type PacketWithEvaluatedAt = SearchPacket & { evaluatedAt?: number };
type SearchOut = { ms: number; ids: string[]; packet?: PacketWithEvaluatedAt };
type ReadOut = { ms: number; hash: string };
type Resident = {
  name: string;
  boundary: 'packet' | 'resident-rows';
  openMs: number;
  firstSearchMs: number;
  open(): Promise<void>;
  search(query: string): Promise<SearchOut>;
  read?(id: string, revision: string): Promise<ReadOut>;
  memoryBytes(): number | undefined;
  close(): Promise<void>;
};

type Measurement = {
  name: string;
  boundary: Resident['boundary'];
  openMs: number;
  firstSearchMs: number;
  reopenMs: number;
  reopenFirstSearchMs: number;
  warm: Stats;
  quality: Quality;
  unstableIds: number;
  memoryBytes?: number;
  maxPacketBytes?: number;
  packetEvaluatedAt?: number;
  readMs?: Stats;
};

type ReferenceMeasurement = {
  name: string;
  qualityOnly: true;
  queries: number;
  quality: Quality;
  elapsedMs: number;
  queryLatency: Stats;
  packets: string[];
  readHashes: string[];
  maxPacketBytes: number;
};

type CliMeasurement = {
  name: string;
  warm: Stats;
  quality: Quality;
  startupFloor: Stats;
  unstableIds: number;
  coldIndexMs?: number;
  indexBytes?: number;
  isolated: boolean;
  ordered: string[][];
};

type CliSpec = {
  root: string;
  command: readonly string[];
  name: string;
  coldIndex?: boolean;
  isolated?: boolean;
};

function options(): Options {
  const opts: Options = {
    docs: 50,
    reps: 3,
    cliReps: 1,
    concurrency: 4,
    worker: process.env.BRAIN_KB_WORKER ?? join(ROOT, 'native/target/release/brain-kb-worker'),
    cli: process.env.BRAIN_KB_CLI ?? join(ROOT, 'native/target/release/gitmark'),
    out: join(tmpdir(), 'second-brain-benchmark.json'),
    profile: false,
    sample: false,
    newProtocol: true,
    variants: parseVariants('current-native,rows,python-cli,rust-cli'),
    focused: false,
    incremental: true,
    forceNoisy: false,
    keep: false,
  };
  for (let i = 2; i < process.argv.length; i++) {
    const arg = process.argv[i];
    const value = () => {
      const next = process.argv[++i];
      if (next === undefined) throw new Error(`${arg}: missing value`);
      return next;
    };
    if (arg === '--docs') opts.docs = Number(value());
    else if (arg === '--reps') opts.reps = Number(value());
    else if (arg === '--cli-reps') opts.cliReps = Number(value());
    else if (arg === '--concurrency') opts.concurrency = Number(value());
    else if (arg === '--worker') opts.worker = resolve(value());
    else if (arg === '--cli') opts.cli = resolve(value());
    else if (arg === '--out') opts.out = resolve(value());
    else if (arg === '--no-profile') opts.profile = false;
    else if (arg === '--profile') opts.profile = true;
    else if (arg === '--sample') opts.sample = true;
    else if (arg === '--new-protocol') opts.newProtocol = true;
    else if (arg === '--reference') {
      const reference = value();
      assert(reference === 'python' || reference === 'python-packet', 'reference must be python-packet');
      opts.reference = 'python-packet';
    }
    else if (arg === '--variants') { opts.variants = parseVariants(value()); opts.focused = true; }
    else if (arg === '--incremental') opts.incremental = true;
    else if (arg === '--no-incremental') opts.incremental = false;
    else if (arg === '--force-noisy') opts.forceNoisy = true;
    else if (arg === '--keep') opts.keep = true;
    else throw new Error(`compare: unknown argument ${arg}`);
  }
  assert(Number.isInteger(opts.docs) && opts.docs >= 50 && opts.docs <= 1024, 'docs must be 50..1024');
  assert(Number.isInteger(opts.reps) && opts.reps >= 1 && opts.reps <= 20, 'reps must be 1..20');
  assert(Number.isInteger(opts.cliReps) && opts.cliReps >= 1 && opts.cliReps <= 10, 'cli-reps must be 1..10');
  assert(
    Number.isInteger(opts.concurrency) && opts.concurrency >= 0 && opts.concurrency <= 16,
    'concurrency must be 0..16',
  );
  if (opts.docs > 200 && !process.argv.includes('--profile')) opts.profile = false;
  if (opts.newProtocol) assert(opts.worker, '--new-protocol requires --worker PATH');
  if (opts.focused) {
    if (!process.argv.includes('--profile')) opts.profile = false;
    if (!process.argv.includes('--concurrency')) opts.concurrency = 0;
    if (!process.argv.includes('--incremental') && !process.argv.includes('--no-incremental')) opts.incremental = false;
  }
  if (opts.reference && opts.variants?.has('python-packet')) {
    throw new Error('compare: python-packet cannot be both timed and reference-only');
  }
  if (opts.variants) {
    if (opts.variants.has('supplied-new') && !opts.newProtocol) throw new Error('compare: supplied-new needs --new-protocol');
    if (opts.variants.has('supplied-rust') && opts.newProtocol) throw new Error('compare: supplied-rust is the legacy protocol; use supplied-new');
    if (opts.variants.has('supplied-new') && !opts.worker) throw new Error('compare: supplied-new needs --worker');
    if (opts.variants.has('supplied-rust') && !opts.worker) throw new Error('compare: supplied-rust needs --worker');
    if (opts.variants.has('gitmark-rust-cli') && !opts.cli) throw new Error('compare: gitmark-rust-cli needs --cli');
  }
  return opts;
}

// The Rust CLI gets its own copy of the corpus so its native index never replaces the
// pinned Python index used by the CLI baseline, profile and incremental phases.
export function copyCorpusForCli(source: { root: string; corpus: { docs: { id: string }[] } }, dest: string): string {
  rmSync(dest, { recursive: true, force: true });
  mkdirSync(dest, { recursive: true, mode: 0o700 });
  for (const doc of source.corpus.docs) {
    const from = join(source.root, doc.id);
    const to = join(dest, doc.id);
    const stat = statSync(from);
    mkdirSync(dirname(to), { recursive: true, mode: 0o700 });
    writeFileSync(to, readFileSync(from), { mode: 0o600 });
    chmodSync(to, stat.mode & 0o777);
    utimesSync(to, stat.atime, stat.mtime);
  }
  return dest;
}

function cliReport(measurement: CliMeasurement | undefined): Omit<CliMeasurement, 'ordered'> | undefined {
  if (!measurement) return undefined;
  const { ordered: _ordered, ...report } = measurement;
  return report;
}

function writeJsonAtomic(path: string, value: unknown): void {
  const temporary = `${path}.tmp`;
  writeFileSync(temporary, JSON.stringify(value, null, 2) + '\n');
  renameSync(temporary, path);
}

function sha256File(path: string): string {
  return createHash('sha256').update(readFileSync(path)).digest('hex');
}

function requireExecutable(path: string, label: string): void {
  assert(existsSync(path), `${label}: missing ${path}`);
  assert((statSync(path).mode & 0o111) !== 0, `${label}: not executable`);
}

function assertIdle(force: boolean): void {
  if (force) return;
  const ps = spawnSync('ps', ['-axo', 'pid=,comm='], { encoding: 'utf8', maxBuffer: 8 * 1024 * 1024 });
  if (ps.status === 0) {
    const busy = ps.stdout
      .split('\n')
      .map((line) => line.trim())
      .filter((line) => line && /\b(cargo|rustc)$/.test(line));
    if (busy.length) {
      throw new Error(
        `compare: build active (${busy.length} cargo/rustc processes); rerun when idle or pass --force-noisy`,
      );
    }
  }
  const load = loadavg()[0];
  if (load > cpus().length) {
    throw new Error(
      `compare: system load ${load.toFixed(1)} exceeds ${cpus().length} CPUs; rerun when idle or pass --force-noisy`,
    );
  }
}

function runSync(command: string, args: string[], timeoutMs: number, env = GITMARK_ENV) {
  const start = performance.now();
  const r = spawnSync(command, args, { encoding: 'utf8', timeout: timeoutMs, env, maxBuffer: 32 * 1024 * 1024 });
  return { code: r.status ?? -1, stdout: r.stdout ?? '', stderr: r.stderr ?? '', ms: performance.now() - start };
}

function runAsync(command: string, args: string[], timeoutMs: number, env = GITMARK_ENV) {
  const start = performance.now();
  const { promise, resolve: done, reject: fail } = Promise.withResolvers<{
    code: number;
    stdout: string;
    stderr: string;
    ms: number;
  }>();
  const child = spawn(command, args, { env, stdio: ['ignore', 'pipe', 'pipe'] });
  let stdout = '';
  let stderr = '';
  let settled = false;
  const timer = setTimeout(() => {
    child.kill('SIGKILL');
    if (!settled) {
      settled = true;
      fail(new Error(`compare: ${basename(command)} timed out after ${timeoutMs}ms`));
    }
  }, timeoutMs);
  child.stdout.on('data', (chunk) => (stdout += chunk));
  child.stderr.on('data', (chunk) => (stderr += chunk));
  child.on('error', (error) => {
    clearTimeout(timer);
    if (!settled) {
      settled = true;
      fail(error);
    }
  });
  child.on('close', (code) => {
    clearTimeout(timer);
    if (!settled) {
      settled = true;
      done({ code: code ?? -1, stdout, stderr, ms: performance.now() - start });
    }
  });
  return promise;
}

function gitmarkArgs(root: string, rest: string[]): string[] {
  return ['-B', GITMARK, '--root', root, ...rest];
}

function gitmarkCliSearch(root: string, query: string, idByPath: ReadonlyMap<string, string>): Promise<SearchOut> {
  return cliSearch([PYTHON, '-B', GITMARK], root, query, idByPath);
}

function cliSearch(
  command: readonly string[],
  root: string,
  query: string,
  idByPath: ReadonlyMap<string, string>,
): Promise<SearchOut> {
  const args = [...command.slice(1), '--root', root, 'search', '-k', '5', '--json', '--', query];
  return runAsync(command[0], args, 60_000).then((r) => {
    assert(r.code === 0, `gitmark CLI search failed (${r.code})`);
    let rows: unknown;
    try {
      rows = JSON.parse(r.stdout || '[]');
    } catch {
      throw new Error('gitmark CLI search: unparsable JSON');
    }
    if (Array.isArray(rows)) {
      for (const row of rows) {
        if (typeof row === 'object' && row !== null && 'path' in row && typeof row.path === 'string') {
          if (row.path.startsWith(root + '/')) row.path = row.path.slice(root.length + 1);
        }
      }
    }
    return { ms: r.ms, ids: topIds(rows, idByPath) };
  });
}

function processRss(pid: number): number | undefined {
  const r = spawnSync('ps', ['-o', 'rss=', '-p', String(pid)], { encoding: 'utf8' });
  if (r.status !== 0) return undefined;
  const value = Number(r.stdout.trim());
  return Number.isFinite(value) && value > 0 ? value * 1024 : undefined;
}

function descendantRss(binary: string): number | undefined {
  const r = spawnSync('ps', ['-axo', 'pid=,ppid=,rss=,command='], {
    encoding: 'utf8',
    maxBuffer: 8 * 1024 * 1024,
  });
  if (r.status !== 0) return undefined;
  let max = 0;
  for (const line of r.stdout.split('\n')) {
    const match = line.trim().match(/^(\d+)\s+(\d+)\s+(\d+)\s+(.*)$/);
    if (!match || Number(match[2]) !== process.pid || !match[4].includes(binary)) continue;
    max = Math.max(max, Number(match[3]) * 1024);
  }
  return max || undefined;
}

class PacketResident implements Resident {
  readonly boundary = 'packet' as const;
  openMs = 0;
  firstSearchMs = 0;
  private kb: Kb | undefined;

  constructor(
    readonly name: string,
    private readonly command: readonly [string, ...string[]],
    private readonly binding: Binding,
  ) {}

  async open(): Promise<void> {
    const start = performance.now();
    this.kb = await openKb(this.binding, this.command);
    this.openMs = performance.now() - start;
  }

  async search(query: string): Promise<SearchOut> {
    assert(this.kb, 'packet worker is not open');
    const start = performance.now();
    const packet = await this.kb.search(query);
    const ms = performance.now() - start;
    return { ms, ids: verifyPacket(packet, this.binding.files).ids, packet };
  }

  async read(id: string, revision: string): Promise<ReadOut> {
    assert(this.kb, 'packet worker is not open');
    const start = performance.now();
    const source = await this.kb.read(id, revision);
    return { ms: performance.now() - start, hash: sha256(source.text) };
  }

  memoryBytes(): number | undefined {
    const match = this.command.length > 2 ? basename(this.command[2]) : basename(this.command[0]);
    return descendantRss(match);
  }

  async close(): Promise<void> {
    const kb = this.kb;
    this.kb = undefined;
    if (kb) await kb.close();
  }
}

class RawClient {
  readonly pid?: number;
  private child: ChildProcess;
  private pending = new Map<
    number,
    { done: (value: Record<string, unknown>) => void; fail: (error: Error) => void; timer: ReturnType<typeof setTimeout> }
  >();
  private next = 1;
  private dead: Error | undefined;

  constructor(command: readonly string[]) {
    this.child = spawn(command[0], command.slice(1), { stdio: ['pipe', 'pipe', 'pipe'], env: {} });
    this.pid = this.child.pid;
    const lines = createInterface({ input: this.child.stdout! });
    lines.on('line', (line) => {
      let value: unknown;
      try {
        value = JSON.parse(line);
      } catch {
        this.failAll(new Error('new worker: malformed output'));
        return;
      }
      if (typeof value !== 'object' || value === null || !('id' in value) || typeof value.id !== 'number') return;
      const entry = this.pending.get(value.id);
      if (!entry) return;
      this.pending.delete(value.id);
      clearTimeout(entry.timer);
      if ('ok' in value && value.ok === false) entry.fail(new Error(`new worker: ${String(value.error ?? 'failed')}`));
      else entry.done(record(value, 'new worker: reply'));
    });
    lines.on('close', () => this.failAll(new Error('new worker: closed stdout')));
    this.child.on('error', (error) => this.failAll(error));
    this.child.on('exit', (code) => {
      if (!this.dead) this.failAll(new Error(`new worker exited (${code})`));
    });
  }

  request(value: Record<string, unknown>, timeoutMs = 60_000): Promise<Record<string, unknown>> {
    const { promise, resolve: done, reject: fail } = Promise.withResolvers<Record<string, unknown>>();
    if (this.dead) {
      fail(this.dead);
      return promise;
    }
    const id = this.next++;
    const timer = setTimeout(() => {
      this.pending.delete(id);
      fail(new Error('new worker: request timed out'));
    }, timeoutMs);
    this.pending.set(id, { done, fail, timer });
    try {
      this.child.stdin!.write(JSON.stringify({ id, ...value }) + '\n');
    } catch (error) {
      this.pending.delete(id);
      clearTimeout(timer);
      fail(error instanceof Error ? error : new Error(String(error)));
    }
    return promise;
  }

  async close(): Promise<void> {
    const child = this.child;
    if (child.exitCode !== null) return;
    const exited = Promise.withResolvers<void>();
    const timer = setTimeout(() => {
      child.kill('SIGKILL');
      exited.resolve();
    }, 2000);
    child.once('exit', () => {
      clearTimeout(timer);
      exited.resolve();
    });
    child.stdin?.end();
    child.kill('SIGTERM');
    await exited.promise;
  }

  private failAll(error: Error): void {
    if (this.dead) return;
    this.dead = error;
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.fail(error);
    }
    this.pending.clear();
  }
}

// The new engine's direct protocol: open a persistent index, search returns the complete
// packet, index is the incremental refresh. Kept separate from the legacy openKb transport.
class NewProtocolResident implements Resident {
  readonly boundary = 'packet' as const;
  openMs = 0;
  firstSearchMs = 0;
  private client: RawClient | undefined;

  constructor(
    readonly name: string,
    private readonly worker: string,
    private readonly binding: Binding,
    private readonly indexPath: string,
  ) {}

  async open(): Promise<void> {
    const start = performance.now();
    this.client = new RawClient([this.worker]);
    await this.client.request({ cmd: 'open', root: this.binding.kbRoot, index: this.indexPath }, 30_000);
    this.openMs = performance.now() - start;
  }

  async search(query: string): Promise<SearchOut> {
    assert(this.client, 'new protocol worker is not open');
    const start = performance.now();
    const reply = await this.client.request({ cmd: 'search', query, limit: 5 });
    const packet = parseNewPacket(record(reply.packet, 'new worker: packet'), this.binding.files);
    return { ms: performance.now() - start, ids: packet.results.map((hit) => hit.id), packet };
  }

  async read(id: string, revision: string): Promise<ReadOut> {
    assert(this.client, 'new protocol worker is not open');
    const start = performance.now();
    const reply = await this.client.request({ cmd: 'read', path: id, revision });
    const source = record(reply.source, 'new worker: source');
    const { id: sourceId, revision: sourceRevision, text } = source;
    assert(typeof sourceId === 'string' && sourceId === id, 'new worker: source id mismatch');
    assert(typeof sourceRevision === 'string' && sourceRevision === revision, 'new worker: source revision mismatch');
    assert(typeof text === 'string', 'new worker: source text');
    return { ms: performance.now() - start, hash: sha256(text) };
  }

  memoryBytes(): number | undefined {
    return this.client?.pid ? processRss(this.client.pid) : undefined;
  }

  async close(): Promise<void> {
    const client = this.client;
    this.client = undefined;
    if (!client) return;
    try {
      await client.request({ cmd: 'close' }, 5000);
    } catch {
      // A closed worker still exits; keep cleanup opaque.
    }
    await client.close();
  }
}

function record(value: unknown, label: string): Record<string, unknown> {
  assert(typeof value === 'object' && value !== null && !Array.isArray(value), label);
  return Object.fromEntries(Object.entries(value));
}

export function parseNewPacket(
  reply: Record<string, unknown>,
  files: Readonly<Record<string, string>>,
): PacketWithEvaluatedAt {
  const rawResults = reply.results;
  assert(Array.isArray(rawResults), 'new worker: results is not an array');
  const results = rawResults.map((raw): KbHit => {
    const item = record(raw, 'new worker: hit');
    const { id, revision, heading, line, offset, trust, status, stale, excerpt, requiresRead, body } = item;
    assert(typeof id === 'string', 'new worker: hit id');
    assert(typeof revision === 'string' && /^[a-f0-9]{64}$/.test(revision), 'new worker: hit revision');
    assert(typeof heading === 'string', 'new worker: hit heading');
    assert(typeof line === 'number' && Number.isInteger(line) && line >= 1, 'new worker: hit line');
    assert(typeof offset === 'number' && Number.isInteger(offset) && offset >= 0, 'new worker: hit offset');
    assert(typeof trust === 'string', 'new worker: hit trust');
    assert(typeof status === 'string', 'new worker: hit status');
    assert(typeof stale === 'boolean', 'new worker: hit stale');
    assert(typeof excerpt === 'boolean', 'new worker: hit excerpt');
    assert(typeof requiresRead === 'boolean', 'new worker: hit requiresRead');
    assert(typeof body === 'string', 'new worker: hit body');
    return { id, revision, heading, line, offset, trust, status, stale, excerpt, requiresRead, body };
  });
  const { bytes, omitted, generation } = reply;
  assert(typeof bytes === 'number' && Number.isInteger(bytes), 'new worker: bytes');
  assert(typeof omitted === 'number' && Number.isInteger(omitted), 'new worker: omitted');
  assert(typeof generation === 'string', 'new worker: generation');
  const packet: PacketWithEvaluatedAt = { results, bytes, omitted, generation };
  if ('evaluatedAt' in reply) {
    assert(typeof reply.evaluatedAt === 'number' && Number.isFinite(reply.evaluatedAt), 'new worker: evaluatedAt');
    packet.evaluatedAt = reply.evaluatedAt;
  }
  verifyPacket(packet, files);
  return packet;
}

async function buildNativeIndex(
  worker: string,
  binding: Binding,
  indexPath: string,
): Promise<{ indexMs: number; indexBytes?: number }> {
  const client = new RawClient([worker]);
  try {
    const start = performance.now();
    await client.request({ cmd: 'index', root: binding.kbRoot, index: indexPath }, 120_000);
    return { indexMs: performance.now() - start, indexBytes: existsSync(indexPath) ? statSync(indexPath).size : undefined };
  } finally {
    await client.close();
  }
}

class RowsResident implements Resident {
  readonly name = 'gitmark-rows';
  readonly boundary = 'resident-rows' as const;
  openMs = 0;
  firstSearchMs = 0;
  private child: ChildProcess | undefined;
  private pending = new Map<
    number,
    { done: (rows: unknown) => void; fail: (error: Error) => void; timer: ReturnType<typeof setTimeout> }
  >();
  private nextId = 1;

  constructor(
    private readonly root: string,
    private readonly idByPath: ReadonlyMap<string, string>,
  ) {}

  open(): Promise<void> {
    const start = performance.now();
    const child = spawn(PYTHON, ['-B', join(ROOT, 'bench/gitmark/worker.py'), GITMARK, this.root], {
      env: GITMARK_ENV,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.child = child;
    let stderr = '';
    child.stderr?.on('data', (chunk) => (stderr = (stderr + chunk).slice(-2000)));
    const ready = Promise.withResolvers<void>();
    const lines = createInterface({ input: child.stdout! });
    lines.on('line', (line) => {
      let value: unknown;
      try {
        value = JSON.parse(line);
      } catch {
        for (const entry of this.pending.values()) entry.fail(new Error('gitmark resident: malformed output'));
        this.pending.clear();
        return;
      }
      if (typeof value !== 'object' || value === null) return;
      if ('ready' in value && value.ready === true) return ready.resolve();
      if (!('id' in value) || typeof value.id !== 'number') return;
      const entry = this.pending.get(value.id);
      if (!entry) return;
      this.pending.delete(value.id);
      clearTimeout(entry.timer);
      if ('ok' in value && value.ok === true && 'results' in value) entry.done(value.results);
      else entry.fail(new Error('gitmark resident: search failed'));
    });
    lines.on('close', () => {
      for (const entry of this.pending.values()) entry.fail(new Error('gitmark resident: closed'));
      this.pending.clear();
      ready.reject(new Error('gitmark resident: closed before ready'));
    });
    child.on('error', (error) => ready.reject(error));
    child.on('exit', (code) => {
      if (code !== 0) ready.reject(new Error(`gitmark resident exited (${code}): ${stderr.trim()}`));
    });
    return ready.promise.then(() => {
      this.openMs = performance.now() - start;
    });
  }

  search(query: string): Promise<SearchOut> {
    assert(this.child, 'gitmark resident is not open');
    const id = this.nextId++;
    const start = performance.now();
    const { promise, resolve: done, reject: fail } = Promise.withResolvers<SearchOut>();
    const timer = setTimeout(() => {
      this.pending.delete(id);
      fail(new Error('gitmark resident: search timed out'));
    }, 60_000);
    this.pending.set(id, {
      done: (rows) => {
        try {
          done({ ms: performance.now() - start, ids: topIds(rows, this.idByPath) });
        } catch (error) {
          fail(error instanceof Error ? error : new Error(String(error)));
        }
      },
      fail,
      timer,
    });
    this.child.stdin!.write(JSON.stringify({ id, query, limit: 5 }) + '\n');
    return promise;
  }

  memoryBytes(): number | undefined {
    return this.child?.pid ? processRss(this.child.pid) : undefined;
  }

  async close(): Promise<void> {
    const child = this.child;
    this.child = undefined;
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.fail(new Error('gitmark resident: closed'));
    }
    this.pending.clear();
    if (!child || child.exitCode !== null) return;
    const exited = Promise.withResolvers<void>();
    const timer = setTimeout(() => {
      child.kill('SIGKILL');
      exited.resolve();
    }, 2000);
    child.once('exit', () => {
      clearTimeout(timer);
      exited.resolve();
    });
    child.stdin?.end();
    child.kill('SIGTERM');
    await exited.promise;
  }
}

type Fixture = {
  dir: string;
  root: string;
  corpus: GeneratedCorpus;
  corpusSha256: string;
  labelsSha256: string;
  coldIndexMs: number;
  indexBytes?: number;
};

function buildFixture(docs: number): Fixture {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), 'brain-perf-')));
  const root = join(dir, 'kb');
  const corpus = generate(root, docs, 'perf');
  unlinkSync(join(root, corpus.rogue.id)); // approval changes are intentional and excluded
  for (const doc of corpus.docs) {
    assert(sha256File(join(root, doc.id)) === doc.revision, `fixture revision mismatch for ${doc.id}`);
  }
  const corpusSha256 = canonicalSha(corpus.docs.map((doc) => [doc.id, doc.revision]));
  const labelsSha256 = canonicalSha(corpus.labels);
  assert(corpusSha256 === corpus.corpusSha256, 'fixture corpus hash mismatch');
  assert(labelsSha256 === corpus.labelsSha256, 'fixture label hash mismatch');
  const cold = runSync(PYTHON, gitmarkArgs(root, ['index']), 120_000);
  assert(cold.code === 0, `gitmark index failed (${cold.code})`);
  const db = join(root, '.gitmark', 'index.db');
  return {
    dir,
    root,
    corpus,
    corpusSha256,
    labelsSha256,
    coldIndexMs: cold.ms,
    indexBytes: existsSync(db) ? statSync(db).size : undefined,
  };
}

function binaryInfo(path: string, label: string) {
  requireExecutable(path, label);
  const stat = statSync(path);
  return { path: label, sha256: sha256File(path), bytes: stat.size, mtime: stat.mtime.toISOString() };
}

function commandVersion(command: string, args: string[]): string | undefined {
  const r = spawnSync(command, args, { encoding: 'utf8' });
  return r.status === 0 ? r.stdout.trim() || undefined : undefined;
}

async function warmAll(residents: Resident[], query: string): Promise<void> {
  for (const resident of residents) {
    await resident.open();
    resident.firstSearchMs = (await resident.search(query)).ms;
  }
}

async function measureResidents(
  residents: Resident[],
  labels: GeneratedCorpus['labels'],
  reps: number,
  files: Readonly<Record<string, string>>,
): Promise<{
  measurements: Measurement[];
  packetPairs: { pairs: number; equal: number; mismatchedCases: number[] };
  read: { pairs: number; equal: number; total: number };
  packets: Map<string, string[]>;
  readHashes: Map<string, string[]>;
}> {
  const qualityIds = new Map<string, string[][]>();
  const referenceIds = new Map<string, string[]>();
  const samples = new Map<string, number[]>();
  const unstable = new Map<string, number>();
  const packets = new Map<string, string[]>();
  const readHashes = new Map<string, string[]>();
  const readSamples = new Map<string, number[]>();
  const maxPacket = new Map<string, number>();
  const evaluatedAt = new Map<string, number>();
  for (const resident of residents) {
    qualityIds.set(resident.name, labels.map(() => []));
    referenceIds.set(resident.name, labels.map(() => []));
    samples.set(resident.name, []);
    unstable.set(resident.name, 0);
    packets.set(resident.name, labels.map(() => ''));
    readHashes.set(resident.name, []);
    readSamples.set(resident.name, []);
    maxPacket.set(resident.name, 0);
    evaluatedAt.set(resident.name, 0);
  }

  for (let i = 0; i < labels.length; i++) {
    for (let rep = 0; rep <= reps; rep++) {
      for (const resident of interleavedOrder(residents, i, rep)) {
        const out = await resident.search(labels[i].query);
        if (rep === 0) {
          qualityIds.get(resident.name)![i] = out.ids;
          referenceIds.get(resident.name)![i] = out.ids;
          if (out.packet) {
            packets.get(resident.name)![i] = JSON.stringify(out.packet.results);
            maxPacket.set(resident.name, Math.max(maxPacket.get(resident.name)!, out.packet.bytes));
            if (typeof out.packet.evaluatedAt === 'number') evaluatedAt.set(resident.name, out.packet.evaluatedAt);
          }
        } else {
          samples.get(resident.name)!.push(out.ms);
          if (JSON.stringify(out.ids) !== JSON.stringify(referenceIds.get(resident.name)![i])) {
            unstable.set(resident.name, unstable.get(resident.name)! + 1);
          }
        }
      }
    }
  }

  for (const resident of residents) {
    if (!resident.read) continue;
    for (const label of labels) {
      const id = label.expected[0];
      if (!id) continue;
      const out = await resident.read(id, files[id]);
      readHashes.get(resident.name)!.push(out.hash);
      readSamples.get(resident.name)!.push(out.ms);
    }
  }

  const measurements: Measurement[] = residents.map((resident) => ({
    name: resident.name,
    boundary: resident.boundary,
    openMs: resident.openMs,
    firstSearchMs: resident.firstSearchMs,
    reopenMs: 0,
    reopenFirstSearchMs: 0,
    warm: summarize(samples.get(resident.name)!),
    quality: scoreQuality(labels, qualityIds.get(resident.name)!),
    unstableIds: unstable.get(resident.name)!,
    memoryBytes: resident.memoryBytes(),
    maxPacketBytes: maxPacket.get(resident.name) || undefined,
    packetEvaluatedAt: evaluatedAt.get(resident.name) || undefined,
    readMs: readSamples.get(resident.name)!.length ? summarize(readSamples.get(resident.name)!) : undefined,
  }));

  const packetNames = residents.filter((resident) => resident.boundary === 'packet').map((r) => r.name);
  const mismatchedCases: number[] = [];
  let pairs = 0;
  let equal = 0;
  for (let a = 0; a < packetNames.length; a++) {
    for (let b = a + 1; b < packetNames.length; b++) {
      for (let i = 0; i < labels.length; i++) {
        pairs++;
        if (packets.get(packetNames[a])![i] === packets.get(packetNames[b])![i]) equal++;
        else mismatchedCases.push(i);
      }
    }
  }
  let readPairs = 0;
  let readEqual = 0;
  for (let a = 0; a < packetNames.length; a++) {
    for (let b = a + 1; b < packetNames.length; b++) {
      const left = readHashes.get(packetNames[a])!;
      const right = readHashes.get(packetNames[b])!;
      assert(left.length === right.length, 'read parity: sample count mismatch');
      for (let i = 0; i < left.length; i++) {
        readPairs++;
        if (left[i] === right[i]) readEqual++;
      }
    }
  }
  return {
    measurements,
    packetPairs: { pairs, equal, mismatchedCases: [...new Set(mismatchedCases)] },
    read: { pairs: readPairs, equal: readEqual, total: readPairs },
    packets,
    readHashes,
  };
}

async function measureReference(
  binding: Binding,
  labels: GeneratedCorpus['labels'],
  files: Readonly<Record<string, string>>,
): Promise<ReferenceMeasurement> {
  const resident = new PacketResident('python-packet-reference', [PYTHON, '-B', LEGACY_WORKER, GITMARK], binding);
  const qualityIds: string[][] = labels.map(() => []);
  const packets: string[] = labels.map(() => '');
  const readHashes: string[] = [];
  const samples: number[] = [];
  let maxPacketBytes = 0;
  const started = performance.now();
  await resident.open();
  try {
    for (let i = 0; i < labels.length; i++) {
      const start = performance.now();
      const out = await resident.search(labels[i].query);
      samples.push(performance.now() - start);
      qualityIds[i] = out.ids;
      if (out.packet) {
        packets[i] = JSON.stringify(out.packet.results);
        maxPacketBytes = Math.max(maxPacketBytes, out.packet.bytes);
      }
      const id = labels[i].expected[0];
      if (id) readHashes.push((await resident.read(id, files[id])).hash);
    }
  } finally {
    await resident.close();
  }
  return {
    name: 'python-packet-reference',
    qualityOnly: true,
    queries: labels.length,
    quality: scoreQuality(labels, qualityIds),
    elapsedMs: performance.now() - started,
    queryLatency: summarize(samples),
    packets,
    readHashes,
    maxPacketBytes,
  };
}

async function reopen(residents: Resident[], query: string, measurements: Measurement[]): Promise<void> {
  for (const resident of residents) {
    await resident.close();
    await resident.open();
    const openMs = resident.openMs;
    const first = await resident.search(query);
    const row = measurements.find((item) => item.name === resident.name);
    assert(row, 'reopen: missing measurement');
    row.reopenMs = openMs;
    row.reopenFirstSearchMs = first.ms;
    await resident.close();
  }
}

function reportedBaseline() {
  const path = join(ROOT, 'bench/results-search-matrix.json');
  if (!existsSync(path)) return undefined;
  try {
    const data = JSON.parse(readFileSync(path, 'utf8')) as {
      corpora?: Record<string, { rows?: Record<string, Record<string, number>> }>;
    };
    const out: Record<string, unknown> = { source: 'bench/results-search-matrix.json' };
    for (const key of ['50', '1000']) {
      const rows = data.corpora?.[key]?.rows;
      if (!rows) continue;
      out[key] = Object.fromEntries(
        Object.entries(rows).map(([name, row]) => [
          name,
          { n: row.n, p50: row.p50, p95: row.p95, complete: row.complete, hits: row.hits, refusals: row.refusals },
        ]),
      );
    }
    return out;
  } catch {
    return undefined;
  }
}

function runForPeakRss(command: readonly string[], input?: string) {
  const result = spawnSync('/usr/bin/time', ['-l', ...command], {
    env: GITMARK_ENV, encoding: 'utf8', timeout: 60_000, maxBuffer: 8 * 1024 * 1024, input,
  });
  assert(!result.error && result.status === 0, 'peak memory process failed');
  const peak = result.stderr.match(/(\d+)\s+maximum resident set size/);
  assert(peak && Number(peak[1]) > 0, 'peak RSS missing');
  return { stdout: result.stdout, peakRssBytes: Number(peak[1]) };
}

function measurePeakMemory(fixture: Fixture, worker: string, index: string, idByPath: ReadonlyMap<string, string>) {
  const queries = fixture.corpus.labels.map(({ query }) => ({ query, limit: 5 }));
  const variants = [
    {
      name: 'supplied-new', boundary: 'packet', command: [worker],
      requests: [{ cmd: 'open', root: fixture.root, index }, ...queries.map((q) => ({ cmd: 'search', ...q })), { cmd: 'close' }],
    },
    {
      name: 'gitmark-rows', boundary: 'resident-rows',
      command: [PYTHON, '-B', join(ROOT, 'bench/gitmark/worker.py'), GITMARK, fixture.root], requests: queries,
    },
  ];
  return variants.map(({ name, boundary, command, requests }) => {
    const result = runForPeakRss(command, requests.map((request, id) => JSON.stringify({ id, ...request }) + '\n').join(''));
    const replies = result.stdout.trim().split('\n').map((line) => record(JSON.parse(line), 'peak memory reply'));
    assert(replies.every((reply) => reply.ok === true || reply.ready === true), `${name}: peak memory request failed`);
    const searches = name === 'supplied-new' ? replies.slice(1, -1) : replies.slice(1);
    assert(searches.length === queries.length, `${name}: peak memory response count mismatch`);
    const ids = searches.map((reply) => name === 'supplied-new'
      ? parseNewPacket(record(reply.packet, 'peak packet'), fixture.corpus.files).results.map((hit) => hit.id)
      : topIds(reply.results, idByPath));
    const quality = scoreQuality(fixture.corpus.labels, ids);
    assert(qualityFloor(quality).length === 0, `${name}: peak memory search quality failed`);
    return { name, boundary, peakRssBytes: result.peakRssBytes, queries: searches.length, quality,
      measurement: 'macOS time -l maximum resident set size; fresh process, existing index, all queries, no index build' };
  });
}

function measureCliPeakMemory(fixture: Fixture, specs: readonly CliSpec[], idByPath: ReadonlyMap<string, string>) {
  return specs.map(({ name, command, root }) => {
    let peakRssBytes = 0;
    const ids = fixture.corpus.labels.map(({ query }) => {
      const result = runForPeakRss([...command, '--root', root, 'search', query, '-k', '5', '--json']);
      peakRssBytes = Math.max(peakRssBytes, result.peakRssBytes);
      return topIds(JSON.parse(result.stdout), idByPath);
    });
    const quality = scoreQuality(fixture.corpus.labels, ids);
    assert(qualityFloor(quality).length === 0, `${name}: CLI peak memory search quality failed`);
    return { name, boundary: 'cli', peakRssBytes, queries: ids.length, quality,
      measurement: 'macOS time -l maximum resident set size; maximum across all queries in fresh CLI processes, existing index' };
  });
}

async function measureClis(
  fixture: Fixture,
  idByPath: ReadonlyMap<string, string>,
  reps: number,
  specs: readonly CliSpec[],
): Promise<CliMeasurement[]> {
  const variants = [];
  for (const spec of specs) {
    const { root, command, name } = spec;
    let coldIndexMs: number | undefined;
    let indexBytes: number | undefined;
    if (spec.coldIndex) {
      const indexed = await runAsync(command[0], [...command.slice(1), '--root', root, 'index'], 120_000);
      assert(indexed.code === 0, `${name} index failed (${indexed.code})`);
      coldIndexMs = indexed.ms;
      const db = join(root, '.gitmark', 'index.db');
      if (existsSync(db)) indexBytes = statSync(db).size;
    }
    const startupFloor: number[] = [];
    for (let i = 0; i < 5; i++) {
      const r = await runAsync(command[0], [...command.slice(1), '--root', root, 'version'], 30_000);
      assert(r.code === 0, `${name} version failed (${r.code})`);
      startupFloor.push(r.ms);
    }
    variants.push({
      spec, coldIndexMs, indexBytes, startupFloor,
      qualityIds: fixture.corpus.labels.map((): string[] => []),
      reference: fixture.corpus.labels.map(() => ''),
      samples: [] as number[],
      unstable: 0,
    });
  }
  // The first pass warms both indexes; measured passes alternate implementations per query.
  for (let rep = 0; rep <= reps; rep++) {
    const order = fixture.corpus.labels.map((_, i) => i);
    if (rep % 2) order.reverse();
    for (const i of order) {
      for (const variant of interleavedOrder(variants, i, rep)) {
        const { command, root } = variant.spec;
        const out = await cliSearch(command, root, fixture.corpus.labels[i].query, idByPath);
        if (rep === 0) {
          variant.qualityIds[i] = out.ids;
          variant.reference[i] = JSON.stringify(out.ids);
        } else {
          variant.samples.push(out.ms);
          if (JSON.stringify(out.ids) !== variant.reference[i]) variant.unstable++;
        }
      }
    }
  }
  return variants.map((variant) => {
    assert(variant.samples.length === reps * fixture.corpus.labels.length, 'CLI measured sample count mismatch');
    return {
      name: variant.spec.name,
      warm: summarize(variant.samples),
      quality: scoreQuality(fixture.corpus.labels, variant.qualityIds),
      startupFloor: summarize(variant.startupFloor),
      unstableIds: variant.unstable,
      coldIndexMs: variant.coldIndexMs,
      indexBytes: variant.indexBytes,
      isolated: Boolean(variant.spec.isolated),
      ordered: variant.qualityIds,
    };
  });
}

async function measureIncremental(
  fixture: Fixture,
  idByPath: ReadonlyMap<string, string>,
  native: { worker: string; indexPath: string } | undefined,
  frozen: boolean,
): Promise<unknown> {
  const label = fixture.corpus.labels.find((item) => item.expected.length > 0);
  assert(label, 'incremental: no positive label');
  const id = label.expected[0];
  const path = join(fixture.root, id);
  const nonce = `qzvupdate${sha256(`${process.pid}:${Date.now()}:${id}`)}`.slice(0, 24);
  appendFileSync(path, `\n## Benchmark update\n${nonce}\n`);
  const revision = sha256File(path);
  const index = await runAsync(PYTHON, gitmarkArgs(fixture.root, ['index']), 120_000);
  const search = await gitmarkCliSearch(fixture.root, nonce, idByPath);
  const updatedBinding: Binding = {
    project: 'perf',
    worktrees: [fixture.corpus.worktree],
    stateDir: fixture.corpus.stateDir,
    kbRoot: fixture.root,
    files: { ...fixture.corpus.files, [id]: revision },
  };
  let packetReopen: unknown = { skipped: 'frozen-rust not selected' };
  if (frozen) {
    const start = performance.now();
    const worker = await openKb(updatedBinding, [FROZEN_WORKER]);
    const openMs = performance.now() - start;
    let reopenSearchMs: number | undefined;
    let reopenFound = false;
    try {
      const t = performance.now();
      const packet = await worker.search(nonce);
      reopenSearchMs = performance.now() - t;
      reopenFound = packet.results.some((hit) => hit.id === id);
    } finally {
      await worker.close();
    }
    packetReopen = { openMs, firstSearchMs: reopenSearchMs, visible: reopenFound };
  }

  let nativeUpdate: unknown;
  if (native) {
    const client = new RawClient([native.worker]);
    try {
      try {
        await client.request({ cmd: 'open', root: fixture.root, index: native.indexPath }, 30_000);
      } catch {
        // The index command opens and refreshes; an absent explicit index is not fatal.
      }
      const indexStart = performance.now();
      await client.request({ cmd: 'index', root: fixture.root, index: native.indexPath }, 120_000);
      const indexMs = performance.now() - indexStart;
      const searchStart = performance.now();
      const reply = await client.request({ cmd: 'search', query: nonce, limit: 5 });
      const searchMs = performance.now() - searchStart;
      const packet = parseNewPacket(record(reply.packet, 'new worker: packet'), updatedBinding.files);
      nativeUpdate = {
        indexMs,
        searchMs,
        visibleMs: indexMs + searchMs,
        found: packet.results.some((hit) => hit.id === id),
        hits: packet.results.length,
      };
    } catch (error) {
      nativeUpdate = { error: error instanceof Error ? error.message : String(error) };
    } finally {
      await client.close();
    }
  }

  return {
    changedDocumentSha256: sha256(id),
    newRevision: revision,
    gitmarkFullIndexMs: index.ms,
    gitmarkSearchMs: search.ms,
    gitmarkVisibleMs: index.ms + search.ms,
    gitmarkFound: search.ids.includes(id),
    packetWorkerProtocol: 'legacy open/search/read/close only; no update command',
    packetReopenAfterUpdate: packetReopen,
    nativeProtocol: nativeUpdate,
    note: 'GitMark CLI rebuilds the full index; the native engine refresh is the incremental path. The legacy packet result is a reopen with an updated binding, not an engine-internal update',
  };
}

type RuntimeStage = {
  worker: string;
  binarySha256: string;
  corpus: 'isolated-copy';
  context?: {
    documentSha256: string;
    writeToVisibleMs: number;
    finalRequestMs: number;
    attempts: number;
    visible: boolean;
    withinDeadline: boolean;
    withinOneSecond: boolean;
    hitCurrent: boolean;
    sourceVerified: boolean;
    firstContextMs: number;
    initialIndexBuild: boolean;
    refresh: { changed: boolean; watched: boolean; watchFailed: boolean };
    firstContextRefresh: { changed: boolean; watched: boolean; watchFailed: boolean };
    documentBytes: number;
    updateSamples: number;
    refreshAndSearch: Stats;
    writeToVisible: Stats;
    refreshWithinTarget: boolean;
  };
  journal?: {
    request: string;
    samples: number;
    put: Stats;
    read: Stats;
    warm: { put: boolean; read: boolean; recall: boolean };
    valuesVerified: boolean;
    versionsVerified: boolean;
    withinTarget: boolean;
  };
  error?: string;
};

export function runtimeRefreshFields(value: unknown): { changed: boolean; watched: boolean; watchFailed: boolean } {
  const source = typeof value === 'object' && value !== null ? Object.fromEntries(Object.entries(value)) : {};
  return {
    changed: source.changed === true,
    watched: source.watched === true,
    watchFailed: source.watchFailed === true,
  };
}

async function runtimeTool(client: RawClient, name: string, args: Record<string, unknown>): Promise<unknown> {
  const reply = await client.request({ cmd: 'runtime_tool', session: 'bench', agent: 'main', name, args });
  return reply.result;
}

async function journalCall(client: RawClient, operation: string, args: Record<string, unknown>): Promise<unknown> {
  const reply = await client.request({
    cmd: 'journal',
    session: 'bench',
    agent: 'main',
    operation,
    args: { ...args, request: 'perf-watch-journal' },
  });
  return reply.result;
}

function runtimeHit(result: Record<string, unknown>, id: string): Record<string, unknown> | undefined {
  const rows = result.results;
  if (!Array.isArray(rows)) return undefined;
  for (const row of rows) {
    if (typeof row !== 'object' || row === null || !('id' in row) || row.id !== id) continue;
    return Object.fromEntries(Object.entries(row));
  }
  return undefined;
}

async function measureRuntime(fixture: Fixture, worker: string): Promise<RuntimeStage> {
  const corpusRoot = join(fixture.dir, 'runtime-corpus');
  const stateDir = join(fixture.dir, 'runtime-state');
  const target = fixture.corpus.docs.find((doc) => statSync(join(fixture.root, doc.id)).size + 128 <= 65_536);
  assert(target, 'runtime stage: no document under 64 KiB');
  const targetPath = join(corpusRoot, target.id);
  const result: RuntimeStage = {
    worker: 'supplied-new',
    binarySha256: sha256File(worker),
    corpus: 'isolated-copy',
  };
  let original: string | undefined;
  const client = new RawClient([worker, '--memory']);
  try {
    copyCorpusForCli(fixture, corpusRoot);
    mkdirSync(stateDir, { recursive: true, mode: 0o700 });
    const binding: Binding = {
      project: 'perf-watch',
      worktrees: [corpusRoot],
      stateDir,
      kbRoot: corpusRoot,
      conversationMemory: false,
      files: { ...fixture.corpus.files },
    };
    await client.request({ cmd: 'runtime_open', binding }, 30_000);
    const firstContextStart = performance.now();
    const warmRecord = Object.fromEntries(
      Object.entries(record(await runtimeTool(client, 'brain_context', { query: fixture.corpus.labels[0].query }), 'runtime context')),
    );
    const firstContextMs = performance.now() - firstContextStart;
    const firstContextRefresh = runtimeRefreshFields(warmRecord.refresh);
    original = readFileSync(targetPath, 'utf8');
    const header = '\n\n## Runtime watcher probe\n';
    const paddingBytes = 65_536 - Buffer.byteLength(original) - Buffer.byteLength(header) - 25;
    assert(paddingBytes >= 0, 'runtime stage: original document too large');
    const prefix = original + 'padding '.repeat(Math.floor(paddingBytes / 8)) + ' '.repeat(paddingBytes % 8) + header;
    const runtimeFiles = { ...fixture.corpus.files };
    const refreshSamples: number[] = [];
    const visibilitySamples: number[] = [];
    let visible = false;
    let finalRequestMs = 0;
    let writeToVisibleMs = 0;
    let attempts = 0;
    let finalRefresh: unknown;
    let hitCurrent = false;
    let sourceVerified = false;
    // Warm the expanded document, then measure 32 same-size edits at the 64 KiB boundary.
    for (let sample = 0; sample <= 32; sample++) {
      const marker = `perfmarker${sha256(`${worker}:${Date.now()}:${target.id}:${sample}`)}`.slice(0, 24);
      const modified = `${prefix}${marker}\n`;
      assert(Buffer.byteLength(modified) === 65_536, 'runtime stage: boundary size mismatch');
      const currentRevision = sha256(modified);
      runtimeFiles[target.id] = currentRevision;
      const writeStart = performance.now();
      writeFileSync(targetPath, modified, 'utf8');
      visible = false;
      attempts = 0;
      while (performance.now() - writeStart < 2_000) {
        attempts++;
        const requestStart = performance.now();
        const reply = await runtimeTool(client, 'brain_context', { query: marker });
        finalRequestMs = performance.now() - requestStart;
        const context = record(reply, 'runtime context');
        const hit = runtimeHit(context, target.id);
        if (hit?.revision === currentRevision) {
          const packet = parseNewPacket(context, runtimeFiles);
          if (packet.results.some((row) => row.id === target.id && row.revision === currentRevision)) {
            visible = true;
            hitCurrent = true;
            finalRefresh = context.refresh;
            break;
          }
        }
        await new Promise((resolve) => setTimeout(resolve, 50));
      }
      writeToVisibleMs = performance.now() - writeStart;
      assert(visible && writeToVisibleMs <= 1_000, 'runtime edit was not visible within 1s');
      const source = record(await runtimeTool(client, 'brain_read', { type: 'source', id: target.id }), 'runtime source');
      sourceVerified = source.revision === currentRevision && source.text === modified;
      assert(sourceVerified, 'runtime source did not match the edited bytes');
      if (sample > 0) {
        refreshSamples.push(finalRequestMs);
        visibilitySamples.push(writeToVisibleMs);
      }
    }
    const refreshAndSearch = summarize(refreshSamples);
    result.context = {
      documentSha256: sha256(target.id),
      writeToVisibleMs,
      finalRequestMs,
      attempts,
      visible,
      withinDeadline: visible,
      withinOneSecond: visible && writeToVisibleMs <= 1_000,
      hitCurrent,
      sourceVerified,
      firstContextMs,
      initialIndexBuild: firstContextRefresh.changed,
      refresh: runtimeRefreshFields(finalRefresh),
      firstContextRefresh,
      documentBytes: 65_536,
      updateSamples: refreshSamples.length,
      refreshAndSearch,
      writeToVisible: summarize(visibilitySamples),
      refreshWithinTarget: refreshAndSearch.p95 <= 100,
    };

    const journalPut = async (key: string, operation: string, summary: string): Promise<Record<string, unknown>> =>
      Object.fromEntries(
        Object.entries(
          record(
            await journalCall(client, 'put', {
              input: {
                kind: 'memory',
                key,
                outcome: 'unknown',
                summary,
                next: '',
                refs: [],
                externalId: '',
                expected: 0,
                operation,
              },
            }),
            'journal put',
          ),
        ),
      );
    const warmPut = await journalPut('warm', 'warm-op', 'journal warm');
    const warmRead = Object.fromEntries(
      Object.entries(record(await journalCall(client, 'read', { key: 'warm' }), 'journal read')),
    );
    const warmRecall = await journalCall(client, 'recall', { query: 'journal warm' });
    const putSamples: number[] = [];
    const readSamples: number[] = [];
    for (let index = 0; index < 64; index++) {
      const key = `journal-${index}`;
      const operation = `operation-${index}`;
      const summary = `journal sample ${index}`;
      const putStart = performance.now();
      const saved = await journalPut(key, operation, summary);
      putSamples.push(performance.now() - putStart);
      assert(saved.version === 1, 'journal put did not create version 1');
      const readStart = performance.now();
      const read = Object.fromEntries(
        Object.entries(record(await journalCall(client, 'read', { key }), 'journal read')),
      );
      readSamples.push(performance.now() - readStart);
      assert(read.summary === summary && read.version === 1, 'journal read did not return the written value');
    }
    const putStats = summarize(putSamples);
    const readStats = summarize(readSamples);
    result.journal = {
      request: 'perf-watch-journal',
      samples: putSamples.length,
      put: putStats,
      read: readStats,
      warm: {
        put: warmPut.version === 1,
        read: warmRead.summary === 'journal warm' && warmRead.version === 1,
        recall: Array.isArray(warmRecall) && warmRecall.length > 0,
      },
      valuesVerified: true,
      versionsVerified: true,
      withinTarget: putStats.p95 <= 10 && readStats.p95 <= 10,
    };
    if (
      !visible ||
      !result.context.sourceVerified ||
      !result.context.refresh.watched ||
      result.context.refresh.watchFailed ||
      !result.context.withinOneSecond ||
      !result.context.refreshWithinTarget
    ) {
      result.error = 'runtime edit missed the 1s visibility or 100ms refresh/search target';
    }
    if (!result.journal.warm.put || !result.journal.warm.read || !result.journal.warm.recall) {
      result.error ??= 'journal warm put/read/recall failed';
    }
  } catch (error) {
    result.error = error instanceof Error ? error.message : String(error);
  } finally {
    if (original !== undefined) {
      try {
        writeFileSync(targetPath, original, 'utf8');
      } catch {
        // The fixture lives under a private temp directory; restore is best-effort.
      }
    }
    try {
      await client.request({ cmd: 'close' }, 5_000);
    } catch {
      // Process teardown follows.
    }
    await client.close().catch(() => {});
  }
  return result;
}

async function profileGitmark(fixture: Fixture): Promise<unknown> {
  const labelsPath = join(fixture.dir, 'profile-labels.json');
  const outPath = join(fixture.dir, 'profile.json');
  writeFileSync(labelsPath, JSON.stringify(fixture.corpus.labels.map((label) => ({ query: label.query }))), {
    mode: 0o600,
  });
  const r = await runAsync(
    PYTHON,
    ['-B', join(ROOT, 'bench/perf/profile_gitmark.py'), GITMARK, fixture.root, labelsPath, outPath],
    180_000,
  );
  if (r.code !== 0 || !existsSync(outPath)) return { error: 'profile_failed', code: r.code };
  try {
    return JSON.parse(readFileSync(outPath, 'utf8'));
  } catch {
    return { error: 'profile_unparsable' };
  }
}

async function collectSample(
  fixture: Fixture,
  pid: number,
  samplePath: string,
  search: (query: string) => Promise<unknown>,
): Promise<{ searches: number; top: { symbol: string; count?: number }[] }> {
  const sampler = spawn('/usr/bin/sample', [String(pid), '2', '1', '-file', samplePath], { stdio: 'ignore' });
  const sampled = Promise.withResolvers<void>();
  sampler.once('exit', () => sampled.resolve());
  const start = Date.now();
  let searches = 0;
  while (Date.now() - start < 1800) {
    for (const label of fixture.corpus.labels) {
      await search(label.query);
      searches++;
      if (Date.now() - start >= 1800) break;
    }
  }
  await sampled.promise;
  if (!existsSync(samplePath)) return { searches, top: [] };
  const lines = readFileSync(samplePath, 'utf8').split('\n');
  const at = lines.findIndex((line) => line.includes('Sort by top of stack'));
  const top: { symbol: string; count?: number }[] = [];
  if (at >= 0) {
    for (const line of lines.slice(at + 1)) {
      const text = line.trim();
      if (!text) continue;
      if (text.startsWith('Binary Images:')) break;
      const match = text.match(/^(.*?)\s+\(in [^)]+\)\s+(\d+)$/);
      if (match) top.push({ symbol: match[1].trim(), count: Number(match[2]) });
      else top.push({ symbol: text });
      if (top.length >= 12) break;
    }
  }
  return { searches, top };
}

async function sampleFrozen(fixture: Fixture, binding: Binding): Promise<unknown> {
  const temp = mkdtempSync(join(tmpdir(), 'brain-kb-'));
  const samplePath = join(temp, 'sample.txt');
  const worker = new RawClient([FROZEN_WORKER]);
  try {
    if (!worker.pid) return { error: 'no_child_pid' };
    let opened = await worker.request({ cmd: 'open', root: binding.kbRoot, files: binding.files, temp });
    if (opened.ok !== true) {
      // Some builds canonicalize the projection path; retry once with the resolved temp.
      opened = await worker.request({
        cmd: 'open',
        root: binding.kbRoot,
        files: binding.files,
        temp: realpathSync(temp),
      });
    }
    if (opened.ok !== true) {
      return { error: 'worker_open_failed', detail: String(opened.error ?? '') };
    }
    const sample = await collectSample(fixture, worker.pid, samplePath, (query) =>
      worker.request({ cmd: 'search', query, limit: 5 }),
    );
    await worker.request({ cmd: 'close' });
    return { worker: 'frozen-rust', binarySha256: sha256File(FROZEN_WORKER), searches: sample.searches, top: sample.top };
  } finally {
    await worker.close().catch(() => {});
    rmSync(temp, { recursive: true, force: true });
  }
}

// Sample the current supplied binary through the direct protocol; this is a separate
// profile from the frozen syscall baseline and labels the exact binary hash.
async function sampleCurrentNew(fixture: Fixture, binding: Binding, workerPath: string, indexPath: string): Promise<unknown> {
  const temp = mkdtempSync(join(tmpdir(), 'brain-perf-sample-'));
  const samplePath = join(temp, 'sample.txt');
  const client = new RawClient([workerPath]);
  try {
    if (!client.pid) return { error: 'no_child_pid' };
    const opened = await client.request({ cmd: 'open', root: binding.kbRoot, index: indexPath }, 30_000);
    if (opened.ok !== true) return { error: 'worker_open_failed', detail: String(opened.error ?? '') };
    const sample = await collectSample(fixture, client.pid, samplePath, (query) =>
      client.request({ cmd: 'search', query, limit: 5 }),
    );
    await client.request({ cmd: 'close' }).catch(() => {});
    return {
      worker: 'supplied-new',
      binarySha256: sha256File(workerPath),
      searches: sample.searches,
      top: sample.top,
    };
  } finally {
    await client.close().catch(() => {});
    rmSync(temp, { recursive: true, force: true });
  }
}

async function main(): Promise<void> {
  const opts = options();
  const loadAtStart = loadavg()[0];
  const cpuCount = cpus().length;
  let maxLoad = loadAtStart;
  let loadSamples = 1;
  const noiseViolations: string[] = [];
  const sampleLoad = () => {
    maxLoad = Math.max(maxLoad, loadavg()[0]);
    loadSamples++;
  };
  assertIdle(opts.forceNoisy);
  assert(existsSync(GITMARK), 'pinned gitmark: missing');
  const gitmarkSha = verifyGitmarkPy();
  assert(gitmarkSha === PINNED.gitmarkSha256, 'pinned gitmark hash mismatch');
  const selected = (name: string) => !opts.variants || opts.variants.has(name);
  if (selected('frozen-rust')) {
    requireExecutable(FROZEN_WORKER, 'optional frozen worker (set BRAIN_FROZEN_WORKER)');
    assert(sha256File(FROZEN_WORKER) === FROZEN_SHA256, 'frozen worker hash mismatch');
  }
  assert(existsSync(LEGACY_WORKER), 'legacy python worker: missing');
  const frozen = selected('frozen-rust') ? binaryInfo(FROZEN_WORKER, 'frozen-rust-7b2f2347') : undefined;
  const supplied = opts.worker ? binaryInfo(opts.worker, 'supplied-worker') : undefined;
  if (supplied && supplied.sha256 === FROZEN_SHA256) {
    throw new Error('compare: supplied worker is byte-identical to the frozen baseline');
  }
  const suppliedCli = opts.cli ? binaryInfo(opts.cli, 'supplied-cli') : undefined;
  const errors: string[] = [];

  const fixture = buildFixture(opts.docs);
  const { corpus, root } = fixture;
  const binding: Binding = {
    project: 'perf',
    worktrees: [corpus.worktree],
    stateDir: corpus.stateDir,
    kbRoot: root,
    files: corpus.files,
  };
  const idByPath = new Map(corpus.docs.map((doc) => [doc.id, doc.id]));
  const timedSelected = (name: string) => selected(name) && !(name === 'python-packet' && opts.reference);
  const specs = residentSpecs({ newProtocol: opts.newProtocol, supplied: Boolean(supplied) }).filter((spec) =>
    timedSelected(spec.name),
  );
  const packetName =
    specs.find((spec) => spec.name === 'supplied-new')?.name ??
    specs.find((spec) => spec.name === 'supplied-rust')?.name ??
    specs.find((spec) => spec.name === 'frozen-rust')?.name;
  const packetCommand: readonly [string, ...string[]] | undefined =
    packetName === 'supplied-rust' || packetName === 'supplied-new'
      ? [opts.worker!]
      : packetName === 'frozen-rust'
        ? [FROZEN_WORKER]
        : undefined;
  const nativeIndex = join(fixture.dir, 'native-index.db');
  let nativeCold: { indexMs: number; indexBytes?: number } | undefined;

  const measurements: Measurement[] = [];
  const residents: Resident[] = [];
  for (const spec of specs) {
    if (spec.kind === 'legacy') {
      const command = spec.name === 'supplied-rust' ? ([opts.worker!] as [string, ...string[]]) : [FROZEN_WORKER];
      residents.push(new PacketResident(spec.name, command, binding));
    } else if (spec.kind === 'python') {
      residents.push(new PacketResident(spec.name, [PYTHON, '-B', LEGACY_WORKER, GITMARK], binding));
    } else if (spec.kind === 'rows') {
      residents.push(new RowsResident(root, idByPath));
    }
  }
  let packetPairs = { pairs: 0, equal: 0, mismatchedCases: [] as number[] };
  let readParity = { pairs: 0, equal: 0, total: 0 };
  let measuredPackets: Map<string, string[]> | undefined;
  let measuredReadHashes: Map<string, string[]> | undefined;
  let reference: ReferenceMeasurement | undefined;
  let referenceParity:
    | {
        packets: { pairs: number; equal: number; mismatchedCases: number[] };
        read: { pairs: number; equal: number };
        evaluatedAt: { native: boolean; reference: boolean; comparable: boolean };
      }
    | undefined;
  let cli: { baseline?: CliMeasurement; supplied?: CliMeasurement } | undefined;
  let concurrency: unknown[] = [];
  let incremental: unknown;
  let runtime: RuntimeStage | undefined;
  let profile: unknown;
  let sample: unknown;
  let peakMemory: ReturnType<typeof measurePeakMemory> | undefined;

  const completedPhases: string[] = [];
  const requestedPhases: string[] = ['fixture', 'residents'];
  if (selected('gitmark-python-cli') || (selected('gitmark-rust-cli') && opts.cli)) requestedPhases.push('cli');
  if (opts.concurrency > 0 && packetName) requestedPhases.push('concurrency');
  if (opts.reference) requestedPhases.push('reference');
  if (opts.newProtocol && selected('supplied-new')) requestedPhases.push('runtime');
  if (opts.incremental && (selected('frozen-rust') || selected('supplied-new'))) requestedPhases.push('incremental');
  if (opts.profile && (selected('gitmark-python-cli') || timedSelected('python-packet'))) requestedPhases.push('profile');
  if (opts.sample && process.platform === 'darwin' && (selected('frozen-rust') || selected('supplied-new'))) requestedPhases.push('sample');
  if (process.platform === 'darwin' && opts.newProtocol && selected('supplied-new')) requestedPhases.push('memory');

  const invocationBase = {
    docs: opts.docs,
    reps: opts.reps,
    cliReps: opts.cliReps,
    concurrency: opts.concurrency,
    newProtocol: opts.newProtocol,
    variants: opts.variants ? [...opts.variants] : 'default',
    reference: opts.reference,
    incremental: opts.incremental,
    suppliedWorker: supplied ? supplied.sha256 : undefined,
    suppliedCli: suppliedCli ? suppliedCli.sha256 : undefined,
  };
  const corpusBase = {
    documents: corpus.docs.length,
    questions: corpus.labels.length,
    positive: corpus.labels.filter((label) => label.expected.length).length,
    negative: corpus.labels.filter((label) => !label.expected.length).length,
    corpusSha256: fixture.corpusSha256,
    labelsSha256: fixture.labelsSha256,
    bytes: corpus.bytes,
    sections: corpus.sections,
  };
  const binariesBase = {
    frozenRust: frozen,
    suppliedWorker: supplied,
    suppliedCli,
    legacyWorkerSha256: sha256File(LEGACY_WORKER),
  };
  const checkpoint = (phase: string, extra: Record<string, unknown> = {}) => {
    sampleLoad();
    try {
      assertIdle(false);
    } catch (error) {
      noiseViolations.push(`${phase}: ${error instanceof Error ? error.message : String(error)}`);
    }
    if (!completedPhases.includes(phase)) completedPhases.push(phase);
    writeJsonAtomic(opts.out, {
      schema: 'brain-perf/1',
      complete: false,
      phase,
      generatedAt: new Date().toISOString(),
      invocation: invocationBase,
      corpus: corpusBase,
      binaries: binariesBase,
      requestedPhases,
      completedPhases,
      errors,
      ...extra,
    });
  };
  checkpoint('fixture');
  const loadSampler = setInterval(sampleLoad, 1_000);

  try {
    if (opts.newProtocol && selected('supplied-new')) {
      try {
        nativeCold = await buildNativeIndex(opts.worker!, binding, nativeIndex);
        residents.push(new NewProtocolResident('supplied-new', opts.worker!, binding, nativeIndex));
      } catch (error) {
        errors.push(`new protocol index: ${error instanceof Error ? error.message : String(error)}`);
      }
    }
    await warmAll(residents, corpus.labels[0].query);
    const measured = await measureResidents(residents, corpus.labels, opts.reps, binding.files);
    measurements.push(...measured.measurements);
    packetPairs = measured.packetPairs;
    readParity = measured.read;
    measuredPackets = measured.packets;
    measuredReadHashes = measured.readHashes;
    await reopen(residents, corpus.labels[0].query, measurements);
    checkpoint('residents', { warmed: measurements, packetPairs, readParity });
    if (process.platform === 'darwin' && opts.newProtocol && selected('supplied-new')) {
      peakMemory = measurePeakMemory(fixture, opts.worker!, nativeIndex, idByPath);
      checkpoint('memory', { peakMemory });
    }
    if (opts.reference === 'python-packet') {
      reference = await measureReference(binding, corpus.labels, binding.files);
      const mismatchedCases: number[] = [];
      let referencePairs = 0;
      let referenceEqual = 0;
      let referenceReadPairs = 0;
      let referenceReadEqual = 0;
      for (const measurement of measurements) {
        if (measurement.boundary !== 'packet') continue;
        const packets = measuredPackets.get(measurement.name);
        const hashes = measuredReadHashes.get(measurement.name);
        if (!packets || !hashes) continue;
        for (let i = 0; i < corpus.labels.length; i++) {
          referencePairs++;
          if (packets[i] === reference.packets[i]) referenceEqual++;
          else mismatchedCases.push(i);
        }
        assert(hashes.length === reference.readHashes.length, 'reference read parity: sample count mismatch');
        for (let i = 0; i < hashes.length; i++) {
          referenceReadPairs++;
          if (hashes[i] === reference.readHashes[i]) referenceReadEqual++;
        }
      }
      const evaluatedAtNative = measurements.some((row) => row.packetEvaluatedAt !== undefined);
      referenceParity = {
        packets: { pairs: referencePairs, equal: referenceEqual, mismatchedCases: [...new Set(mismatchedCases)] },
        read: { pairs: referenceReadPairs, equal: referenceReadEqual },
        evaluatedAt: { native: evaluatedAtNative, reference: false, comparable: false },
      };
      checkpoint('reference', {
        referenceOnly: {
          name: reference.name,
          qualityOnly: true,
          queries: reference.queries,
          quality: reference.quality,
          elapsedMs: reference.elapsedMs,
          queryLatency: reference.queryLatency,
          maxPacketBytes: reference.maxPacketBytes,
        },
        referenceParity,
      });
    }

    if (
      opts.concurrency > 0 &&
      packetName &&
      packetCommand &&
      measurements.some((row) => row.name === packetName) &&
      (!timedSelected('python-packet') || measurements.some((row) => row.name === 'python-packet'))
    ) {
      const primary = packetName === 'supplied-new'
        ? () => new NewProtocolResident('supplied-new', opts.worker!, binding, nativeIndex)
        : () => new PacketResident(packetName, packetCommand, binding);
      const factories: { name: string; make: () => Resident }[] = [{ name: packetName, make: primary }];
      if (timedSelected('python-packet')) {
        factories.push({
          name: 'python-packet',
          make: () => new PacketResident('python-packet', [PYTHON, '-B', LEGACY_WORKER, GITMARK], binding),
        });
      }
      concurrency = await measureConcurrency(factories, corpus.labels, opts.concurrency, measurements, opts.reps);
      checkpoint('concurrency', { concurrency });
    }

    const cliSpecs: CliSpec[] = [];
    if (selected('gitmark-python-cli')) {
      cliSpecs.push({ root: fixture.root, command: [PYTHON, '-B', GITMARK], name: 'gitmark-python-cli' });
    }
    if (selected('gitmark-rust-cli') && opts.cli) {
      const cliRoot = join(fixture.dir, 'cli-rust-root');
      copyCorpusForCli(fixture, cliRoot);
      cliSpecs.push({
        root: cliRoot, command: [opts.cli], name: 'gitmark-rust-cli', coldIndex: true, isolated: true,
      });
    }
    const cliMeasurements = await measureClis(fixture, idByPath, opts.cliReps, cliSpecs);
    cli = {
      baseline: cliMeasurements.find((row) => row.name === 'gitmark-python-cli'),
      supplied: cliMeasurements.find((row) => row.name === 'gitmark-rust-cli'),
    };
    if (process.platform === 'darwin') {
      peakMemory = [...(peakMemory ?? []), ...measureCliPeakMemory(fixture, cliSpecs, idByPath)];
    }
    checkpoint('cli', { cli: { baseline: cliReport(cli?.baseline), supplied: cliReport(cli?.supplied) } });
    if (opts.profile && (selected('gitmark-python-cli') || timedSelected('python-packet'))) {
      profile = await profileGitmark(fixture);
      checkpoint('profile', { profile });
    }
    if (
      opts.newProtocol &&
      selected('supplied-new') &&
      opts.worker &&
      measurements.some((row) => row.name === 'supplied-new')
    ) {
      try {
        runtime = await measureRuntime(fixture, opts.worker);
        if (runtime.error) errors.push(`runtime: ${runtime.error}`);
        checkpoint('runtime', { runtime });
      } catch (error) {
        errors.push(`runtime: ${error instanceof Error ? error.message : String(error)}`);
      }
    }
    if (opts.sample && process.platform === 'darwin') {
      const samples: Record<string, unknown> = {};
      if (selected('frozen-rust')) samples.frozen = await sampleFrozen(fixture, binding);
      if (
        selected('supplied-new') &&
        opts.worker &&
        measurements.some((row) => row.name === 'supplied-new')
      ) {
        samples.suppliedNew = await sampleCurrentNew(fixture, binding, opts.worker, nativeIndex);
      }
      if (Object.keys(samples).length) {
        sample = samples;
        checkpoint('sample', { sample });
      }
    }
    if (opts.incremental && (selected('frozen-rust') || selected('supplied-new'))) {
      incremental = await measureIncremental(
        fixture,
        idByPath,
        opts.newProtocol && selected('supplied-new') ? { worker: opts.worker!, indexPath: nativeIndex } : undefined,
        selected('frozen-rust'),
      );
      checkpoint('incremental', { incremental });
      if (typeof incremental === 'object' && incremental !== null && 'nativeProtocol' in incremental) {
        const native = incremental.nativeProtocol;
        if (typeof native === 'object' && native !== null && 'error' in native) {
          errors.push(`incremental native: ${String(native.error)}`);
        }
      }
    }
  } catch (error) {
    errors.push(error instanceof Error ? error.message : String(error));
  } finally {
    clearInterval(loadSampler);
    sampleLoad();
    for (const resident of residents) await resident.close().catch(() => {});
    if (!opts.keep) rmSync(fixture.dir, { recursive: true, force: true });
  }

  const parityFailure =
    packetPairs.pairs > 0 && packetPairs.equal !== packetPairs.pairs
      ? [`packet parity ${packetPairs.equal}/${packetPairs.pairs}`]
      : [];
  const readFailure =
    readParity.pairs > 0 && readParity.equal !== readParity.pairs
      ? [`read parity ${readParity.equal}/${readParity.pairs}`]
      : [];
  const unstableFailure = measurements
    .filter((row) => row.unstableIds > 0)
    .map((row) => `${row.name}: unstable ids ${row.unstableIds}`);
  const cliUnstableFailure = [
    ...(cli?.baseline?.unstableIds ? [`${cli.baseline.name}: unstable ids ${cli.baseline.unstableIds}`] : []),
    ...(cli?.supplied?.unstableIds ? [`${cli.supplied.name}: unstable ids ${cli.supplied.unstableIds}`] : []),
  ];
  const qualityTargets: { name: string; quality: Quality }[] = [
    ...measurements.map((row) => ({ name: row.name, quality: row.quality })),
    ...(cli?.baseline ? [{ name: cli.baseline.name, quality: cli.baseline.quality }] : []),
    ...(cli?.supplied ? [{ name: cli.supplied.name, quality: cli.supplied.quality }] : []),
    ...(reference ? [{ name: reference.name, quality: reference.quality }] : []),
  ];
  const qualityFailure = qualityTargets.flatMap(({ name, quality }) =>
    qualityFloor(quality).map((issue) => `${name}: ${issue}`),
  );
  const cliParity = cli?.baseline && cli?.supplied ? compareCliOrdered(cli.baseline.ordered, cli.supplied.ordered) : undefined;
  const cliParityFailure =
    cliParity && cliParity.equal !== cliParity.pairs
      ? [`cli parity ${cliParity.equal}/${cliParity.pairs} queries, ${cliParity.mismatchedIds} differing ids`]
      : [];
  const referencePacketFailure =
    referenceParity && referenceParity.packets.equal !== referenceParity.packets.pairs
      ? [`reference packet parity ${referenceParity.packets.equal}/${referenceParity.packets.pairs}`]
      : [];
  const referenceReadFailure =
    referenceParity && referenceParity.read.equal !== referenceParity.read.pairs
      ? [`reference read parity ${referenceParity.read.equal}/${referenceParity.read.pairs}`]
      : [];
  const allErrors = [
    ...errors,
    ...parityFailure,
    ...readFailure,
    ...unstableFailure,
    ...cliUnstableFailure,
    ...qualityFailure,
    ...cliParityFailure,
    ...referencePacketFailure,
    ...referenceReadFailure,
  ];
  const cliReported = { baseline: cliReport(cli?.baseline), supplied: cliReport(cli?.supplied) };
  const evaluatedAtNative = measurements.some((row) => row.packetEvaluatedAt !== undefined);
  const intentionalDifferences = [
    'approval/denial behavior is out of scope: every fixture document is indexed and comparable in both packet paths',
    ...(evaluatedAtNative
      ? ['native packet evaluatedAt is preserved; the frozen Python oracle has no evaluatedAt envelope field']
      : []),
  ];
  const missingPhases = requestedPhases.filter((phase) => !completedPhases.includes(phase));
  const complete = allErrors.length === 0 && missingPhases.length === 0;

  const result = {
    schema: 'brain-perf/1',
    methodology: 'warmed-per-query-concurrency/whole-run-noise/peak-rss/64k-updates',
    complete,
    phase: 'final',
    requestedPhases,
    completedPhases,
    missingPhases,
    generatedAt: new Date().toISOString(),
    invocation: {
      docs: opts.docs,
      reps: opts.reps,
      cliReps: opts.cliReps,
      concurrency: opts.concurrency,
      newProtocol: opts.newProtocol,
      variants: opts.variants ? [...opts.variants] : 'default',
      reference: opts.reference,
      incremental: opts.incremental,
      suppliedWorker: supplied ? supplied.sha256 : undefined,
      suppliedCli: suppliedCli ? suppliedCli.sha256 : undefined,
    },
    pinned: { ...PINNED, gitmarkSha256Actual: gitmarkSha, verified: gitmarkSha === PINNED.gitmarkSha256 },
    corpus: {
      documents: corpus.docs.length,
      questions: corpus.labels.length,
      positive: corpus.labels.filter((label) => label.expected.length).length,
      negative: corpus.labels.filter((label) => !label.expected.length).length,
      corpusSha256: fixture.corpusSha256,
      labelsSha256: fixture.labelsSha256,
      bytes: corpus.bytes,
      sections: corpus.sections,
      coldIndexMs: fixture.coldIndexMs,
      indexBytes: fixture.indexBytes,
    },
    binaries: {
      frozenRust: frozen,
      suppliedWorker: supplied,
      suppliedCli,
      legacyWorkerSha256: sha256File(LEGACY_WORKER),
    },
    host: {
      platform: process.platform,
      arch: process.arch,
      cpus: cpus().length,
      cpu: cpus()[0]?.model,
      loadavg: loadavg(),
      bun: process.versions.bun ? `bun ${process.versions.bun}` : undefined,
      node: process.versions.node,
      rustc: commandVersion('rustc', ['--version']),
      python: commandVersion(PYTHON, ['--version']),
    },
    noise: {
      loadAtStart,
      maxLoad,
      loadSamples,
      violations: noiseViolations,
      cpus: cpuCount,
      forcedNoisy: opts.forceNoisy,
      comparable: !opts.forceNoisy && maxLoad <= cpuCount && noiseViolations.length === 0,
    },
    protocol: {
      corpus: 'bench/scale/generator.ts; every indexed file is in the binding; approval changes excluded',
      packet: 'the native engine returns the complete packet; the frozen adapter is only an old-reference baseline; excerpts and 2048-byte budget are native work',
      resident: 'bench/gitmark/worker.py imports pinned gitmark.py; rows are SQLite ranking plus Python row serialization',
      packetPython: 'bench/baselines/kb_worker.py imports pinned gitmark.py and implements the old packet contract through the frozen adapter',
      cli: 'Python pinned gitmark.py or the supplied Rust CLI once per query; latency includes process startup, SQLite open, search and JSON output',
      concurrency: 'N independent worker processes, each running its assigned labels sequentially; workers run concurrently, so at most N requests are in flight',
      updates: 'GitMark CLI rebuilds the index; the frozen packet workers have no update command; the new engine index command is incremental',
      newProtocol:
        'direct JSONL: open(root,index) opens an existing persistent index, search returns results/bytes/omitted/generation, index is the refresh, read(path,revision), close',
      workerAssumption:
        'a legacy supplied worker is measured only through the frozen adapter; --new-protocol measures the direct native open/index/search/read/close protocol. Production kb.ts is a thin native RPC and does not format packets',
      cliAssumption: 'a supplied CLI must accept <cli> --root ROOT search QUERY -k 5 --json and print gitmark-compatible rows',
    },
    cliIsolation: {
      pythonIndex: 'fixture root .gitmark/index.db',
      rustIndex: 'isolated corpus copy .gitmark/index.db',
      shared: false,
    },
    scenarios: {
      cold: {
        indexMs: fixture.coldIndexMs,
        indexBytes: fixture.indexBytes,
        nativeIndex: nativeCold,
        cli: {
          python: cli?.baseline ? { indexMs: fixture.coldIndexMs, indexBytes: fixture.indexBytes } : undefined,
          rust: cli?.supplied ? { indexMs: cli.supplied.coldIndexMs, indexBytes: cli.supplied.indexBytes } : undefined,
        },
      },
      warmed: measurements,
      peakMemory,
      referenceOnly: reference
        ? {
            name: reference.name,
            qualityOnly: true,
            queries: reference.queries,
            quality: reference.quality,
            elapsedMs: reference.elapsedMs,
            queryLatency: reference.queryLatency,
            maxPacketBytes: reference.maxPacketBytes,
          }
        : undefined,
      cli: cliReported,
      concurrency,
      incremental,
      profile,
      sample,
      runtime,
    },
    qualityChecks: {
      packetPairs,
      readParity,
      referenceParity,
      cliParity,
      intentionalDifferences,
      packetComparability: 'selected packet variants share the same corpus, metadata and no-approval binding; results are compared field-for-field',
    },
    reportedBaseline: reportedBaseline(),
    errors: allErrors,
  };

  writeJsonAtomic(opts.out, result);
  const packetRow = measurements.find((row) => row.name === packetName);
  const pythonRow = measurements.find((row) => row.name === 'python-packet');
  const rowsRow = measurements.find((row) => row.name === 'gitmark-rows');
  const newRow = measurements.find((row) => row.name === 'supplied-new');
  const pair = (row: Measurement | CliMeasurement | undefined) =>
    row ? `${row.warm.p50.toFixed(2)}/${row.warm.p95.toFixed(2)} ms` : 'unavailable';
  console.log(
    `compare: ${corpus.docs.length} docs, ${corpus.labels.length} questions; ` +
      `packet ${pair(packetRow)}, python-packet ${pair(pythonRow)}, rows ${pair(rowsRow)}, ` +
      `new ${pair(newRow)}, cli ${pair(cli?.baseline)}, rust-cli ${pair(cli?.supplied)}; ` +
      `packet parity ${packetPairs.equal}/${packetPairs.pairs}, read parity ${readParity.equal}/${readParity.pairs}, ` +
      `cli parity ${cliParity?.equal ?? 0}/${cliParity?.pairs ?? 0}`,
  );
  if (!complete) {
    if (allErrors.length) console.error(`compare: ${allErrors.length} issue(s): ${allErrors.join('; ')}`);
    if (missingPhases.length) console.error(`compare: incomplete phases: ${missingPhases.join(', ')}`);
    process.exitCode = 1;
  }
}

async function measureConcurrency(
  factories: { name: string; make: () => Resident }[],
  labels: GeneratedCorpus['labels'],
  count: number,
  measurements: Measurement[],
  reps: number,
): Promise<unknown[]> {
  const rows: unknown[] = [];
  for (const factory of factories) {
    const workers: Resident[] = [];
    try {
      for (let i = 0; i < count; i++) {
        const worker = factory.make();
        await worker.open();
        workers.push(worker);
      }
      const outs: SearchOut[] = new Array(labels.length);
      const samples: number[] = [];
      let unstableIds = 0;
      await Promise.all(
        workers.map(async (worker, index) => {
          for (let i = index; i < labels.length; i += workers.length) {
            const warm = await worker.search(labels[i].query);
            outs[i] = warm;
            for (let rep = 0; rep < reps; rep++) {
              const out = await worker.search(labels[i].query);
              samples.push(out.ms);
              if (JSON.stringify(out.ids) !== JSON.stringify(warm.ids)) unstableIds++;
            }
          }
        }),
      );
      assert(samples.length === labels.length * reps, 'concurrency: measured sample count mismatch');
      assert(unstableIds === 0, 'concurrency: repeated result IDs changed');
      const stats = summarize(samples);
      const single = measurements.find((row) => row.name === factory.name);
      assert(single, `concurrency: missing single-run row for ${factory.name}`);
      const rss = workers.map((worker) => worker.memoryBytes());
      rows.push({
        name: factory.name,
        workers: count,
        warmupPerQuery: 1,
        measuredRepeatsPerQuery: reps,
        unstableIds,
        residentBytesAfterQueries: rss,
        totalResidentBytesAfterQueries: rss.every((bytes) => bytes !== undefined)
          ? rss.reduce<number>((total, bytes) => total + bytes!, 0) : undefined,
        ...stats,
        quality: scoreQuality(labels, outs.map((out) => out.ids)),
        p50OverSingleP50: stats.p50 / single.warm.p50,
        p95OverSingleP95: stats.p95 / single.warm.p95,
      });
    } finally {
      for (const worker of workers) await worker.close().catch(() => {});
    }
  }
  return rows;
}

if (import.meta.main) {
  main().catch((error) => {
    console.error(error instanceof Error ? error.message : String(error));
    process.exitCode = 1;
  });
}
