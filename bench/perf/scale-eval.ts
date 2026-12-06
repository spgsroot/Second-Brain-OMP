// Hardware scale benchmark & retrieval eval for Second Brain (Rust core).
// Tests both Markdown KB (indexing, resident search, CLI search, source read,
// incremental 64 KiB refresh, retrieval eval) and SQLite Journal (put, read,
// FTS5 recall) across 100, 1000, 5000, 10000, 15000, and 20000 records.
import { spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import {
  existsSync,
  mkdirSync,
  mkdtempSync,
  realpathSync,
  rmSync,
  statSync,
  writeFileSync,
} from 'node:fs';
import { arch, cpus, platform, release, tmpdir, totalmem } from 'node:os';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { NativeClient, WORKER } from '../../rpc';
import { openJournal } from '../../journal';
import { summarize, verifyPacket, type Stats } from './lib';

const ROOT = fileURLToPath(new URL('../..', import.meta.url));
const GITMARK_BIN = join(
  ROOT,
  process.platform === 'win32'
    ? 'native/target/release/gitmark.exe'
    : 'native/target/release/gitmark',
);

const ADJ_EN = [
  'amber', 'cobalt', 'cedar', 'juniper', 'saffron', 'onyx', 'willow', 'granite',
  'indigo', 'hazel', 'emerald', 'quartz', 'copper', 'silver', 'azure', 'crimson',
  'olive', 'sandy', 'ashen', 'rusty', 'sapphire', 'lilac', 'tar', 'snow',
  'solar', 'glass', 'topaz', 'coal', 'violet', 'crystal', 'moss', 'jade',
];
const MID_EN = [
  'north', 'south', 'east', 'west', 'alpha', 'bravo', 'delta', 'sigma',
  'lunar', 'tidal', 'polar', 'rapid', 'prime', 'outer', 'inner', 'upper',
  'lower', 'frost', 'storm', 'ridge', 'creek', 'crest', 'drift', 'flare',
  'gleam', 'spark', 'pulse', 'orbit', 'spire', 'bloom', 'flint', 'slate',
];
const NOUN_EN = [
  'relay', 'throttle', 'ledger', 'cache', 'queue', 'beacon', 'gate', 'fetch',
  'spool', 'router', 'clock', 'archive', 'shard', 'mirror', 'latch', 'bridge',
  'harbor', 'lantern', 'compass', 'anchor', 'vault', 'prism', 'atlas', 'orchard',
  'kiln', 'tunnel', 'meadow', 'foundry', 'signal', 'pilot', 'quarry', 'arbor',
];

const ADJ_RU = [
  'янтарное', 'кобальтовое', 'кедровое', 'можжевеловое', 'шафрановое', 'ониксовое',
  'ивовое', 'гранитное', 'индиговое', 'ореховое', 'изумрудное', 'кварцевое',
  'медное', 'серебряное', 'лазурное', 'малиновое', 'оливковое', 'песчаное',
  'пепельное', 'ржавое', 'сапфировое', 'сиреневое', 'смоляное', 'снежное',
  'солнечное', 'стеклянное', 'топазовое', 'угольное', 'фиалковое', 'хрустальное',
  'моховое', 'яшмовое',
];
const MID_RU = [
  'северное', 'южное', 'восточное', 'западное', 'верхнее', 'нижнее', 'внешнее', 'внутреннее',
  'быстрое', 'тихое', 'горное', 'речное', 'лесное', 'морское', 'степное', 'лунное',
  'звездное', 'дальнее', 'ближнее', 'новое', 'главное', 'опорное', 'базовое', 'резервное',
  'рабочее', 'тестовое', 'крайнее', 'среднее', 'прямое', 'круглое', 'плотное', 'чистое',
];
const NOUN_RU = [
  'реле', 'кольцо', 'зеркало', 'хранилище', 'соединение', 'устройство', 'облако',
  'поле', 'ядро', 'колесо', 'окно', 'гнездо', 'звено', 'русло', 'полотно',
  'волокно', 'покрытие', 'течение', 'сечение', 'вращение', 'включение',
  'отключение', 'переключение', 'смещение', 'расширение', 'сжатие', 'слияние',
  'ветвление', 'кодирование', 'сравнение', 'управление', 'наблюдение',
];

const KINDS = [
  'certificate rotation runbook',
  'cache warmup runbook',
  'queue drain runbook',
  'rollout verification runbook',
] as const;

type DocSpec = {
  id: string;
  revision: string;
  topicEn: string;
  topicRu: string;
  code: string;
  sections: number;
  bytes: number;
};

type Label = {
  kind: string;
  query: string;
  expected: string[];
};

function sha256(text: string): string {
  return createHash('sha256').update(text).digest('hex');
}

function nowMs(): number {
  return performance.now();
}

function sqliteBundleBytes(dbPath: string): number {
  let total = 0;
  for (const p of [dbPath, `${dbPath}-wal`, `${dbPath}-shm`]) {
    if (existsSync(p)) total += statSync(p).size;
  }
  return total;
}

function typo(value: string): string {
  const words = value.split(' ');
  const idx = words.length - 1;
  const w = words[idx];
  const at = Math.max(1, Math.floor(w.length / 2));
  words[idx] = w.slice(0, at) + w.slice(at + 1);
  return words.join(' ');
}

function generateScaleCorpus(root: string, count: number): {
  docs: DocSpec[];
  files: Record<string, string>;
  labels: Label[];
  totalBytes: number;
  totalSections: number;
} {
  mkdirSync(root, { recursive: true });
  const docs: DocSpec[] = [];
  const files: Record<string, string> = {};
  let totalBytes = 0;
  let totalSections = 0;

  // Pre-create lane directories to avoid repeated mkdirSync overhead
  for (let lane = 0; lane < 20; lane++) {
    mkdirSync(join(root, 'runbooks', `lane-${lane}`), { recursive: true });
  }

  for (let i = 0; i < count; i++) {
    const a = i % 32;
    const m = Math.floor(i / 32) % 32;
    const n = Math.floor(i / 1024) % 32;
    const topicEn = `${ADJ_EN[a]} ${MID_EN[m]} ${NOUN_EN[n]}`;
    const topicRu = `${ADJ_RU[a]} ${MID_RU[m]} ${NOUN_RU[n]}`;
    const code = `ZQ${(i + 1).toString(36).toUpperCase().padStart(4, '0')}X`;
    const kind = KINDS[i % KINDS.length];
    const title = `${topicEn} ${kind}`;
    const lane = i % 20;
    const description = `Synthetic runbook for ${topicEn} (${topicRu}) in lane L${lane}; designation ${code}.`;
    const aliases = [topicEn, topicRu, code];
    const frontmatter = [
      '---',
      'status: active',
      `title: ${JSON.stringify(title)}`,
      `description: ${JSON.stringify(description)}`,
      `aliases: [${aliases.map((x) => JSON.stringify(x)).join(', ')}]`,
      `tags: ["runbook", ${JSON.stringify(kind.split(' ')[0])}, ${JSON.stringify(`lane-${lane}`)}]`,
      'node_type: runbook',
      'updated: "2026-09-01"',
      'stale_after: "2030-01-01"',
      '---',
      '',
      '',
    ].join('\n');

    const sectionCount = 8 + (i % 5);
    const sections: [string, string][] = [
      ['Scope', `This synthetic runbook applies only to ${topicEn} (${topicRu}) in lane L${lane}.`],
      ['Prerequisites', `Confirm inventory for ${topicEn} and compare certificate fingerprint with handover note.`],
      ['Certificate rotation', `Replace certificate for ${topicEn} during maintenance window, then verify trust chain.`],
      ['Queue drain', `Drain pending messages for ${topicRu} and stop if oldest item exceeds lane L${lane} age limit.`],
      ['Reporting', `Record designation ${code} and observed result in handover note.`],
      ['Verification', `Run verification probe for ${topicEn}. Mismatch blocks rollout.`],
      ['Stop conditions', 'Do not retry when outcome is unknown. Escalate with original evidence.'],
      ['Recovery', `If verification fails, restore last confirmed snapshot for ${topicEn} on standby path.`],
      ['Cache warmup', `Warm read cache for ${topicRu}, then compare latency with previous checkpoint.`],
      ['Related runbooks', `Do not apply the ${topicEn} procedure outside its approved scope.`],
      ['Change history', `Synthetic revision ${code}; generated for scale benchmark.`],
      ['Contacts', 'Fixture owner: benchmark-owner.'],
    ];

    const body = [
      `# ${title}`,
      '',
      ...sections.slice(0, sectionCount).flatMap(([h, t]) => [`## ${h}`, t, '']),
    ].join('\n');
    const text = frontmatter + body;
    const id = `runbooks/lane-${lane}/${String(i).padStart(5, '0')}-${ADJ_EN[a]}-${MID_EN[m]}-${NOUN_EN[n]}.md`;
    writeFileSync(join(root, id), text);
    const revision = sha256(text);
    const bytes = Buffer.byteLength(text);
    totalBytes += bytes;
    totalSections += sectionCount;
    files[id] = revision;
    docs.push({ id, revision, topicEn, topicRu, code, sections: sectionCount, bytes });
  }

  // Pick 45 spread targets across the full range [0, count - 1] so queries test the entire index
  const pick = (slot: number, totalSlots: number) =>
    Math.min(count - 1, Math.floor((slot * (count - 1)) / Math.max(1, totalSlots - 1)));
  const targets = Array.from({ length: 45 }, (_, idx) => docs[pick(idx, 45)]);

  const labels: Label[] = [];
  const add = (kind: string, query: string, expected: string[]) => labels.push({ kind, query, expected });
  for (let i = 0; i < 6; i++) add('alias-en', targets[i].topicEn, [targets[i].id]);
  for (let i = 6; i < 12; i++) add('alias-ru', targets[i].topicRu, [targets[i].id]);
  for (let i = 12; i < 18; i++) add('paraphrase-en', `how do I rotate the ${targets[i].topicEn} certificate without breaking the queue`, [targets[i].id]);
  for (let i = 18; i < 24; i++) add('paraphrase-ru', `${targets[i].topicRu}: как обновить сертификат и не сломать очередь`, [targets[i].id]);
  for (let i = 24; i < 30; i++) add('designation', targets[i].code, [targets[i].id]);
  for (let i = 30; i < 35; i++) add('typo', `${typo(targets[i].topicEn)} ${targets[i].code} certificate`, [targets[i].id]);
  for (let i = 35; i < 45; i += 2) add('multi', `${targets[i].topicEn} and ${targets[i + 1].topicEn} verification status`, [targets[i].id, targets[i + 1].id]);
  for (let i = 0; i < 6; i++) {
    add('negative', `qzv${sha256(`scale-negative:${count}:${i}`).slice(0, 12)}`, []);
  }

  return { docs, files, labels, totalBytes, totalSections };
}

function getProcessMemoryBytes(pid: number): number | undefined {
  if (process.platform === 'win32') {
    const res = spawnSync(
      'powershell',
      ['-NoProfile', '-Command', `(Get-Process -Id ${pid} -ErrorAction SilentlyContinue).PeakWorkingSet64`],
      { encoding: 'utf8' },
    );
    const v = Number(res.stdout.trim());
    return Number.isFinite(v) && v > 0 ? v : undefined;
  }
  return undefined;
}

type CategoryEval = {
  queries: number;
  complete: number;
  hits: number;
  expected: number;
  mrr: number;
  refusals: number;
  falsePositives: number;
};

type ScalePointResult = {
  records: number;
  kb: {
    sections: number;
    corpusBytes: number;
    indexBuildMs: number;
    indexDocsPerSec: number;
    indexSectionsPerSec: number;
    indexDbBytes: number;
    reopenMs: number;
    searchReps: number;
    searchSamples: number;
    search: Stats;
    searchQps: number;
    read: Stats;
    cliSamples: number;
    cli: Stats;
    incrementalRefreshMs: Stats;
    workerPeakRssBytes?: number;
    eval: {
      positives: number;
      negatives: number;
      complete: number;
      hits: number;
      expected: number;
      recallAt5: number;
      completeRate: number;
      mrrAt5: number;
      refusals: number;
      falsePositives: number;
      refusalAccuracy: number;
      maxPacketBytes: number;
      cliTop5Agreement: number;
      byCategory: Record<string, CategoryEval>;
    };
  };
  journal: {
    records: number;
    bulkLoadMs: number;
    dbBytes: number;
    put: Stats;
    read: Stats;
    recall: Stats;
    recallHits: number;
    recallQueries: number;
  };
};

async function benchmarkKb(count: number, reps: number, cliQueries: number): Promise<ScalePointResult['kb']> {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), `sb-scale-kb-${count}-`)));
  const kbRoot = join(dir, 'kb');
  const indexPath = join(kbRoot, '.gitmark', 'index.db');

  try {
    const genStart = nowMs();
    const corpus = generateScaleCorpus(kbRoot, count);
    const genMs = nowMs() - genStart;
    console.error(`[KB ${count}] generated ${count} docs (${corpus.totalSections} sections, ${(corpus.totalBytes / 1024 / 1024).toFixed(2)} MiB) in ${genMs.toFixed(0)} ms`);

    // 1. Cold full index build via resident worker
    const client = new NativeClient([WORKER]);
    let workerPeakRssBytes: number | undefined;
    try {
      await client.request({ cmd: 'open', root: kbRoot, index: indexPath }, 120_000);
      const t0 = nowMs();
      const idxReply = await client.request({ cmd: 'index' }, 300_000);
      const indexBuildMs = nowMs() - t0;
      const indexDbBytes = sqliteBundleBytes(indexPath);
      console.error(`[KB ${count}] indexed ${idxReply.files} files / ${idxReply.chunks} chunks in ${indexBuildMs.toFixed(1)} ms (${(indexDbBytes / 1024 / 1024).toFixed(2)} MiB DB)`);

      // 2. Warmup pass + eval collection
      let maxPacketBytes = 0;
      const firstRunIds: string[][] = [];
      for (const label of corpus.labels) {
        const reply = await client.request({ cmd: 'search', query: label.query, limit: 5 }, 60_000);
        const packet = reply.packet as { results: { id: string; revision: string; status: string; body: string }[]; bytes: number };
        const verified = verifyPacket(packet, corpus.files, 2048);
        if (verified.bytes > maxPacketBytes) maxPacketBytes = verified.bytes;
        firstRunIds.push(verified.ids);
      }

      // 3. Timed warm search repetitions
      const searchTimes: number[] = [];
      for (let r = 0; r < reps; r++) {
        for (let i = 0; i < corpus.labels.length; i++) {
          const t = nowMs();
          const reply = await client.request({ cmd: 'search', query: corpus.labels[i].query, limit: 5 }, 60_000);
          searchTimes.push(nowMs() - t);
          const packet = reply.packet as { results: { id: string }[] };
          const ids = packet.results.map((h) => h.id);
          if (JSON.stringify(ids) !== JSON.stringify(firstRunIds[i])) {
            throw new Error(`Unstable search result for query ${i} at N=${count}`);
          }
        }
      }

      // 4. Source read latency (40 positive targets)
      const readTimes: number[] = [];
      for (const label of corpus.labels) {
        if (!label.expected.length) continue;
        const id = label.expected[0];
        const rev = corpus.files[id];
        const t = nowMs();
        const reply = await client.request({ cmd: 'read', path: id, revision: rev }, 30_000);
        readTimes.push(nowMs() - t);
        const src = reply.source as { id: string; revision: string };
        if (src.id !== id || src.revision !== rev) throw new Error(`Read mismatch for ${id}`);
      }

      // Capture worker peak RSS before closing
      const pid = (client as unknown as { child?: { pid?: number } }).child?.pid;
      if (pid) workerPeakRssBytes = getProcessMemoryBytes(pid);

      await client.close();

      // 5. Reopen latency on warm persistent index
      const client2 = new NativeClient([WORKER]);
      const reopenStart = nowMs();
      const reopened = await client2.request({ cmd: 'open', root: kbRoot, index: indexPath }, 30_000);
      const reopenMs = nowMs() - reopenStart;
      if (reopened.ready !== true) throw new Error('Reopened index not ready');

      // 6. Incremental 64 KiB edit + refresh latency (via gitmark index / worker index)
      const editDoc = corpus.docs[Math.floor(count / 2)];
      const editPath = join(kbRoot, editDoc.id);
      const pad = 'x'.repeat(60_000);
      const refreshTimes: number[] = [];
      for (let e = 0; e < 10; e++) {
        const content = [
          '---',
          'status: active',
          `title: "${editDoc.topicEn} edit ${e}"`,
          'node_type: runbook',
          '---',
          `# ${editDoc.topicEn} edit ${e}`,
          `Updated marker scaleedit${e} ${editDoc.code}.`,
          pad,
          '',
        ].join('\n');
        writeFileSync(editPath, content);
        const t = nowMs();
        await client2.request({ cmd: 'index' }, 60_000);
        refreshTimes.push(nowMs() - t);
      }
      await client2.close();

      // Restore original editDoc before CLI benchmark (re-index cleanly)
      const restoreClient = new NativeClient([WORKER]);
      writeFileSync(
        editPath,
        `---\nstatus: active\ntitle: "${editDoc.topicEn} runbook"\naliases: ["${editDoc.topicEn}", "${editDoc.topicRu}", "${editDoc.code}"]\nnode_type: runbook\n---\n# ${editDoc.topicEn}\n${editDoc.code}\n`,
      );
      await restoreClient.request({ cmd: 'open', root: kbRoot, index: indexPath }, 30_000);
      await restoreClient.request({ cmd: 'index' }, 60_000);
      await restoreClient.close();

      // 7. Standalone CLI search benchmark (gitmark.exe search --json)
      const cliTimes: number[] = [];
      let cliAgree = 0;
      const env = { ...process.env, GITMARK_NO_GIT: '1' };
      // Warmup 1 CLI call
      spawnSync(GITMARK_BIN, ['--root', kbRoot, 'search', corpus.labels[0].query, '-k', '5', '--json'], {
        encoding: 'utf8',
        env,
      });
      const step = Math.max(1, Math.floor(corpus.labels.length / cliQueries));
      const sampledIndices: number[] = [];
      for (let i = 0; i < corpus.labels.length && sampledIndices.length < cliQueries; i += step) {
        sampledIndices.push(i);
      }
      for (const idx of sampledIndices) {
        const label = corpus.labels[idx];
        const t = nowMs();
        const res = spawnSync(GITMARK_BIN, ['--root', kbRoot, 'search', label.query, '-k', '5', '--json'], {
          encoding: 'utf8',
          env,
        });
        cliTimes.push(nowMs() - t);
        if (res.status !== 0) throw new Error(`CLI search failed: ${res.stderr}`);
        const rows = JSON.parse(res.stdout) as { path: string }[];
        const cliIds: string[] = [];
        for (const r of rows) {
          if (!cliIds.includes(r.path)) cliIds.push(r.path);
          if (cliIds.length >= 5) break;
        }
        // Check if CLI finds the same top expected docs
        const ok = label.expected.length === 0
          ? cliIds.length === 0
          : label.expected.every((id) => cliIds.includes(id));
        if (ok) cliAgree++;
      }

      // 8. Compute retrieval eval metrics (Recall@5, Complete Rate, MRR@5, Refusal Acc, per-category)
      let positives = 0;
      let negatives = 0;
      let complete = 0;
      let hits = 0;
      let expectedTotal = 0;
      let mrrSum = 0;
      let refusals = 0;
      let falsePositives = 0;
      const byCategory: Record<string, CategoryEval> = {};

      for (let i = 0; i < corpus.labels.length; i++) {
        const label = corpus.labels[i];
        const ids = firstRunIds[i];
        const cat = (byCategory[label.kind] ??= {
          queries: 0,
          complete: 0,
          hits: 0,
          expected: 0,
          mrr: 0,
          refusals: 0,
          falsePositives: 0,
        });
        cat.queries++;
        if (label.expected.length > 0) {
          positives++;
          const found = label.expected.filter((id) => ids.includes(id)).length;
          hits += found;
          expectedTotal += label.expected.length;
          cat.hits += found;
          cat.expected += label.expected.length;
          if (found === label.expected.length) {
            complete++;
            cat.complete++;
          }
          // Reciprocal rank of first relevant hit
          const firstRank = ids.findIndex((id) => label.expected.includes(id));
          const rr = firstRank >= 0 ? 1 / (firstRank + 1) : 0;
          mrrSum += rr;
          cat.mrr += rr;
        } else {
          negatives++;
          if (ids.length === 0) {
            refusals++;
            cat.refusals++;
          } else {
            falsePositives += ids.length;
            cat.falsePositives += ids.length;
          }
        }
      }
      for (const cat of Object.values(byCategory)) {
        if (cat.expected > 0) cat.mrr = cat.mrr / cat.queries;
      }

      const searchStats = summarize(searchTimes);
      const result: ScalePointResult['kb'] = {
        sections: corpus.totalSections,
        corpusBytes: corpus.totalBytes,
        indexBuildMs,
        indexDocsPerSec: count / (indexBuildMs / 1000),
        indexSectionsPerSec: corpus.totalSections / (indexBuildMs / 1000),
        indexDbBytes,
        reopenMs,
        searchReps: reps,
        searchSamples: searchTimes.length,
        search: searchStats,
        searchQps: 1000 / searchStats.mean,
        read: summarize(readTimes),
        cliSamples: cliTimes.length,
        cli: summarize(cliTimes),
        incrementalRefreshMs: summarize(refreshTimes),
        workerPeakRssBytes,
        eval: {
          positives,
          negatives,
          complete,
          hits,
          expected: expectedTotal,
          recallAt5: hits / expectedTotal,
          completeRate: complete / positives,
          mrrAt5: mrrSum / positives,
          refusals,
          falsePositives,
          refusalAccuracy: refusals / negatives,
          maxPacketBytes,
          cliTop5Agreement: cliAgree / sampledIndices.length,
          byCategory,
        },
      };

      console.error(
        `[KB ${count}] search p50=${searchStats.p50.toFixed(2)}ms p95=${searchStats.p95.toFixed(2)}ms | CLI p50=${result.cli.p50.toFixed(2)}ms p95=${result.cli.p95.toFixed(2)}ms | Recall@5=${(result.eval.recallAt5 * 100).toFixed(1)}% MRR@5=${result.eval.mrrAt5.toFixed(3)} Refusal=${result.eval.refusals}/${result.eval.negatives}`,
      );
      return result;
    } finally {
      await client.close().catch(() => {});
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

async function benchmarkJournal(count: number): Promise<ScalePointResult['journal']> {
  const dir = realpathSync(mkdtempSync(join(tmpdir(), `sb-scale-journal-${count}-`)));
  const kbRoot = join(dir, 'kb');
  const stateDir = join(dir, 'state');
  mkdirSync(kbRoot, { recursive: true });
  mkdirSync(stateDir, { recursive: true });
  writeFileSync(join(kbRoot, 'seed.md'), '# Seed\n');

  const binding = {
    project: `scale-j-${count}`,
    worktrees: [dir],
    stateDir,
    kbRoot,
    conversationMemory: true,
  };

  try {
    const journal = await openJournal(binding);
    try {
      const bulkStart = nowMs();
      const putTimes: number[] = [];
      const sampleKeys: { req: string; key: string; token: string; query: string }[] = [];
      const sampleStride = Math.max(1, Math.floor(count / 40));

      for (let i = 0; i < count; i++) {
        const a = i % 32;
        const m = Math.floor(i / 32) % 32;
        const n = Math.floor(i / 1024) % 32;
        const token = `J${(i + 1).toString(36).toUpperCase().padStart(4, '0')}`;
        const topic = `${ADJ_EN[a]} ${MID_EN[m]} ${NOUN_EN[n]}`;
        const req = `req-${Math.floor(i / 10)}`;
        const key = `entry-${i}`;
        const t = nowMs();
        await journal.put(req, 'bench-session', {
          kind: 'memory',
          key,
          expected: 0,
          operation: randomUUID(),
          summary: `Decision ${token}: ${topic} configured with stable retry backoff for lane ${i % 20}.`,
          next: '',
          outcome: 'observed',
          externalId: 'user-quote',
          refs: [],
        });
        const elapsed = nowMs() - t;
        // Record tail sample of puts (last 100 writes at full table size) for steady-state put latency
        if (i >= count - 100) putTimes.push(elapsed);
        if (i % sampleStride === 0 && sampleKeys.length < 40) {
          sampleKeys.push({ req, key, token, query: `${token} ${topic}` });
        }
      }
      const bulkLoadMs = nowMs() - bulkStart;

      // Read latency across 40 spread records
      const readTimes: number[] = [];
      for (const s of sampleKeys) {
        const t = nowMs();
        const entry = await journal.read(s.req, s.key);
        readTimes.push(nowMs() - t);
        if (!entry || !entry.summary.includes(s.token)) {
          throw new Error(`Journal read mismatch for ${s.key}`);
        }
      }

      // FTS5 recall latency & accuracy across 40 spread queries
      const recallTimes: number[] = [];
      let recallHits = 0;
      for (const s of sampleKeys) {
        const t = nowMs();
        const hits = await journal.recall(s.query);
        recallTimes.push(nowMs() - t);
        if (hits.some((h) => h.key === s.key)) recallHits++;
      }

      const dbPath = join(stateDir, 'second-brain', binding.project, 'journal.db');
      const dbBytes = sqliteBundleBytes(dbPath);

      const putStats = summarize(putTimes);
      const readStats = summarize(readTimes);
      const recallStats = summarize(recallTimes);
      console.error(
        `[Journal ${count}] loaded in ${(bulkLoadMs / 1000).toFixed(2)}s (${(dbBytes / 1024 / 1024).toFixed(2)} MiB) | put p95=${putStats.p95.toFixed(2)}ms | read p95=${readStats.p95.toFixed(2)}ms | recall p50=${recallStats.p50.toFixed(2)}ms p95=${recallStats.p95.toFixed(2)}ms (${recallHits}/${sampleKeys.length})`,
      );

      return {
        records: count,
        bulkLoadMs,
        dbBytes,
        put: putStats,
        read: readStats,
        recall: recallStats,
        recallHits,
        recallQueries: sampleKeys.length,
      };
    } finally {
      await journal.close();
    }
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
}

async function main() {
  const args = process.argv.slice(2);
  let sizes = [100, 1000, 5000, 10000, 15000, 20000];
  let reps = 3;
  let cliQueries = 23;
  let outPath = join(ROOT, 'bench/perf/scale-windows-report.json');

  for (let i = 0; i < args.length; i++) {
    if (args[i] === '--sizes') sizes = args[++i].split(',').map(Number);
    else if (args[i] === '--reps') reps = Number(args[++i]);
    else if (args[i] === '--cli-queries') cliQueries = Number(args[++i]);
    else if (args[i] === '--out') outPath = resolve(args[++i]);
  }

  const cpuList = cpus();
  const report = {
    schema: 'second-brain-scale-eval/1',
    recordedAt: new Date().toISOString(),
    hardware: {
      cpu: cpuList[0]?.model?.trim() ?? 'unknown',
      logicalCores: cpuList.length,
      totalMemoryGiB: Number((totalmem() / 1024 ** 3).toFixed(2)),
      platform: platform(),
      release: release(),
      arch: arch(),
      bun: Bun.version,
    },
    sizes,
    reps,
    cliQueries,
    points: [] as ScalePointResult[],
  };

  for (const count of sizes) {
    console.error(`\n=== Running scale point N=${count} ===`);
    const kb = await benchmarkKb(count, reps, cliQueries);
    const journal = await benchmarkJournal(count);
    report.points.push({ records: count, kb, journal });
    mkdirSync(dirname(outPath), { recursive: true });
    writeFileSync(outPath, JSON.stringify(report, null, 2) + '\n');
  }

  console.log(`Wrote scale eval report to ${outPath}`);
}

await main();
