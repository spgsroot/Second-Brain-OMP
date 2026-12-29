// Public synthetic smoke benchmark. No model, network, private notes, or gold hints at query time.
import {createHash} from 'node:crypto';
import {mkdirSync,mkdtempSync,readFileSync,realpathSync,rmSync,writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {openJournal} from '../journal';
import {openKb} from '../kb';
import type {Kb} from '../contracts';

if (process.argv.includes('--memory')) {
  await import('./memory-eval');
  process.exit(process.exitCode ?? 0);
}

const records=[
  ['atlas','Atlas staging rollback','Release 418 started, final outcome unknown.','Inspect job 418 before another deployment.','unknown'],
  ['vega','Vega sandbox rollback','The deployment stopped during verification.','Check the Vega canary revision.','unknown'],
  ['parser','Parser ordering regression','OrderTie failed on tied event times.','Run OrderTie after restoring stable sorting.','observed'],
  ['export','Export ordering decision','Use stable keys in the export manifest.','Compare manifest checksums.','observed'],
  ['snapshot','Snapshot recovery','The snapshot was restored, acceptance is pending.','Read the control file and compare the stored digest.','unknown'],
] as const;
const cases:[string,string[]][]=[['Atlas staging release',['atlas']],['Vega canary verification',['vega']],['OrderTie regression',['parser']],['export manifest keys',['export']],['snapshot digest',['snapshot']],['rollback',['atlas','vega']],['quasar moonstone',[]]];
const root=realpathSync(mkdtempSync(join(tmpdir(),'brain-eval-'))), kbRoot=join(root,'notes'),stateDir=join(root,'state'),work=join(root,'work');
for(const p of [kbRoot,stateDir,work])mkdirSync(p,{mode:0o700});
const b={project:'eval',worktrees:[work],kbRoot,stateDir,conversationMemory:true};
let j=await openJournal(b),kb:Kb|undefined;
try{
  const sections=[];
  for(const [id,title,summary,next,outcome] of records){
    const body=`# ${title}\n${summary}\nNext: ${next}\nOutcome: ${outcome}`;
    const note=`---\nstatus: active\ntitle: ${title}\n---\n${body}\n`, file=id+'.md';
    writeFileSync(join(kbRoot,file),note);const revision=createHash('sha256').update(note).digest('hex');
    sections.push(`## ${id}\n${body}`);
    await j.put(id,'before-restart',{kind:'checkpoint',key:'checkpoint',expected:0,operation:id,summary:title+'. '+summary,next,outcome,externalId:id==='atlas'?'418':'',refs:[{id:file,revision}]});
  }
  const handoff=join(work,'HANDOFF.md');writeFileSync(handoff,sections.join('\n\n'));await j.close();j=await openJournal(b);kb=await openKb(b);
  const flat=readFileSync(handoff,'utf8').trim().split(/^## /m).filter(Boolean);
  const scores={handoff:0,journal:0,runbook:0};
  for(const [query,target] of cases){
    const terms=query.toLowerCase().split(/\s+/);
    const baseline=flat.map(text=>({id:text.split('\n')[0],text,score:terms.filter(t=>text.toLowerCase().includes(t)).length})).filter(x=>x.score).sort((a,b)=>b.score-a.score);
    const journal=await j.recall(query), packet=await kb.search(query);
    const hit=packet.results[0], kbText=hit?(await kb.read(hit.id,hit.revision)).text:'';
    const label=records.find(r=>r[0]===target[0]);
    const score=(ids:string[],next:boolean)=>!target.length?!ids.length:target.length===1?ids[0]===target[0]&&next:target.every(id=>ids.slice(0,5).includes(id));
    const flatOK=score(baseline.map(x=>x.id),!!label && baseline[0]?.text.includes(label[3]) && baseline[0]?.text.includes(`Outcome: ${label[4]}`));
    const journalOK=score(journal.map(x=>x.request),!!label && journal[0]?.next===label[3] && journal[0]?.outcome===label[4] && (label[0]!=='atlas'||journal[0]?.externalId==='418'));
    const kbOK=score(packet.results.map(h=>h.id.replace(/\.md$/,'')),!!label && kbText.includes(label[3]) && kbText.includes(`Outcome: ${label[4]}`));
    scores.handoff+=+flatOK;scores.journal+=+journalOK;scores.runbook+=+kbOK;
    console.log(JSON.stringify({query,target,handoff:flatOK,journal:journalOK,runbook:kbOK}));
  }
  console.log(JSON.stringify({cases:cases.length,passed:scores,metric:'single: top-1 with expected next check and outcome; ambiguous: all expected in top-5; negative: empty results'}));
  if(scores.journal!==cases.length||scores.runbook!==cases.length)process.exitCode=1;
}finally{try{await kb?.close();}finally{await j.close();rmSync(root,{recursive:true,force:true});}}
