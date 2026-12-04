import {expect, test} from 'bun:test';
import type {Binding} from './contracts';
import {openKb} from './kb';
import {MAX_FRAME, NativeClient, WORKER} from './rpc';

test('oversized response rejects the request without killing the worker', async () => {
  const script = `
    const readline = require('node:readline');
    const rl = readline.createInterface({input: process.stdin});
    rl.on('line', line => {
      const message = JSON.parse(line);
      if (message.id === 1) process.stdout.write(JSON.stringify({id: 1, ok: true, result: 'x'.repeat(${MAX_FRAME + 100})}) + '\\n');
      else if (message.id === 2) process.stdout.write(JSON.stringify({id: 2, ok: true, result: 'ok'}) + '\\n');
      else if (message.cmd === 'close') process.exit(0);
    });
  `;
  const client = new NativeClient([process.execPath, '-e', script]);
  try {
    await expect(client.request({cmd: 'first'})).rejects.toMatchObject({code: 'too_large'});
    expect(await client.call<string>({cmd: 'second'})).toBe('ok');
    expect(client.failed).toBe(false);
  } finally {
    await client.close();
  }
});

test('kb rejects a malformed packet and a mismatched source', async () => {
  const script = `
    const readline = require('node:readline');
    const rl = readline.createInterface({input: process.stdin});
    rl.on('line', line => {
      const message = JSON.parse(line);
      if (message.cmd === 'open') process.stdout.write(JSON.stringify({id: message.id, ok: true, ready: true}) + '\\n');
      else if (message.cmd === 'index') process.stdout.write(JSON.stringify({id: message.id, ok: true, ready: true}) + '\\n');
      else if (message.cmd === 'search') process.stdout.write(JSON.stringify({id: message.id, ok: true, packet: {results: [{}], bytes: 0, omitted: 0, generation: 'a'.repeat(64)}}) + '\\n');
      else if (message.cmd === 'read') process.stdout.write(JSON.stringify({id: message.id, ok: true, source: {id: 'other.md', revision: 'b'.repeat(64), text: 'wrong'}}) + '\\n');
      else if (message.cmd === 'close') process.exit(0);
    });
  `;
  const binding: Binding = {project: 'p', stateDir: '/tmp', kbRoot: '/tmp'};
  const kb = await openKb(binding, [process.execPath, '-e', script]);
  try {
    await expect(kb.search('x')).rejects.toMatchObject({code: 'protocol'});
    await expect(kb.read('a.md')).rejects.toMatchObject({code: 'protocol'});
  } finally {
    await kb.close();
  }
});

test('both native protocols accept an exact-limit UTF-8 payload after rejecting one extra byte', async () => {
  const overhead = Buffer.byteLength(JSON.stringify({cmd: 'close', payload: '', id: 1}));
  const available = MAX_FRAME - overhead;
  const payload = '🧠'.repeat(Math.floor(available / 4)) + 'x'.repeat(available % 4);
  for (const command of [[WORKER], [WORKER, '--memory']] as const) {
    const client = new NativeClient(command);
    try {
      await expect(client.request({cmd: 'close', payload: payload + 'x'})).rejects.toMatchObject({code: 'invalid_input'});
      expect((await client.request({cmd: 'close', payload})).ok).toBe(true);
    } finally {await client.close();}
  }
});
