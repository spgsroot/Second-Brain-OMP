// node --experimental-transform-types --test experiments/semantic.test.mjs
import {test} from 'node:test';
import {execFile} from 'node:child_process';
import {promisify} from 'node:util';
import assert from 'node:assert/strict';
import {createServer} from 'node:http';
import {once} from 'node:events';
import {mkdtempSync, mkdirSync, realpathSync, rmSync, writeFileSync, statSync, readFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import {NativeClient,WORKER} from '../rpc.ts';
import {semantic,encoder,models} from './semantic.mjs';

const config = {model:'intfloat/multilingual-e5-small',revision:'fixture-v1',threshold:0.93};
test('only literal loopback with a pinned model and explicit threshold',()=>{
  const host='127.0.0.1';
  for(const authority of [`https://${host}`, 'http://example.org',`http://${host}:80@example.com`,'http://192.0.2.1']) {
    assert.throws(()=>encoder({...config,url:`${authority}:8000/v1/embeddings`}));
  }
  assert.throws(()=>semantic({...config,threshold:undefined,url:`http://${host}:1234/v1/embeddings`}));
});

test('optional retrieval rechecks authority, revisions and opt-out, never stalls the worker',async t=>{
  const root=realpathSync(mkdtempSync(join(tmpdir(),'semantic-test-')));
  const kbRoot=join(root,'notes'),stateDir=join(root,'state');
  mkdirSync(kbRoot);mkdirSync(stateDir,{mode:0o700});
  const note=join(kbRoot,'guide.md');
  writeFileSync(note,'Canary rollback policy. '.repeat(50));
  writeFileSync(join(kbRoot,'private.md'),'---\nnoindex: true\n---\nPrivate content');
  writeFileSync(join(kbRoot,'expired.md'),'---\nstale_after: 2000-01-01\n---\nExpired policy');
  let mode='normal';const inputs=[];
  const service=createServer(async(req,res)=>{
    let raw='';for await(const part of req) raw+=part;
    const {input,model,revision,pooling}=JSON.parse(raw);inputs.push(...input);
    if(mode==='hang') return;
    if(mode==='redirect') {res.writeHead(307,{location:'/unexpected'});res.end();return;}
    const data=input.map((text,index)=>{
      const embedding=Array(models.get(model).dims).fill(0);embedding[text.includes('unrelated')?1:0]=1;
      return {index,embedding};
    });
    res.end(JSON.stringify({data,model,revision:mode==='wrong'?'other':revision,pooling}));
  });
  service.listen(0,'127.0.0.1');await once(service,'listening');
  const url=`http://${service.address().address}:${service.address().port}/v1/embeddings`;
  const client=new NativeClient([WORKER,'--memory']);let cache;
  const call=(cmd,data={})=>client.call({cmd,session:'task',agent:'pi',cwd:root,...data});
  const rpc=data=>call('runtime_semantic',data);
  const journal=(operation,args)=>call('journal',{operation,args});
  t.after(async()=>{await cache?.close();await client.close();service.closeAllConnections();service.close();rmSync(root,{recursive:true,force:true});});
  await call('runtime_open',{host:'pi',binding:{project:'sample',kbRoot,stateDir,conversationMemory:true}});
  const base={request:'task',key:'live'};
  const put=(expected,summary)=>journal('put',{request:'task',input:{expected,summary,operation:`put-${expected}`,key:'live',kind:'memory',externalId:'user',refs:[],next:'',outcome:'observed'}});
  await put(0,'Canary undo procedure');
  const create=(auto=false)=>semantic({...config,url,auto},'sample',rpc);
  cache=create();
  await assert.rejects(rpc({project:'other',action:'open'}),/mismatch/);
  assert.deepEqual(await cache.search('entry','return to stable'),[]);
  assert.equal(inputs.length,0);
  const build=await cache.build();assert.equal(build.sources,2);assert.equal(build.encodedFragments,3);
  assert.equal((await cache.build()).encodedFragments,0);
  assert(inputs.every(s=>s.startsWith('passage: ') && !/Private|Expired/.test(s)));
  const {path}=await rpc({project:'sample',action:'open'});
  assert.equal(statSync(path).mode&0o777,0o600);
  assert(!readFileSync(path).includes('Canary'));
  assert.equal((await cache.search('entry','return to stable'))[0].quote,'Canary undo procedure');
  assert.equal((await cache.search('source','return to stable'))[0].id,'guide.md');
  assert.deepEqual(await cache.search('entry','unrelated'),[]);
  const n=inputs.length;
  assert.deepEqual(await cache.search('entry','return to stable',true),[]);
  assert.deepEqual(await cache.search('entry','do not remember: canary'),[]);
  assert.equal(inputs.length,n);
  writeFileSync(note,'Changed on disk');
  assert.deepEqual(await cache.search('source','return to stable'),[]);
  await put(1,'Canary updated procedure');
  assert.deepEqual(await cache.search('entry','return to stable'),[]);
  await cache.build();
  await journal('retract',{...base,operation:'retract',expected:2});
  const db=new DatabaseSync(path,{readOnly:true});
  assert.equal(db.prepare("SELECT count(*) AS n FROM fragments WHERE kind='entry'").get().n,0);db.close();
  assert.deepEqual(await cache.search('entry','return to stable'),[]);
  await cache.close(); cache=create(true);
  await cache.build();
  assert.equal((await cache.search('source','canary',true))[0].id,'guide.md');
  const berta=encoder({...config,url,model:'sergeyzh/BERTA'});
  for(const role of ['query','document','similar']) await berta.encode(role,['probe'],AbortSignal.timeout(500));
  assert.deepEqual(inputs.slice(-3),['search_query: probe','search_document: probe','paraphrase: probe']);
  for(mode of ['redirect','wrong']) await assert.rejects(berta.encode('query',['probe'],AbortSignal.timeout(500)));
  mode='normal';
  if (process.env.PI_PACKAGE_DIR) {
    const {stdout}=await promisify(execFile)(process.execPath,['tools/pi-smoke.mjs',process.env.PI_PACKAGE_DIR,'--semantic'],
      {env:{...process.env,PI_BRAIN_SEMANTIC:JSON.stringify({...config,url})},timeout:30000});
    assert.match(stdout,/semantic adapter: OK/);
  }
  if (process.env.TEST_COMPARE) {
    const configs=Array.from(models.keys(),model=>({...config,model,url}));
    const {stdout}=await promisify(execFile)(process.execPath,['--experimental-transform-types','experiments/compare.mjs'],
      {env:{...process.env,PI_BRAIN_COMPARE:JSON.stringify(configs)},timeout:90000});
    const results=stdout.trim().split('\n').map(line=>JSON.parse(line));
    assert.equal(results.length,3);
    assert(results.slice(1).every(r=>!r.eligible && !r.failures));
  }
  mode='hang';
  const start=performance.now();const slow=cache.search('source','hang');
  await call('runtime_command',{args:'status'});
  assert(performance.now()-start<95);
  assert.deepEqual(await slow,[]);
  assert(performance.now()-start<200);
  const sent=inputs.length;
  assert.deepEqual(await cache.search('source','again'),[]);assert.equal(sent,inputs.length);
  await call('runtime_turn',{prompt:'не запоминай',agentKind:'pi-interactive'});
  await assert.rejects(rpc({action:'page',kind:'entry',project:'sample'}),/paused/);
});
