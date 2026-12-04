import type {Binding} from './contracts';
import {JournalError, openJournal} from './journal';

// Child process for the real competing-writers test. Every confirmed put is replayed
// once with the same operation key to prove lost-response idempotency under contention.
const [stateDir, project, writer, roundsText] = process.argv.slice(2);
if (!stateDir || !project || !writer || !roundsText) throw new Error('race worker arguments are invalid');
const binding: Binding = {project, worktrees: [stateDir], stateDir, kbRoot: stateDir};
const journal = await openJournal(binding);
const rounds = Number(roundsText);
const versions: number[] = [];
try {
  for (let round = 0; round < rounds; round++) {
    const operation = `op-${writer}-${round}`;
    let entry = null;
    for (let attempt = 0; attempt < 10000 && !entry; attempt++) {
      const head = await journal.read('race', 'k');
      try {
        entry = await journal.put('race', `s${writer}`, {
          kind: 'checkpoint', key: 'k', outcome: 'observed',
          summary: `writer ${writer} round ${round}`, next: 'continue',
          refs: [], externalId: '', expected: head?.version ?? 0, operation,
        });
      } catch (error) {
        if (error instanceof JournalError && error.code === 'revision_conflict') continue;
        throw error;
      }
    }
    if (!entry) throw new Error('race worker exhausted retries');
    const replay = await journal.put('race', `s${writer}`, {
      kind: 'checkpoint', key: 'k', outcome: 'observed',
      summary: `writer ${writer} round ${round}`, next: 'continue',
      refs: [], externalId: '', expected: entry.version - 1, operation,
    });
    if (replay.version !== entry.version) throw new Error('lost-response replay changed the version');
    versions.push(entry.version);
  }
} finally {
  await journal.close();
}
process.stdout.write(`${JSON.stringify(versions)}\n`);
