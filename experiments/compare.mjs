// Offline corpus only. Set PI_BRAIN_COMPARE to two local {model,url,revision} objects.
import assert from 'node:assert/strict';
import {mkdirSync,mkdtempSync,realpathSync,rmSync} from 'node:fs';
import {join} from 'node:path';
import {tmpdir} from 'node:os';
import {cases,seed,binding} from '../tools/memory-eval.ts';
import {mergeRecall} from '../pi-history.ts';
import {NativeClient,WORKER} from '../rpc.ts';
import {encoder,semantic,models} from './semantic.mjs';

const configs=JSON.parse(process.env.PI_BRAIN_COMPARE??'[]');
assert.deepEqual(configs.map(c=>c.model).sort(),[...models.keys()].sort(),'configure both pinned local models');
const scale=Number(process.argv[2]??1000);
assert([1000,20000].includes(scale));
const root=realpathSync(mkdtempSync(join(tmpdir(),'brain-compare-')));
const worker=new NativeClient([WORKER,'--memory']);
const project='comparison';
const rpc=data=>worker.call({cmd:'runtime_semantic',session:'bench',agent:'pi',cwd:root,...data});
const control=cases.filter(c=>c.split==='control');
const dev=cases.filter(c=>c.split==='dev' && ['paraphrase','bilingual'].includes(c.category));
const dot=(a,b)=>a.reduce((s,v,i)=>s+v*b[i],0);
// Calibrate separately for asymmetric retrieval and symmetric near-duplicate
// detection. A hard negative is the nearest other task, not a random word.
async function calibrate(model,symmetric) {
  const encode=async(role,texts)=>{
    const vectors=[];
    for(let i=0;i<texts.length;i+=8) vectors.push(...await model.encode(role,texts.slice(i,i+8),AbortSignal.timeout(10000)));
    return vectors;
  };
  const queries=await encode(symmetric?'similar':'query',dev.map(t=>t.query));
  const docs=await encode(symmetric?'similar':'document',dev.map(t=>t.text));
  const positives=queries.map((q,i)=>dot(q,docs[i]));
  const negatives=queries.map((q,i)=>Math.max(...docs.map((d,j)=>i===j?-1:dot(q,d))));
  const score=t=>positives.filter(v=>v>=t).length-negatives.filter(v=>v>=t).length;
  return [...positives,1].filter(v=>v>=0 && v<=1).sort((a,b)=>score(b)-score(a)||b-a)[0];
}
async function metrics(search) {
  const totals={};
  for(const t of control) {
    const base=await worker.call({cmd:'pi_tool',name:'brain_recall',args:{query:t.query},session:'bench',agent:'pi',cwd:root});
    const rows=mergeRecall(base,search?await search('entry',t.query):[]);
    const ids=rows.map(r=>`${r.request}:${r.key}:${r.version}`);
    assert(!rows.some(r=>r.session==='foreign'||r.key==='revoked'||(r.request.startsWith('mutable-')&&r.version!==2)));
    const rank=ids.findIndex(id=>t.expected.includes(id))+1;
    const group=totals[t.category]??={n:0,top1:0,recall5:0,falseHints:0};
    group.n++;group.top1+=+(rank===1);group.recall5+=+(rank>0 && rank<=5);
    if(!t.expected.length) group.falseHints+=ids.length;
  }
  return totals;
}
try {
  for(const dir of [project,'notes']) mkdirSync(join(root,dir),{mode:0o700});
  await seed(project,scale,root);
  await worker.call({cmd:'runtime_open',host:'pi',cwd:root,binding:binding(project,root)});
  const baseline=await metrics();console.log(JSON.stringify({scale,baseline}));
  for(const config of configs) {
    const model=encoder(config);
    const threshold=await calibrate(model,false), duplicateThreshold=await calibrate(model,true);
    const cache=semantic({...config,threshold},project,rpc);
    try {
      const start=performance.now();const index=await cache.build();const indexMs=Math.round(performance.now()-start);
      const result=await metrics(cache.search);
      const eligible=cache.failures===0 && ['paraphrase','bilingual'].every(c=>result[c].recall5-baseline[c].recall5>=0.1*result[c].n) &&
        result.exact.top1>=baseline.exact.top1 && result.negative.falseHints<=baseline.negative.falseHints;
      console.log(JSON.stringify({scale,model:config.model,revision:config.revision,threshold,duplicateThreshold,index,indexMs,result,failures:cache.failures,eligible}));
    } finally {await cache.close();}
  }
} finally {await worker.close();rmSync(root,{recursive:true,force:true});}
