import { expect, test } from 'bun:test';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import { copyCorpusForCli, parseNewPacket, residentSpecs, runtimeRefreshFields } from './compare';

test('a supplied new protocol never receives the legacy supplied variant', () => {
  const names = residentSpecs({ newProtocol: true, supplied: true }).map((spec) => spec.name);
  expect(names).toContain('supplied-new');
  expect(names).not.toContain('supplied-rust');
  const legacy = residentSpecs({ newProtocol: false, supplied: true }).map((spec) => spec.name);
  expect(legacy).toContain('supplied-rust');
  expect(legacy).not.toContain('supplied-new');
  expect(residentSpecs({ newProtocol: false, supplied: false }).map((spec) => spec.name)).not.toContain(
    'supplied-rust',
  );
});

test('native evaluatedAt survives packet parsing and must be numeric', () => {
  const revision = 'a'.repeat(64);
  const hit = {
    id: 'note.md', revision, heading: '', line: 1, offset: 0, trust: 'unverified',
    status: 'active', stale: false, excerpt: false, requiresRead: false, body: 'text',
  };
  const bytes = Buffer.byteLength(JSON.stringify(hit));
  const packet = parseNewPacket({results: [hit], bytes, omitted: 0, generation: 'b'.repeat(64), evaluatedAt: 123.5}, {
    'note.md': revision,
  });
  expect(packet.evaluatedAt).toBe(123.5);
  expect(() => parseNewPacket({results: [hit], bytes, omitted: 0, generation: 'b'.repeat(64), evaluatedAt: 'late'}, {
    'note.md': revision,
  })).toThrow('evaluatedAt');
});

test('runtime refresh fields are read without inventing watcher state', () => {
  expect(runtimeRefreshFields({changed: true, watched: true, watchFailed: false})).toEqual({
    changed: true,
    watched: true,
    watchFailed: false,
  });
  expect(runtimeRefreshFields({changed: false})).toEqual({changed: false, watched: false, watchFailed: false});
  expect(runtimeRefreshFields(null)).toEqual({changed: false, watched: false, watchFailed: false});
});

test('Rust CLI corpus copy keeps docs/metadata and never copies the Python index', () => {
  const source = mkdtempSync(join(tmpdir(), 'perf-copy-source-'));
  const dest = mkdtempSync(join(tmpdir(), 'perf-copy-dest-'));
  try {
    const doc = join(source, 'docs', 'note.md');
    mkdirSync(dirname(doc), { recursive: true, mode: 0o700 });
    writeFileSync(doc, 'alpha saffron\n', { mode: 0o640 });
    const sourceIndex = join(source, '.gitmark', 'index.db');
    mkdirSync(dirname(sourceIndex), { recursive: true });
    writeFileSync(sourceIndex, 'python-index-sentinel');
    copyCorpusForCli({ root: source, corpus: { docs: [{ id: 'docs/note.md' }] } }, dest);
    expect(readFileSync(join(dest, 'docs', 'note.md'), 'utf8')).toBe('alpha saffron\n');
    expect(statSync(join(dest, 'docs', 'note.md')).mode & 0o777).toBe(0o640);
    expect(existsSync(join(dest, '.gitmark'))).toBe(false);
    expect(readFileSync(sourceIndex, 'utf8')).toBe('python-index-sentinel');
  } finally {
    rmSync(source, { recursive: true, force: true });
    rmSync(dest, { recursive: true, force: true });
  }
});
