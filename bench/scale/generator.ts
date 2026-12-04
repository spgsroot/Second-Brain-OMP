// Deterministic invented Markdown corpus for the installed scale benchmark.
// No real names, recipients, paths, secrets or KB text. Writes only under the caller's temp root.
import { createHash } from 'node:crypto';
import { mkdirSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';

export type GeneratedDoc = {
  id: string;
  title: string;
  aliases: string[];
  body: string;
  text: string;
  revision: string;
  topicEn: string;
  topicRu: string;
  code: string;
  sections: number;
};

export type GeneratedLabel = { kind: string; query: string; expected: string[] };

export type GeneratedCorpus = {
  project: string;
  root: string;
  worktree: string;
  stateDir: string;
  docs: GeneratedDoc[];
  labels: GeneratedLabel[];
  files: Record<string, string>;
  rogue: { id: string; text: string; revision: string };
  corpusSha256: string;
  labelsSha256: string;
  bytes: number;
  sections: { min: number; max: number; total: number };
  distractors: number;
};

const ADJ_EN = [
  'amber', 'cobalt', 'cedar', 'juniper', 'saffron', 'onyx', 'willow', 'granite',
  'indigo', 'hazel', 'emerald', 'quartz', 'copper', 'silver', 'azure', 'crimson',
  'olive', 'sandy', 'ashen', 'rusty', 'sapphire', 'lilac', 'tar', 'snow',
  'solar', 'glass', 'topaz', 'coal', 'violet', 'crystal', 'moss', 'jade',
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

function sha256(text: string): string {
  return createHash('sha256').update(text).digest('hex');
}

function sectionParagraphs(doc: {
  topicEn: string;
  topicRu: string;
  code: string;
  lane: number;
  revision: string;
}): [string, string][] {
  const { topicEn, topicRu, code, lane, revision } = doc;
  return [
    ['Scope', `This synthetic runbook applies only to ${topicEn} (${topicRu}) in lane L${lane}. It contains invented benchmark facts and no production guidance.`],
    ['Prerequisites', `Confirm the inventory record for ${topicEn} and compare the current certificate fingerprint with the handover note before any change.`],
    ['Certificate rotation', `Replace the certificate for ${topicEn} during the maintenance window, then verify the trust chain and record the serial.`],
    ['Queue drain', `Drain pending messages for ${topicRu} and stop if the oldest item exceeds the age limit for lane L${lane}.`],
    ['Reporting', `Record the designation ${code} and the observed result in the handover note. Do not include unrelated project data.`],
    ['Verification', `Run the verification probe for ${topicEn}. A mismatch between the observed and expected response blocks the rollout.`],
    ['Stop conditions', 'Do not retry when the outcome is unknown. Escalate with the original evidence and keep the previous revision.'],
    ['Recovery', `If verification fails, restore the last confirmed snapshot for ${topicEn} and keep traffic on the standby path.`],
    ['Cache warmup', `Warm the read cache for ${topicRu}, then compare the measured latency with the previous checkpoint.`],
    ['Related runbooks', `Other lanes use different names. Do not apply the ${topicEn} procedure outside its approved scope.`],
    ['Change history', `Synthetic revision ${revision.slice(0, 12)}; content invented for benchmark reproducibility.`],
    ['Contacts', 'Fixture owner: benchmark-owner. No real recipients, credentials or external services.'],
  ];
}

function makeDoc(root: string, index: number): GeneratedDoc {
  const topicEn = `${ADJ_EN[index % ADJ_EN.length]} ${NOUN_EN[Math.floor(index / ADJ_EN.length) % NOUN_EN.length]}`;
  const topicRu = `${ADJ_RU[index % ADJ_RU.length]} ${NOUN_RU[Math.floor(index / ADJ_RU.length) % NOUN_RU.length]}`;
  const code = `ZQ${(index + 1).toString(36).toUpperCase().padStart(3, '0')}X`;
  const kind = KINDS[index % KINDS.length];
  const title = `${topicEn} ${kind}`;
  const lane = index % 10;
  const description = `Synthetic runbook for ${topicEn} (${topicRu}) in lane L${lane}; designation ${code}.`;
  const aliases = [topicEn, topicRu, code];
  const frontmatter = [
    '---',
    'status: active',
    `title: ${JSON.stringify(title)}`,
    `description: ${JSON.stringify(description)}`,
    `aliases: [${aliases.map((alias) => JSON.stringify(alias)).join(', ')}]`,
    `tags: [${JSON.stringify('runbook')}, ${JSON.stringify(kind.split(' ')[0])}, ${JSON.stringify(`lane-${lane}`)}]`,
    'node_type: runbook',
    'updated: "2026-09-01"',
    'stale_after: "2030-01-01"',
    '---',
    '',
    '',
  ].join('\n');
  const count = 8 + (index % 5);
  const body = [`# ${title}`, '', ...sectionParagraphs({ topicEn, topicRu, code, lane, revision: code }).slice(0, count)
    .flatMap(([heading, text]) => [`## ${heading}`, text, '']),
  ].join('\n');
  const text = frontmatter + body;
  const id = `runbooks/lane-${lane}/${String(index).padStart(4, '0')}-${topicEn.toLowerCase().replace(/[^a-z0-9]+/g, '-').replace(/^-|-$/g, '')}.md`;
  const file = join(root, id);
  mkdirSync(dirname(file), { recursive: true, mode: 0o700 });
  writeFileSync(file, text, { mode: 0o600 });
  return {
    id,
    title,
    aliases,
    body,
    text,
    revision: sha256(text),
    topicEn,
    topicRu,
    code,
    sections: count,
  };
}

function typo(value: string): string {
  const words = value.split(' ');
  const at = Math.max(1, Math.floor((words[1] ?? words[0]).length / 2));
  if (words.length > 1) words[1] = words[1].slice(0, at) + words[1].slice(at + 1);
  else words[0] = words[0].slice(0, at) + words[0].slice(at + 1);
  return words.join(' ');
}

function labelsFor(docs: GeneratedDoc[]): GeneratedLabel[] {
  const labels: GeneratedLabel[] = [];
  const add = (kind: string, query: string, expected: string[]) => labels.push({ kind, query, expected });
  for (let i = 0; i < 6; i++) add('alias-en', docs[i].topicEn, [docs[i].id]);
  for (let i = 6; i < 12; i++) add('alias-ru', docs[i].topicRu, [docs[i].id]);
  for (let i = 12; i < 18; i++) add('paraphrase-en', `how do I rotate the ${docs[i].topicEn} certificate without breaking the queue`, [docs[i].id]);
  for (let i = 18; i < 24; i++) add('paraphrase-ru', `${docs[i].topicRu}: как обновить сертификат и не сломать очередь`, [docs[i].id]);
  for (let i = 24; i < 30; i++) add('designation', docs[i].code, [docs[i].id]);
  for (let i = 30; i < 35; i++) add('typo', `${typo(docs[i].topicEn)} ${docs[i].code} certificate`, [docs[i].id]);
  for (let i = 35; i < 45; i += 2) add('multi', `${docs[i].topicEn} and ${docs[i + 1].topicEn} verification status`, [docs[i].id, docs[i + 1].id]);
  for (let i = 0; i < 6; i++) {
    const query = `qzv${sha256(`negative:${i}`).slice(0, 12)}`;
    add('negative', query, []);
  }
  return labels;
}

export function generate(root: string, count: number, project: string): GeneratedCorpus {
  if (!Number.isInteger(count) || count < 50 || count > ADJ_EN.length * NOUN_EN.length) {
    throw new Error('scale fixture: unsupported document count');
  }
  mkdirSync(root, { recursive: true, mode: 0o700 });
  const worktree = join(root, '..', 'worktree');
  const stateDir = join(root, '..', 'state');
  mkdirSync(worktree, { recursive: true, mode: 0o700 });
  mkdirSync(stateDir, { recursive: true, mode: 0o700 });
  const docs: GeneratedDoc[] = [];
  for (let i = 0; i < count; i++) docs.push(makeDoc(root, i));
  const labels = labelsFor(docs);
  for (const label of labels) {
    if (label.expected.some((id) => !docs.some((doc) => doc.id === id))) throw new Error('scale fixture: missing label document');
    if (!label.expected.length && docs.some((doc) => doc.text.includes(label.query))) {
      throw new Error('scale fixture: negative query is present in corpus');
    }
  }
  const rogueText = [
    '---',
    'status: active',
    'title: Unapproved fixture',
    'aliases: ["forbiddenquasar"]',
    '---',
    '',
    '# Unapproved fixture',
    'This file exists in the root but is not in the approved binding.',
    '',
  ].join('\n');
  writeFileSync(join(root, 'rogue.md'), rogueText, { mode: 0o600 });
  const files = Object.fromEntries(docs.map((doc) => [doc.id, doc.revision]));
  return {
    project,
    root,
    worktree,
    stateDir,
    docs,
    labels,
    files,
    rogue: { id: 'rogue.md', text: rogueText, revision: sha256(rogueText) },
    corpusSha256: sha256(JSON.stringify(docs.map((doc) => [doc.id, doc.revision]))),
    labelsSha256: sha256(JSON.stringify(labels)),
    bytes: docs.reduce((total, doc) => total + Buffer.byteLength(doc.text), 0),
    sections: {
      min: Math.min(...docs.map((doc) => doc.sections)),
      max: Math.max(...docs.map((doc) => doc.sections)),
      total: docs.reduce((total, doc) => total + doc.sections, 0),
    },
    distractors: docs.filter((doc) => !labels.some((label) => label.expected.includes(doc.id))).length,
  };
}
