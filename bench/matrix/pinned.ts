// Fixed public OntoShip snapshot used by the pilot comparisons.
// Do not resolve main independently; verify the file hash before a baseline run.
import { createHash } from 'node:crypto';
import { existsSync, readFileSync } from 'node:fs';
import { fileURLToPath } from 'node:url';

export const ONTOSHIP_REPOSITORY = 'https://github.com/vakovalskii/ontoship';
export const ONTOSHIP_REVISION = 'cb5de9a4bb6b30654e04777fa2461bf39f9433db';
export const GITMARK_PY_SHA256 = '5eb453400fd47622ecc61e3232b036e5c861e50d6421237e6708aee1968abe3f';
export const GITMARK_PY = fileURLToPath(new URL('../../tools/upstream/ontoship/gitmark.py', import.meta.url));

export function verifyGitmarkPy(): string {
  if (!existsSync(GITMARK_PY)) throw new Error('pinned gitmark.py is missing');
  const actual = createHash('sha256').update(readFileSync(GITMARK_PY)).digest('hex');
  if (actual !== GITMARK_PY_SHA256) throw new Error('pinned gitmark.py hash mismatch');
  return actual;
}
