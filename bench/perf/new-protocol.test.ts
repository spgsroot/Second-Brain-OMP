import { describe, expect, test } from 'bun:test';
import { parseNewPacket } from './compare';

const revision = 'a'.repeat(64);
const hit = {
  id: 'runbooks/one.md',
  revision,
  heading: 'Scope',
  line: 12,
  offset: 8,
  trust: 'unverified',
  status: 'active',
  stale: false,
  excerpt: true,
  requiresRead: false,
  body: 'source slice',
};
const bytes = Buffer.byteLength(JSON.stringify(hit));
const files = { 'runbooks/one.md': revision };

describe('new engine packet boundary', () => {
  test('accepts the documented packet shape', () => {
    const packet = parseNewPacket({ results: [hit], bytes, omitted: 0, generation: 'b'.repeat(64) }, files);
    expect(packet.results).toEqual([hit]);
    expect(packet.bytes).toBe(bytes);
  });

  test('preserves searchable non-active status metadata', () => {
    const archived = {...hit, status: 'archived'};
    const packet = parseNewPacket({results: [archived], bytes: Buffer.byteLength(JSON.stringify(archived)), omitted: 0, generation: 'b'.repeat(64)}, files);
    expect(packet.results[0].status).toBe('archived');
  });

  test('rejects missing fields and a mismatched byte count', () => {
    expect(() => parseNewPacket({ results: [hit], bytes, omitted: 0 }, files)).toThrow('generation');
    expect(() => parseNewPacket({ results: [hit], bytes: bytes + 1, omitted: 0, generation: 'b'.repeat(64) }, files)).toThrow(
      'byte count mismatch',
    );
    expect(() =>
      parseNewPacket({ results: [{ ...hit, offset: '8' }], bytes, omitted: 0, generation: 'b'.repeat(64) }, files),
    ).toThrow('offset');
  });
});
