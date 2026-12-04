import type {Binding, Kb, Source} from './contracts';
import {NativeClient, NativeError, WORKER} from './rpc';

export type KbHit = {
  id: string; revision: string; heading: string; line: number; offset: number;
  trust: string; status: string; stale: boolean; excerpt: boolean; requiresRead: boolean; body: string;
};
export type SearchPacket = {results: KbHit[]; bytes: number; omitted: number; generation: string};

const HEX = /^[a-f0-9]{64}$/;
const MAX_QUERY = 2048;
const BUDGET = 2048;
const isObject = (value: unknown): value is Record<string, unknown> => typeof value === 'object' && value !== null && !Array.isArray(value);

function searchPacket(value: unknown): SearchPacket {
  if (!isObject(value) || !Array.isArray(value.results)
      || !Number.isSafeInteger(value.bytes) || (value.bytes as number) < 0 || (value.bytes as number) > BUDGET
      || !Number.isSafeInteger(value.omitted) || (value.omitted as number) < 0
      || typeof value.generation !== 'string' || !HEX.test(value.generation)) {
    throw new NativeError('protocol', 'Rust response has an invalid search packet');
  }
  let bytes = 0;
  for (const hit of value.results) {
    if (!isObject(hit) || typeof hit.id !== 'string' || !hit.id
        || typeof hit.revision !== 'string' || !HEX.test(hit.revision)
        || typeof hit.heading !== 'string'
        || !Number.isSafeInteger(hit.line) || (hit.line as number) < 1
        || !Number.isSafeInteger(hit.offset) || (hit.offset as number) < 0
        || typeof hit.trust !== 'string' || typeof hit.status !== 'string'
        || typeof hit.stale !== 'boolean' || typeof hit.excerpt !== 'boolean'
        || typeof hit.requiresRead !== 'boolean' || typeof hit.body !== 'string'
        || (!hit.excerpt && hit.offset !== 0)) {
      throw new NativeError('protocol', 'Rust response has an invalid search hit');
    }
    bytes += Buffer.byteLength(JSON.stringify(hit));
  }
  if (bytes !== value.bytes) throw new NativeError('protocol', 'Rust response has inconsistent packet bytes');
  return value as SearchPacket;
}

function source(value: unknown, id: string, revision: string | undefined): Source {
  if (!isObject(value) || typeof value.id !== 'string' || value.id !== id
      || typeof value.revision !== 'string' || !HEX.test(value.revision)
      || typeof value.text !== 'string'
      || (revision !== undefined && value.revision !== revision)) {
    throw new NativeError('protocol', 'Rust response has an invalid source');
  }
  return value as Source;
}

export async function openKb(binding: Binding, command: readonly [string, ...string[]] = [WORKER]): Promise<Kb> {
  const rpc = new NativeClient(command);
  try {
    const opened = await rpc.request({cmd: 'open', root: binding.kbRoot});
    if (typeof opened.ready !== 'boolean') throw new NativeError('protocol', 'Rust response has no open status');
    const indexed = await rpc.request({cmd: 'index'});
    if (indexed.ready !== true) throw new NativeError('protocol', 'Rust index is not ready');
  } catch (error) {await rpc.close(); throw error;}
  return {
    async search(query: string) {
      if (typeof query !== 'string' || !query.trim() || query.length > MAX_QUERY) throw new NativeError('invalid_input', 'query is invalid');
      const reply = await rpc.request({cmd: 'search', query, limit: 5});
      return searchPacket(reply.packet);
    },
    async read(id: string, revision?: string) {
      if (typeof id !== 'string' || !id || id.length > 512) throw new NativeError('invalid_input', 'id is invalid');
      if (revision !== undefined && (typeof revision !== 'string' || !HEX.test(revision))) throw new NativeError('invalid_input', 'revision is invalid');
      const reply = await rpc.request({cmd: 'read', path: id, ...(revision ? {revision} : {})});
      return source(reply.source, id, revision);
    },
    close: () => rpc.close(),
  };
}
