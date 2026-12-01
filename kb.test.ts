import { afterEach, expect, test } from 'bun:test';
import { createHash } from 'node:crypto';
import {
  mkdirSync,
  mkdtempSync,
  readFileSync,
  readdirSync,
  realpathSync,
  rmSync,
  symlinkSync,
  writeFileSync,
} from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';
import type { Binding, Kb } from './contracts';
import { openKb, type KbHit, type SearchPacket } from './kb';

const roots: string[] = [];
const kbs: Kb[] = [];

afterEach(async () => {
  for (const kb of kbs.splice(0)) await kb.close().catch(() => {});
  for (const root of roots.splice(0)) rmSync(root, { recursive: true, force: true });
});

function note(frontmatter: string, body: string): string {
  return `---\n${frontmatter}\n---\n${body}\n`;
}

function createCorpus(files: Record<string, string>): { root: string; binding: Binding } {
  const root = realpathSync(mkdtempSync(join(tmpdir(), 'kb-test-')));
  roots.push(root);
  const hashes: Record<string, string> = {};
  for (const [rel, content] of Object.entries(files)) {
    const path = join(root, ...rel.split('/'));
    mkdirSync(dirname(path), { recursive: true });
    writeFileSync(path, content, 'utf8');
    hashes[rel] = createHash('sha256').update(readFileSync(path)).digest('hex');
  }
  const binding: Binding = {
    project: 'test-project',
    worktrees: [root],
    stateDir: root,
    kbRoot: root,
    files: hashes,
  };
  return { root, binding };
}

async function open(binding: Binding): Promise<Kb> {
  const kb = await openKb(binding);
  kbs.push(kb);
  return kb;
}

test(
  'ranked IDs, aliases and section lines match the GitMark 0.3.1 reference fixture',
  async () => {
    const { root, binding } = createCorpus({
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
    const live = join(root, '.gitmark', 'index.db');
    mkdirSync(dirname(live), { recursive: true });
    writeFileSync(live, 'sentinel');
    const kb = await open(binding);
    // Frozen output from GitMark on the three invented documents above.
    for (const [query, expected] of [
      ['saffron certificate', [['runbooks/cert.md', 9]]],
      ['renewal', [['runbooks/cert.md', 7]]],
      ['refund cards', [['notes/cards.md', 8], ['runbooks/cert.md', 7]]],
    ] as const) {
      const packet = (await kb.search(query)) as SearchPacket;
      expect(packet.results.map(hit=>[hit.id, hit.line])).toEqual(expected);
    }
    expect(readFileSync(live, 'utf8')).toBe('sentinel');
    await kb.close();
  },
  30_000,
);

test(
  'changed and removed sources fail closed for search and read',
  async () => {
    const { root, binding } = createCorpus({
      'runbooks/cert.md': note(
        'title: "Certificate rotation"\naliases: [renewal]\nstatus: active',
        '# Rotation\n\n## Step\nKeep the saffron certificate until cutover.',
      ),
      'notes/other.md': note(
        'title: "Other"\nstatus: active',
        '# Other\n\n## Step\nUnrelated material.',
      ),
    });
    const kb = await open(binding);
    const packet = (await kb.search('saffron certificate')) as SearchPacket;
    const hit = packet.results[0];
    expect(hit.id).toBe('runbooks/cert.md');
    const source = await kb.read(hit.id, hit.revision);
    expect(createHash('sha256').update(source.text, 'utf8').digest('hex')).toBe(hit.revision);

    const path = join(root, 'runbooks/cert.md');
    writeFileSync(path, note('title: "Certificate rotation"\nstatus: active', '# Rotation\n\nchanged text'), 'utf8');
    // One changed indexed source invalidates the whole ranking, not just its own hit.
    await expect(kb.search('saffron certificate')).rejects.toThrow();
    const editError = await kb.read(hit.id, hit.revision).catch((error: unknown) => String(error));
    expect(editError).not.toContain('changed text');
    expect(editError).not.toContain('saffron');
    const newRevision = createHash('sha256').update(readFileSync(path)).digest('hex');
    await expect(kb.read(hit.id, newRevision)).rejects.toThrow();
    const unchanged = await kb.read('notes/other.md', binding.files['notes/other.md']);
    expect(unchanged.text).toContain('Unrelated material.');

    rmSync(path);
    await expect(kb.search('saffron certificate')).rejects.toThrow();
    await expect(kb.read(hit.id, hit.revision)).rejects.toThrow();
  },
  30_000,
);

test(
  'missing or changed approved bytes refuse the whole corpus at open',
  async () => {
    const changed = createCorpus({
      'note.md': note('title: "Note"\nstatus: active', '# Note\n\n## Step\nsaffron'),
    });
    writeFileSync(join(changed.root, 'note.md'), '# changed bytes\n', 'utf8');
    await expect(openKb(changed.binding)).rejects.toThrow();

    const missing = createCorpus({
      'note.md': note('title: "Note"\nstatus: active', '# Note\n\n## Step\nsaffron'),
    });
    rmSync(join(missing.root, 'note.md'));
    await expect(openKb(missing.binding)).rejects.toThrow();
  },
  30_000,
);

test(
  'out-of-root, absolute and symlinked approved paths are refused',
  async () => {
    const { root, binding } = createCorpus({
      'clean.md': note('title: "Clean"\nstatus: active', '# Clean\n\n## Step\nnothing secret'),
    });
    const digest = binding.files['clean.md'];
    await expect(openKb({ ...binding, files: { '../outside.md': digest } })).rejects.toThrow();
    await expect(openKb({ ...binding, files: { [join(root, 'clean.md')]: digest } })).rejects.toThrow();
    symlinkSync(join(root, 'clean.md'), join(root, 'linked.md'));
    await expect(openKb({ ...binding, files: { 'linked.md': digest } })).rejects.toThrow();
  },
  30_000,
);

test(
  'inactive, opted-out and secret revisions never reach the projection',
  async () => {
    const { root, binding } = createCorpus({
      'active.md': note('title: "Active"\nstatus: active', '# Active\n\n## Step\nsaffron works'),
      'archived.md': note('title: "Archived"\nstatus: archived', '# Archived\n\n## Step\nsaffron old'),
      'optout.md': note(
        'title: "Optout"\nstatus: active\nnoindex: true',
        '# Optout\n\n## Step\nsaffron private',
      ),
      'remember.md': note(
        'title: "Remember off"\nstatus: active\nremember: false',
        '# Remember off\n\n## Step\nsaffron private',
      ),
      'memory.md': note(
        'title: "Memory off"\nstatus: active\nmemory: false',
        '# Memory off\n\n## Step\nsaffron private',
      ),
      'forget.md': note(
        'title: "Forget"\nstatus: active',
        '# Forget\n\n## Step\nPlease do not remember the saffron note.',
      ),
      'forget-ru.md': note(
        'title: "Forget RU"\nstatus: active',
        '# Forget RU\n\n## Step\nНе запоминать эту заметку про saffron.',
      ),
      'secret.md': note(
        'title: "Secret"\nstatus: active',
        '# Secret\n\n## Step\nsaffron hidden\ntoken: abcdefgh12345678',
      ),
    });
    const kb = await open(binding);
    const packet = (await kb.search('saffron')) as SearchPacket;
    expect(packet.results.map((result) => result.id)).toEqual(['active.md']);
    for (const rel of [
      'archived.md',
      'optout.md',
      'remember.md',
      'memory.md',
      'forget.md',
      'forget-ru.md',
      'secret.md',
    ]) {
      const error = await kb.read(rel, binding.files[rel]).catch((cause: unknown) => String(cause));
      expect(error).not.toContain('abcdefgh');
      expect(error).not.toContain('saffron');
    }
    expect(readdirSync(root)).not.toContain('.gitmark');
  },
  30_000,
);

test(
  'five ranked hits share 2048 UTF-8 JSON bytes with exact source slices',
  async () => {
    const files: Record<string, string> = {};
    for (let index = 0; index < 5; index++) {
      const body =
        `# Note ${index}\n\n` +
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
    const packet = (await kb.search('needle saffron')) as SearchPacket;
    expect(packet.results.length).toBeLessThanOrEqual(5);
    expect(packet.bytes).toBeLessThanOrEqual(2048);
    expect(packet.bytes).toBe(
      packet.results.reduce((sum, hit) => sum + Buffer.byteLength(JSON.stringify(hit)), 0),
    );
    expect(packet.results.length).toBeGreaterThan(0);
    for (const hit of packet.results) {
      expect(hit.revision).toBe(binding.files[hit.id]);
      expect(hit.status).toBe('active');
      expect(hit.trust).toBe('unverified');
      expect(hit.stale).toBe(false);
      expect(hit.requiresRead).toBe(false);
      expect(hit.heading).toBe('Needle section');
      const source = await kb.read(hit.id, hit.revision);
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
    const packet = (await kb.search('saffron status')) as SearchPacket;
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
    const packet = (await kb.search('saffron procedure')) as SearchPacket;
    const stale = packet.results.find((hit) => hit.id === 'stale.md');
    const fresh = packet.results.find((hit) => hit.id === 'fresh.md');
    expect(stale?.stale).toBe(true);
    expect(fresh?.stale).toBe(false);
    await expect(kb.read('stale.md', binding.files['stale.md'])).resolves.toBeDefined();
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
    const packet = (await kb.search('needle')) as SearchPacket;
    expect(packet.results.length).toBe(5);
    expect(packet.bytes).toBeLessThanOrEqual(2048);
    for (let index = 0; index < 5; index++) {
      const hit = packet.results.find((result) => result.id === `notes/long-${index}.md`);
      expect(hit).toBeDefined();
      if (!hit) continue;
      expect(hit.excerpt).toBe(true);
      expect(hit.body).toContain(`needle ${index}`);
      expect(hit.requiresRead).toBe(index === 0);
      const source = await kb.read(hit.id, hit.revision);
      expect(source.text.slice(hit.offset, hit.offset + hit.body.length)).toBe(hit.body);
    }
  },
  30_000,
);

test(
  'an unavailable search projection does not prevent reading another approved revision',
  async () => {
    const { root, binding } = createCorpus({
      'note.md': note('title: "Note"\nstatus: active', '# Note\n\n## Step\nsaffron step'),
      'other.md': note('title: "Other"\nstatus: active', '# Other\n\nIndependent source.'),
    });
    const kb = await open(binding);
    const first = await kb.read('note.md', binding.files['note.md']);
    expect(first.text).toContain('saffron step');
    writeFileSync(join(root, 'other.md'), 'changed since approval');
    await expect(kb.search('saffron')).rejects.toThrow();
    const again = await kb.read('note.md', binding.files['note.md']);
    expect(again.text).toBe(first.text);
    await kb.close();
  },
  30_000,
);

test(
  'close stops the child and removes the private projection',
  async () => {
    const { binding } = createCorpus({
      'note.md': note('title: "Note"\nstatus: active', '# Note\n\n## Step\nsaffron step'),
    });
    const isolated = realpathSync(mkdtempSync(join(tmpdir(), 'kb-tmp-')));
    roots.push(isolated);
    const previous = process.env.TMPDIR;
    process.env.TMPDIR = isolated;
    try {
      const kb = await openKb(binding);
      kbs.push(kb);
      await kb.search('saffron');
      await kb.close();
      expect(readdirSync(isolated)).toEqual([]);
      await expect(kb.search('saffron')).rejects.toThrow();
      await kb.close();
    } finally {
      if (previous === undefined) delete process.env.TMPDIR;
      else process.env.TMPDIR = previous;
    }
  },
  30_000,
);
