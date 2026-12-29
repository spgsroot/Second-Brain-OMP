import {spawn, type ChildProcessWithoutNullStreams} from 'node:child_process';
import {fileURLToPath} from 'node:url';

const WORKER_BIN = process.platform === 'win32' ? './native/target/release/brain-kb-worker.exe' : './native/target/release/brain-kb-worker';
export const WORKER = fileURLToPath(new URL(WORKER_BIN, import.meta.url));
export type Reply = Record<string, unknown> & {id: number; ok: boolean};
export class NativeError extends Error {
  constructor(public readonly code: string, message: string) {super(message); this.name = 'NativeError';}
}
const object = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value);
// UTF-8 bytes of the JSON payload; the line delimiter is not part of the limit.
export const MAX_FRAME = 16 * 1024 * 1024;

/** Transport only: the Rust process owns indexing, storage, and session decisions. */
export class NativeClient {
  private readonly child: ChildProcessWithoutNullStreams;
  private readonly pending = new Map<number, {resolve: (reply: Reply) => void; reject: (error: Error) => void; timer: ReturnType<typeof setTimeout>}>();
  private readonly exited: Promise<void>;
  private sequence = 0;
  private buffered = '';
  private dead: Error | undefined;
  private discarding = false;
  private closing: Promise<void> | undefined;

  constructor(command: readonly [string, ...string[]] = [WORKER]) {
    this.child = spawn(command[0], command.slice(1), {stdio: ['pipe', 'pipe', 'pipe']});
    const exited = Promise.withResolvers<void>();
    this.exited = exited.promise;
    this.child.once('close', exited.resolve);
    this.child.stdout.setEncoding('utf8');
    this.child.stdout.on('data', (chunk: string) => this.receive(chunk));
    this.child.stderr.resume();
    this.child.stdin.on('error', error => this.fail(error));
    this.child.on('error', error => this.fail(error));
    this.child.on('close', () => this.fail(new NativeError('closed', 'Rust worker closed')));
  }

  get failed(): boolean { return this.dead !== undefined; }
  get pid(): number | undefined { return this.child.pid; }

  private receive(chunk: string): void {
    if (this.discarding) {
      const newline = chunk.indexOf('\n');
      if (newline < 0) return;
      this.discarding = false;
      chunk = chunk.slice(newline + 1);
    }
    this.buffered += chunk;
    for (;;) {
      const newline = this.buffered.indexOf('\n');
      if (newline < 0) break;
      const line = this.buffered.slice(0, newline);
      this.buffered = this.buffered.slice(newline + 1);
      if (Buffer.byteLength(line) > MAX_FRAME) {
        this.rejectOversized(line);
        continue;
      }
      if (!line.trim()) continue;
      let reply: unknown;
      try {reply = JSON.parse(line);} catch {this.fail(new NativeError('protocol', 'Invalid Rust response')); return;}
      if (!object(reply) || !Number.isSafeInteger(reply.id) || typeof reply.ok !== 'boolean') {
        this.fail(new NativeError('protocol', 'Invalid Rust response envelope')); return;
      }
      const id = reply.id as number;
      const entry = this.pending.get(id);
      if (!entry) continue;
      clearTimeout(entry.timer); this.pending.delete(id);
      if (reply.ok) entry.resolve({...reply, id, ok: true});
      else entry.reject(new NativeError(typeof reply.error === 'string' ? reply.error : 'storage', typeof reply.message === 'string' ? reply.message : 'Rust operation failed'));
    }
    if (Buffer.byteLength(this.buffered) > MAX_FRAME) {
      const prefix = this.buffered;
      this.buffered = '';
      this.discarding = true;
      this.rejectOversized(prefix);
    }
  }

  private rejectOversized(prefix: string): void {
    const match = /"id"\s*:\s*(\d+)/.exec(prefix.slice(0, 4096));
    const id = match ? Number(match[1]) : undefined;
    const error = new NativeError('too_large', 'Rust response exceeds frame limit');
    if (id !== undefined && Number.isSafeInteger(id)) {
      const entry = this.pending.get(id);
      if (entry) {
        clearTimeout(entry.timer);
        this.pending.delete(id);
        entry.reject(error);
      }
      return;
    }
    for (const entry of this.pending.values()) {
      clearTimeout(entry.timer);
      entry.reject(error);
    }
    this.pending.clear();
  }

  request(message: Record<string, unknown>, timeout = 30_000): Promise<Reply> {
    if (this.dead || this.closing) return Promise.reject(this.dead ?? new NativeError('closed', 'Rust worker is closing'));
    const id = ++this.sequence;
    const payload = JSON.stringify({...message, id});
    if (Buffer.byteLength(payload) > MAX_FRAME) return Promise.reject(new NativeError('invalid_input', 'Request exceeds frame limit'));
    const frame = payload + '\n';
    const {promise, resolve, reject} = Promise.withResolvers<Reply>();
    const timer = setTimeout(() => this.fail(new NativeError('timeout', 'Rust operation timed out; mutation outcome may be unknown')), timeout);
    this.pending.set(id, {resolve, reject, timer});
    this.child.stdin.write(frame, error => {if (error) this.fail(error);});
    return promise;
  }

  async call<T>(message: Record<string, unknown>): Promise<T> {
    const reply = await this.request(message);
    if (!Object.hasOwn(reply, 'result')) throw new NativeError('protocol', 'Rust response has no result');
    return reply.result as T;
  }

  private fail(error: Error): void {
    if (this.dead) return;
    this.dead = error;
    for (const entry of this.pending.values()) {clearTimeout(entry.timer); entry.reject(error);}
    this.pending.clear(); this.buffered = '';
    if (this.child.exitCode === null && this.child.signalCode === null) this.child.kill('SIGKILL');
  }

  close(): Promise<void> {
    if (this.closing) return this.closing;
    this.closing = (async () => {
      if (this.child.exitCode !== null || this.child.signalCode !== null) return;
      if (!this.dead) this.child.stdin.end(JSON.stringify({id: ++this.sequence, cmd: 'close'}) + '\n');
      const delay = Promise.withResolvers<void>();
      const timer = setTimeout(delay.resolve, 2_000);
      await Promise.race([this.exited, delay.promise]);
      clearTimeout(timer);
      if (this.child.exitCode === null && this.child.signalCode === null) {
        this.child.kill('SIGKILL'); await this.exited;
      }
    })();
    return this.closing;
  }
}
