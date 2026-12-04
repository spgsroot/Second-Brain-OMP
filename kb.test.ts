import { afterEach, expect, test } from 'bun:test';
import { createHash } from 'node:crypto';
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import type { Binding, Kb, Source } from './contracts';
import { openKb, type SearchPacket } from './kb';
import { NativeClient, type Reply } from './rpc';

const roots: string[] = [];
const kbs: Kb[] = [];
const clients: NativeClient[] = [];

afterEach(async () => {
  for (const client of clients.splice(0)) await client.close().catch(() => {});
  for (const kb of kbs.splice(0)) await kb.close().catch(() => {});
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function note(frontmatter: string, body: string): string {
  return `---\n${frontmatter}\n---\n${body}\n`;
}

function sha(text: string): string {
  return createHash('sha256').update(text, 'utf8').digest('hex');
}

function createCorpus(files: Record<string, string>): { root: string; binding: Binding } {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'kb-test-')));
  roots.push(root);
  for (const [rel, content] of Object.entries(files)) {
    const path = join(root, ...rel.split('/'));
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, content, 'utf8');
  }
  return {
    root,
    binding: { project: 'kb-test', worktrees: [root], stateDir: root, kbRoot: root },
  };
}

async function open(binding: Binding): Promise<Kb> {
  const kb = await openKb(binding);
  kbs.push(kb);
  return kb;
}

function raw(): NativeClient {
  const client = new NativeClient();
  clients.push(client);
  return client;
}

function packetOf(reply: Reply): SearchPacket {
  const packet = reply.packet;
  if (typeof packet !== 'object' || packet === null || !('results' in packet) || !Array.isArray(packet.results)) {
    throw new Error('search reply has no packet');
  }
  return packet as SearchPacket;
}

function sourceOf(reply: Reply): Source {
  const source = reply.source;
  if (typeof source !== 'object' || source === null || !('text' in source) || typeof source.text !== 'string') {
    throw new Error('read reply has no source');
  }
  return source as Source;
}

test(
  'ranked IDs, aliases and section lines match the GitMark 0.3.1 reference fixture',
  async () => {
    const { binding } = createCorpus({
      'runbooks/cert.md': note(
        'title: "Certificate rotation"\ndescription: "Rotate the saffron certificate"\naliases: [renewal, "saffron card"]\nstatus: active',
        '# Certificate rotation\n\n## Rotation\nStop before deleting the saffron certificate.',
      ),
      'runbooks/deploy.md': note(
        'title: "Deploy"\naliases: [ship]\nstatus: active',
        '# Deploy\n\n## Gate\nCheck the release gate before shipping.',
      ),
      'notes/cards.md': note(
        'title: "Payments"\ndescription: "billing cards"\nstatus: active',
        '# Payments\n\n## Refund\nRefund cards on dispute.',
      ),
    });
    const kb = await open(binding);
    // Frozen output from GitMark on the three invented documents above.
    for (const [query, expected] of [
      ['saffron certificate', [['runbooks/cert.md', 9]]],
      ['renewal', [['runbooks/cert.md', 7]]],
      ['refund cards', [['notes/cards.md', 8], ['runbooks/cert.md', 7]]],
    ] as const) {
      const packet = await kb.search(query);
      expect(packet.results.map((hit) => [hit.id, hit.line])).toEqual(expected);
    }
  },
  30_000,
);

test(
  'plain, inactive, opted-out and secret-marked documents are searchable and readable without a hash',
  async () => {
    const files: Record<string, string> = {
      'plain.md': 'ordinary markdown without frontmatter; saffron\n',
      'runbooks/active.md': note(
        'title: "Active"\nstatus: active\nverified:\n  - by: human:alice',
        '# Active\n\n## Step\nsaffron works',
      ),
      'runbooks/archived.md': note('title: "Archived"\nstatus: archived', '# Archived\n\n## Step\nsaffron old'),
      'notes/optout.md': note(
        'title: "Optout"\nstatus: active\nnoindex: true',
        '# Optout\n\n## Step\nsaffron private',
      ),
      'notes/secret.md': note(
        'title: "Secret"\nstatus: active',
        '# Secret\n\n## Step\nsaffron hidden\ntoken: fixture-123456',
      ),
      'vendor/skipped.md': '# Vendor\n\nsaffron excluded from discovery',
    };
    const { binding } = createCorpus(files);
    const kb = await open(binding);
    const packet = await kb.search('saffron');
    const byId = new Map(packet.results.map((hit) => [hit.id, hit]));
    for (const rel of Object.keys(files).filter((id) => !id.startsWith('vendor/'))) {
      const hit = byId.get(rel);
      expect(hit).toBeDefined();
      if (!hit) continue;
      expect(hit.revision).toBe(sha(files[rel]));
      const source = await kb.read(rel);
      expect(source.text).toBe(files[rel]);
      expect(source.revision).toBe(hit.revision);
    }
    expect(byId.get('runbooks/active.md')?.trust).toBe('human');
    expect(byId.get('plain.md')?.status).toBe('');
    expect(byId.get('runbooks/archived.md')?.status).toBe('archived');
    expect(byId.has('vendor/skipped.md')).toBe(false);
    const unindexed = await kb.read('vendor/skipped.md');
    expect(unindexed.text).toBe(files['vendor/skipped.md']);
    expect((await kb.read('runbooks/archived.md')).text).toContain('saffron old');
    expect((await kb.read('notes/secret.md')).text).toContain('token: fixture-123456');
    expect((await kb.read('notes/optout.md')).text).toContain('saffron private');
  },
  30_000,
);

test(
  'five ranked hits share 2048 UTF-8 JSON bytes with exact UTF-16 source slices',
  async () => {
    const files: Record<string, string> = {};
    for (let index = 0; index < 5; index++) {
      const emoji = index === 0 ? '😀'.repeat(350) : '';
      const body =
        `# Note ${index}\n\n` +
        `${emoji}padding line\n` +
        'padding line\n'.repeat(120) +
        '\n## Needle section\n' +
        `needle ${index} saffron\n` +
        'after line\n'.repeat(80);
      files[`notes/note-${index}.md`] = note(
        `title: "Note ${index}"\ndescription: "needle saffron ${index}"\nstatus: active`,
        body,
      );
    }
    const { binding } = createCorpus(files);
    const kb = await open(binding);
    const packet = await kb.search('needle saffron');
    expect(packet.results.length).toBe(5);
    expect(packet.bytes).toBeLessThanOrEqual(2048);
    expect(packet.bytes).toBe(
      packet.results.reduce((sum, hit) => sum + Buffer.byteLength(JSON.stringify(hit)), 0),
    );
    for (const hit of packet.results) {
      const content = files[hit.id];
      expect(hit.revision).toBe(sha(content));
      expect(hit.status).toBe('active');
      expect(hit.trust).toBe('unverified');
      expect(hit.stale).toBe(false);
      expect(hit.requiresRead).toBe(false);
      expect(hit.heading).toBe('Needle section');
      const source = await kb.read(hit.id);
      expect(source.text.slice(hit.offset, hit.offset + hit.body.length)).toBe(hit.body);
      expect(source.text.split('\n')[hit.line - 1]).toContain('Needle section');
      expect(hit.body).toContain('needle');
    }
    expect(packet.results.some((hit) => hit.excerpt)).toBe(true);
  },
  30_000,
);

test(
  'the excerpt keeps the beginning of a nearby negative instruction',
  async () => {
    const body =
      '# Rotation\n' +
      'Do NOT delete the certificate.\n' +
      'Check the saffron status before cutover.\n' +
      'filler line\n'.repeat(400);
    const { binding } = createCorpus({
      'warning.md': note('title: "Warning"\nstatus: active', body),
    });
    const kb = await open(binding);
    const packet = await kb.search('saffron status');
    const hit = packet.results[0];
    expect(hit.id).toBe('warning.md');
    expect(hit.excerpt).toBe(true);
    expect(hit.body).toContain('Do NOT delete the certificate.');
    expect(hit.body).toContain('saffron status');
    expect(hit.requiresRead).toBe(false);
  },
  30_000,
);

test(
  'elapsed stale_after is reported explicitly, not silently hidden',
  async () => {
    const { binding } = createCorpus({
      'stale.md': note(
        'title: "Stale"\nstatus: active\nstale_after: 2000-01-01',
        '# Stale\n\n## Step\nlegacy saffron procedure',
      ),
      'fresh.md': note(
        'title: "Fresh"\nstatus: active',
        '# Fresh\n\n## Step\ncurrent saffron procedure',
      ),
    });
    const kb = await open(binding);
    const packet = await kb.search('saffron procedure');
    const stale = packet.results.find((hit) => hit.id === 'stale.md');
    const fresh = packet.results.find((hit) => hit.id === 'fresh.md');
    expect(stale?.stale).toBe(true);
    expect(fresh?.stale).toBe(false);
    await expect(kb.read('stale.md')).resolves.toBeDefined();
  },
  30_000,
);

test(
  'long single-line prefixes do not hide the native match among five hits',
  async () => {
    const files: Record<string, string> = {};
    for (let index = 0; index < 5; index++) {
      const warning = index === 0 ? 'Do NOT delete the certificate. ' : '';
      const body =
        `# Title ${index}\n\n` +
        warning +
        'prefix '.repeat(700) +
        `needle ${index} tail after the long single line\n`;
      files[`notes/long-${index}.md`] = note(
        `title: "Long ${index}"\ndescription: "needle long ${index}"\nstatus: active`,
        body,
      );
    }
    const { binding } = createCorpus(files);
    const kb = await open(binding);
    const packet = await kb.search('needle');
    expect(packet.results.length).toBe(5);
    expect(packet.bytes).toBeLessThanOrEqual(2048);
    for (let index = 0; index < 5; index++) {
      const hit = packet.results.find((result) => result.id === `notes/long-${index}.md`);
      expect(hit).toBeDefined();
      if (!hit) continue;
      expect(hit.excerpt).toBe(true);
      expect(hit.body).toContain(`needle ${index}`);
      expect(hit.requiresRead).toBe(index === 0);
      const source = await kb.read(hit.id);
      expect(source.text.slice(hit.offset, hit.offset + hit.body.length)).toBe(hit.body);
    }
  },
  30_000,
);

// openKb indexes on open and exposes no refresh hook; this drives the documented worker
// protocol to assert stale-index, latest-read and explicit-refresh behavior only.
test(
  'open reuses a stale index; search does not reindex, latest read is immediate and refresh is explicit',
  async () => {
    const { root } = createCorpus({ 'note.md': 'alpha saffron\n' });
    const index = join(root, '.gitmark', 'index.db');
    const client = raw();
    const opened = await client.request({ cmd: 'open', root, index });
    expect(opened.ready).toBe(false);
    await expect(client.request({ cmd: 'search', query: 'saffron' })).rejects.toMatchObject({ code: 'not_found' });

    const indexed = await client.request({ cmd: 'index' });
    expect(indexed.files).toBe(1);
    const first = packetOf(await client.request({ cmd: 'search', query: 'alpha' }));
    const hit = first.results[0];
    expect(hit.id).toBe('note.md');
    const oldRevision = hit.revision;

    const resumed = raw();
    const reopened = await resumed.request({ cmd: 'open', root, index });
    expect(reopened.ready).toBe(true);
    const persisted = packetOf(await resumed.request({ cmd: 'search', query: 'alpha' }));
    expect(persisted.results.map((row) => row.id)).toEqual(['note.md']);
    await resumed.close();

    writeFileSync(join(root, 'note.md'), 'bravo saffron\n');
    const stale = packetOf(await client.request({ cmd: 'search', query: 'bravo' }));
    expect(stale.results).toEqual([]);
    const latest = sourceOf(await client.request({ cmd: 'read', path: 'note.md' }));
    expect(latest.text).toBe('bravo saffron\n');
    expect(latest.revision).not.toBe(oldRevision);
    const historical = sourceOf(await client.request({ cmd: 'read', path: 'note.md', revision: oldRevision }));
    expect(historical.text).toBe('alpha saffron\n');
    await expect(client.request({ cmd: 'read', path: 'note.md', revision: '0'.repeat(64) })).rejects.toMatchObject({
      code: 'revision_unavailable',
    });

    const refreshed = await client.request({ cmd: 'index' });
    expect(refreshed.updated).toBe(1);
    const fresh = packetOf(await client.request({ cmd: 'search', query: 'bravo' }));
    expect(fresh.results.map((row) => row.id)).toEqual(['note.md']);
    await expect(client.request({ cmd: 'read', path: 'note.md', revision: oldRevision })).rejects.toMatchObject({
      code: 'revision_unavailable',
    });
  },
  30_000,
);

test(
  'latest read is path-scoped and an unknown revision is revision_unavailable',
  async () => {
    const { root, binding } = createCorpus({ 'clean.md': 'alpha saffron\n' });
    const outside = realpathSync(mkdtempSync(join(tmpdir(), 'kb-outside-')));
    roots.push(outside);
    writeFileSync(join(outside, 'outside.md'), 'outside text\n');
    const kb = await open(binding);
    await expect(kb.read('../outside.md')).rejects.toMatchObject({ code: 'invalid_input' });
    await expect(kb.read(join(root, 'clean.md'))).rejects.toMatchObject({ code: 'invalid_input' });
    await expect(kb.read('missing.md')).rejects.toMatchObject({ code: 'not_found' });
    symlinkSync(join(root, 'clean.md'), join(root, 'link.md'));
    await expect(kb.read('link.md')).rejects.toMatchObject({ code: 'not_found' });
    await expect(kb.read('clean.md', '0'.repeat(64))).rejects.toMatchObject({ code: 'revision_unavailable' });
    expect((await kb.read('clean.md')).text).toBe('alpha saffron\n');
  },
  30_000,
);

test(
  'close stops the worker and later calls reject',
  async () => {
    const { binding } = createCorpus({ 'note.md': note('title: "Note"\nstatus: active', '# Note\n\n## Step\nsaffron step') });
    const kb = await open(binding);
    await kb.search('saffron');
    await kb.close();
    await expect(kb.search('saffron')).rejects.toMatchObject({ code: 'closed' });
    await expect(kb.read('note.md')).rejects.toMatchObject({ code: 'closed' });
    await kb.close();
  },
  30_000,
);
