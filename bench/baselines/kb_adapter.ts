import { spawn, type ChildProcess } from 'node:child_process';
import { mkdtempSync, rmdirSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { basename, isAbsolute, join, resolve, sep } from 'node:path';
import { createInterface } from 'node:readline';
import { fileURLToPath } from 'node:url';
import type { Binding as ContractBinding, Kb, Source } from '../../contracts';

// Frozen adapter for the pre-native packet path. The optional file map keeps the legacy
// Python worker and the old receipt checks usable after production Binding dropped it.
export type Binding = ContractBinding & {files?: Record<string, string>};

const LIMIT = 5;
const BUDGET = 2048;
const MAX_QUERY = 2048;
const OPEN_TIMEOUT_MS = 30_000;
const SEARCH_TIMEOUT_MS = 60_000;
const READ_TIMEOUT_MS = 10_000;
const CLOSE_GRACE_MS = 2_000;
const WORKER = fileURLToPath(new URL('../../native/target/release/brain-kb-worker', import.meta.url));

export type KbHit = {
  id: string; // approved relative Markdown path
  revision: string; // SHA-256 of the exact authorized file bytes
  heading: string; // native section heading; empty before the first heading
  line: number; // 1-based native section start line in the full file, frontmatter included
  offset: number; // UTF-16 index into read().text where body begins
  trust: string; // GitMark trust tier from frontmatter `verified`: human, machine or unverified
  status: string; // always active
  stale: boolean; // frontmatter `stale_after` elapsed per GitMark; metadata, not revocation
  excerpt: boolean; // true when body is a partial source slice, false when it is the whole file
  requiresRead: boolean; // a nearby warning could not fit with the match; read the full revision first
  body: string; // exact source slice: read().text.slice(offset, offset + body.length)
};
export type SearchPacket = {
  results: KbHit[];
  bytes: number;
  omitted: number;
  generation: string;
};

type Row = {
  id: string;
  revision: string;
  heading: string;
  line: number;
  trust: string;
  status: string;
  stale: boolean;
  snippet: string;
  text: string;
};
type Reply = {
  id: number;
  ok: true;
  temp?: string;
  generation?: string;
  rows?: unknown;
  source?: unknown;
};

const unavailable = () => new Error('Second Brain KB: unavailable');
const byteSize = (value: unknown) => Buffer.byteLength(JSON.stringify(value));
const isObject = (value: unknown): value is Record<string, unknown> =>
  typeof value === 'object' && value !== null && !Array.isArray(value);

function lineStart(text: string, line: number): number {
  let at = 0;
  for (let n = 1; n < line; n++) {
    const next = text.indexOf('\n', at);
    if (next < 0) return text.length;
    at = next + 1;
  }
  return at;
}

// Fallback locator used only when GitMark's native snippet cannot be mapped to source.
function matchStart(row: Row, query: string): number {
  const { text } = row;
  const start = lineStart(text, row.line);
  const terms = [...new Set(query.toLowerCase().match(/[\p{L}\p{N}_-]{2,}/gu) ?? [])].sort(
    (a, b) => b.length - a.length,
  );
  let best = 0;
  let bestAt = start;
  let at = start;
  while (at < text.length) {
    const nl = text.indexOf('\n', at);
    const end = nl < 0 ? text.length : nl;
    const line = text.slice(at, end).toLowerCase();
    if (at > start && /^#{1,6}\s/.test(line)) break;
    let score = 0;
    let first = -1;
    for (const term of terms) {
      const found = line.indexOf(term);
      if (found >= 0) {
        score += term.length;
        first = first < 0 ? found : Math.min(first, found);
      }
    }
    if (score > best) {
      best = score;
      bestAt = at + first;
    }
    at = end + 1;
  }
  if (best > 0) return bestAt;
  const heading = row.heading.trim().toLowerCase();
  if (heading) {
    const found = text.toLowerCase().indexOf(heading, start);
    if (found >= 0) return found;
  }
  return start;
}

function lineAt(text: string, index: number): number {
  const newline = text.lastIndexOf('\n', Math.max(0, index) - 1);
  return newline < 0 ? 0 : newline + 1;
}

const WARNING_RE =
  /\b(?:do\s+not|don[’']?t|never)\b|(?<![А-Яа-яЁё])не(?:\s|льзя)/gi;

function hasWarning(text: string, start: number, end: number): boolean {
  WARNING_RE.lastIndex = Math.max(0, start);
  const found = WARNING_RE.exec(text);
  return found !== null && found.index < end;
}

function jsonByteCost(text: string, start: number, end: number, limit: number): number {
  let total = 0;
  let at = start;
  while (at < end) {
    const char = String.fromCodePoint(text.codePointAt(at)!);
    total += Buffer.byteLength(JSON.stringify(char)) - 2;
    if (total > limit) return total;
    at += char.length;
  }
  return total;
}

function retreatByJsonBytes(text: string, anchor: number, budget: number, floor: number): number {
  let at = anchor;
  let total = 0;
  while (at > floor) {
    let width = 1;
    if (
      at >= 2 &&
      (text.charCodeAt(at - 1) & 0xfc00) === 0xdc00 &&
      (text.charCodeAt(at - 2) & 0xfc00) === 0xd800
    ) {
      width = 2;
    }
    const char = text.slice(at - width, at);
    const cost = Buffer.byteLength(JSON.stringify(char)) - 2;
    if (total + cost > budget) break;
    total += cost;
    at -= width;
  }
  return at;
}

function snippetExec(row: Row, fragment: string, from: number): RegExpExecArray | null {
  const pattern = fragment
    .split(/\s+/)
    .map((word) => word.replace(/[.*+?^${}()|[\]\\]/g, '\\$&'))
    .join('\\s+');
  if (!pattern) return null;
  const found = new RegExp(pattern, 'gi');
  found.lastIndex = from;
  return found.exec(row.text);
}

// Prefer SQLite's highlighted term inside its native snippet; the snippet itself can exceed budget.
function nativeMatchStart(row: Row): number {
  const section = lineStart(row.text, row.line);
  for (const fragment of row.snippet.split('…')) {
    const highlighted = /\u00bb([\s\S]*?)\u00ab/.exec(fragment);
    if (!highlighted || !highlighted[1].trim()) continue;
    const plain = fragment.replace(/[»«]/g, '').trim();
    const whole = plain ? snippetExec(row, plain, section) : null;
    if (whole) {
      const local = snippetExec(row, highlighted[1].trim(), whole.index);
      if (local && local.index < whole.index + whole[0].length) return local.index;
    }
    const fallback = snippetExec(row, highlighted[1].trim(), section);
    if (fallback) return fallback.index;
  }
  return -1;
}

type Window = { start: number; anchor: number; requiresRead: boolean };

function excerptWindow(row: Row, query: string, bodyBytes: number): Window {
  const text = row.text;
  const section = lineStart(text, row.line);
  const native = nativeMatchStart(row);
  const anchor = Math.min(
    Math.max(native >= 0 ? native : matchStart(row, query), section),
    text.length,
  );
  const line = Math.max(section, lineAt(text, anchor));
  let preferred = line;
  let warning = hasWarning(text, line, anchor);
  if (line > section) {
    const previousStart = lineAt(text, line - 1);
    const previousEnd = line - 1;
    const previousTail = text.slice(Math.max(previousStart, previousEnd - 400), previousEnd).trim();
    const previousHead = text
      .slice(previousStart, Math.min(previousStart + 40, previousEnd))
      .trim()
      .replace(/^[-*+]\s+|^\d+[.)]\s+|^>\s*/, '');
    const continuesSentence =
      previousTail.length > 0 &&
      !/[.!?:;]\s*$/.test(previousTail) &&
      !/^#{1,6}\s/.test(previousHead) &&
      !/^[-*+]\s+|^\d+[.)]\s+/.test(previousHead);
    const previousWarning = hasWarning(text, previousStart, previousEnd);
    if (previousWarning || continuesSentence) preferred = previousStart;
    warning ||= previousWarning;
  }
  const reserveAfter = Math.min(160, Math.floor(bodyBytes / 2));
  const maxPrefix = Math.max(0, bodyBytes - reserveAfter);
  if (jsonByteCost(text, preferred, anchor, maxPrefix) <= maxPrefix) {
    return { start: preferred, anchor, requiresRead: false };
  }
  let start = retreatByJsonBytes(text, anchor, maxPrefix, section);
  if (start > section && start < anchor) {
    const space = text.indexOf(' ', start);
    if (space >= 0 && space < anchor) start = space + 1;
  }
  return { start: Math.max(section, Math.min(start, anchor)), anchor, requiresRead: warning };
}

function excerpt(row: Row, query: string, budget: number): KbHit | undefined {
  const item: KbHit = {
    id: row.id,
    revision: row.revision,
    heading: row.heading,
    line: row.line,
    offset: row.text.length,
    trust: row.trust,
    status: row.status,
    stale: row.stale,
    excerpt: true,
    requiresRead: false,
    body: '',
  };
  // Reserve the widest offset so later setting the real offset cannot exceed the budget.
  let left = budget - byteSize(item);
  if (left <= 0) return undefined;
  const window = excerptWindow(row, query, left);
  let start = window.start;
  if (start > 0 && start < row.text.length && (row.text.charCodeAt(start) & 0xfc00) === 0xdc00) {
    start--;
  }
  const buildEnd = (from: number): number => {
    let end = from;
    let remaining = left;
    while (end < row.text.length) {
      const char = String.fromCodePoint(row.text.codePointAt(end)!);
      const cost = Buffer.byteLength(JSON.stringify(char)) - 2;
      if (cost > remaining) break;
      remaining -= cost;
      end += char.length;
    }
    return end;
  };
  let requiresRead = window.requiresRead;
  let end = buildEnd(start);
  // A window that stops before the native match is useless; move to the match or omit the hit.
  if (end <= window.anchor && start < window.anchor) {
    start = window.anchor;
    requiresRead = true;
    end = buildEnd(start);
  }
  if (end <= window.anchor) return undefined;
  item.offset = start;
  item.requiresRead = requiresRead;
  item.body = row.text.slice(start, end);
  return byteSize(item) <= budget ? item : undefined;
}

function fullHit(row: Row): KbHit {
  return {
    id: row.id,
    revision: row.revision,
    heading: row.heading,
    line: row.line,
    offset: 0,
    trust: row.trust,
    status: row.status,
    stale: row.stale,
    excerpt: false,
    requiresRead: false,
    body: row.text,
  };
}

function packet(rows: Row[], query: string, generation: string): SearchPacket {
  const trials = rows.map((row) => {
    const full = fullHit(row);
    // A full document already over budget cannot fit in any per-hit share; skip its serialization.
    const size = Buffer.byteLength(row.text) > BUDGET ? BUDGET + 1 : byteSize(full);
    return { row, full, size };
  });
  // Short hits are delivered whole; the rest share the remaining budget.
  let available = BUDGET;
  let large = trials.length;
  for (const size of trials.map((trial) => trial.size).sort((a, b) => a - b)) {
    if (large === 0) break;
    if (size > Math.floor(available / large)) break;
    available -= size;
    large--;
  }
  const share = large ? Math.floor(available / large) : BUDGET;
  const results: KbHit[] = [];
  let bytes = 0;
  for (const trial of trials) {
    const item = trial.size <= share ? trial.full : excerpt(trial.row, query, share);
    if (!item) continue;
    results.push(item);
    bytes += byteSize(item);
  }
  if (bytes > BUDGET) throw unavailable();
  return { results, bytes, omitted: rows.length - results.length, generation };
}

function parseRows(value: unknown): Row[] {
  if (!Array.isArray(value) || value.length > LIMIT) throw unavailable();
  const seen = new Set<string>();
  return value.map((raw) => {
    if (!isObject(raw)) throw unavailable();
    const { id, revision, heading, line, trust, status, stale, snippet, text } = raw;
    if (
      typeof id !== 'string' ||
      typeof revision !== 'string' ||
      !/^[a-f0-9]{64}$/.test(revision) ||
      typeof heading !== 'string' ||
      typeof line !== 'number' ||
      !Number.isInteger(line) ||
      line < 1 ||
      typeof trust !== 'string' ||
      typeof status !== 'string' ||
      status !== 'active' ||
      typeof stale !== 'boolean' ||
      typeof snippet !== 'string' ||
      typeof text !== 'string' ||
      seen.has(id)
    ) {
      throw unavailable();
    }
    seen.add(id);
    return { id, revision, heading, line, trust, status: 'active', stale, snippet, text };
  });
}

function parseSource(value: unknown): Source | undefined {
  if (!isObject(value)) return undefined;
  const { id, revision, text } = value;
  if (
    typeof id !== 'string' ||
    typeof revision !== 'string' ||
    !/^[a-f0-9]{64}$/.test(revision) ||
    typeof text !== 'string'
  ) {
    return undefined;
  }
  return { id, revision, text };
}

function waitExit(child: ChildProcess, ms: number): Promise<void> {
  if (child.exitCode !== null) return Promise.resolve();
  const { promise, resolve: done } = Promise.withResolvers<void>();
  let timer: ReturnType<typeof setTimeout>;
  const onExit = () => {
    clearTimeout(timer);
    done();
  };
  timer = setTimeout(() => {
    child.off('exit', onExit);
    done();
  }, ms);
  child.once('exit', onExit);
  return promise;
}

function removeProjection(temp: string | undefined, parent: string): void {
  if (!temp || !isAbsolute(temp) || !basename(temp).startsWith('brain-kb-')) return;
  const path = resolve(temp);
  if (parent && path.startsWith(parent + sep)) rmdirSync(path); // Rust never stores corpus files here.
}

class Rpc {
  private child: ChildProcess | null = null;
  private pending = new Map<
    number,
    { resolve: (reply: Reply) => void; reject: (error: Error) => void; timer: ReturnType<typeof setTimeout> }
  >();
  private next = 1;
  private dead: Error | null = null;
  private closing = false;
  private temp: string | undefined;
  private tempRoot = '';

  async start(binding: Binding, temp: string, command: readonly [string, ...string[]]): Promise<{ temp?: string; generation: string }> {
    this.temp = temp;
    this.tempRoot = resolve(tmpdir());
    const child = spawn(command[0], command.slice(1), {
      env: command[0] === WORKER ? {} : process.env,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.child = child;
    const { stdin, stdout, stderr } = child;
    if (!stdin || !stdout || !stderr) throw unavailable();
    stderr.on('data', () => {}); // Never surface raw child output.
    stdin.on('error', () => this.die());
    child.on('error', () => this.die());
    child.on('exit', () => {
      if (!this.closing) this.die();
    });
    const lines = createInterface({ input: stdout });
    lines.on('close', () => {
      if (!this.closing) this.die();
    });
    lines.on('line', (line) => {
      if (!line.trim()) return;
      let parsed: unknown;
      try {
        parsed = JSON.parse(line);
      } catch {
        this.die();
        return;
      }
      if (!isObject(parsed) || typeof parsed.id !== 'number' || !Number.isInteger(parsed.id)) {
        this.die();
        return;
      }
      const entry = this.pending.get(parsed.id);
      if (!entry) return; // late reply after a timeout
      this.pending.delete(parsed.id);
      clearTimeout(entry.timer);
      if (parsed.ok !== true) {
        entry.reject(unavailable());
        return;
      }
      entry.resolve({
        id: parsed.id,
        ok: true,
        temp: typeof parsed.temp === 'string' ? parsed.temp : undefined,
        generation: typeof parsed.generation === 'string' ? parsed.generation : undefined,
        rows: parsed.rows,
        source: parsed.source,
      });
    });
    const opened = await this.request(
      { cmd: 'open', root: binding.kbRoot, files: binding.files ?? {}, temp },
      OPEN_TIMEOUT_MS,
    );
    if (
      typeof opened.generation !== 'string' ||
      !/^[a-f0-9]{64}$/.test(opened.generation) ||
      (opened.temp !== undefined && opened.temp !== temp)
    ) {
      throw unavailable();
    }
    return { temp, generation: opened.generation };
  }

  request(message: Record<string, unknown>, timeoutMs: number): Promise<Reply> {
    if (this.dead) return Promise.reject(this.dead);
    const child = this.child;
    if (!child || !child.stdin) return Promise.reject(unavailable());
    const id = this.next++;
    const { promise, resolve: resolveReply, reject: rejectReply } = Promise.withResolvers<Reply>();
    const timer = setTimeout(() => {
      this.pending.delete(id);
      const error = unavailable();
      this.die();
      rejectReply(error);
    }, timeoutMs);
    this.pending.set(id, { resolve: resolveReply, reject: rejectReply, timer });
    try {
      child.stdin.write(JSON.stringify({ ...message, id }) + '\n');
    } catch {
      this.pending.delete(id);
      clearTimeout(timer);
      rejectReply(unavailable());
    }
    return promise;
  }

  private die(): void {
    if (this.dead || this.closing) return;
    const error = unavailable();
    this.dead = error;
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(error);
    }
    this.pending.clear();
    this.child?.kill('SIGKILL');
    try {
      removeProjection(this.temp, this.tempRoot);
    } catch {
      // Projection cleanup is best-effort after a hard failure.
    }
    this.temp = undefined;
  }

  async close(temp: string | undefined): Promise<void> {
    this.closing = true;
    const child = this.child;
    if (child && child.exitCode === null) {
      try {
        child.stdin?.write(JSON.stringify({ id: this.next++, cmd: 'close' }) + '\n');
        child.stdin?.end();
      } catch {
        // The child may already be gone.
      }
      await waitExit(child, CLOSE_GRACE_MS);
      if (child.exitCode === null) {
        child.kill('SIGTERM');
        await waitExit(child, 1_000);
      }
      if (child.exitCode === null) {
        child.kill('SIGKILL');
        await waitExit(child, 1_000);
      }
    }
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(unavailable());
    }
    this.pending.clear();
    try {
      removeProjection(this.temp ?? temp, this.tempRoot || resolve(tmpdir()));
    } catch {
      // Cleanup failure must not expose a path or mask the closed state.
    }
    this.temp = undefined;
  }
}

// The optional command is for offline differential tests. The OMP entry point never accepts it from policy or tools.
export async function openKb(binding: Binding, command: readonly [string, ...string[]] = [WORKER]): Promise<Kb> {
  if (
    !binding ||
    typeof binding.kbRoot !== 'string' ||
    !isObject(binding.files ?? {})
  ) {
    throw unavailable();
  }
  const rpc = new Rpc();
  let temp: string | undefined;
  let generation = '';
  try {
    temp = mkdtempSync(join(tmpdir(), 'brain-kb-'));
    const opened = await rpc.start(binding, temp, command);
    generation = opened.generation;
  } catch {
    try {
      await rpc.close(temp);
    } catch {
      // Keep the binding failure opaque even if child cleanup is interrupted.
    }
    throw unavailable();
  }
  let closed = false;
  return {
    async search(query: string) {
      if (closed) throw unavailable();
      if (typeof query !== 'string' || !query.trim() || query.length > MAX_QUERY) throw unavailable();
      const reply = await rpc.request({ cmd: 'search', query, limit: LIMIT }, SEARCH_TIMEOUT_MS);
      return packet(parseRows(reply.rows), query, generation);
    },
    async read(id: string, revision: string) {
      if (closed) throw unavailable();
      if (typeof id !== 'string' || typeof revision !== 'string') throw unavailable();
      const reply = await rpc.request({ cmd: 'read', path: id, revision }, READ_TIMEOUT_MS);
      const source = parseSource(reply.source);
      if (!source || source.id !== id || source.revision !== revision) throw unavailable();
      return source;
    },
    async close() {
      if (closed) return;
      closed = true;
      await rpc.close(temp);
    },
  };
}
