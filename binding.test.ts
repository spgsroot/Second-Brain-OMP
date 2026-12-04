import {test,expect} from 'bun:test';
import {mkdirSync,mkdtempSync,realpathSync,rmSync,writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {bind,projectPolicy} from './binding';
import type {Binding} from './contracts';

test('a project config is a binding, not a per-file approval list',()=>{
  const root=realpathSync(mkdtempSync(join(tmpdir(),'brain-bind-')));
  const previous=process.env.HOME;
  process.env.HOME=root;
  try {
    const [work,kb,state,other]=['work','kb','state','other'].map(n=>join(root,n));
    for(const dir of [work,kb,state,other]) mkdirSync(dir,{mode:0o700});
    const path=join(root,'config.json');
    const binding: Binding={project:'project-test',worktrees:[work],stateDir:state,kbRoot:kb,conversationMemory:true};
    writeFileSync(path,JSON.stringify(binding),{mode:0o600});

    expect(projectPolicy(work)).not.toBe(projectPolicy(other));
    expect(projectPolicy(work).endsWith('.json')).toBe(true);
    const loaded=bind(path);
    expect(loaded.binding).toEqual(binding);
    expect(Object.hasOwn(loaded.binding,'files')).toBe(false);
    expect(Object.keys(loaded)).toEqual(['binding']);
    expect(Object.hasOwn(loaded,'authorize')).toBe(false);

    writeFileSync(path,JSON.stringify({...binding,kbRoot:'relative'}),{mode:0o600});
    expect(()=>bind(path)).toThrow('kbRoot must be an existing absolute directory');
    writeFileSync(path,JSON.stringify({...binding,project:'bad project'}),{mode:0o600});
    expect(()=>bind(path)).toThrow('invalid project identifier');
  } finally {
    if(previous===undefined) delete process.env.HOME;
    else process.env.HOME=previous;
    rmSync(root,{recursive:true,force:true});
  }
});
