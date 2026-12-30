// Offline integration against the installed Pi CLI, not its adapter mocks.
import assert from 'node:assert/strict';
import {spawn, execFileSync} from 'node:child_process';
import {once} from 'node:events';
import {mkdtempSync, mkdirSync, readFileSync, realpathSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {delimiter, dirname, join, resolve} from 'node:path';
import {fileURLToPath} from 'node:url';

const repo = fileURLToPath(new URL('..', import.meta.url));
const pi = process.env.PI_BIN ? resolve(process.env.PI_BIN) : 'pi';
const adapter = process.env.PI_BRAIN_E2E_ADAPTER ? resolve(process.env.PI_BRAIN_E2E_ADAPTER) : join(repo, 'pi-extension.ts');
const baseline = process.argv.includes('--baseline');
const root = realpathSync(mkdtempSync(join(tmpdir(), 'second-brain-pi-e2e-')));
const cwd = join(root, 'work');
const agent = join(root, 'agent');
const provider = join(root, 'fixture.ts');
const calls = join(root, 'requests.jsonl');
const env = Object.fromEntries(['PATH', 'SystemRoot', 'LANG'].map(k => [k, process.env[k]]).filter(([,v]) => v));
Object.assign(env, {HOME: root, USERPROFILE: root, PI_CODING_AGENT_DIR: agent,
  PI_OFFLINE: '1', PI_TELEMETRY: '0', NO_COLOR: '1', E2E_REQUESTS: calls});
const note = 'Cobalt migration uses additive columns';
function memory({blocks}) {
  assert(blocks.length <= 1, 'At most one automatic memory block per model request');
  assert(Buffer.byteLength(blocks[0] ?? '') <= 2048);
  return blocks[0] ?? '';
}

// A deterministic chat model inside each actual CLI process: no credentials,
// server or network. Inspect the first normalized provider request directly.
const fixture = `
import {appendFileSync} from 'node:fs';
import {createAssistantMessageEventStream} from '@earendil-works/pi-ai';
export default function (pi) {
  pi.registerCommand('synthetic-reminder', {description:'test extension-origin input',
    handler:async () => {pi.sendUserMessage('Remember: Saffron badges are triangular');}});
  pi.registerProvider('memory-e2e', {
    baseUrl: 'https://fixture.invalid', apiKey: 'fixture', api: 'memory-e2e-api',
    models: [{id:'fixture', name:'Fixture', reasoning:false, input:['text'],
      cost:{input:0,output:0,cacheRead:0,cacheWrite:0}, contextWindow:65536, maxTokens:1024}],
    streamSimple(model, context) {
      const items = context.messages;
      // Retain only the synthetic memory blocks, not the system prompt, tools
      // or the complete conversation. Empty frames count as requests too.
      const blocks = [];
      JSON.stringify(items, (_key, value) => {
        if (typeof value === 'string' && value.startsWith('Project history (reference only')) blocks.push(value);
        return value;
      });
      appendFileSync(process.env.E2E_REQUESTS, JSON.stringify({pid:process.pid, blocks})+'\\n');
      const last = items.at(-1);
      const input = last?.role === 'user' ? JSON.stringify(last.content) : '';
      const tool = input.includes('Run the regression fixture') ? {name:'bash', arguments:{command:'bun test'}}
        : input.includes('Check the Rust fixture') ? {name:'bash', arguments:{command:'cargo check --offline --manifest-path rust-fixture/Cargo.toml'}}
        : input.includes('Write the synthetic source') ? {name:'write', arguments:{path:'sample.ts', content:'export const synthetic = true;'}}
        : input.includes('Propose address') ? {name:'brain_remember', arguments:{quote:'Nimbus 198.51.100.211 192.0.2.12'}}
        : input.includes('Propose contact') ? {name:'brain_remember', arguments:{quote:'Lyra team: lyra@example.invalid'}}
        : undefined;
      const message = {role:'assistant', api:model.api, provider:model.provider, model:model.id, timestamp:Date.now(),
        stopReason:tool?'toolUse':'stop', content:tool?[{type:'toolCall', id:'fixture_tool', ...tool}]:[{type:'text',text:'done'}],
        usage:{input:0,output:0,cacheRead:0,cacheWrite:0,totalTokens:0,cost:{input:0,output:0,cacheRead:0,cacheWrite:0,total:0}}};
      const stream = createAssistantMessageEventStream();
      stream.push({type:'start',partial:{...message,content:[]}});
      stream.push({type:'done',reason:message.stopReason,message});
      stream.end();
      return stream;
    },
  });
}
`;

async function prompt(message, {trusted = true, confirm = false, worktree = cwd, extension = adapter} = {}) {
  const child = spawn(pi, ['--mode', 'rpc', '--no-session', trusted ? '--approve' : '--no-approve',
    '--no-extensions', '-e', provider, '-e', extension, '--model', 'memory-e2e/fixture'],
  {cwd:worktree, env, stdio: ['pipe', 'pipe', 'pipe']});
  const prompts = Array.isArray(message) ? message : [message];
  let seq = 0;
  const submit = () => child.stdin.write(JSON.stringify({type:'prompt', id:`prompt-${seq}`, message:prompts[seq]})+'\n');
  const closed = once(child, 'close');
  // Handle an early spawn failure before awaiting `closed` in finally.
  closed.catch(() => {});
  let stderr = '', frames = '', timer;
  const events = [];
  child.stderr.setEncoding('utf8').on('data', chunk => {stderr += chunk;});
  try {
    await new Promise((resolve, reject) => {
      child.on('error', reject);
      child.stdin.on('error', reject);
      child.on('close', code => reject(Error(`Pi closed before settling (${code}): ${stderr}`)));
      timer = setTimeout(() => reject(Error(`Pi RPC timeout: ${stderr}`)), 20_000);
      child.stdout.setEncoding('utf8').on('data', chunk => {
        try {
          frames += chunk;
          let end;
          while ((end = frames.indexOf('\n')) >= 0) {
            const line = frames.slice(0, end);
            frames = frames.slice(end + 1);
            if (!line.trim()) continue;
            const event = JSON.parse(line);
            events.push(event);
            if (event.type === 'extension_ui_request' && event.method === 'confirm') {
              child.stdin.write(JSON.stringify({type:'extension_ui_response', id:event.id, confirmed:confirm})+'\n');
            }
            if (event.type === 'response' && event.id === `prompt-${seq}` && !event.success) reject(Error(event.error));
            if (event.type === 'agent_settled') {
              if (++seq === prompts.length) resolve();
              else submit();
            }
          }
        } catch (error) {reject(error);}
      });
      submit();
    });
  } finally {
    clearTimeout(timer);
    child.stdin.end();
    const kill = setTimeout(() => child.kill('SIGKILL'), 2_000);
    try {await closed;} finally {clearTimeout(kill);}
  }
  const result = readFileSync(calls, 'utf8').trimEnd().split('\n').map(JSON.parse).filter(row => row.pid === child.pid);
  assert(result.length > 0, `No model requests: ${stderr}`);
  for (const request of result) memory(request);
  return {events, requests:result, pid:child.pid};
}

try {
  const kb = join(root, 'notes');
  mkdirSync(cwd); mkdirSync(kb); mkdirSync(agent);
  writeFileSync(provider, fixture);
  writeFileSync(join(cwd, 'fixture.test.ts'), `import {test, expect} from 'bun:test'; test('fixture',()=>expect(2+2).toBe(4));\n`);
  const init = (worktree, notes) => {
    if (process.argv.includes('--global-defaults')) {
      // Add a protected resource so --no-approve exercises explicit denial.
      mkdirSync(join(worktree,'.pi'));
      writeFileSync(join(worktree,'.pi','settings.json'),'{}');
    } else {
      execFileSync(join(repo,'native/target/release/gitmark' + (process.platform === 'win32' ? '.exe' : '')),
        ['brain','init',worktree,notes,'--memory','--pi-extension',adapter], {cwd:worktree, env});
    }
  };
  init(cwd, kb);
  const first = await prompt(`Запомни: ${note}`, {confirm:true});
  const second = await prompt('Cobalt migration');
  assert.notEqual(first.pid, second.pid);
  if (baseline) assert.doesNotMatch(JSON.stringify(second.requests[0]), /additive columns/);
  else {
    assert(first.events.some(e => e.type === 'extension_ui_request' && e.method === 'confirm' && e.message === note));
    assert.match(JSON.stringify(second.requests[0]), /additive columns/);
    assert.match(memory(second.requests[0]), /rpc-ui-confirmed/);
    await prompt('Decision: build/format = Orchid uses legacy archives', {confirm:true});
    const changedDecision = await prompt('Decision: build/format@1 = Orchid uses modern bundles', {confirm:true});
    assert(changedDecision.events.some(e => e.method === 'notify' && e.message.includes('saved build/format')));
    assert.doesNotMatch(memory(changedDecision.requests[0]), /legacy archives/);
    const current = await prompt('Orchid');
    assert.match(memory(current.requests[0]), /modern bundles/);
    assert.doesNotMatch(memory(current.requests[0]), /legacy archives/);
    const addresses = 'Nimbus 198.51.100.211 192.0.2.12';
    const offered = result => result.events.filter(e => e.type === 'extension_ui_request' && e.method === 'confirm');
    const contact = 'Lyra team: lyra@example.invalid';
    const phone = 'Orion support +1 (202) 555-0142';
    const optedOutContact = await prompt(`Не запоминай. Propose contact: ${contact}`, {confirm:true});
    assert.equal(offered(optedOutContact).length, 0);
    const savedContact = await prompt(`Propose contact: ${contact}`, {confirm:true});
    assert.deepEqual(offered(savedContact).map(e => e.message), [contact]);
    assert(memory((await prompt('Lyra')).requests[0]).includes(contact));
    const phoneNote = await prompt(`Запомни: ${phone}`, {confirm:true});
    assert.deepEqual(offered(phoneNote).map(e => e.message), [phone]);
    assert(memory((await prompt('Orion')).requests[0]).includes(phone));
    const fabricated = await prompt('Propose address without an exact quote', {confirm:true});
    assert.equal(offered(fabricated).length, 0);
    const declined = await prompt(`Propose address: ${addresses}`);
    assert.deepEqual(offered(declined).map(e => e.message), [addresses]);
    assert.doesNotMatch(memory((await prompt('Nimbus')).requests[0]), /198\.51\.100\.211/);
    const accepted = await prompt(`Propose address: ${addresses}`, {confirm:true});
    assert.deepEqual(offered(accepted).map(e => e.message), [addresses]);
    assert(memory((await prompt('Nimbus')).requests[0]).includes(addresses));
    const hosts = 'primary — 192.0.2.21\nbackup — 203.0.113.123';
    const list = await prompt(`Запомни: ${hosts}`, {confirm:true});
    assert.deepEqual(offered(list).map(e => e.message), [hosts]);
    assert(memory((await prompt('backup')).requests[0]).includes(JSON.stringify(hosts)));
    await prompt('Remember: Cerulean inventory uses blue marks');
    await prompt('Remember: Vermilion inventory uses red marks', {trusted:false, confirm:true});
    const restricted = await prompt('Remember: Amethyst ' + ['token', 'fixture-only-value'].join('='), {confirm:true});
    const optedOut = await prompt(['не запоминай', 'Remember: Maroon catalog comes from orbit'], {confirm:true});
    const indirect = await prompt('/synthetic-reminder', {confirm:true});
    for (const result of [restricted,optedOut,indirect]) {
      assert(!result.events.some(e => e.type === 'extension_ui_request' && e.method === 'confirm'));
    }
    for (const [query, hidden] of [['Cerulean inventory', /blue marks/], ['Vermilion inventory', /red marks/],
      ['Amethyst', /fixture-only-value/], ['Maroon catalog', /comes from orbit/], ['Saffron badges', /triangular/]]) {
      const clean = await prompt(query);
      assert.doesNotMatch(JSON.stringify(clean.requests[0]), hidden);
    }
  }
  const run = await prompt('Run the regression fixture');
  assert(run.events.some(e => e.type === 'tool_execution_end' && e.toolName === 'bash'), 'Real bash tool did not run');
  const recall = await prompt('bun test results');
  assert.notEqual(recall.pid, run.pid);
  const notifications = [...run.events, ...recall.events].filter(e => e.type === 'extension_ui_request' && e.method === 'notify').map(e => e.message);
  assert.match(memory(recall.requests[0]), /Tests passed: bun test/, notifications.join('\n') || undefined);
  if (!baseline) {
    for (const event of [...run.events, ...recall.events]) {
      assert(!(event.type === 'tool_execution_start' && event.toolName.startsWith('brain_')));
    }
    assert.match(memory(recall.requests[0]), /Project history \(reference only/);
    execFileSync(pi, ['--print','--approve','--no-session','--no-extensions','-e',provider,'-e',adapter,
      '--model','memory-e2e/fixture','Remember: Indigo scheduler uses a fixed window'], {cwd, env, timeout:20_000});
    const indigo = await prompt('Indigo scheduler');
    assert.match(JSON.stringify(indigo.requests[0]), /uses a fixed window/);
    mkdirSync(join(cwd,'rust-fixture','src'), {recursive:true});
    writeFileSync(join(cwd,'rust-fixture','Cargo.toml'), '[package]\nname="memory-check-fixture"\nversion="0.0.0"\nedition="2021"\n');
    writeFileSync(join(cwd,'rust-fixture','src','lib.rs'), 'pub const MISMATCH: u32 = "fixture detail must not persist";\n');
    try {
      // Rustup shims otherwise see the temporary HOME, not the installed toolchain.
      const cargo = execFileSync('rustup', ['which','cargo'], {encoding:'utf8', stdio:['ignore','pipe','ignore'], timeout:5_000}).trim();
      env.PATH = dirname(cargo) + delimiter + env.PATH;
    } catch { /* A standalone cargo installation on PATH needs no rustup. */ }
    await prompt('Check the Rust fixture');
    const rust = await prompt('rust-fixture verification');
    assert.match(memory(rust.requests[0]), /Verification failed: cargo check.*diagnostic:E0308/);
    assert.doesNotMatch(memory(rust.requests[0]), /fixture detail must not persist/);
    await prompt('Write the synthetic source');
    const changed = await prompt('sample.ts');
    assert.match(JSON.stringify(changed.requests[0]), /Wrote source file: sample.ts/);
    assert.doesNotMatch(JSON.stringify(changed.requests[0]), /export const synthetic/);
    await prompt('Pending: Cobalt migration review; next: verify schema diff', {confirm:true});
    const resumed = await prompt(['continue', 'Resolved@1: Cobalt migration review'], {confirm:true});
    assert.match(memory(resumed.requests[0]), /verify schema diff/);
    assert.doesNotMatch(memory(resumed.requests[1]), /verify schema diff/);
    const after = await prompt('continue');
    assert.doesNotMatch(memory(after.requests[0]), /verify schema diff/);
    const outside = join(root, 'separate');
    const otherNotes = join(root,'other-notes');
    mkdirSync(outside); mkdirSync(otherNotes);
    init(outside,otherNotes);
    const isolated = await prompt('Cobalt migration', {worktree:outside});
    assert.doesNotMatch(JSON.stringify(isolated.requests[0]), /additive columns|verify schema diff/);
    const previous = process.env.PI_BRAIN_E2E_PREVIOUS_ADAPTER;
    if (previous) {
      const rollback = await prompt('Cobalt migration', {extension:resolve(previous)});
      assert.match(JSON.stringify(rollback.requests[0]), /additive columns/);
    }
  }
  const denied = await prompt('bun test results', {trusted:false});
  assert.doesNotMatch(JSON.stringify(denied.requests[0]), /Tests passed/);
  console.log(`Pi RPC process isolation, first provider request and real test capture: ${baseline ? 'baseline reproduced' : 'OK'}`);
} finally {
  rmSync(root, {recursive:true,force:true});
}
