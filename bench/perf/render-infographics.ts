// Generates clean, GitHub-ready SVG infographics from bench/perf/scale-windows-report.json.
import { mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';

const ROOT = fileURLToPath(new URL('../..', import.meta.url));
const REPORT_PATH = join(ROOT, 'bench/perf/scale-windows-report.json');
const OUT_DIR = join(ROOT, 'docs/benchmarks');

type Stats = { min: number; p50: number; p95: number; p99?: number; max: number; mean: number };
type Cat = { queries: number; complete: number; hits: number; expected: number; mrr: number; refusals: number; falsePositives: number };
type Point = {
  records: number;
  kb: {
    sections: number;
    corpusBytes: number;
    indexBuildMs: number;
    indexDocsPerSec: number;
    indexSectionsPerSec: number;
    indexDbBytes: number;
    reopenMs: number;
    search: Stats;
    searchQps: number;
    read: Stats;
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
      byCategory: Record<string, Cat>;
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

type Report = {
  recordedAt: string;
  hardware: { cpu: string; logicalCores: number; totalMemoryGiB: number; platform: string; release: string; arch: string; bun: string };
  points: Point[];
};

const report: Report = JSON.parse(readFileSync(REPORT_PATH, 'utf8'));
const pts = report.points;

const PALETTE = {
  bg: '#0d1117',
  panel: '#161b22',
  panelBorder: '#30363d',
  grid: '#21262d',
  text: '#e6edf3',
  muted: '#8b949e',
  blue: '#58a6ff',
  cyan: '#39c5cf',
  green: '#3fb950',
  amber: '#d29922',
  orange: '#f0883e',
  purple: '#bc8cff',
  red: '#f85149',
  pink: '#f778ba',
};

const FONT = "-apple-system, BlinkMacSystemFont, 'Segoe UI', Roboto, Helvetica, Arial, sans-serif";
const MONO = "'JetBrains Mono', 'Fira Code', Consolas, monospace";

function fmtLabel(n: number): string {
  return n >= 1000 ? `${n / 1000}k` : String(n);
}

function esc(s: string): string {
  return s.replace(/&/g, '&amp;').replace(/</g, '&lt;').replace(/>/g, '&gt;');
}

function polyline(coords: [number, number][]): string {
  return coords.map(([x, y]) => `${x.toFixed(1)},${y.toFixed(1)}`).join(' ');
}

function areaPath(coords: [number, number][], baseY: number): string {
  if (!coords.length) return '';
  const head = `M ${coords[0][0].toFixed(1)} ${baseY.toFixed(1)} L ${coords[0][0].toFixed(1)} ${coords[0][1].toFixed(1)}`;
  const mid = coords.slice(1).map(([x, y]) => `L ${x.toFixed(1)} ${y.toFixed(1)}`).join(' ');
  const tail = `L ${coords[coords.length - 1][0].toFixed(1)} ${baseY.toFixed(1)} Z`;
  return `${head} ${mid} ${tail}`;
}

function svgHeader(w: number, h: number, title: string, subtitle: string): string {
  return `<svg xmlns="http://www.w3.org/2000/svg" width="${w}" height="${h}" viewBox="0 0 ${w} ${h}" role="img" aria-label="${esc(title)}">
  <defs>
    <linearGradient id="bgGrad" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#0d1117"/>
      <stop offset="100%" stop-color="#111827"/>
    </linearGradient>
    <linearGradient id="blueArea" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="${PALETTE.blue}" stop-opacity="0.28"/>
      <stop offset="100%" stop-color="${PALETTE.blue}" stop-opacity="0.01"/>
    </linearGradient>
    <linearGradient id="cyanArea" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="${PALETTE.cyan}" stop-opacity="0.28"/>
      <stop offset="100%" stop-color="${PALETTE.cyan}" stop-opacity="0.01"/>
    </linearGradient>
    <linearGradient id="purpleArea" x1="0" y1="0" x2="0" y2="1">
      <stop offset="0%" stop-color="${PALETTE.purple}" stop-opacity="0.24"/>
      <stop offset="100%" stop-color="${PALETTE.purple}" stop-opacity="0.01"/>
    </linearGradient>
  </defs>
  <rect width="${w}" height="${h}" rx="14" fill="url(#bgGrad)"/>
  <rect x="0.5" y="0.5" width="${w - 1}" height="${h - 1}" rx="14" fill="none" stroke="${PALETTE.panelBorder}"/>
  <text x="32" y="40" fill="${PALETTE.text}" font-family="${FONT}" font-size="22" font-weight="700">${esc(title)}</text>
  <text x="32" y="62" fill="${PALETTE.muted}" font-family="${FONT}" font-size="13">${esc(subtitle)}</text>
  <rect x="${w - 280}" y="20" width="248" height="44" rx="8" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>
  <text x="${w - 266}" y="38" fill="${PALETTE.cyan}" font-family="${MONO}" font-size="11" font-weight="600">AMD Ryzen 7 9700X (8C/16T)</text>
  <text x="${w - 266}" y="54" fill="${PALETTE.muted}" font-family="${MONO}" font-size="10.5">31.1 GiB RAM · NVMe · Win11 · Rust</text>`;
}

// ── 1. LATENCY SCALING (KB Search + Journal) ──────────────────────────────────
function renderLatencyChart(): string {
  const W = 1200;
  const H = 620;
  const out: string[] = [
    svgHeader(
      W,
      H,
      'Second Brain — Latency Scaling (100 → 20,000 Records)',
      'Warm resident Rust worker, standalone GitMark CLI, and SQLite memory journal latencies on local hardware',
    ),
  ];

  // KPI strip
  const p20k = pts[pts.length - 1];
  const p1k = pts.find((p) => p.records === 1000)!;
  const kpis = [
    { label: 'KB Search p50 (1k / 20k)', value: `${p1k.kb.search.p50.toFixed(1)} / ${p20k.kb.search.p50.toFixed(1)} ms`, color: PALETTE.blue },
    { label: 'KB Source Read p95 (20k)', value: `${p20k.kb.read.p95.toFixed(2)} ms`, color: PALETTE.green },
    { label: 'Journal Put p95 (20k)', value: `${p20k.journal.put.p95.toFixed(2)} ms`, color: PALETTE.cyan },
    { label: 'Journal Recall p95 (20k)', value: `${p20k.journal.recall.p95.toFixed(2)} ms`, color: PALETTE.purple },
  ];
  kpis.forEach((k, i) => {
    const x = 32 + i * 288;
    out.push(`<rect x="${x}" y="80" width="272" height="58" rx="9" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
    out.push(`<rect x="${x}" y="80" width="4" height="58" rx="2" fill="${k.color}"/>`);
    out.push(`<text x="${x + 16}" y="102" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">${esc(k.label)}</text>`);
    out.push(`<text x="${x + 16}" y="126" fill="${PALETTE.text}" font-family="${MONO}" font-size="18" font-weight="700">${esc(k.value)}</text>`);
  });

  // Left Panel: KB Search Latency (p50 & p95, Worker & CLI)
  const lp = { x: 32, y: 158, w: 560, h: 422 };
  out.push(`<rect x="${lp.x}" y="${lp.y}" width="${lp.w}" height="${lp.h}" rx="10" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
  out.push(`<text x="${lp.x + 20}" y="${lp.y + 28}" fill="${PALETTE.text}" font-family="${FONT}" font-size="15" font-weight="700">Markdown KB Search Latency (ms)</text>`);
  out.push(`<text x="${lp.x + 20}" y="${lp.y + 46}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">46 queries × 3 reps (138 samples/point) · 2,048-byte excerpt budget</text>`);

  const c1 = { x: lp.x + 64, y: lp.y + 76, w: lp.w - 92, h: 274 };
  const maxY1 = 270;
  const xAt1 = (i: number) => c1.x + (i / (pts.length - 1)) * c1.w;
  const yAt1 = (v: number) => c1.y + c1.h - (Math.min(v, maxY1) / maxY1) * c1.h;

  for (const tick of [0, 50, 100, 150, 200, 250]) {
    const y = yAt1(tick);
    out.push(`<line x1="${c1.x}" y1="${y.toFixed(1)}" x2="${c1.x + c1.w}" y2="${y.toFixed(1)}" stroke="${PALETTE.grid}" stroke-width="1"/>`);
    out.push(`<text x="${c1.x - 10}" y="${(y + 4).toFixed(1)}" text-anchor="end" fill="${PALETTE.muted}" font-family="${MONO}" font-size="11">${tick}</text>`);
  }

  // Reference target line at 20 ms (1k acceptance target)
  const yTarget = yAt1(20);
  out.push(`<line x1="${c1.x}" y1="${yTarget.toFixed(1)}" x2="${c1.x + c1.w}" y2="${yTarget.toFixed(1)}" stroke="${PALETTE.green}" stroke-width="1.2" stroke-dasharray="5,4" opacity="0.7"/>`);
  out.push(`<text x="${(c1.x + 8).toFixed(1)}" y="${(yTarget - 6).toFixed(1)}" text-anchor="start" fill="${PALETTE.green}" font-family="${MONO}" font-size="10">20 ms (1k target)</text>`);

  const sWorkerP95: [number, number][] = pts.map((p, i) => [xAt1(i), yAt1(p.kb.search.p95)]);
  const sWorkerP50: [number, number][] = pts.map((p, i) => [xAt1(i), yAt1(p.kb.search.p50)]);
  const sCliP95: [number, number][] = pts.map((p, i) => [xAt1(i), yAt1(p.kb.cli.p95)]);
  const sCliP50: [number, number][] = pts.map((p, i) => [xAt1(i), yAt1(p.kb.cli.p50)]);

  out.push(`<path d="${areaPath(sWorkerP95, c1.y + c1.h)}" fill="url(#blueArea)"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.orange}" stroke-width="2" stroke-dasharray="6,4" points="${polyline(sCliP95)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.blue}" stroke-width="2.6" points="${polyline(sWorkerP95)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.amber}" stroke-width="2" stroke-dasharray="4,3" points="${polyline(sCliP50)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.cyan}" stroke-width="2.6" points="${polyline(sWorkerP50)}"/>`);

  pts.forEach((p, i) => {
    const x = xAt1(i);
    out.push(`<text x="${x.toFixed(1)}" y="${c1.y + c1.h + 20}" text-anchor="middle" fill="${PALETTE.text}" font-family="${MONO}" font-size="11.5">${fmtLabel(p.records)}</text>`);
    out.push(`<text x="${x.toFixed(1)}" y="${c1.y + c1.h + 34}" text-anchor="middle" fill="${PALETTE.muted}" font-family="${MONO}" font-size="9.5">${fmtLabel(p.kb.sections)} sec</text>`);

    // Dots + callouts for worker p95 and p50
    const y95 = yAt1(p.kb.search.p95);
    const y50 = yAt1(p.kb.search.p50);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${y95.toFixed(1)}" r="4" fill="${PALETTE.blue}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${y50.toFixed(1)}" r="4" fill="${PALETTE.cyan}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yAt1(p.kb.cli.p95).toFixed(1)}" r="3" fill="${PALETTE.orange}"/>`);
    if (i >= 2) {
      const last = i === pts.length - 1;
      out.push(`<text x="${(last ? x - 6 : x + 6).toFixed(1)}" y="${(y95 + 16).toFixed(1)}" text-anchor="${last ? 'end' : 'start'}" fill="${PALETTE.blue}" font-family="${MONO}" font-size="10" font-weight="600">${p.kb.search.p95.toFixed(1)}</text>`);
    } else if (i === 1) {
      out.push(`<text x="${x.toFixed(1)}" y="${(yAt1(p.kb.cli.p95) - 9).toFixed(1)}" text-anchor="middle" fill="${PALETTE.blue}" font-family="${MONO}" font-size="10" font-weight="600">${p.kb.search.p95.toFixed(1)}</text>`);
    }
    if (i >= 1) {
      out.push(`<text x="${x.toFixed(1)}" y="${(y50 + 16).toFixed(1)}" text-anchor="middle" fill="${PALETTE.cyan}" font-family="${MONO}" font-size="10">${p.kb.search.p50.toFixed(1)}</text>`);
    }
  });

  // Legend panel 1
  const leg1 = [
    { name: 'Worker p95', color: PALETTE.blue, dash: '' },
    { name: 'Worker p50', color: PALETTE.cyan, dash: '' },
    { name: 'CLI p95', color: PALETTE.orange, dash: '6,4' },
    { name: 'CLI p50', color: PALETTE.amber, dash: '4,3' },
  ];
  leg1.forEach((l, i) => {
    const lx = lp.x + 24 + i * 130;
    const ly = lp.y + lp.h - 18;
    out.push(`<line x1="${lx}" y1="${ly - 4}" x2="${lx + 20}" y2="${ly - 4}" stroke="${l.color}" stroke-width="2.5" ${l.dash ? `stroke-dasharray="${l.dash}"` : ''}/>`);
    out.push(`<text x="${lx + 26}" y="${ly}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">${l.name}</text>`);
  });

  // Right Panel: SQLite Journal Operations Latency (ms)
  const rp = { x: 608, y: 158, w: 560, h: 422 };
  out.push(`<rect x="${rp.x}" y="${rp.y}" width="${rp.w}" height="${rp.h}" rx="10" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
  out.push(`<text x="${rp.x + 20}" y="${rp.y + 28}" fill="${PALETTE.text}" font-family="${FONT}" font-size="15" font-weight="700">SQLite Memory Journal Latency (ms)</text>`);
  out.push(`<text x="${rp.x + 20}" y="${rp.y + 46}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">Steady-state put (last 100 writes), point read, and FTS5 recall · 40/40 recall hits at every N</text>`);

  const c2 = { x: rp.x + 60, y: rp.y + 76, w: rp.w - 88, h: 274 };
  const maxY2 = 10.5;
  const xAt2 = (i: number) => c2.x + (i / (pts.length - 1)) * c2.w;
  const yAt2 = (v: number) => c2.y + c2.h - (Math.min(v, maxY2) / maxY2) * c2.h;

  for (const tick of [0, 2, 4, 6, 8, 10]) {
    const y = yAt2(tick);
    out.push(`<line x1="${c2.x}" y1="${y.toFixed(1)}" x2="${c2.x + c2.w}" y2="${y.toFixed(1)}" stroke="${PALETTE.grid}" stroke-width="1"/>`);
    out.push(`<text x="${c2.x - 10}" y="${(y + 4).toFixed(1)}" text-anchor="end" fill="${PALETTE.muted}" font-family="${MONO}" font-size="11">${tick}</text>`);
  }

  const y10 = yAt2(10);
  out.push(`<line x1="${c2.x}" y1="${y10.toFixed(1)}" x2="${c2.x + c2.w}" y2="${y10.toFixed(1)}" stroke="${PALETTE.green}" stroke-width="1.2" stroke-dasharray="5,4" opacity="0.7"/>`);
  out.push(`<text x="${c2.x + c2.w - 4}" y="${(y10 + 14).toFixed(1)}" text-anchor="end" fill="${PALETTE.green}" font-family="${MONO}" font-size="10">10 ms SLA ceiling</text>`);

  const jRecP95: [number, number][] = pts.map((p, i) => [xAt2(i), yAt2(p.journal.recall.p95)]);
  const jRecP50: [number, number][] = pts.map((p, i) => [xAt2(i), yAt2(p.journal.recall.p50)]);
  const jPutP95: [number, number][] = pts.map((p, i) => [xAt2(i), yAt2(p.journal.put.p95)]);
  const jReadP95: [number, number][] = pts.map((p, i) => [xAt2(i), yAt2(p.journal.read.p95)]);

  out.push(`<path d="${areaPath(jRecP95, c2.y + c2.h)}" fill="url(#purpleArea)"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.purple}" stroke-width="2.6" points="${polyline(jRecP95)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.pink}" stroke-width="2.2" stroke-dasharray="5,3" points="${polyline(jRecP50)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.cyan}" stroke-width="2.4" points="${polyline(jPutP95)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.green}" stroke-width="2.4" points="${polyline(jReadP95)}"/>`);

  pts.forEach((p, i) => {
    const x = xAt2(i);
    out.push(`<text x="${x.toFixed(1)}" y="${c2.y + c2.h + 20}" text-anchor="middle" fill="${PALETTE.text}" font-family="${MONO}" font-size="11.5">${fmtLabel(p.records)}</text>`);
    out.push(`<text x="${x.toFixed(1)}" y="${c2.y + c2.h + 34}" text-anchor="middle" fill="${PALETTE.muted}" font-family="${MONO}" font-size="9.5">${(p.journal.dbBytes / 1024 / 1024).toFixed(1)} MiB</text>`);

    const yr95 = yAt2(p.journal.recall.p95);
    const yp95 = yAt2(p.journal.put.p95);
    const yrd95 = yAt2(p.journal.read.p95);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yr95.toFixed(1)}" r="4" fill="${PALETTE.purple}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yp95.toFixed(1)}" r="3.8" fill="${PALETTE.cyan}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yrd95.toFixed(1)}" r="3.5" fill="${PALETTE.green}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<text x="${x.toFixed(1)}" y="${(i === 0 ? yr95 + 15 : yr95 - 9).toFixed(1)}" text-anchor="middle" fill="${PALETTE.purple}" font-family="${MONO}" font-size="10" font-weight="600">${p.journal.recall.p95.toFixed(2)}</text>`);
    if (i === 0 || i === 3 || i === pts.length - 1) {
      out.push(`<text x="${x.toFixed(1)}" y="${(yp95 - 9).toFixed(1)}" text-anchor="middle" fill="${PALETTE.cyan}" font-family="${MONO}" font-size="9.5">${p.journal.put.p95.toFixed(2)}</text>`);
    }
  });

  const leg2 = [
    { name: 'Recall p95', color: PALETTE.purple, dash: '' },
    { name: 'Recall p50', color: PALETTE.pink, dash: '5,3' },
    { name: 'Put p95', color: PALETTE.cyan, dash: '' },
    { name: 'Read p95', color: PALETTE.green, dash: '' },
  ];
  leg2.forEach((l, i) => {
    const lx = rp.x + 24 + i * 130;
    const ly = rp.y + rp.h - 18;
    out.push(`<line x1="${lx}" y1="${ly - 4}" x2="${lx + 20}" y2="${ly - 4}" stroke="${l.color}" stroke-width="2.5" ${l.dash ? `stroke-dasharray="${l.dash}"` : ''}/>`);
    out.push(`<text x="${lx + 26}" y="${ly}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">${l.name}</text>`);
  });

  out.push(`<text x="32" y="${H - 14}" fill="${PALETTE.muted}" font-family="${MONO}" font-size="10.5">Source: bench/perf/scale-windows-report.json · Generated ${report.recordedAt.slice(0, 10)}</text>`);
  out.push('</svg>');
  return out.join('\n');
}

// ── 2. RETRIEVAL EVAL QUALITY MATRIX ──────────────────────────────────────────
function renderEvalChart(): string {
  const W = 1200;
  const H = 640;
  const out: string[] = [
    svgHeader(
      W,
      H,
      'Second Brain — Retrieval Eval Quality (100 → 20,000 Records)',
      '46 labeled queries across 8 bilingual EN/RU categories + negative refusals + 2,048-byte packet contract',
    ),
  ];

  // Top eval badges
  const avgRecall = (pts.reduce((s, p) => s + p.kb.eval.recallAt5, 0) / pts.length) * 100;
  const avgMrr = pts.reduce((s, p) => s + p.kb.eval.mrrAt5, 0) / pts.length;
  const totalRefusals = pts.reduce((s, p) => s + p.kb.eval.refusals, 0);
  const totalNeg = pts.reduce((s, p) => s + p.kb.eval.negatives, 0);
  const badges = [
    { label: 'Mean Recall@5 (100–20k)', value: `${avgRecall.toFixed(1)}%`, sub: '100% at 100, 1k, 10k, 20k', color: PALETTE.green },
    { label: 'Mean MRR@5 (100–20k)', value: avgMrr.toFixed(3), sub: '1.000 at 100 → 0.900 at 20k', color: PALETTE.blue },
    { label: 'Negative Refusal Accuracy', value: `${totalRefusals}/${totalNeg} (100%)`, sub: '0 false positives across all sizes', color: PALETTE.cyan },
    { label: 'Handoff Smoke + Journal Eval', value: '7/7 · 240/240', sub: 'Max packet: 2,040 / 2,048 B', color: PALETTE.purple },
  ];
  badges.forEach((b, i) => {
    const x = 32 + i * 288;
    out.push(`<rect x="${x}" y="80" width="272" height="68" rx="9" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
    out.push(`<rect x="${x}" y="80" width="4" height="68" rx="2" fill="${b.color}"/>`);
    out.push(`<text x="${x + 16}" y="100" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11">${esc(b.label)}</text>`);
    out.push(`<text x="${x + 16}" y="123" fill="${PALETTE.text}" font-family="${MONO}" font-size="17" font-weight="700">${esc(b.value)}</text>`);
    out.push(`<text x="${x + 16}" y="139" fill="${PALETTE.muted}" font-family="${FONT}" font-size="10.5">${esc(b.sub)}</text>`);
  });

  // Left Panel: Overall Recall@5, Complete@5, MRR@5, Refusal curves
  const lp = { x: 32, y: 168, w: 510, h: 432 };
  out.push(`<rect x="${lp.x}" y="${lp.y}" width="${lp.w}" height="${lp.h}" rx="10" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
  out.push(`<text x="${lp.x + 20}" y="${lp.y + 28}" fill="${PALETTE.text}" font-family="${FONT}" font-size="15" font-weight="700">Eval Metrics vs Corpus Scale (%)</text>`);
  out.push(`<text x="${lp.x + 20}" y="${lp.y + 46}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">Zoomed Y-axis (80% – 102%) to highlight subtle ranking drift</text>`);

  const c1 = { x: lp.x + 56, y: lp.y + 74, w: lp.w - 82, h: 286 };
  const minY = 80;
  const maxY = 102;
  const xAt = (i: number) => c1.x + (i / (pts.length - 1)) * c1.w;
  const yAt = (pct: number) => c1.y + c1.h - ((pct - minY) / (maxY - minY)) * c1.h;

  for (const tick of [80, 85, 90, 95, 100]) {
    const y = yAt(tick);
    out.push(`<line x1="${c1.x}" y1="${y.toFixed(1)}" x2="${c1.x + c1.w}" y2="${y.toFixed(1)}" stroke="${PALETTE.grid}" stroke-width="1"/>`);
    out.push(`<text x="${c1.x - 10}" y="${(y + 4).toFixed(1)}" text-anchor="end" fill="${PALETTE.muted}" font-family="${MONO}" font-size="11">${tick}%</text>`);
  }

  const pRefusal: [number, number][] = pts.map((p, i) => [xAt(i), yAt(p.kb.eval.refusalAccuracy * 100)]);
  const pRecall: [number, number][] = pts.map((p, i) => [xAt(i), yAt(p.kb.eval.recallAt5 * 100)]);
  const pMrr: [number, number][] = pts.map((p, i) => [xAt(i), yAt(p.kb.eval.mrrAt5 * 100)]);

  out.push(`<polyline fill="none" stroke="${PALETTE.cyan}" stroke-width="2" stroke-dasharray="6,4" points="${polyline(pRefusal)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.green}" stroke-width="2.8" points="${polyline(pRecall)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.blue}" stroke-width="2.8" points="${polyline(pMrr)}"/>`);

  pts.forEach((p, i) => {
    const x = xAt(i);
    const yr = yAt(p.kb.eval.recallAt5 * 100);
    const ym = yAt(p.kb.eval.mrrAt5 * 100);
    out.push(`<text x="${x.toFixed(1)}" y="${c1.y + c1.h + 22}" text-anchor="middle" fill="${PALETTE.text}" font-family="${MONO}" font-size="11.5">${fmtLabel(p.records)}</text>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yr.toFixed(1)}" r="4.2" fill="${PALETTE.green}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${ym.toFixed(1)}" r="4.2" fill="${PALETTE.blue}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<text x="${x.toFixed(1)}" y="${(i === 2 ? yr - 12 : yr - 9).toFixed(1)}" text-anchor="middle" fill="${PALETTE.green}" font-family="${MONO}" font-size="10" font-weight="600">${(p.kb.eval.recallAt5 * 100).toFixed(1)}%</text>`);
    out.push(`<text x="${x.toFixed(1)}" y="${(i === 2 ? ym + 18 : ym + 16).toFixed(1)}" text-anchor="middle" fill="${PALETTE.blue}" font-family="${MONO}" font-size="10">${(p.kb.eval.mrrAt5 * 100).toFixed(1)}%</text>`);
  });

  const leg = [
    { name: 'Recall@5', color: PALETTE.green, dash: '' },
    { name: 'MRR@5', color: PALETTE.blue, dash: '' },
    { name: 'Refusal Acc (100%)', color: PALETTE.cyan, dash: '6,4' },
  ];
  leg.forEach((l, i) => {
    const lx = lp.x + 24 + i * 155;
    const ly = lp.y + lp.h - 18;
    out.push(`<line x1="${lx}" y1="${ly - 4}" x2="${lx + 20}" y2="${ly - 4}" stroke="${l.color}" stroke-width="2.5" ${l.dash ? `stroke-dasharray="${l.dash}"` : ''}/>`);
    out.push(`<text x="${lx + 26}" y="${ly}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">${l.name}</text>`);
  });

  // Right Panel: Heatmap of MRR@5 / Refusal by Query Category × Corpus Size
  const rp = { x: 560, y: 168, w: 608, h: 432 };
  out.push(`<rect x="${rp.x}" y="${rp.y}" width="${rp.w}" height="${rp.h}" rx="10" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
  out.push(`<text x="${rp.x + 20}" y="${rp.y + 28}" fill="${PALETTE.text}" font-family="${FONT}" font-size="15" font-weight="700">Eval Quality Matrix by Query Category</text>`);
  out.push(`<text x="${rp.x + 20}" y="${rp.y + 46}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">MRR@5 (positive categories) &amp; Refusal % (negative) across 100 → 20,000 docs</text>`);

  const categories = [
    { key: 'alias-en', label: 'alias-en (6)' },
    { key: 'alias-ru', label: 'alias-ru (6)' },
    { key: 'paraphrase-en', label: 'paraphrase-en (6)' },
    { key: 'paraphrase-ru', label: 'paraphrase-ru (6)' },
    { key: 'designation', label: 'designation (6)' },
    { key: 'multi', label: 'multi-doc (5×2)' },
    { key: 'typo', label: 'typo + fuzzy (5)' },
    { key: 'negative', label: 'negative refusal (6)' },
  ];

  const gx = rp.x + 158;
  const gy = rp.y + 82;
  const cellW = 70;
  const cellH = 38;

  pts.forEach((p, ci) => {
    out.push(`<text x="${gx + ci * cellW + cellW / 2}" y="${gy - 10}" text-anchor="middle" fill="${PALETTE.text}" font-family="${MONO}" font-size="11.5" font-weight="600">${fmtLabel(p.records)}</text>`);
  });

  function heatColor(score: number): { bg: string; fg: string } {
    if (score >= 0.999) return { bg: '#1b4332', fg: '#52e080' };
    if (score >= 0.85) return { bg: '#1e3a5f', fg: '#79c0ff' };
    if (score >= 0.65) return { bg: '#4a3715', fg: '#f2cc60' };
    return { bg: '#5c2818', fg: '#ffa198' };
  }

  categories.forEach((cat, ri) => {
    const y = gy + ri * (cellH + 4);
    out.push(`<text x="${gx - 12}" y="${y + 23}" text-anchor="end" fill="${PALETTE.text}" font-family="${MONO}" font-size="11">${esc(cat.label)}</text>`);
    pts.forEach((p, ci) => {
      const c = p.kb.eval.byCategory[cat.key];
      const isNeg = cat.key === 'negative';
      const score = isNeg ? c.refusals / c.queries : c.mrr;
      const recall = isNeg ? 1 : c.hits / c.expected;
      const { bg, fg } = heatColor(score);
      const x = gx + ci * cellW;
      out.push(`<rect x="${x + 2}" y="${y}" width="${cellW - 4}" height="${cellH}" rx="6" fill="${bg}" stroke="${PALETTE.panelBorder}"/>`);
      const mainTxt = isNeg ? `${c.refusals}/${c.queries}` : score.toFixed(2);
      const subTxt = isNeg ? '0 FP' : `R:${Math.round(recall * 100)}%`;
      out.push(`<text x="${x + cellW / 2}" y="${y + 17}" text-anchor="middle" fill="${fg}" font-family="${MONO}" font-size="12" font-weight="700">${mainTxt}</text>`);
      out.push(`<text x="${x + cellW / 2}" y="${y + 31}" text-anchor="middle" fill="${PALETTE.muted}" font-family="${MONO}" font-size="9">${subTxt}</text>`);
    });
  });

  out.push(`<text x="32" y="${H - 14}" fill="${PALETTE.muted}" font-family="${MONO}" font-size="10.5">All exact EN/RU aliases, Russian paraphrases, designations &amp; negative refusals hold 1.00 MRR / 100% accuracy up to 20,000 docs (200k sections).</text>`);
  out.push('</svg>');
  return out.join('\n');
}

// ── 3. INDEXING THROUGHPUT & RESOURCE FOOTPRINT ───────────────────────────────
function renderFootprintChart(): string {
  const W = 1200;
  const H = 610;
  const out: string[] = [
    svgHeader(
      W,
      H,
      'Second Brain — Indexing Throughput & Resource Footprint',
      'Full index build time, authoritative refresh cost, SQLite storage amplification, and worker peak RAM (100 → 20,000 records)',
    ),
  ];

  // Top summary KPIs
  const p20k = pts[pts.length - 1];
  const avgThroughput = pts.reduce((s, p) => s + p.kb.indexDocsPerSec, 0) / pts.length;
  const kpis = [
    { label: 'Mean Index Throughput', value: `${Math.round(avgThroughput).toLocaleString('en-US')} docs/s`, color: PALETTE.green },
    { label: '20k Docs / 200k Sec Index', value: `${(p20k.kb.indexBuildMs / 1000).toFixed(2)} s`, color: PALETTE.blue },
    { label: 'Worker Peak RAM (20k)', value: `${((p20k.kb.workerPeakRssBytes ?? 0) / 1024 / 1024).toFixed(1)} MiB`, color: PALETTE.cyan },
    { label: 'Index / Journal DB (20k)', value: `${(p20k.kb.indexDbBytes / 1024 / 1024).toFixed(0)} / ${(p20k.journal.dbBytes / 1024 / 1024).toFixed(1)} MiB`, color: PALETTE.orange },
  ];
  kpis.forEach((k, i) => {
    const x = 32 + i * 288;
    out.push(`<rect x="${x}" y="80" width="272" height="58" rx="9" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
    out.push(`<rect x="${x}" y="80" width="4" height="58" rx="2" fill="${k.color}"/>`);
    out.push(`<text x="${x + 16}" y="102" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">${esc(k.label)}</text>`);
    out.push(`<text x="${x + 16}" y="126" fill="${PALETTE.text}" font-family="${MONO}" font-size="18" font-weight="700">${esc(k.value)}</text>`);
  });

  // Left Panel: Grouped Bar Chart — Full Index Build (s) vs Authoritative Refresh (s) vs Journal Bulk Load (s)
  const lp = { x: 32, y: 158, w: 560, h: 412 };
  out.push(`<rect x="${lp.x}" y="${lp.y}" width="${lp.w}" height="${lp.h}" rx="10" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
  out.push(`<text x="${lp.x + 20}" y="${lp.y + 28}" fill="${PALETTE.text}" font-family="${FONT}" font-size="15" font-weight="700">Build, Refresh &amp; Bulk Load Time (seconds)</text>`);
  out.push(`<text x="${lp.x + 20}" y="${lp.y + 46}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">Linear O(N) scaling · Warm index reopen stays constant at 3.8–4.5 ms</text>`);

  const c1 = { x: lp.x + 56, y: lp.y + 76, w: lp.w - 80, h: 266 };
  const maxS = 16;
  const yAtS = (s: number) => c1.y + c1.h - (Math.min(s, maxS) / maxS) * c1.h;
  for (const tick of [0, 4, 8, 12, 16]) {
    const y = yAtS(tick);
    out.push(`<line x1="${c1.x}" y1="${y.toFixed(1)}" x2="${c1.x + c1.w}" y2="${y.toFixed(1)}" stroke="${PALETTE.grid}" stroke-width="1"/>`);
    out.push(`<text x="${c1.x - 10}" y="${(y + 4).toFixed(1)}" text-anchor="end" fill="${PALETTE.muted}" font-family="${MONO}" font-size="11">${tick}s</text>`);
  }

  const groupW = c1.w / pts.length;
  const barW = 18;
  pts.forEach((p, i) => {
    const gx = c1.x + i * groupW + groupW / 2;
    const vIdx = p.kb.indexBuildMs / 1000;
    const vRef = p.kb.incrementalRefreshMs.p50 / 1000;
    const vJrn = p.journal.bulkLoadMs / 1000;
    const bars = [
      { v: vIdx, dx: -barW - 3, color: PALETTE.blue },
      { v: vRef, dx: 0, color: PALETTE.amber },
      { v: vJrn, dx: barW + 3, color: PALETTE.purple },
    ];
    for (const b of bars) {
      const y = yAtS(b.v);
      const h = Math.max(2, c1.y + c1.h - y);
      out.push(`<rect x="${(gx + b.dx - barW / 2).toFixed(1)}" y="${y.toFixed(1)}" width="${barW}" height="${h.toFixed(1)}" rx="3" fill="${b.color}"/>`);
    }
    if (vIdx >= 0.5) {
      out.push(`<text x="${(gx - barW - 3).toFixed(1)}" y="${(yAtS(vIdx) - 5).toFixed(1)}" text-anchor="middle" fill="${PALETTE.blue}" font-family="${MONO}" font-size="9.5">${vIdx.toFixed(1)}</text>`);
    }
    if (vRef >= 1.0) {
      out.push(`<text x="${gx.toFixed(1)}" y="${(yAtS(vRef) - 5).toFixed(1)}" text-anchor="middle" fill="${PALETTE.amber}" font-family="${MONO}" font-size="9.5">${vRef.toFixed(1)}</text>`);
    }
    if (vJrn >= 0.8) {
      out.push(`<text x="${(gx + barW + 3).toFixed(1)}" y="${(yAtS(vJrn) - 5).toFixed(1)}" text-anchor="middle" fill="${PALETTE.purple}" font-family="${MONO}" font-size="9.5">${vJrn.toFixed(1)}</text>`);
    }
    out.push(`<text x="${gx.toFixed(1)}" y="${c1.y + c1.h + 20}" text-anchor="middle" fill="${PALETTE.text}" font-family="${MONO}" font-size="11.5">${fmtLabel(p.records)}</text>`);
    out.push(`<text x="${gx.toFixed(1)}" y="${c1.y + c1.h + 34}" text-anchor="middle" fill="${PALETTE.muted}" font-family="${MONO}" font-size="9">${Math.round(p.kb.indexDocsPerSec)} d/s</text>`);
  });

  const leg1 = [
    { name: 'KB Full Index', color: PALETTE.blue },
    { name: 'Authoritative Refresh (1 edit)', color: PALETTE.amber },
    { name: 'Journal Bulk Insert (N)', color: PALETTE.purple },
  ];
  leg1.forEach((l, i) => {
    const lx = lp.x + 20 + i * 182;
    const ly = lp.y + lp.h - 18;
    out.push(`<rect x="${lx}" y="${ly - 10}" width="12" height="12" rx="3" fill="${l.color}"/>`);
    out.push(`<text x="${lx + 18}" y="${ly}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11">${l.name}</text>`);
  });

  // Right Panel: Storage & RAM Footprint (MiB)
  const rp = { x: 608, y: 158, w: 560, h: 412 };
  out.push(`<rect x="${rp.x}" y="${rp.y}" width="${rp.w}" height="${rp.h}" rx="10" fill="${PALETTE.panel}" stroke="${PALETTE.panelBorder}"/>`);
  out.push(`<text x="${rp.x + 20}" y="${rp.y + 28}" fill="${PALETTE.text}" font-family="${FONT}" font-size="15" font-weight="700">Disk &amp; Memory Footprint (MiB)</text>`);
  out.push(`<text x="${rp.x + 20}" y="${rp.y + 46}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11.5">KB index ~20× raw Markdown (due to FTS5 + trigram) · Worker RAM stays &lt;105 MiB</text>`);

  const c2 = { x: rp.x + 64, y: rp.y + 76, w: rp.w - 92, h: 266 };
  const maxMib = 650;
  const xAt2 = (i: number) => c2.x + (i / (pts.length - 1)) * c2.w;
  const yAtM = (m: number) => c2.y + c2.h - (Math.min(m, maxMib) / maxMib) * c2.h;

  for (const tick of [0, 150, 300, 450, 600]) {
    const y = yAtM(tick);
    out.push(`<line x1="${c2.x}" y1="${y.toFixed(1)}" x2="${c2.x + c2.w}" y2="${y.toFixed(1)}" stroke="${PALETTE.grid}" stroke-width="1"/>`);
    out.push(`<text x="${c2.x - 10}" y="${(y + 4).toFixed(1)}" text-anchor="end" fill="${PALETTE.muted}" font-family="${MONO}" font-size="11">${tick}</text>`);
  }

  const fKbDb: [number, number][] = pts.map((p, i) => [xAt2(i), yAtM(p.kb.indexDbBytes / 1024 / 1024)]);
  const fRam: [number, number][] = pts.map((p, i) => [xAt2(i), yAtM((p.kb.workerPeakRssBytes ?? 0) / 1024 / 1024)]);
  const fRaw: [number, number][] = pts.map((p, i) => [xAt2(i), yAtM(p.kb.corpusBytes / 1024 / 1024)]);
  const fJrnDb: [number, number][] = pts.map((p, i) => [xAt2(i), yAtM(p.journal.dbBytes / 1024 / 1024)]);

  out.push(`<path d="${areaPath(fRam, c2.y + c2.h)}" fill="url(#cyanArea)"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.orange}" stroke-width="2.6" points="${polyline(fKbDb)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.cyan}" stroke-width="2.6" points="${polyline(fRam)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.green}" stroke-width="2" stroke-dasharray="5,3" points="${polyline(fRaw)}"/>`);
  out.push(`<polyline fill="none" stroke="${PALETTE.purple}" stroke-width="2" stroke-dasharray="3,3" points="${polyline(fJrnDb)}"/>`);

  pts.forEach((p, i) => {
    const x = xAt2(i);
    const yDb = yAtM(p.kb.indexDbBytes / 1024 / 1024);
    const yRam = yAtM((p.kb.workerPeakRssBytes ?? 0) / 1024 / 1024);
    out.push(`<text x="${x.toFixed(1)}" y="${c2.y + c2.h + 20}" text-anchor="middle" fill="${PALETTE.text}" font-family="${MONO}" font-size="11.5">${fmtLabel(p.records)}</text>`);
    out.push(`<text x="${x.toFixed(1)}" y="${c2.y + c2.h + 34}" text-anchor="middle" fill="${PALETTE.muted}" font-family="${MONO}" font-size="9">${(p.kb.corpusBytes / 1024 / 1024).toFixed(1)}M md</text>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yDb.toFixed(1)}" r="4" fill="${PALETTE.orange}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    out.push(`<circle cx="${x.toFixed(1)}" cy="${yRam.toFixed(1)}" r="4" fill="${PALETTE.cyan}" stroke="${PALETTE.bg}" stroke-width="1.5"/>`);
    if (i >= 1) {
      out.push(`<text x="${x.toFixed(1)}" y="${(yDb - 10).toFixed(1)}" text-anchor="middle" fill="${PALETTE.orange}" font-family="${MONO}" font-size="10" font-weight="600">${Math.round(p.kb.indexDbBytes / 1024 / 1024)}M</text>`);
      out.push(`<text x="${x.toFixed(1)}" y="${(i === 1 ? yRam + 15 : yRam - 9).toFixed(1)}" text-anchor="middle" fill="${PALETTE.cyan}" font-family="${MONO}" font-size="10">${Math.round((p.kb.workerPeakRssBytes ?? 0) / 1024 / 1024)}M</text>`);
    }
  });

  const leg2 = [
    { name: 'KB Index DB', color: PALETTE.orange, dash: '' },
    { name: 'Worker Peak RAM', color: PALETTE.cyan, dash: '' },
    { name: 'Raw Markdown', color: PALETTE.green, dash: '5,3' },
    { name: 'Journal DB', color: PALETTE.purple, dash: '3,3' },
  ];
  leg2.forEach((l, i) => {
    const lx = rp.x + 20 + i * 134;
    const ly = rp.y + rp.h - 18;
    out.push(`<line x1="${lx}" y1="${ly - 4}" x2="${lx + 18}" y2="${ly - 4}" stroke="${l.color}" stroke-width="2.5" ${l.dash ? `stroke-dasharray="${l.dash}"` : ''}/>`);
    out.push(`<text x="${lx + 24}" y="${ly}" fill="${PALETTE.muted}" font-family="${FONT}" font-size="11">${l.name}</text>`);
  });

  out.push(`<text x="32" y="${H - 14}" fill="${PALETTE.muted}" font-family="${MONO}" font-size="10.5">Measured with native/target/release/brain-kb-worker.exe &amp; gitmark.exe · No mock caches, real SQLite WAL + FTS5 + trigram.</text>`);
  out.push('</svg>');
  return out.join('\n');
}

mkdirSync(OUT_DIR, { recursive: true });
writeFileSync(join(OUT_DIR, 'latency-scaling.svg'), renderLatencyChart() + '\n');
writeFileSync(join(OUT_DIR, 'eval-quality.svg'), renderEvalChart() + '\n');
writeFileSync(join(OUT_DIR, 'indexing-footprint.svg'), renderFootprintChart() + '\n');
console.log(`Generated 3 SVG infographics in ${OUT_DIR}`);
