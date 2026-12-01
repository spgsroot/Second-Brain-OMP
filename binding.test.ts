import {test, expect} from 'bun:test';
import {mkdtempSync,mkdirSync,realpathSync,chmodSync,writeFileSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {bind,projectPolicy} from './binding';

test('a project policy needs no model list; worktree, drift and permissions still apply',()=>{
  const root=realpathSync(mkdtempSync(join(tmpdir(),'brain-bind-')));
  try {
    const [work,kb,state,other]=['work','kb','state','other'].map(n=>join(root,n));
    for(const dir of [work,kb,state,other]) mkdirSync(dir,{mode:0o700});
    const path=join(root,'policy.json');
    const b={project:'p',worktrees:[work],stateDir:state,kbRoot:kb,files:{'doc.md':'1'.repeat(64)}};
    writeFileSync(path,JSON.stringify(b),{mode:0o600});const session=bind(path);session.authorize(work);
    expect(projectPolicy(work)).not.toBe(projectPolicy(other));
    expect(()=>session.authorize(other)).toThrow('unauthorized');
    chmodSync(path,0o644);expect(()=>session.authorize(work)).toThrow('unauthorized');chmodSync(path,0o600);
    writeFileSync(path,JSON.stringify({...b,files:{}}));expect(()=>session.authorize(work)).toThrow('unauthorized');
    writeFileSync(path,JSON.stringify({...b,files:{'../private.md':'1'.repeat(64)}}));expect(()=>bind(path)).toThrow('unauthorized');
  } finally {rmSync(root,{recursive:true,force:true})}
});
