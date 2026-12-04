// Persistent Rust RPC bridge. All journal storage, validation, hashing and
// recovery live in native/src/journal.rs; this module only owns one resident
// worker per binding and maps the RPC envelope to the public Journal contract.

import {randomUUID} from 'node:crypto';
import {NativeClient, NativeError, WORKER} from './rpc';
import type {Binding, Entry, Journal, Put} from './contracts';

export type JournalErrorCode =
  | 'validation_error' | 'revision_conflict' | 'operation_conflict' | 'retracted'
  | 'binding_unavailable' | 'storage_unavailable' | 'revocation_log_unavailable';

const ERROR_CODES: Record<JournalErrorCode, true> = {
  validation_error: true, revision_conflict: true, operation_conflict: true, retracted: true,
  binding_unavailable: true, storage_unavailable: true, revocation_log_unavailable: true,
};

export class JournalError extends NativeError {
  constructor(code: JournalErrorCode, message: string) {
    super(code, message);
    this.name = 'JournalError';
  }
}

function translate(error: unknown): JournalError {
  if (error instanceof JournalError) return error;
  if (error instanceof NativeError) {
    const code = Object.hasOwn(ERROR_CODES, error.code) ? error.code as JournalErrorCode : 'storage_unavailable';
    return new JournalError(code, error.message);
  }
  return new JournalError('storage_unavailable', error instanceof Error ? error.message : 'journal storage unavailable');
}

export type Watermark = {seq: number; hash: string};
export type BackupReport = {
  ok: true; action: 'backup'; backup: string; manifest: string; evidence: string;
  project: string; watermark: Watermark; revocations: string | null; revocationHead: string;
  live: number; revisions: number; evidenceFiles: number; sha256: string;
};
export type RestoreReport = {
  ok: true; action: 'restore'; restored: string; project: string; watermark: Watermark;
  appliedRevocations: number; live: number; revisions: number;
  evidenceFiles: number; evidenceRefs: number;
};
export type RestoreOptions = {
  from: string; out: string; revocations: string; head: string;
  manifest?: string; evidence?: string;
};
export type IntegrityReport = {
  ok: true; project: string; schema: number; live: number;
  revisions: number; operations: number; events: number; revocations: number;
  watermark: Watermark; fts: boolean;
};

export type JournalClient = Journal & {
  integrity(): Promise<IntegrityReport>;
  backup(out: string, options?: {revocations?: string}): Promise<BackupReport>;
  restore(options: RestoreOptions): Promise<RestoreReport>;
  export(request: string): Promise<unknown>;
  exportAll(): Promise<unknown>;
};

type SharedRuntime = {
  client: NativeClient;
  ready: Promise<void>;
  refs: number;
  key: string;
};

const runtimes = new Map<string, SharedRuntime>();

function bindingKey(binding: Binding): string {
  return JSON.stringify({
    project: binding.project,
    stateDir: binding.stateDir,
    kbRoot: binding.kbRoot,
    worktrees: binding.worktrees ?? [],
    conversationMemory: binding.conversationMemory === true,
  });
}

async function acquire(binding: Binding): Promise<SharedRuntime> {
  const key = bindingKey(binding);
  let runtime = runtimes.get(key);
  if (!runtime) {
    const client = new NativeClient([WORKER, '--memory']);
    const holder: SharedRuntime = {client, ready: Promise.resolve(), refs: 0, key};
    holder.ready = client.call({cmd: 'runtime_open', binding}).then(
      () => undefined,
      async error => {
        if (runtimes.get(key) === holder) runtimes.delete(key);
        await client.close();
        throw error;
      },
    );
    runtimes.set(key, holder);
    runtime = holder;
  }
  try { await runtime.ready; }
  catch (error) { throw translate(error); }
  runtime.refs++;
  return runtime;
}

async function release(runtime: SharedRuntime): Promise<void> {
  if (runtime.refs > 0) runtime.refs--;
  if (runtime.refs > 0) return;
  if (runtimes.get(runtime.key) === runtime) runtimes.delete(runtime.key);
  await runtime.client.close();
}

class BridgeJournal implements JournalClient {
  private readonly session = randomUUID();
  private closed = false;
  constructor(private readonly runtime: SharedRuntime) {}

  private async call<T>(operation: string, args: Record<string, unknown>, session = this.session): Promise<T> {
    if (this.closed) throw new JournalError('storage_unavailable', 'journal is closed');
    try {
      return await this.runtime.client.call<T>({cmd: 'journal', session, operation, args});
    } catch (error) {
      throw translate(error);
    }
  }

  async requests(): Promise<string[]> { return this.call('requests', {}); }
  async recall(query: string): Promise<Entry[]> { return this.call('recall', {query}); }
  async list(request: string): Promise<Entry[]> { return this.call('list', {request}); }
  async read(request: string, key: string): Promise<Entry | null> {
    return this.call('read', {request, key});
  }

  async put(request: string, session: string, input: Put, readVersion?: number): Promise<Entry> {
    const args: Record<string, unknown> = {request, input};
    if (readVersion !== undefined) args.readVersion = readVersion;
    // The Rust envelope session is also the stored entry session for put.
    return this.call('put', args, session);
  }

  async retract(request: string, key: string, expected: number, session: string, operation: string): Promise<void> {
    await this.call('retract', {request, key, expected, operation}, session);
  }

  async integrity(): Promise<IntegrityReport> { return this.call('integrity', {}); }

  async backup(out: string, options: {revocations?: string} = {}): Promise<BackupReport> {
    const args: Record<string, unknown> = {out};
    if (options.revocations !== undefined) args.revocations = options.revocations;
    return this.call('backup', args);
  }

  async restore(options: RestoreOptions): Promise<RestoreReport> {
    const args: Record<string, unknown> = {
      from: options.from, out: options.out,
      revocations: options.revocations, head: options.head,
    };
    if (options.manifest !== undefined) args.manifest = options.manifest;
    if (options.evidence !== undefined) args.evidence = options.evidence;
    return this.call('restore', args);
  }

  async export(request: string): Promise<unknown> { return this.call('export', {request}); }
  async exportAll(): Promise<unknown> { return this.call('export_all', {}); }

  async close(): Promise<void> {
    if (this.closed) return;
    this.closed = true;
    await release(this.runtime);
  }
}

export async function openJournal(binding: Binding): Promise<JournalClient> {
  const runtime = await acquire(binding);
  return new BridgeJournal(runtime);
}
