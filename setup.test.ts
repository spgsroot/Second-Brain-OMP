import {test,expect} from 'bun:test';
import {spawnSync} from 'node:child_process';
import {existsSync,mkdirSync,mkdtempSync,readFileSync,realpathSync,rmSync,statSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import {fileURLToPath} from 'node:url';
const cli=fileURLToPath(new URL('./setup.ts',import.meta.url));
test('init writes a binding without files, keeps the loader and state, and has no approval commands',()=>{
  const root=realpathSync(mkdtempSync(join(tmpdir(),'brain-install-'))),work=join(root,'work'),kb=join(root,'notes');
  for(const p of [work,kb]) mkdirSync(p);
  const run=(...args:string[])=>spawnSync(process.execPath,[cli,...args],{env:{...process.env,HOME:root},encoding:'utf8'});
  try{
    const init=run('init',work,kb,'--memory');expect(init.status).toBe(0);
    const configPath=init.stdout.trim();
    const first=JSON.parse(readFileSync(configPath,'utf8'));
    expect(Object.hasOwn(first,'files')).toBe(false);
    expect(first.files).toBeUndefined();
    expect(first.conversationMemory).toBe(true);
    expect(first.worktrees).toEqual([work]);
    expect(first.kbRoot).toBe(kb);
    expect(statSync(configPath).mode&0o777).toBe(0o600);
    expect(statSync(first.stateDir).mode&0o777).toBe(0o700);

    const loader=join(work,'.omp','extensions','second-brain.ts');
    expect(existsSync(loader)).toBe(true);
    expect(statSync(loader).mode&0o777).toBe(0o600);

    const before=readFileSync(configPath,'utf8');
    const again=run('init',work,kb,'--memory');
    expect(again.status).toBe(1);
    expect(readFileSync(configPath,'utf8')).toBe(before);
    expect(existsSync(first.stateDir)).toBe(true);

    // The host CLI has no approve/revoke commands; setup must reject one.
    expect(run('approve',work,'run.md','0'.repeat(64)).status).toBe(1);

    rmSync(configPath);
    writeFileSync(loader,'unrelated');
    const blocked=run('init',work,kb,'--memory');
    expect(blocked.status).toBe(1);
    expect(readFileSync(loader,'utf8')).toBe('unrelated');
    expect(existsSync(configPath)).toBe(false);
    expect(existsSync(first.stateDir)).toBe(true);
  }finally{rmSync(root,{recursive:true,force:true});}
});
