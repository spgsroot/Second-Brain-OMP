// Run with Node >=22 and the path to the installed Pi coding-agent package.
// Exercises Pi's real loader, generated project entry point and release worker;
// no credentials, provider requests, global config or actual session files.
import assert from 'node:assert/strict';
import childProcess, {execFileSync} from 'node:child_process';
import {syncBuiltinESMExports} from 'node:module';
import {once} from 'node:events';
import {mkdtempSync, mkdirSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import {pathToFileURL} from 'node:url';

if (!process.argv[2]) throw new Error('Pass the installed @earendil-works/pi-coding-agent directory');
const root = mkdtempSync(join(tmpdir(), 'second-brain-pi-'));
const cwd = join(root, 'work');
const kb = join(root, 'notes');
const entries = [], notices = [];
const ctx = {cwd, isProjectTrusted: () => true, ui: {notify: (...args) => notices.push(args)},
  sessionManager: {getSessionId: () => 'test-session', getBranch: () => entries, getEntries: () => entries}};
let extension, worker;
const spawn = childProcess.spawn;
const emit = (event, data = {}) => extension.handlers.get(event)[0](data, ctx);
const tool = (name, args = {}) => extension.tools.get(name).definition.execute('call', args, undefined, undefined, ctx)
  .then(result => JSON.parse(result.content[0].text));
const command = args => extension.commands.get('brain').handler(args, ctx);
async function turn(prompt, source = 'interactive') {
  await emit('input', {text: prompt, source});
  const systemPromptOptions = {appendSystemPrompt: 'previous'};
  await emit('before_agent_start', {messageType: 'user', prompt, systemPromptOptions});
  assert.match(systemPromptOptions.appendSystemPrompt, /^previous\n\nAll agents/, JSON.stringify(notices));
}
function testResult(id, failed = false) {
  return emit('tool_result', {toolName: 'bash', toolCallId: id, input: {command: 'cargo test'},
    content: [{type: 'text', text: failed ? '1 failed' : '4 passed'}], isError: failed});
}
try {
  childProcess.spawn = function (path, args, options) {
    const child = spawn(path, args, options);
    if (String(path).includes('brain-kb-worker') && args?.includes('--memory')) worker = child;
    return child;
  };
  syncBuiltinESMExports();
  process.env.HOME = root;
  process.env.PI_CODING_AGENT_DIR = join(root, 'agent');
  delete process.env.OMP_BRAIN_BINDING;
  delete process.env.PI_BRAIN_BINDING;
  delete process.env.PI_BRAIN_RECALL;
  process.env.PI_BRAIN_CONCEPTS = JSON.stringify([['aurora','север']]);
  // Synthetic vectors test ranking, not the quality of a language model.
  process.env.PI_BRAIN_VECTORS = join(root, 'terms.vec');
  writeFileSync(process.env.PI_BRAIN_VECTORS, '3 2\naurora 1 0\npolar 0.97 0.08\nsummer 0 1\n');
  const {loadExtensions, createExtensionRuntime} = await import(pathToFileURL(resolve(process.argv[2], 'dist/core/extensions/loader.js')).href);
  mkdirSync(cwd); mkdirSync(kb);
  writeFileSync(join(kb, 'ops.md'), 'Aurora maintenance procedure.');
  const binary = resolve('native/target/release/gitmark' + (process.platform === 'win32' ? '.exe' : ''));
  execFileSync(binary, ['brain','init',cwd,kb,'--memory','--pi-extension',resolve('pi-extension.ts')]);
  async function load(path) {
    const runtime = createExtensionRuntime();
    runtime.appendEntry = (customType, data) => entries.push({type:'custom', customType, data});
    const result = await loadExtensions([path], cwd, undefined, runtime);
    assert.deepEqual(result.errors, []);
    extension = result.extensions[0];
    assert.equal(extension.tools.size, 6);
    assert(extension.commands.has('brain'));
  }
  await load(resolve('extension.ts'));
  await emit('session_shutdown');
  if (process.argv.includes('--semantic')) {
    await load(resolve('experiments/pi-semantic.ts'));
    await turn('Remember: Apollo uses the previous image');
    await command('index');
    assert.match(notices.at(-1)[0],/encodedFragments/,JSON.stringify(notices));
    const rows=await tool('brain_recall',{query:'undo rollout'});
    assert.equal(rows[0].quote,'Apollo uses the previous image');
    assert.equal((await tool('brain_context',{query:'undo rollout'})).semanticSources[0].id,'ops.md');
    console.log('Pi semantic adapter: OK');
    await emit('session_shutdown');
    entries.length=0;
  }
  const loader = join(cwd,'.pi/extensions/second-brain.ts');
  await load(loader);
  ctx.isProjectTrusted = () => false;
  await assert.rejects(tool('brain_recall'), /trust/);
  ctx.isProjectTrusted = () => true;
  await turn('Запомни: Aurora uses incremental backups');
  assert.equal((await tool('brain_recall',{query:'север'}))[0].quote, 'Aurora uses incremental backups');
  assert.equal((await tool('brain_context',{query:'север'})).results[0].id, 'ops.md');
  assert.equal((await tool('brain_context',{query:'polar'})).results[0].id, 'ops.md');
  assert.equal((await tool('brain_recall',{query:'polar'}))[0].quote, 'Aurora uses incremental backups');
  assert.deepEqual(await tool('brain_recall',{query:'summer'}), []);
  await turn('север');
  const transient = await emit('context', {messages: []});
  assert.match(transient.messages[0].content, /Aurora/);
  assert(Buffer.byteLength(transient.messages[0].content) <= 2048);
  assert(!JSON.stringify(entries).includes('Aurora'));
  await command('preview');
  const [preview] = JSON.parse(notices.at(-1)[0].split('\n')[1]);
  assert.equal(preview.channel,'expanded');
  assert.equal(preview.reason,'selected');
  assert(preview.ageSeconds >= 0);
  assert.doesNotMatch(notices.at(-1)[0], /Aurora|север/);
  const visible = await extension.tools.get('brain_recall').definition.execute('visible',{query:'север'},undefined,undefined,ctx);
  const msg = {...visible,role:'toolResult',toolName:'brain_recall'};
  const before = entries.length;
  for(let i=0;i<50;i++) assert.equal(await emit('context',{messages:[msg]}),undefined);
  assert.equal(entries.length,before);
  await command('preview');
  assert.match(notices.at(-1)[0],new RegExp(`turn ${Buffer.byteLength(transient.messages[0].content)} bytes`));
  assert.match(notices.at(-1)[0],/visible/);
  assert(await emit('context',{messages:[{...msg,details:{brainProject:'foreign'}}]}));
  assert(await emit('context',{messages:[]}));
  await turn('Run the suite');
  const first = await testResult('first');
  assert.match(first.content[1].text, /Memory saved/);
  const receipt = first.content[1].text.match(/receipt: (\w+)/)[1];
  assert.equal((await tool('brain_remember')).saved, true);
  assert.match((await testResult('second')).content[1].text, /Memory consolidated/);
  assert.equal((await tool('brain_recall',{query:'cargo'})).length, 1);
  await assert.rejects(tool('brain_remember'), /specify/);
  await emit('before_agent_start', {messageType:'custom',systemPromptOptions:{}});
  await assert.rejects(tool('brain_remember',{receipt}), /expired/);
  await turn('cargo');
  assert(!JSON.stringify(await emit('context',{messages:[]})).includes(receipt));
  await turn('Check migration state');
  await assert.rejects(tool('brain_remember',{receipt}), /receipt/);
  await assert.rejects(tool('brain_remember',{note:'A made up decision'}), /source/);
  const checkpoint = {summary:'Check migration state', next:'Read schema'};
  assert.equal((await tool('brain_checkpoint',checkpoint)).version,1);
  assert.equal((await tool('brain_checkpoint',checkpoint)).version,1);
  await assert.rejects(tool('brain_checkpoint',{...checkpoint,next:'Other step'}), /stale|version/);
  await tool('brain_read',{type:'entry',key:'checkpoint'});
  assert.equal((await tool('brain_checkpoint',{...checkpoint,next:'Other step'})).version,2);
  await turn('continue');
  const preCompact = entries.length;
  await emit('session_compact');
  assert.equal(await emit('context',{messages:[]}),undefined);
  assert.equal(entries.length,preCompact);
  await turn('continue');
  assert.match((await emit('context',{messages:[]})).messages[0].content,/Other step/);
  const longSummary = 'Проверка '.repeat(41).trim();
  await turn(longSummary);
  await tool('brain_read',{type:'entry',key:'checkpoint'});
  await tool('brain_checkpoint',{summary:longSummary, next:'ш'.repeat(512)});
  await turn('continue');
  const limited = (await emit('context',{messages:[]})).messages[0].content;
  assert(Buffer.byteLength(limited) <= 2048);
  assert.match(limited, /"requiresRead":true/);
  process.env.PI_BRAIN_RECALL = 'manual';
  // Check the actual worker response, not just the adapter's display guard.
  let frames = '';
  const capture = chunk => { frames += chunk; };
  worker.stdout.on('data', capture);
  try { await turn('Aurora'); } finally { worker.stdout.off('data', capture); }
  assert.deepEqual(JSON.parse(frames).result.recent, []);
  assert.equal(await emit('context',{messages:[]}), undefined);
  assert.equal((await tool('brain_recall',{query:'Aurora'})).length,1);
  delete process.env.PI_BRAIN_RECALL;
  await turn('Запомни: injected message','extension');
  assert.deepEqual(await tool('brain_recall',{query:'injected'}), []);
  await command('leave');
  assert(worker);
  if (process.argv.includes('--rss') && process.platform !== 'win32') {
    const rss = pid => Number(execFileSync('ps',['-o','rss=','-p',String(pid)]));
    console.log(JSON.stringify({piLoaderRssKiB:rss(process.pid),workerRssKiB:rss(worker.pid)}));
  }
  const stopped = once(worker, 'close');
  worker.kill('SIGKILL');
  await stopped;
  await turn('Aurora');
  assert.equal(await emit('context',{messages:[]}), undefined);
  await assert.rejects(tool('brain_remember',{quote:'Aurora'}), /no task selected/);
  await emit('session_shutdown');
  await load(loader);
  await turn('Aurora');
  assert.equal(await emit('context',{messages:[]}), undefined);
  assert.equal((await tool('brain_recall',{query:'Aurora'})).length,1);
  await command('new');
  await turn('Run the suite again');
  await emit('input', {source:'interactive', streamingBehavior:'steer', text:'не запоминай'});
  assert.equal(await testResult('interrupt'), undefined);
  await emit('session_shutdown');
  await load(loader);
  await turn('Запомни: declined record');
  assert.deepEqual(await tool('brain_recall',{query:'declined'}), []);
  await assert.rejects(tool('brain_remember',{quote:'declined record'}), /paused/);
  assert.deepEqual(notices.filter(([,kind]) => kind === 'warning'), []);
  await emit('session_shutdown');
  entries.length = 0;
  await load(loader);
  // A failed opening on the opt-out input must not lose consent when Pi
  // subsequently gets a working binding and the prompt has been transformed.
  const concepts = process.env.PI_BRAIN_CONCEPTS;
  process.env.PI_BRAIN_CONCEPTS = 'invalid';
  try { await emit('input', {source:'rpc', text:'не запоминай'}); }
  finally { process.env.PI_BRAIN_CONCEPTS = concepts; }
  assert.equal(entries.at(-1).data.paused, true);
  await emit('before_agent_start', {messageType:'user', prompt:'transformed', systemPromptOptions:{}});
  await turn('Remember: Citrine status is private');
  assert.deepEqual(await tool('brain_recall',{query:'Citrine'}), []);
  assert.equal(notices.filter(([,kind]) => kind === 'warning').length, 1);
  console.log('Pi loader, runtime, scoped consent, automatic memory and consolidation: OK');
} finally {
  try { if (extension) await emit('session_shutdown'); }
  finally {
    childProcess.spawn = spawn;
    syncBuiltinESMExports();
    rmSync(root, {recursive:true,force:true});
  }
}
