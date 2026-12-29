// Development-only adapter. No model downloads, DNS, proxies, redirects or remote fallback.
import {request} from 'node:http';
import {Worker} from 'node:worker_threads';

export const models = new Map([
  ['intfloat/multilingual-e5-small',{dims:384, query:'query: ', document:'passage: ',similar:'query: '}],
  ['sergeyzh/BERTA',{dims:768, query:'search_query: ', document:'search_document: ',similar:'paraphrase: '}],
]);
export function encoder({url,model,revision}) {
  const spec=models.get(model);
  if (!spec || !/^[\w.-]{1,128}$/.test(revision??'') || !/^http:\/\/(127\.0\.0\.1|\[::1\]):[1-9]\d{0,4}\/v1\/embeddings$/.test(url)) throw Error('expected pinned local encoder');
  const endpoint=new URL(url);
  return {dims:spec.dims, key:JSON.stringify([model,revision,'mean','unicode-768-v1']),
    async encode(role,texts,signal) {
      if(!Object.hasOwn(spec,role)||role==='dims'||!texts.length||texts.length>8) throw Error('bad batch');
      const input=texts.map(s=>spec[role]+s);
      const body=JSON.stringify({model,revision,input,pooling:'mean',max_length:512});
      const reply=await new Promise((resolve,reject)=>{
        const req=request(endpoint,{method:'POST',signal,agent:false,headers:{'Content-Type':'application/json','Content-Length':Buffer.byteLength(body)}},res=>{
          if(res.statusCode!==200) {res.destroy();reject(Error('encoder status'));return;}
          const chunks=[];let bytes=0;
          res.on('error',reject);
          res.on('data',chunk=>{bytes+=chunk.length;if(bytes>512*1024) res.destroy(Error('encoder limit'));else chunks.push(chunk);});
          res.on('end',()=>{try {resolve(JSON.parse(Buffer.concat(chunks).toString()));} catch {reject(Error('encoder payload'));}});
        });
        req.on('error',reject);req.end(body);
      });
      if(reply.model!==model||reply.revision!==revision||reply.pooling!=='mean'||!Array.isArray(reply.data)||reply.data.length!==input.length) throw Error('encoder mismatch');
      return reply.data.map(({index,embedding},i)=>{
        if(index!==i||!Array.isArray(embedding)||embedding.length!==spec.dims||!embedding.every(Number.isFinite)) throw Error('invalid embedding');
        const norm=Math.hypot(...embedding);
        if(!Number.isFinite(norm)||!norm) throw Error('zero vector');
        return Float32Array.from(embedding,v=>v/norm);
      });
    }};
}

function cacheThread(options) {
  const worker=new Worker(new URL('./semantic-worker.mjs',import.meta.url),{workerData:options});
  const pending=new Map(); let seq=0, dead=false;
  function fail() { dead=true;for(const {reject} of pending.values()) reject(Error('cache unavailable'));pending.clear(); }
  worker.on('error',fail);worker.on('exit',fail);
  worker.on('message',({id,error,value})=>{
    const callbacks=pending.get(id);pending.delete(id);
    if(error) callbacks?.reject(Error('cache error'));else callbacks?.resolve(value);
  });
  return {call(op,args={}) {
    if(dead||pending.size>=16) return Promise.reject(Error('cache busy'));
    return new Promise((resolve,reject)=>{const id=++seq; pending.set(id,{resolve,reject});worker.postMessage({op,id,...args});});
  },close(){fail();return worker.terminate();}};
}

// A cache reference alone never authorizes a result. Re-resolve against the
// primary store after encoding and again after every nearest-neighbor scan.
export function semantic(settings, project, rpc) {
  const model=encoder(settings);
  let failures=0;
  const threshold=settings.threshold;
  if(!Number.isFinite(threshold)||threshold<0||threshold>1) throw Error('set a measured retrieval threshold');
  const lifetime=new AbortController();
  let cache, opening, draining, cooldown=0, busy=false, indexing=false;
  const queue=new Map();
  const call=(action,data={})=>{lifetime.signal.throwIfAborted();return rpc({action,project,...data});};
  async function db(op,data) {
    lifetime.signal.throwIfAborted();
    opening??=call('open').then(({path})=>{
      lifetime.signal.throwIfAborted();
      cache=cacheThread({path,project,model:model.key,dims:model.dims});
    });
    await opening;
    return cache.call(op,data);
  }
  async function indexRow({ref,body}) {
    if(await db('exists',{ref})) return 0;
    const chars=Array.from(body), vectors=[];
    for(let start=0;start<chars.length;start+=768*8) {
      const batch=[];
      for(let i=start;i<Math.min(chars.length,start+768*8);i+=768) batch.push(chars.slice(i,i+768).join(''));
      vectors.push(...await model.encode('document',batch,AbortSignal.any([lifetime.signal,AbortSignal.timeout(10000)])));
    }
    if(!(await call('resolve',{refs:[ref]}))[0]) {await db('remove',{ref});return 0;}
    await db('save',{ref,vectors});
    // Close the gap between the last primary read and the separate cache commit.
    if(!(await call('resolve',{refs:[ref]}))[0]) {await db('remove',{ref});return 0;}
    return vectors.length;
  }
  function schedule() {
    if(!indexing && queue.size && Date.now()>=cooldown) draining=drain();
  }
  async function drain() {
    indexing=true;
    try {
      while(queue.size) {
        const [k,ref]=queue.entries().next().value;queue.delete(k);
        if(!await db('built')) continue; // first build must be explicit
        const row=await call('item',{ref});
        if(row) await indexRow(row);else await db('remove',{ref});
      }
    } catch {cooldown=Date.now()+30000;} finally {indexing=false;}
  }
  return {
    get failures() {return failures;},
    async build() {
      await draining;
      if(indexing) throw Error('indexing in progress');
      indexing=true;let fragments=0, sources=0;
      try {
        await db('begin');
        for(const kind of ['entry','source']) {
          let cursor=null;
          do {
            const page=await call('page',{kind,cursor});
            for(const row of page.rows) {fragments+=await indexRow(row);sources++;}
            cursor=page.next;
          } while(cursor);
        }
        await db('finish');cooldown=0;
        return {sources,encodedFragments:fragments};
      } finally {indexing=false;schedule();}
    },
    changed({request,key}) {
      if(!request||!key||key==='checkpoint') return;
      if(queue.size<32) queue.set(JSON.stringify([request,key]),{kind:'entry',request,source:key});
      schedule();
    },
    async remove(request,key) {
      queue.delete(JSON.stringify([request,key]));
      await db('remove',{ref:{kind:'entry',request,source:key}});
    },
    async search(kind,query,automatic=false) {
      if(!query?.trim()||busy||Date.now()<cooldown||(automatic&&!settings.auto)) return [];
      busy=true;
      const deadline=Date.now()+100;
      const signal=AbortSignal.any([lifetime.signal,AbortSignal.timeout(100)]);
      const run=async()=>{
        if(!await call('allow',{query}) || !await db('warm',{kind})) return [];
        const [v]=await model.encode('query',[query],signal);
        const refs=await db('search',{kind,query:v,threshold,deadline});
        if(!refs.length) return [];
        signal.throwIfAborted();
        const hits=await call('resolve',{refs});
        for(const [i,row] of hits.entries()) if(!row) await db('remove',{ref:refs[i]});
        return hits.filter(Boolean);
      };
      try {
        return await Promise.race([run(),new Promise((_,reject)=>signal.addEventListener('abort',()=>reject(Error('budget')),{once:true}))]);
      } catch {failures++;cooldown=Date.now()+30000;return [];}
      finally {busy=false;}
    },
    close(){lifetime.abort();queue.clear();return cache?.close();},
  };
}
