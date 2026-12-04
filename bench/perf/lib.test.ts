import { describe, expect, test } from 'bun:test';
import {
  canonicalSha,
  interleavedOrder,
  percentile,
  compareCliOrdered,
  qualityFloor,
  scoreQuality,
  summarize,
  topIds,
  verifyPacket,
} from './lib';

describe('benchmark statistics', () => {
  test('nearest-rank percentiles use the published convention', () => {
    expect(percentile([4, 1, 3, 2], 0.5)).toBe(2);
    expect(percentile([4, 1, 3, 2], 0.95)).toBe(4);
    expect(percentile([7], 0.95)).toBe(7);
    const stats = summarize([10, 20, 30, 40]);
    expect(stats).toEqual({ n: 4, min: 10, p50: 20, p95: 40, max: 40, mean: 25 });
  });

  test('keeps p99 only when the sample is large enough', () => {
    expect(summarize([1, 2, 3]).p99).toBeUndefined();
    expect(summarize(Array.from({ length: 100 }, (_, index) => index + 1)).p99).toBe(99);
  });

  test('variant order alternates without mutating the input', () => {
    const variants = ['old', 'new'];
    expect(interleavedOrder(variants, 0, 0)).toEqual(['old', 'new']);
    expect(interleavedOrder(variants, 0, 1)).toEqual(['new', 'old']);
    expect(interleavedOrder(variants, 1, 0)).toEqual(['new', 'old']);
    expect(variants).toEqual(['old', 'new']);
  });
});

describe('result parsing', () => {
  test('collapses repeated paths, keeps order and caps at five', () => {
    const ids = new Map([
      ['a.md', 'a'],
      ['b.md', 'b'],
      ['c.md', 'c'],
    ]);
    const rows = [
      { path: 'b.md' },
      { path: 'b.md' },
      { path: 'a.md' },
      { path: 'c.md' },
      { path: 'c.md' },
    ];
    expect(topIds(rows, ids)).toEqual(['b', 'a', 'c']);
    expect(topIds(rows, ids, 2)).toEqual(['b', 'a']);
    expect(() => topIds([{ path: 'unknown.md' }], ids)).toThrow('unknown document path');
    expect(() => topIds({ path: 'a.md' }, ids)).toThrow('not an array');
  });
});

describe('quality accounting', () => {
  test('counts complete positives, expected hits and empty negatives separately', () => {
    const labels = [{ expected: ['a', 'b'] }, { expected: ['c'] }, { expected: [] }, { expected: [] }];
    const results = [['a', 'b'], ['a'], [], ['x']];
    expect(scoreQuality(labels, results)).toEqual({
      positives: 2,
      negatives: 2,
      complete: 1,
      hits: 2,
      expected: 3,
      refusals: 1,
      falsePositives: 1,
    });
  });

  test('rejects duplicate ids instead of double counting', () => {
    expect(() => scoreQuality([{ expected: ['a'] }], [['a', 'a']])).toThrow('duplicate id');
  });

  test('fails the expected label floor for missing targets and refusal regressions', () => {
    const labels = [{ expected: ['a', 'b'] }, { expected: [] }];
    const quality = scoreQuality(labels, [['a'], ['x']]);
    expect(qualityFloor(quality)).toEqual(['complete 0/1', 'hits 1/2', 'refusals 0/1', 'false positives 1']);
  });

  test('CLI parity reports ids and query counts without query text', () => {
    expect(compareCliOrdered([['a', 'b'], ['c']], [['a', 'b'], ['c']])).toEqual({
      pairs: 2,
      equal: 2,
      mismatchedQueries: 0,
      mismatchedIds: 0,
    });
    expect(compareCliOrdered([['a', 'b'], ['c']], [['b'], ['c', 'd']])).toEqual({
      pairs: 2,
      equal: 0,
      mismatchedQueries: 2,
      mismatchedIds: 2,
    });
  });
});

describe('packet contract', () => {
  const hit = { id: 'a.md', revision: 'a'.repeat(64), status: 'active', body: 'text' };
  const files = { 'a.md': 'a'.repeat(64) };
  const bytes = Buffer.byteLength(JSON.stringify(hit));

  test('accepts a budget-compliant packet', () => {
    expect(verifyPacket({ results: [hit], bytes }, files)).toEqual({ ids: ['a.md'], bytes });
  });

  test('rejects stale revisions, wrong byte counts and over-budget packets', () => {
    expect(() => verifyPacket({ results: [hit], bytes }, { 'a.md': 'b'.repeat(64) })).toThrow('revision mismatch');
    expect(() => verifyPacket({ results: [hit], bytes: bytes + 1 }, files)).toThrow('byte count mismatch');
    const big = { ...hit, body: 'x'.repeat(2100) };
    const bigBytes = Buffer.byteLength(JSON.stringify(big));
    expect(() => verifyPacket({ results: [big], bytes: bigBytes }, files)).toThrow('over budget');
  });

  test('rejects duplicate ids', () => {
    const size = bytes * 2;
    expect(() => verifyPacket({ results: [hit, { ...hit }], bytes: size }, files)).toThrow('duplicate hit');
  });
});

test('corpus hashes are deterministic and order-sensitive', () => {
  const rows = [
    ['a.md', '1'],
    ['b.md', '2'],
  ];
  expect(canonicalSha(rows)).toBe(canonicalSha([...rows]));
  expect(canonicalSha(rows)).not.toBe(canonicalSha([...rows].reverse()));
});
