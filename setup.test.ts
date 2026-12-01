import {test,expect} from 'bun:test';
import {spawnSync} from 'node:child_process';
import {mkdirSync,mkdtempSync,readFileSync,writeFileSync,realpathSync,rmSync,statSync,symlinkSync} from 'node:fs';
import {join} from 'node:path';import {tmpdir} from 'node:os';
import {fileURLToPath} from 'node:url';
const cli=fileURLToPath(new URL('./setup.ts',import.meta.url));
test('operator approves reviewed bytes, revokes a missing file, never overwrites an unrelated loader',()=>{
  const root=realpathSync(mkdtempSync(join(tmpdir(),'brain-install-'))),work=join(root,'work'),kb=join(root,'notes');
  for(const p of [work,kb])mkdirSync(p);
  const run=(cmd:string,...args:string[])=>spawnSync(process.execPath,[cli,cmd,work,...args],{env:{...process.env,HOME:root},encoding:'utf8'});
  try{
    const init=run('init',kb,'--memory');expect(init.status).toBe(0);const policy=init.stdout.trim();const b=()=>JSON.parse(readFileSync(policy,'utf8'));
    expect(b().files).toEqual({});expect(b().conversationMemory).toBe(true);expect(statSync(policy).mode&0o777).toBe(0o600);expect(run('init',kb).status).toBe(1);
    const note=join(kb,'run.md');writeFileSync(note,'Rev one');const sha=run('review','run.md').stdout.trim().split(' ').at(-1)!;
    writeFileSync(note,'Rev two');expect(run('approve','run.md',sha).status).toBe(1);const next=run('review','run.md').stdout.trim().split(' ').at(-1)!;
    expect(run('approve','run.md',next).status).toBe(0);expect(b().files).toEqual({'run.md':next});symlinkSync('run.md',join(kb,'link.md'));expect(run('approve','link.md',next).status).toBe(1);
    rmSync(note);expect(run('revoke','run.md').status).toBe(0);expect(b().files).toEqual({});
    rmSync(policy);const loader=join(work,'.omp','extensions','second-brain.ts');writeFileSync(loader,'unrelated');expect(run('init',kb).status).toBe(1);expect(readFileSync(loader,'utf8')).toBe('unrelated');
  }finally{rmSync(root,{recursive:true,force:true});}
});
