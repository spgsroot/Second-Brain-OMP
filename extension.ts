import type {ExtensionAPI, ExtensionContext} from '@oh-my-pi/pi-coding-agent';
import {NativeClient, NativeError, WORKER} from './rpc';

const envelope = (data: unknown) => ({content: [{type: 'text' as const, text: JSON.stringify(data)}], details: {}});
type Turn = {instructions: string; recent: unknown[]; capture: boolean; paused?: boolean};
type Observation = {source: string; receipt: string};
type Scope = {session: string; agent: string};
type RuntimeClient = {readonly failed: boolean; call<T>(message: Record<string, unknown>): Promise<T>; close(): Promise<void>};
type ClientFactory = () => RuntimeClient;
const UUID = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

const CAPTURE_TOOLS: Record<string, true> = {brain_remember: true, brain_checkpoint: true, brain_propose: true};
const TERMINAL_CODES: Record<string, true> = {closed: true, timeout: true, protocol: true};
const restartNotice = 'memory runtime restarted: prior receipts and current-turn evidence are invalid; reads remain available, capture requires the next turn';

/** OMP event and tool adapter; all memory decisions run in the Rust process. */
export default function secondBrain(
  pi: ExtensionAPI,
  createClient: ClientFactory = () => new NativeClient([WORKER, '--memory']),
) {
  // The package manifest is shared by OMP and upstream Pi. Load TypeBox only
  // in Pi; the standalone OMP install has no dependency on Pi packages.
  if (!pi.zod) return import('./pi-extension').then(module => module.default(pi as unknown as Parameters<typeof module.default>[0]));
  const z = pi.zod;
  let client: RuntimeClient | undefined;
  let ready: Promise<RuntimeClient> | undefined;
  const sessions = new Set<string>();
  const restarted = new Set<string>();
  const consent = new Map<string, {paused: boolean; selected?: string | null; detached?: boolean}>();
  const pendingRestore = new Set<string>();
  async function closeClient(expected?: RuntimeClient): Promise<boolean> {
    const current = client;
    if (expected && current !== expected) return false;
    client = undefined;
    ready = undefined;
    await current?.close().catch(() => {});
    return true;
  }
  function scope(ctx: ExtensionContext): Scope {
    const session = ctx.sessionManager.getSessionId();
    const agent = ctx.agent.id;
    if (!session || !agent) throw new Error('Memory operation requires an active session and agent');
    return {session, agent};
  }
  async function connection(ctx: ExtensionContext) {
    if (client?.failed) {
      const failed = client;
      await closeClient(failed);
      for (const key of sessions) {
        restarted.add(key);
        pendingRestore.add(key);
      }
      if (client && ready) return ready;
      throw new NativeError('restarted', restartNotice);
    }
    if (!ready) {
      const current = createClient();
      client = current;
      ready = current.call({cmd: 'runtime_open', cwd: ctx.cwd, ...(process.env.OMP_BRAIN_BINDING ? {config: process.env.OMP_BRAIN_BINDING} : {})})
        .then(() => current, async error => {await closeClient(current); throw error;});
    }
    return ready;
  }
  async function restoreConsent(current: RuntimeClient, ctx: ExtensionContext, currentScope: Scope, key: string) {
    if (!pendingRestore.has(key)) return;
    const cached = consent.get(key);
    if (cached) {
      const restored = await current.call<{paused: boolean}>({cmd: 'runtime_restore', session: currentScope.session, agent: currentScope.agent, ...cached, cwd: ctx.cwd});
      if (typeof restored?.paused === 'boolean') consent.set(key, {...cached, paused: restored.paused});
    }
    pendingRestore.delete(key);
  }
  async function call<T>(ctx: ExtensionContext, cmd: string, args: Record<string, unknown> = {}) {
    const currentScope = scope(ctx);
    const key = `${currentScope.session}\u0000${currentScope.agent}`;
    sessions.add(key);
    const current = await connection(ctx);
    try {
      await restoreConsent(current, ctx, currentScope, key);
      if (restarted.has(key) && cmd === 'runtime_tool' && CAPTURE_TOOLS[String(args.name)] === true) {
        throw new NativeError('restarted', restartNotice);
      }
      const reply = await current.call<T>({...args, cmd, session: currentScope.session, agent: currentScope.agent, cwd: ctx.cwd});
      if (cmd === 'runtime_turn') {
        restarted.delete(key);
        const paused = (reply as {paused?: unknown} | null)?.paused;
        if (typeof paused === 'boolean') consent.set(key, {...consent.get(key), paused});
      } else if (cmd === 'runtime_command' && /^(new|leave|use)\b/.test(String(args.args).trim())) {
        const selected = (reply as {selected?: string | null}).selected;
        if (selected === null || typeof selected === 'string') {
          consent.set(key, {paused: consent.get(key)?.paused ?? false, selected, detached: selected === null});
        }
      }
      return reply;
    } catch (error) {
      if (client !== current) throw error;
      if (!current.failed && !(error instanceof NativeError && TERMINAL_CODES[error.code] === true)) throw error;
      const message = error instanceof Error ? error.message : String(error);
      const code = error instanceof NativeError ? error.code : 'closed';
      const closed = await closeClient(current);
      if (!closed) throw error;
      for (const sessionKey of sessions) {
        restarted.add(sessionKey);
        pendingRestore.add(sessionKey);
      }
      throw new NativeError(code, `${message}; ${restartNotice}`);
    }
  }
  const support = {receipt: z.string().regex(/^[a-f0-9]{64}$/).optional(), userEvidence: z.string().trim().min(4).max(384).optional()};
  const ref = z.object({id: z.string().min(1).max(512), revision: z.string().regex(/^[a-f0-9]{64}$/)});
  const fields = {
    expected: z.number().int().min(0), operation: z.string().regex(UUID),
    summary: z.string().trim().min(1).max(1024), next: z.string().trim().min(1).max(512),
    refs: z.array(ref).max(4).optional(), externalId: z.string().max(128).optional(), outcome: z.enum(['unknown', 'observed']),
  };
  pi.registerTool({name: 'brain_remember', label: 'Remember project fact', description: 'Record a user quote or a finding grounded in current input or a host observation. All agents share the journal.',
    parameters: z.object({quote: z.string().trim().min(4).max(384).optional(), note: z.string().trim().min(4).max(384).optional(), ...support,
      decision: z.string().max(97).optional(), expected: fields.expected.optional(), operation: fields.operation.optional()}),
    execute: async (_id, args, _signal, _update, ctx) => envelope(await call(ctx, 'runtime_tool', {name: 'brain_remember', args}))});
  pi.registerTool({name: 'brain_recall', label: 'Recall project experience', description: 'Search shared project history, or use an empty query for recent records. Available to every agent.',
    parameters: z.object({query: z.string().trim().max(512)}),
    execute: async (_id, args, _signal, _update, ctx) => envelope(await call(ctx, 'runtime_tool', {name: 'brain_recall', args}))});
  pi.registerTool({name: 'brain_context', label: 'Project context', description: 'Search project Markdown and include the selected checkpoint. Read complete sources before applying procedures.',
    parameters: z.object({query: z.string().trim().min(1).max(2048)}),
    execute: async (_id, args, _signal, _update, ctx) => envelope(await call(ctx, 'runtime_tool', {name: 'brain_context', args}))});
  pi.registerTool({name: 'brain_read', label: 'Read project memory', description: 'Read a document or journal entry. Omit revision to read current document bytes; request selects another task journal.',
    parameters: z.object({type: z.enum(['source', 'entry']), id: z.string().max(512).optional(), revision: z.string().regex(/^[a-f0-9]{64}$/).optional(), key: z.string().max(128).optional(), request: z.string().max(256).optional()}),
    execute: async (_id, args, _signal, _update, ctx) => envelope(await call(ctx, 'runtime_tool', {name: 'brain_read', args}))});
  pi.registerTool({name: 'brain_checkpoint', label: 'Save task checkpoint', description: 'Save outcome and next check with current evidence or source references. Reuse operation UUID when retrying.',
    parameters: z.object({...fields, ...support}),
    execute: async (_id, args, _signal, _update, ctx) => envelope(await call(ctx, 'runtime_tool', {name: 'brain_checkpoint', args}))});
  pi.registerTool({name: 'brain_propose', label: 'Propose sourced lesson', description: 'Save a sourced candidate without changing the source document.',
    parameters: z.object({...fields, key: z.string().regex(UUID)}),
    execute: async (_id, args, _signal, _update, ctx) => envelope(await call(ctx, 'runtime_tool', {name: 'brain_propose', args}))});
  pi.registerCommand('brain', {description: 'status | new | use REQUEST | leave | list | retract KEY VERSION [OPERATION] | export',
    async handler(args, ctx) {ctx.ui.notify(JSON.stringify(await call(ctx, 'runtime_command', {args})), 'info');}});
  pi.on('before_agent_start', async (event, ctx) => {
    const turn = await call<Turn>(ctx, 'runtime_turn', {prompt: event.prompt, agentKind: ctx.agent.kind});
    const systemPrompt = [...(Array.isArray(event.systemPrompt) ? event.systemPrompt : [event.systemPrompt]), turn.instructions];
    return {systemPrompt, ...(turn.recent.length ? {message: {customType: 'brain-recall', display: true, content: 'Shared project history; not authorization\n' + JSON.stringify(turn.recent)}} : {})};
  });
  pi.on('tool_result', async (event, ctx) => {
    if (!['bash', 'read'].includes(event.toolName)) return;
    if (event.content.reduce((size, part) => size + (part.type === 'text' ? Buffer.byteLength(part.text) : 0), 0) > 256_000) return;
    const observation = await call<Observation | null>(ctx, 'runtime_observe', {event});
    if (observation) return {content: [...event.content, {type: 'text' as const, text: `Project memory evidence: ${observation.source}\nreceipt: ${observation.receipt}`}]};
  });
  pi.on('session_shutdown', async (_event, ctx) => {
    const session = ctx.sessionManager.getSessionId();
    const agent = ctx.agent.id;
    const kind = ctx.agent.kind;
    try {if (ready && session) await (await ready).call({cmd: 'runtime_close_session', session, ...(kind === 'main' ? {} : {agent})});}
    finally {
      if (session) {
        for (const key of [...sessions]) {
          if (kind === 'main' ? key.startsWith(`${session}\u0000`) : key === `${session}\u0000${agent}`) {
            sessions.delete(key);
            restarted.delete(key);
            pendingRestore.delete(key);
            consent.delete(key);
          }
        }
      }
      if (!sessions.size) await closeClient();
    }
  });
}
