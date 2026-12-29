// SQLite scans stay off both the Pi event loop and the Rust RPC loop.
import {parentPort, workerData} from 'node:worker_threads';
import {DatabaseSync} from 'node:sqlite';
import {openSync, closeSync, lstatSync, realpathSync} from 'node:fs';
import {dirname} from 'node:path';

const {path, project, model, dims} = workerData;
const privatePath = (name,dir=false) => {
  const s=lstatSync(name);
  if (s.uid!==process.getuid() || (s.mode&0o077) || (dir ? !s.isDirectory() : !s.isFile() || s.nlink!==1)) throw Error('private cache required');
};
if (realpathSync(dirname(path))!==dirname(path)) throw Error('unexpected cache path');
privatePath(dirname(path),true);
try {closeSync(openSync(path,'wx',0o600));} catch(e) {if(e.code!=='EEXIST') throw e;}
privatePath(path);
for(const suffix of ['-wal','-shm','-journal']) {
  try {privatePath(path+suffix);} catch(e) {if(e.code!=='ENOENT') throw e;}
}
const db=new DatabaseSync(path);
if(lstatSync(path).size && db.prepare('PRAGMA application_id').get().application_id!==0x53424d31) throw Error('not a semantic cache');
db.exec(`PRAGMA trusted_schema=OFF; PRAGMA busy_timeout=30; PRAGMA secure_delete=ON;
 PRAGMA application_id=0x53424d31;
 CREATE TABLE IF NOT EXISTS ready(project TEXT,model TEXT,PRIMARY KEY(project,model)) WITHOUT ROWID;
 CREATE TABLE IF NOT EXISTS fragments(
 project TEXT, model TEXT, kind TEXT, request TEXT, source TEXT, revision TEXT, part INTEGER, vector BLOB NOT NULL,
 PRIMARY KEY(project,model,kind,request,source,revision,part)) WITHOUT ROWID;
 CREATE TEMP TABLE visited(kind TEXT,request TEXT,source TEXT,revision TEXT,PRIMARY KEY(kind,request,source,revision)) WITHOUT ROWID;`);
const key=r=>[r.kind,r.request,r.source,r.revision];
const exists=db.prepare('SELECT 1 FROM fragments WHERE project=? AND model=? AND kind=? AND request=? AND source=? AND revision=? LIMIT 1');
const visit=db.prepare('INSERT OR IGNORE INTO visited VALUES(?,?,?,?)');
const remove=db.prepare('DELETE FROM fragments WHERE project=? AND kind=? AND request=? AND source=?');
const insert=db.prepare('INSERT INTO fragments VALUES (?,?,?,?,?,?,?,?)');
const scan=db.prepare('SELECT request,source,revision,vector FROM fragments WHERE project=? AND model=? AND kind=?');
function handle({op,ref,vectors,kind,query,threshold,deadline}) {
  switch(op) {
    case 'begin':
      db.prepare('DELETE FROM ready WHERE project=? AND model=?').run(project,model);
      db.exec('DELETE FROM visited'); return;
    case 'finish':
      db.prepare('DELETE FROM fragments WHERE project=? AND (kind,request,source,revision) NOT IN (SELECT * FROM visited)').run(project);
      db.prepare('INSERT OR IGNORE INTO ready VALUES(?,?)').run(project,model);
      return;
    case 'exists': visit.run(...key(ref)); return !!exists.get(project,model,...key(ref));
    case 'built': return !!db.prepare('SELECT 1 FROM ready WHERE project=? AND model=?').get(project,model);
    case 'warm': return !!db.prepare('SELECT 1 FROM fragments JOIN ready USING(project,model) WHERE project=? AND model=? AND kind=? LIMIT 1').get(project,model,kind);
    case 'remove': remove.run(project,ref.kind,ref.request,ref.source); return;
    case 'save':
      db.exec('BEGIN IMMEDIATE');
      try {
        db.prepare('DELETE FROM fragments WHERE project=? AND kind=? AND request=? AND source=? AND (model=? OR revision<>?)').run(project,ref.kind,ref.request,ref.source,model,ref.revision);
        vectors.forEach((v,i)=>insert.run(project,model,...key(ref),i,new Uint8Array(v.buffer,v.byteOffset,v.byteLength)));
        db.exec('COMMIT');
      } catch(e) {db.exec('ROLLBACK');throw e;}
      return;
    case 'search': {
      const best=[];
      for(const row of scan.iterate(project,model,kind)) {
        if(Date.now()>=deadline) throw Error('scan budget');
        if(row.vector.byteLength!==dims*4) throw Error('incompatible cache');
        const v=new Float32Array(row.vector.buffer,row.vector.byteOffset,dims);
        let score=0;
        for(let i=0;i<dims;i++) score+=v[i]*query[i];
        if(!Number.isFinite(score)||score<threshold) continue;
        const index=best.findIndex(r=>r.request===row.request && r.source===row.source);
        if(index!==-1 && best[index].score>=score) continue;
        if(index!==-1) best.splice(index,1);
        best.push({kind,request:row.request,source:row.source,revision:row.revision,score});
        best.sort((a,b)=>b.score-a.score);best.length=Math.min(10,best.length);
      }
      return best.map(({score,...ref})=>ref);
    }
    default: throw Error('bad cache request');
  }
}
parentPort.on('message',message=>{
  try {parentPort.postMessage({id:message.id,value:handle(message)});}
  catch {parentPort.postMessage({id:message.id,error:true});}
});
