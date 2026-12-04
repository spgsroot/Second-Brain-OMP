import {spawnSync} from 'node:child_process';
import {fileURLToPath} from 'node:url';
import {WORKER} from './rpc';

export function setup(args: string[]): string {
  const extension = fileURLToPath(new URL('./extension.ts', import.meta.url));
  const result = spawnSync(WORKER, ['--host', ...args, ...(args[0] === 'init' ? ['--extension', extension] : [])], {encoding: 'utf8'});
  if (result.error) throw result.error;
  if (result.status !== 0) throw new Error(result.stderr.trim() || 'Memory initialization failed');
  return result.stdout.trim();
}
if (import.meta.main) {
  try {console.log(setup(process.argv.slice(2)));}
  catch (error) {console.error(error instanceof Error ? error.message : 'Memory initialization failed'); process.exitCode = 1;}
}
