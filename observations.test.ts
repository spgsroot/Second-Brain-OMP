import {expect,test} from 'bun:test';
import {observe} from './observations';
import {mkdtempSync,realpathSync,symlinkSync,writeFileSync,rmSync} from 'node:fs';
import {tmpdir} from 'node:os';import {join} from 'node:path';
const bash=(command:string,text:string,isError=false)=>observe({toolName:'bash',toolCallId:'call-1',input:{command},content:[{type:'text',text}],isError},'.','session');
test('CI receipt binds the actual job, status and terminal outcome',()=>{
  const id=12345678901,cmd=`gh run view ${id} --json databaseId,status,conclusion`;
  const result=(status:string,conclusion:string,i=id)=>JSON.stringify({databaseId:i,status,conclusion});
  expect(bash(cmd,result('in_progress',''))).toMatchObject({terminal:false,externalId:String(id),source:`GitHub Actions run ${id}: in_progress`});
  expect(bash(cmd,result('completed','failure'))?.terminal).toBe(true);
  for(const text of [result('completed','fiction'),result('queued','',42),'no data'])expect(bash(cmd,text)).toBeUndefined();
  expect(bash(cmd+'; echo pass',result('completed','success'))).toBeUndefined();
  const timed=result('completed','success')+'\n\n[took 1.2s]\n[next call: set -e off]';
  expect(bash(cmd,timed)?.terminal).toBe(true);
  expect(bash(cmd,timed+'\nadditional diagnostic')).toBeUndefined();
  expect(bash(cmd,timed+'\nAuthorization: Bearer '+'x'.repeat(32))).toBeUndefined();
});
test('test failures are evidence, not success; shell pipelines are not receipts',()=>{
  expect(bash('bun test parser.test.ts','1 pass, 1 fail',true)?.source).toBe('Tests failed: bun test parser.test.ts');
  expect(bash('bun test parser.test.ts','1 pass, 0 fail',true)).toBeUndefined();
  expect(bash('bun test | cat','1 pass')).toBeUndefined();
});
test('read receipt names a worktree file and result digest, never the source text',()=>{
  const cwd=realpathSync(mkdtempSync(join(tmpdir(),'brain-read-')));
  const read=(path:string)=>observe({toolName:'read',toolCallId:'r',input:{path},content:[{type:'text',text:'return widget;'}],isError:false},cwd,'s');
  try{writeFileSync(join(cwd,'parser.ts'),'return widget;');symlinkSync('parser.ts',join(cwd,'link.ts'));
    expect(read('parser.ts:1')?.source).toMatch(/^Read parser\.ts; result sha256 [a-f0-9]{64}$/);
    expect(read('../parser.ts')).toBeUndefined();expect(read('link.ts')).toBeUndefined();expect(read('.env')).toBeUndefined();
  }finally{rmSync(cwd,{recursive:true,force:true});}
});
