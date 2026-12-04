import { createHash } from 'node:crypto';
import { homedir } from 'node:os';
import { closeSync, constants, fstatSync, openSync, readFileSync, realpathSync, statSync } from 'node:fs';
import { dirname, isAbsolute, join, resolve, sep } from 'node:path';
import type { Binding } from './contracts';

// Worktrees can select only their operator-owned policy; never trust a policy from the checkout.
export function projectPolicy(cwd: string): string {
  const key=createHash('sha256').update(realpathSync(cwd)).digest('hex');
  return join(homedir(),'.config','omp','second-brain','projects',`${key}.json`);
}

const denied = () => new Error('Second Brain: binding unavailable or unauthorized');
function privateDir(path: string) {
  const s = statSync(path);
  return s.isDirectory() && s.uid === process.getuid?.() && (s.mode & 0o077) === 0;
}
function policyFile(path: string) {
  if (!isAbsolute(path) || realpathSync(path) !== path || !privateDir(dirname(path))) throw denied();
  const fd = openSync(path, constants.O_RDONLY | constants.O_NOFOLLOW);
  try {
    const s = fstatSync(fd);
    if (!s.isFile() || s.uid !== process.getuid?.() || (s.mode & 0o077) || s.size > 1048576) throw denied();
    return readFileSync(fd,'utf8');
  } finally { closeSync(fd); }
}

// Pin one policy generation per session. A removal, replacement or edit stops use until restart.
export function bind(path: string) {
  try {
    const raw = policyFile(path);
    const b: Binding = JSON.parse(raw);
    if (!b || typeof b.project !== 'string' || !/^[a-zA-Z0-9][\w.-]{0,79}$/.test(b.project) ||
        !Array.isArray(b.worktrees) || !b.worktrees.length || !b.files || typeof b.files !== 'object' || Array.isArray(b.files)) throw denied();
    for (const dir of [b.stateDir,b.kbRoot,...b.worktrees]) {
      if (typeof dir !== 'string' || !isAbsolute(dir) || realpathSync(dir)!==dir || !statSync(dir).isDirectory()) throw denied();
    }
    if (!privateDir(b.stateDir) || [b.kbRoot,...b.worktrees].some(dir=>b.stateDir===dir || b.stateDir.startsWith(dir+sep))) throw denied();
    for (const [file, hash] of Object.entries(b.files)) {
      if (!file.endsWith('.md') || !resolve(b.kbRoot,file).startsWith(b.kbRoot+sep) || /[\x00-\x1f\\]/.test(file) ||
          file.split('/').some(s=>!s || s.startsWith('.')) || typeof hash !== 'string' || !/^[a-f0-9]{64}$/.test(hash)) throw denied();
    }
    return { binding:b, authorize(cwd:string) {
      try {
        if (policyFile(path)!==raw || !b.worktrees.includes(realpathSync(cwd)) ||
            !privateDir(b.stateDir) || realpathSync(b.stateDir)!==b.stateDir || realpathSync(b.kbRoot)!==b.kbRoot) throw denied();
      } catch { throw denied(); }
    }};
  } catch { throw denied(); }
}
