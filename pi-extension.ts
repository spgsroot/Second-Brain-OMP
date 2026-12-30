import type {ExtensionAPI, ExtensionContext} from '@earendil-works/pi-coding-agent';
import {StringEnum} from '@earendil-works/pi-ai';
import {Type, type TSchema} from 'typebox';
import {NativeClient, WORKER} from './rpc';
import {budget, history, mergeRecall, type Recall, type Trace} from './pi-history';

const optional = Type.Optional;
const text = (maxLength: number, minLength = 1) => Type.String({minLength, maxLength});
const digest = Type.String({pattern: '^[a-f0-9]{64}$'});
const uuid = Type.String({pattern: '^[0-9a-fA-F]{8}-(?:[0-9a-fA-F]{4}-){3}[0-9a-fA-F]{12}$'});
const support = {receipt: optional(digest), userEvidence: optional(text(384, 4))};
const fields = {
  summary: text(1024), next: text(512),
  refs: optional(Type.Array(Type.Object({id: text(512), revision: digest}), {maxItems: 4})),
  externalId: optional(text(128, 0)),
};
const expected = Type.Integer({minimum: 0});
const outcome = StringEnum(['unknown', 'observed'] as const);
const definitions: [string, string, TSchema][] = [
  ['brain_context', 'Search project Markdown. Read complete sources before applying procedures.', Type.Object({query: text(2048)})],
  ['brain_read', 'Read a source by id and optional revision, or an entry by key and optional request.', Type.Object({
    type: StringEnum(['source','entry'] as const), id: optional(text(512)), revision: optional(digest), key: optional(text(128)), request: optional(text(256)),
  })],
  ['brain_recall', 'Search project history. Omit query for recent records.', Type.Object({query: optional(text(512, 0))})],
  ['brain_remember', 'Save an exact quote, receipt, or sourced note. Empty arguments save the sole observation. For a mutable decision use a direct quote, decision subject/attribute, expected version and operation UUID. Read request project-decisions with that key before replacing.', Type.Object({
    quote: optional(text(384, 4)), note: optional(text(384, 4)), ...support,
    decision: optional(text(97)), expected: optional(expected), operation: optional(uuid),
  }, {additionalProperties: false})],
  ['brain_checkpoint', 'Save summary and next step. Quote input exactly or cite evidence. Read the current checkpoint before updating it.', Type.Object({
    ...fields, ...support, expected: optional(expected), operation: optional(uuid), outcome: optional(outcome),
  })],
  ['brain_propose', 'Propose a lesson with an exact excerpt and source revisions.', Type.Object({
    ...fields, key: uuid, expected, operation: uuid, outcome,
  })],
];

type State = {session: string; selected: string | null; paused: boolean; detached: boolean};
type Commit = {key: string; request: string; consolidated?: boolean; decision?: boolean; saved: true};
type Save = Commit | {saved: false; reason: string};
type Confirmation = {challenge: string; quote: string};
type Turn = {instructions: string; recent: Recall[]; trace?: Trace[]; paused: boolean; automatic?: Save;
  confirmation?: Confirmation; restored?: string; recovery?: string;
  captureReason?: string; readStatus?: string};
type Observation = {receipt: string; source: string; automatic?: Save; checkpoint?: Save};
const stateType = 'second-brain-scope-v1';

function restore(ctx: ExtensionContext): State {
  const session = ctx.sessionManager.getSessionId();
  const state: State = {session, selected: null, paused: false, detached: false};
  // Privacy opt-out is session-wide even when navigating to an older branch.
  for (const entry of ctx.sessionManager.getEntries()) {
    if (entry.type !== 'custom' || entry.customType !== stateType) continue;
    const data = entry.data as State;
    if (data?.session === session && data.paused) state.paused = true;
  }
  for (const entry of ctx.sessionManager.getBranch()) {
    if (entry.type !== 'custom' || entry.customType !== stateType) continue;
    const data = entry.data as State;
    if (data?.session !== session) continue;
    state.detached = data.detached === true;
    state.selected = !state.detached && typeof data.selected === 'string' ? data.selected : null;
  }
  return state;
}

type Semantic = {
  build(): Promise<unknown>;
  search(kind: 'entry'|'source', query: string, automatic?: boolean): Promise<Recall[]>;
  changed(row: {request:string; key:string}): void;
  remove(request:string,key:string): Promise<void>;
  close(): void | Promise<unknown>;
};
type Factory = (project:string, rpc:(data:Record<string,unknown>)=>Promise<unknown>) => Semantic;
export default function secondBrainPi(pi: ExtensionAPI) { install(pi); }

// The optional factory is supplied only by the separate experimental entry point.
export function install(pi: ExtensionAPI, factory?: Factory) {
  let semantic: Semantic | undefined;
  let state: State | undefined;
  let client: NativeClient | undefined;
  let ready: Promise<void> | undefined;
  let cwd: string | undefined;
  let active = false;
  let generation = 0;
  let warned = false;
  let input: {text: string; source: string} | undefined;
  let project = '';
  let recent: Recall[] = [];
  let trace: Trace[] = [];
  let block = history([]);
  let totalBytes = 0;
  let diagnostics: {read?: string; capture?: string; recovery?: string; write?: string; observation?: string; error?: string} = {};
  function resetHistory() {
    recent = []; trace = []; block = history([]); totalBytes = 0;
    diagnostics = {};
  }

  // Recall precedes capture (and RPC confirmation). Do not send the previous
  // version to the model on the very turn that replaced or resolved it.
  function invalidate(commit: Commit) {
    const index = recent.findIndex(row => row.request === commit.request && row.key === commit.key);
    if (index < 0) return;
    recent.splice(index, 1);
    trace.splice(index, 1);
    block = history(recent, trace);
  }

  async function close() {
    const old = client;
    client = ready = cwd = undefined;
    active = false;
    generation++;
    resetHistory();
    project = '';
    const cache = semantic;
    semantic = undefined;
    await Promise.allSettled([old?.close(), cache?.close()]);
  }
  function save(changes: Partial<State>) {
    if (!state || Object.entries(changes).every(([k,v]) => state![k as keyof State] === v)) return;
    if (changes.paused) { void semantic?.close(); semantic = undefined; }
    state = {...state, ...changes};
    pi.appendEntry(stateType, state);
  }
  function warning(ctx: ExtensionContext, error: unknown) {
    const code = (error as {code?: unknown} | undefined)?.code;
    diagnostics.error = typeof code === 'string' && /^[a-z_]{1,48}$/.test(code) ? code : 'unavailable';
    if (warned) return;
    warned = true;
    ctx.ui.notify(`Second Brain: ${diagnostics.error}. Check the worker build and project binding; see /brain preview.`, 'warning');
  }
  async function call<T>(ctx: ExtensionContext, cmd: string, data: Record<string, unknown> = {}): Promise<T> {
    if (!ctx.isProjectTrusted()) throw new Error('Project trust required');
    const session = ctx.sessionManager.getSessionId();
    if (!session || (cwd && cwd !== ctx.cwd) || (state && state.session !== session)) throw new Error('Memory scope changed; reload Pi');
    state ??= restore(ctx);
    if (client?.failed) await close();
    if (!client) {
      const config = process.env.PI_BRAIN_BINDING || process.env.OMP_BRAIN_BINDING;
      const concepts = process.env.PI_BRAIN_CONCEPTS ? JSON.parse(process.env.PI_BRAIN_CONCEPTS) : undefined;
      const current = new NativeClient([WORKER, '--memory']);
      client = current;
      cwd = ctx.cwd;
      const snapshot = state;
      ready = (async () => {
        const opened = await current.call<{project:string; vectorsLoaded?: boolean}>({cmd: 'runtime_open', host: 'pi', cwd, config, concepts, vectors: process.env.PI_BRAIN_VECTORS});
        if (current === client) project = opened.project;
        if (opened.vectorsLoaded === false) ctx.ui.notify('Second Brain: invalid vector file, using lexical search and concepts only.', 'warning');
        await current.call({cmd: 'runtime_restore', agent: 'pi', ...snapshot});
      })();
    }
    const current = client;
    try { await ready; } catch (error) { if (client === current) await close(); throw error; }
    if (current !== client || !ctx.isProjectTrusted()) throw new Error('Memory scope changed');
    if (!active && (cmd === 'runtime_observe' || cmd === 'runtime_confirm_rpc_quote' || (cmd === 'pi_tool' && ['brain_remember','brain_checkpoint','brain_propose'].includes(String(data.name))))) {
      throw new Error('Current evidence expired; wait for the next user turn');
    }
    try {
      return await current.call<T>({...data, cmd, session, agent: 'pi', cwd: ctx.cwd});
    } catch (error) {
      if (client === current && current.failed) await close();
      throw error;
    }
  }

  async function confirmQuote(ctx: ExtensionContext, {challenge, quote}: Confirmation, signal?: AbortSignal): Promise<Save | undefined> {
    const issued = generation;
    const session = ctx.sessionManager.getSessionId();
    const valid = () => active && generation === issued && ctx.isProjectTrusted() && ctx.mode === 'rpc'
      && session === ctx.sessionManager.getSessionId() && !signal?.aborted;
    if (!valid()) return;
    const accepted = await ctx.ui.confirm('Second Brain: save to project memory?', quote, {timeout: 15_000});
    if (!valid()) return;
    if (accepted !== true) return {saved:false, reason:'rpc-not-confirmed'};
    const result = await call<Save>(ctx, 'runtime_confirm_rpc_quote', {challenge});
    if (valid()) return result;
  }

  function experiment(ctx:ExtensionContext) {
    if (!factory || !client || state?.paused || !ctx.isProjectTrusted()) return;
    const owner = client;
    try {
      return semantic ??= factory(project, async data => {
        if (client !== owner || owner.failed || state?.paused) throw Error('scope changed');
        return call(ctx, 'runtime_semantic', data);
      });
    } catch { return undefined; }
  }
  for (const [name, description, parameters] of definitions) {
    pi.registerTool({name, label: name, description, parameters,
      async execute(_id, args, signal, _update, ctx) {
        signal?.throwIfAborted();
        let result = await call<Record<string, unknown>>(ctx, 'pi_tool', {name, args});
        if (name === 'brain_remember' && result.confirmation) {
          // The challenge is internal to the adapter; never forward it to the model.
          const confirmed = await confirmQuote(ctx, result.confirmation as Confirmation, signal);
          if (!confirmed) throw new Error('Memory confirmation expired');
          diagnostics.write = confirmed.saved ? 'saved' : confirmed.reason;
          result = confirmed;
        }
        const query = (args as {query?:string}).query;
        if (factory && query && (name === 'brain_recall' || name === 'brain_context')) {
          const kind = name === 'brain_context' ? 'source' : 'entry';
          const owner = client;
          const hits = await experiment(ctx)?.search(kind,query) ?? [];
          if (owner !== client || !ctx.isProjectTrusted()) throw Error('Memory session changed');
          signal?.throwIfAborted();
          if (hits.length && kind === 'source') result.semanticSources = hits.slice(0,5);
          if (hits.length && Array.isArray(result)) {
            const rows = result as Recall[];
            rows.splice(0,rows.length,...mergeRecall(rows,hits));
          }
        }
        if (factory && name === 'brain_remember' && result?.saved) experiment(ctx)?.changed({request:String(result.request),key:String(result.key)});
        if (result?.decision) resetHistory();
        else if (['brain_remember','brain_checkpoint','brain_propose'].includes(name) && typeof result.request === 'string') {
          save({selected: result.request});
          if (name === 'brain_checkpoint' && recent[0]?.key === 'checkpoint') {
            recent.shift(); trace.shift(); block = history(recent, trace);
          }
        }
        return {content: [{type: 'text' as const, text: JSON.stringify(result)}], details: {brainProject: project}};
      },
    });
  }
  pi.registerCommand('brain', {description: 'status | new | use REQUEST | leave | list | retract KEY VERSION [OPERATION] | export | preview | usage' + (factory ? ' | index' : ''),
    async handler(args, ctx) {
      if (args.trim() === 'preview') {
        if (!ctx.isProjectTrusted()) {ctx.ui.notify('Second Brain: project-untrusted', 'info'); return;}
        ctx.ui.notify(`${block.bytes}/${budget} bytes; turn ${totalBytes} bytes\n${block.stats.length ? JSON.stringify(block.stats) : 'No automatic history for this turn.'}\n${JSON.stringify(diagnostics)}`, 'info');
        return;
      }
      if (factory && args.trim() === 'index') {
        await call(ctx, 'runtime_command', {args:'usage'});
        try {
          const stats = await experiment(ctx)?.build();
          if (!stats) throw Error();
          ctx.ui.notify(JSON.stringify(stats),'info');
        } catch {ctx.ui.notify('Semantic index unavailable; lexical search remains active.', 'warning');}
        return;
      }
      const result = await call<{selected?: string | null}>(ctx, 'runtime_command', {args});
      if (/^(new|use|leave)\b/.test(args.trim())) {
        save({selected: result.selected ?? null, detached: args.trim() === 'leave'});
        resetHistory();
        active = false;
        generation++;
      }
      if (/^retract\s/.test(args.trim())) {
        resetHistory();
        if (state) await experiment(ctx)?.remove(state.selected ?? state.session,args.trim().split(/\s+/)[1]).catch(()=>{});
      }
      ctx.ui.notify(JSON.stringify(result), 'info');
    },
  });
  pi.on('input', async (event, ctx) => {
    generation++;
    input = event.streamingBehavior ? undefined : {text: event.text, source: event.source};
    // Check possible privacy directives before any downstream input transform.
    // The worker owns the actual grammar; this is only a conservative prefilter.
    const directPrivacy = ['rpc','interactive'].includes(event.source) && /(?:\bdo\s+not\b|\bdon['’]t\b|не\s+)/iu.test(event.text);
    if ((event.streamingBehavior || directPrivacy) && ctx.isProjectTrusted()) {
      active = false;
      resetHistory();
      try {
        const result = await call<{paused: boolean}>(ctx, 'runtime_interrupt', {prompt: event.text});
        save({paused: result.paused});
        if (result.paused) diagnostics.capture = 'opt-out';
      } catch (error) {
        // If privacy classification fails, a restarted worker must not resume
        // writing before the user starts a new session.
        if (directPrivacy && state?.session === ctx.sessionManager.getSessionId()) {
          save({paused: true});
          await close();
        }
        warning(ctx, error);
      }
    }
    return {action: 'continue'};
  });
  pi.on('before_agent_start', async (event, ctx) => {
    const prompt = event.messageType === 'user' ? event.prompt : '';
    const source = input?.text === prompt ? input.source : undefined;
    input = undefined;
    resetHistory();
    active = false;
    if (!ctx.isProjectTrusted()) return;
    const agentKind = source === 'interactive' ? 'pi-interactive' : source === 'rpc' && ctx.mode === 'rpc' ? 'pi-rpc' : 'pi-indirect';
    try {
      const autoRecall = process.env.PI_BRAIN_RECALL !== 'manual';
      const turn = await call<Turn>(ctx, 'runtime_turn', {prompt, agentKind, autoRecall});
      save({paused: turn.paused, ...(turn.restored ? {selected: turn.restored} : {})});
      diagnostics = {read:turn.readStatus, capture:turn.captureReason, recovery:turn.recovery, write:'none'};
      active = !!prompt;
      warned = false;
      let saved = turn.automatic;
      if (agentKind === 'pi-rpc' && turn.confirmation && !turn.paused) {
        saved = await confirmQuote(ctx, turn.confirmation);
        if (!saved) return;
      }
      if (saved?.saved) {
        diagnostics.write = saved.consolidated ? 'consolidated' : 'saved';
        if (!saved.decision) save({selected: saved.request});
        ctx.ui.notify(`Second Brain: saved ${saved.key}`, 'info');
        if (factory) experiment(ctx)?.changed(saved);
      } else if (saved) {
        diagnostics.write = saved.reason;
        ctx.ui.notify(`Second Brain: not saved (${saved.reason})`, 'info');
      }
      event.systemPromptOptions.appendSystemPrompt = [event.systemPromptOptions.appendSystemPrompt, turn.instructions].filter(Boolean).join('\n\n');
      // Older workers ignore autoRecall. Keep the adapter guard for them.
      if (autoRecall) {
        recent = turn.recent;
        trace = turn.trace ?? [];
        if (saved?.saved && !saved.consolidated) invalidate(saved);
        if (factory && prompt && !state?.detached && !turn.paused && recent.length < 5 && !recent.some(r=>r.key !== 'checkpoint')) {
          const owner = client;
          const hits = await experiment(ctx)?.search('entry',prompt,true) ?? [];
          if (client !== owner || !active) return;
          for (const hit of hits.filter(row => row.source !== 'agent-hypothesis').slice(0,5-recent.length)) {
            recent.push(hit);trace.push({channel:'semantic',ageSeconds:null});
          }
        }
        block = history(recent,trace);
      }
    } catch (error) { warning(ctx, error); }
  });
  pi.on('context', (event, ctx) => {
    if (!recent.length || !ctx.isProjectTrusted() || cwd !== ctx.cwd || state?.session !== ctx.sessionManager.getSessionId()) return;
    block = history(recent, trace, event.messages, project);
    if (!block.bytes) return;
    totalBytes += block.bytes;
    return {messages: [...event.messages, {role: 'custom' as const, customType: 'brain-recall', content: block.content, display: false, timestamp: 0}]};
  });
  pi.on('tool_result', async (event, ctx) => {
    if (!active || !['read','bash','edit','write'].includes(event.toolName) || !ctx.isProjectTrusted()) return;
    const content = event.content.filter(part => part.type === 'text');
    if (content.reduce((n, part) => n + Buffer.byteLength(part.text), 0) > 256_000) {
      diagnostics.observation = 'oversized'; return;
    }
    try {
      const {toolName, toolCallId, input, isError} = event;
      // Only pass the selector, never edits, write bodies or other tool arguments.
      const selector = toolName === 'bash' ? {command: input.command} : {path: input.path};
      const result = await call<Observation | null>(ctx, 'runtime_observe', {event: {toolName, toolCallId, input: selector, isError, content, revision: process.env.PI_BRAIN_REVISION}});
      if (!result) {diagnostics.observation = 'unsupported-or-excluded'; return;}
      diagnostics.observation = result.automatic?.saved ? (result.automatic.consolidated ? 'consolidated' : 'saved') : 'receipt-only';
      if (result.checkpoint) diagnostics.observation = result.checkpoint.saved ? 'checkpointed' : result.checkpoint.reason;
      if (result.checkpoint?.saved && !result.checkpoint.consolidated) invalidate(result.checkpoint);
      const saved = result.automatic;
      const selected = saved?.saved ? saved : result.checkpoint?.saved ? result.checkpoint : undefined;
      if (selected) save({selected: selected.request});
      if (saved?.saved && factory) experiment(ctx)?.changed(saved);
      const status = saved?.saved ? `\nMemory ${saved.consolidated ? 'consolidated' : 'saved'}: ${saved.key}` : '';
      return {content: [...event.content, {type: 'text' as const, text: `Project memory evidence: ${result.source}\nreceipt: ${result.receipt}${status}`}]};
    } catch (error) { warning(ctx, error); }
  });
  pi.on('agent_end', () => { active = false; generation++; });
  pi.on('session_compact', () => { resetHistory(); });
  pi.on('session_tree', async () => { await close(); state = input = undefined; });
  pi.on('session_shutdown', async () => { await close(); state = input = undefined; });
}
