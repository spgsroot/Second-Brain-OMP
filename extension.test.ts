import {expect, test} from 'bun:test';
import type {ExtensionAPI} from '@oh-my-pi/pi-coding-agent';
import secondBrain from './extension';
import {NativeError} from './rpc';

type Schema = ((...args: unknown[]) => Schema) & {[key: string]: (...args: unknown[]) => Schema};
// Test seam: a minimal zod-shaped stub; extension tests never parse user input.
const schema = new Proxy(function () {}, {
  get: () => (..._args: unknown[]) => schema,
  apply: () => schema,
}) as unknown as Schema;
const zod = new Proxy({}, {
  get: () => (..._args: unknown[]) => schema,
}) as unknown as Record<string, (...args: unknown[]) => Schema>; // test seam: zod stub only

class FakeClient {
  failed = false;
  closed = false;
  calls: Record<string, unknown>[] = [];
  constructor(private readonly handle: (message: Record<string, unknown>) => Promise<unknown> | unknown) {}
  async call<T>(message: Record<string, unknown>): Promise<T> {
    this.calls.push(message);
    return await this.handle(message) as T;
  }
  async close(): Promise<void> {
    this.closed = true;
  }
}

function harness(clients: FakeClient[]) {
  const tools = new Map<string, {execute: (...args: unknown[]) => Promise<unknown>}>();
  const handlers = new Map<string, (...args: unknown[]) => Promise<unknown>>();
  const pi = {
    zod,
    registerTool: (tool: {name: string; execute: (...args: unknown[]) => Promise<unknown>}) => tools.set(tool.name, tool),
    registerCommand: () => {},
    on: (name: string, handler: (...args: unknown[]) => Promise<unknown>) => handlers.set(name, handler),
  };
  // test seam: harness supplies only the extension API surface used here.
  secondBrain(pi as unknown as ExtensionAPI, () => clients.shift()!);
  const ctx = {cwd: '/tmp', sessionManager: {getSessionId: () => 'session'}, agent: {id: 'child', kind: 'sub'}};
  return {ctx, tools, handlers};
}

test('opt-out consent is restored before the next turn after worker death', async () => {
  let paused = false;
  const first = new FakeClient(message => {
    if (message.cmd === 'runtime_open') return {};
    if (message.cmd === 'runtime_turn') return {instructions: '', recent: [], capture: false, paused: true};
    if (message.cmd === 'runtime_tool') {
      first.failed = true;
      throw new NativeError('closed', 'worker gone');
    }
    return {};
  });
  const second = new FakeClient(message => {
    if (message.cmd === 'runtime_open') return {};
    if (message.cmd === 'runtime_restore') {
      paused = message.paused === true;
      return {paused};
    }
    if (message.cmd === 'runtime_turn') return {instructions: '', recent: [], capture: !paused, paused};
    if (message.cmd === 'runtime_tool' && message.name === 'brain_remember' && paused) {
      throw new NativeError('paused', 'recording paused at user request');
    }
    return {};
  });
  const {ctx, tools, handlers} = harness([first, second]);
  const turn = handlers.get('before_agent_start')!;
  await turn({prompt: 'do not remember this', systemPrompt: ['base']}, ctx);
  await expect(tools.get('brain_remember')!.execute('id', {quote: 'hunter2'}, undefined, undefined, ctx)).rejects.toMatchObject({code: 'closed'});
  await turn({prompt: 'next turn', systemPrompt: ['base']}, ctx);
  expect(second.calls.map(call => call.cmd)).toEqual(['runtime_open', 'runtime_restore', 'runtime_turn']);
  expect(second.calls[1].paused).toBe(true);
  await expect(tools.get('brain_remember')!.execute('id', {quote: 'hunter2'}, undefined, undefined, ctx)).rejects.toMatchObject({code: 'paused'});
});

test('a stale failed call cannot close a replacement worker', async () => {
  const {promise: pending, reject: rejectFirst} = Promise.withResolvers<unknown>();
  const first = new FakeClient(message => {
    if (message.cmd === 'runtime_open') return {};
    if (message.cmd === 'runtime_tool') return pending;
    return {};
  });
  const second = new FakeClient(message => {
    if (message.cmd === 'runtime_open') return {};
    if (message.cmd === 'runtime_tool') return {ok: true};
    return {};
  });
  const {ctx, tools} = harness([first, second]);
  const recall = tools.get('brain_recall')!;
  const stale = recall.execute('id', {query: ''}, undefined, undefined, ctx);
  first.failed = true;
  await expect(recall.execute('id', {query: ''}, undefined, undefined, ctx)).rejects.toMatchObject({code: 'restarted'});
  await expect(recall.execute('id', {query: ''}, undefined, undefined, ctx)).resolves.toBeDefined();
  rejectFirst(new NativeError('closed', 'old worker'));
  await expect(stale).rejects.toMatchObject({code: 'closed'});
  expect(second.closed).toBe(false);
});
