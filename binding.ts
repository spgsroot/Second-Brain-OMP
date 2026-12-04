import {spawnSync} from 'node:child_process';
import type {Binding} from './contracts';
import {WORKER} from './rpc';

function host(command: string, value: string): string {
  const result = spawnSync(WORKER, ['--host', command, value], {encoding: 'utf8'});
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(result.stderr.trim() || 'Unable to load memory configuration');
  return result.stdout.trim();
}
export function projectPolicy(cwd: string): string {return host('config-path', cwd);}
export function bind(path: string): {binding: Binding} {return {binding: JSON.parse(host('config', path))};}
