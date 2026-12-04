// Pure helpers shared by the fast comparison runner and its focused tests.
// Nothing here starts processes or touches a benchmark corpus.
import { createHash } from 'node:crypto';

export type Stats = { n: number; min: number; p50: number; p95: number; p99?: number; max: number; mean: number };
export type Quality = {
  positives: number;
  negatives: number;
  complete: number;
  hits: number;
  expected: number;
  refusals: number;
  falsePositives: number;
};

export function assert(condition: unknown, message: string): asserts condition {
  if (!condition) throw new Error(message);
}

export function sha256(value: string | Uint8Array): string {
  return createHash('sha256').update(value).digest('hex');
}

export function canonicalSha(value: unknown): string {
  return sha256(JSON.stringify(value));
}

// Nearest-rank percentile, the same convention as bench/matrix/report.py.
export function percentile(values: readonly number[], p: number): number {
  assert(values.length > 0, 'percentile: no samples');
  assert(p > 0 && p <= 1, 'percentile: p must be in (0, 1]');
  const sorted = [...values].sort((a, b) => a - b);
  return sorted[Math.max(0, Math.ceil(sorted.length * p) - 1)];
}

export function summarize(values: readonly number[]): Stats {
  assert(values.length > 0, 'summarize: no samples');
  assert(values.every((value) => Number.isFinite(value) && value >= 0), 'summarize: invalid sample');
  let min = Infinity;
  let max = -Infinity;
  let total = 0;
  for (const value of values) {
    if (value < min) min = value;
    if (value > max) max = value;
    total += value;
  }
  const stats: Stats = {
    n: values.length,
    min,
    p50: percentile(values, 0.5),
    p95: percentile(values, 0.95),
    max,
    mean: total / values.length,
  };
  // A nearest-rank p99 from a tiny focused sample is noise, not a percentile.
  if (values.length >= 100) stats.p99 = percentile(values, 0.99);
  return stats;
}

// Alternate variant order per case and repeat so drift cannot favour one implementation.
export function interleavedOrder<T>(items: readonly T[], caseIndex: number, rep: number): T[] {
  const copy = [...items];
  return (caseIndex + rep) % 2 === 0 ? copy : copy.reverse();
}

// gitmark-compatible CLI/resident rows: collapse chunks to distinct files, preserving order.
export function topIds(
  rows: unknown,
  idByPath: ReadonlyMap<string, string>,
  limit = 5,
): string[] {
  assert(Array.isArray(rows), 'rows: not an array');
  const seen = new Set<string>();
  const ids: string[] = [];
  for (const row of rows) {
    assert(typeof row === 'object' && row !== null && !Array.isArray(row), 'rows: malformed row');
    assert('path' in row, 'rows: missing path');
    const path = row.path;
    assert(typeof path === 'string', 'rows: missing path');
    const id = idByPath.get(path);
    assert(id !== undefined, `rows: unknown document path`);
    if (seen.has(id)) continue;
    seen.add(id);
    ids.push(id);
    if (ids.length >= limit) break;
  }
  return ids;
}

// Validate the shared packet contract before counting quality.
export function verifyPacket(
  packet: { results: readonly { id: string; revision: string; status: string; body: string }[]; bytes: number },
  files: Readonly<Record<string, string>>,
  budget = 2048,
): { ids: string[]; bytes: number } {
  assert(Array.isArray(packet.results), 'packet: results is not an array');
  assert(packet.results.length <= 5, 'packet: more than five hits');
  const seen = new Set<string>();
  let bytes = 0;
  const ids: string[] = [];
  for (const hit of packet.results) {
    assert(typeof hit.id === 'string' && typeof hit.body === 'string', 'packet: malformed hit');
    assert(!seen.has(hit.id), 'packet: duplicate hit');
    assert(files[hit.id] === hit.revision, 'packet: revision mismatch');
    assert(typeof hit.status === 'string', 'packet: malformed status');
    seen.add(hit.id);
    ids.push(hit.id);
    bytes += Buffer.byteLength(JSON.stringify(hit));
  }
  assert(packet.bytes === bytes, 'packet: byte count mismatch');
  assert(packet.bytes <= budget, 'packet: over budget');
  return { ids, bytes };
}

export function qualityFloor(quality: Quality): string[] {
  const issues: string[] = [];
  if (quality.complete !== quality.positives) issues.push(`complete ${quality.complete}/${quality.positives}`);
  if (quality.hits !== quality.expected) issues.push(`hits ${quality.hits}/${quality.expected}`);
  if (quality.refusals !== quality.negatives) issues.push(`refusals ${quality.refusals}/${quality.negatives}`);
  if (quality.falsePositives !== 0) issues.push(`false positives ${quality.falsePositives}`);
  return issues;
}

export type OrderedComparison = { pairs: number; equal: number; mismatchedQueries: number; mismatchedIds: number };

// Aggregate-only comparison for two ordered result sets; never records query text.
export function compareCliOrdered(left: readonly (readonly string[])[], right: readonly (readonly string[])[]): OrderedComparison {
  assert(left.length === right.length, 'ordered comparison: case count mismatch');
  let equal = 0;
  let mismatchedIds = 0;
  for (let i = 0; i < left.length; i++) {
    if (JSON.stringify(left[i]) === JSON.stringify(right[i])) {
      equal++;
      continue;
    }
    const leftSet = new Set(left[i]);
    const rightSet = new Set(right[i]);
    for (const id of leftSet) if (!rightSet.has(id)) mismatchedIds++;
    for (const id of rightSet) if (!leftSet.has(id)) mismatchedIds++;
  }
  return {
    pairs: left.length,
    equal,
    mismatchedQueries: left.length - equal,
    mismatchedIds,
  };
}

export function scoreQuality(
  labels: readonly { expected: readonly string[] }[],
  results: readonly (readonly string[])[],
): Quality {
  assert(labels.length === results.length, 'quality: label/result count mismatch');
  const quality: Quality = {
    positives: 0,
    negatives: 0,
    complete: 0,
    hits: 0,
    expected: 0,
    refusals: 0,
    falsePositives: 0,
  };
  for (let i = 0; i < labels.length; i++) {
    const expected = labels[i].expected;
    const ids = results[i];
    assert(new Set(ids).size === ids.length, 'quality: duplicate id');
    if (expected.length) {
      quality.positives++;
      const found = expected.filter((id) => ids.includes(id)).length;
      quality.hits += found;
      quality.expected += expected.length;
      if (found === expected.length) quality.complete++;
    } else {
      quality.negatives++;
      if (ids.length === 0) quality.refusals++;
      else quality.falsePositives += ids.length;
    }
  }
  return quality;
}
