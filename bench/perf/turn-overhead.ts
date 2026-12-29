// Run with Bun after cargo build --release. No model, live project or external service.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {mkdirSync, mkdtempSync, realpathSync, rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {NativeClient, WORKER} from '../../rpc';

const root = realpathSync(mkdtempSync(join(tmpdir(), 'brain-turn-')));
const kbRoot = join(root, 'notes');
const stateDir = join(root, 'state');
const turn = {cmd: 'runtime_turn', cwd: root, session: 'perf', agent: 'pi', agentKind: 'pi-interactive'};
const samples = {auto: [] as number[], manual: [] as number[]};
const bytes = {auto: [] as number[], manual: [] as number[]};
const records = Number(process.argv[2] ?? 1000);
assert([1000,20000].includes(records));
const started = performance.now();
const worker = new NativeClient([process.argv[3] ?? WORKER, '--memory']);
try {
  mkdirSync(kbRoot);
  mkdirSync(stateDir, {mode: 0o700});
  await worker.call({cmd: 'runtime_open', host: 'pi', cwd: root,
    binding: {project: 'benchmark', kbRoot, stateDir, conversationMemory: true}});
  const coldMs = performance.now()-started;
  const indexing = performance.now();
  for (let i = 0; i < records; i++) {
    const result = await worker.call<{automatic: {saved: boolean}}>({...turn, autoRecall: false,
      prompt: `Remember: Rollback service ${i} requires staging checks`});
    assert.equal(result.automatic.saved, true);
  }
  const seedMs = Math.round(performance.now()-indexing);
  for (let i = 0; i < 320; i++) {
    for (const autoRecall of [i % 2 === 0, i % 2 !== 0]) {
      const mode = autoRecall ? 'auto' : 'manual';
      const started = performance.now();
      const reply = await worker.request({...turn, prompt: 'Как откатить сервис?', autoRecall});
      const elapsed = performance.now() - started;
      assert.equal((reply.result as {recent: unknown[]}).recent.length, autoRecall ? 5 : 0);
      if (i < 20) continue;
      samples[mode].push(elapsed);
      bytes[mode].push(Buffer.byteLength(JSON.stringify(reply)));
    }
  }
  const workerRssKiB = process.platform==='win32' ? null : Number(execFileSync('ps',['-o','rss=','-p',String(worker.pid)]));
  console.log(JSON.stringify({records,coldMs:+coldMs.toFixed(2),seedMs,workerRssKiB,bunRssKiB:Math.round(process.memoryUsage().rss/1024)}));
  for (const mode of ['auto', 'manual'] as const) {
    const times = samples[mode].sort((a,b) => a-b);
    const n = times.length;
    const percentile = (q: number) => +times[Math.ceil(n*q)-1].toFixed(3);
    console.log(JSON.stringify({mode, n, p50Ms: percentile(0.5), p95Ms: percentile(0.95),
      medianReplyBytes: bytes[mode].sort((a,b) => a-b)[n/2]}));
  }
} finally {
  try { await worker.close(); } finally { rmSync(root, {recursive: true, force: true}); }
}
