// bun tools/handoff-eval.ts --memory [--vec=/absolute/vocabulary.vec]
// One public task per line. Nothing from the labels is sent with the query.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {mkdirSync, mkdtempSync, realpathSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join} from 'node:path';
import {NativeClient, WORKER} from '../rpc.ts';
import {history, type Recall, type Trace} from '../pi-history.ts';

const exact = `EADDRINUSE ECONNRESET ENOSPC ETIMEDOUT EPIPE EACCES EROFS ELOOP EBUSY ENOENT
parseManifest flushQueue restoreBackup joinSegments mergeHeaders decodeFrame buildGraph readConfig runSuite closeSession
src/ui/menu.ts lib/fs/walk.rs app/auth/oauth.py bin/launch.sh tools/audit.rb tests/fixture.sql docs/upgrade.md ci/check.yml infra/main.tf cmd/server.go
ERR_EMPTY_BODY ERR_BAD_MAGIC ERR_MISSING_TAG ERR_INVALID_STATE ERR_SCHEMA_DRIFT ERR_DUPLICATE_KEY ERR_STALE_HEAD ERR_BAD_ENCODING ERR_LOCK_TIMEOUT ERR_UNKNOWN_SCOPE`.split(/\s+/);
const pairs = (data: string) => data.trim().split('\n').map(line => line.split('|'));
const paraphrase = pairs(`
How to undo a rollout?|Revert the deployment to the previous image
Prevent double billing|Idempotent charges require unique payment keys
What slows down startup?|Cold launch waits on font discovery
Where are expired rows removed?|Nightly cleanup deletes obsolete records
Stop jobs from starving|Fair scheduling uses weighted queues
Handle a broken connection|Reconnect after socket loss
How do we shrink artifacts?|Compress binaries before upload
Why is rendering choppy?|Frame drops follow costly layout recalculation
Prevent concurrent edits|Optimistic locking guards document writes
Share objects between threads|Use a synchronized pool for workers
Keep messages in order|Sequence numbers guarantee ordered delivery
How can we undo a bad commit?|Revert the offending changeset
Find orphaned volumes|List disks without attached instances
Reduce database round trips|Batch SQL statements in a transaction
Make builds reproducible|Pin compiler and dependencies
Who can edit invoices?|Billing permissions require manager role
Defer expensive work|Lazy evaluation computes values on demand
Run tasks in parallel|Use a bounded concurrency executor
How to prevent stale reads?|Invalidate cached values on writes
Hide sensitive values in logs|Redact credentials before tracing
Skip invalid lines|Discard malformed input records
Recover a removed branch|Use reflog to locate deleted refs
Why are dates one day off?|Timezone conversion crosses midnight
Avoid losing edits on exit|Autosave drafts before shutdown
Limit incoming traffic|Rate limiting uses a token bucket
Protect against partial updates|Atomic replacement uses rename
Handle a full disk|Rotate oversized archives to reclaim space
How to detect leaked handles?|Track open file descriptors
Which binary is selected?|PATH resolution picks the first executable
Prevent infinite recursion|Cycle detection terminates graph traversal
Why are requests waiting?|Pool exhaustion blocks callers
Cancel pending downloads|Abort outstanding transfers on close
What makes the page load faster?|Preload critical stylesheets
Stop flaky assertions|Replace sleeps with deterministic barriers
How to compare releases?|Diff tagged versions in git
Avoid cloning large objects|Pass immutable references instead of copies
Why is output garbled?|Incorrect charset corrupts text
Reduce repeated parsing|Memoize syntax trees by content digest
Who owns a crashed process?|Supervisor restarts failed children
How to find the original caller?|Inspect the stack trace`);
const bilingual = pairs(`
Как откатить релиз?|Rollback the release using the stable tag
Восстановить бэкап|Restore backup from yesterday
Задержка при входе|Login latency exceeds the target
Сбой миграции|Migration failure requires manual repair
Кэш и производительность|Cache performance depends on locality
Таймаут и повтор|Timeout triggers retry with backoff
Проверить права|Inspect permissions before access
Взаимоблокировка БД|Database deadlock detected
Развернуть зависимости|Deploy dependencies first
Тестирование после простоя|Testing after downtime is mandatory
Сборка мусора|Garbage collection pauses worker threads
Балансировщик нагрузки|Load balancer rotates healthy nodes
Очередь сообщений|Message queue has durable storage
Утечка памяти|Memory leak fixed in allocator
Проверка подписи|Signature verification runs locally
Истечение сертификата|Certificate expiration blocks renewal
Сжатие изображений|Image compression is lossless
Слияние веток|Merge branches after review
Ограничение скорости|Rate limiter enforces quotas
Потеря пакетов|Packet loss on wireless links
Release deployment|Развертывание нового релиза
Cache restore|Восстановление кеша из снимка
Service outage|Недоступность сервиса ночью
Authentication failure|Сбой при входе
Database migration|Миграция БД вручную
Dependency tests|Тесты на зависимости
Retry timeout|Таймаут на повтор операции
Rollback performance|Производительность при операции откат
Backup latency|Задержка при выполнении бэкапа
Authorization deadlock|Авторизация вызывает взаимоблокировку
Source maps|Карты исходного кода включены
Build pipeline|Конвейер сборки обновлён
Lock contention|Конкуренция за блокировки растёт
Disk pressure|Не хватает места на диске
Request tracing|Трассировка запросов включена
Event loop|Цикл событий остановлен
Input validation|Проверка ввода на сервере
Crash dump|Дамп аварийного завершения сохранён
Clock drift|Расхождение часов мешает синхронизации
Feature toggles|Флаги функций выключены`);
const incidents = pairs(`
Atlas 502 spike|Atlas gateway restarted after 502 burst
Vega import stuck|Vega import blocked on locks
Orion DNS outage|Orion resolver dropped DNS replies
Lyra lost orders|Lyra orders replayed from archive
Gemini crash|Gemini null pointer crash during export
Fenix expired sessions|Fenix sessions ended after clock jump
Hydra deployment failed|Hydra missing image tag stopped deployment
Taurus dropped spans|Taurus telemetry buffer overflowed
Eridanus disk saturation|Eridanus snapshots consumed all disk space
Neptune rollback|Neptune rollback waiting for approval
Mercury queue lag|Mercury overloaded consumers drained queue
Pluto invalid invoices|Pluto tax rounding corrupted invoices
Luna blank page|Luna stylesheet hid main page
Sol deadlock|Sol deadlock resolved by lock ordering
Terra slow queries|Terra queries missed index
Mars checksum mismatch|Mars artifact checksum failed verification
Venus sync failed|Venus upstream sync rate limited
Titan load surge|Titan traffic doubled during campaign
Rhea missing alerts|Rhea alerts muted by schedule
Io build hang|Io build waited for a prompt
Europa high latency|Europa latency increased during compaction
Ceres stale replicas|Ceres replicas lag after migration
Pallas invalid redirects|Pallas redirects lost path prefix
Juno failed payments|Juno payments rejected by provider
Vesta corrupt archive|Vesta archive truncated by failed upload
Dione memory growth|Dione retained unbounded memory buffers
Iris duplicate delivery|Iris delivery retried after lost acknowledgement
Echo login failures|Echo login failed after cookie change
Helios node eviction|Helios node ran out of inodes
Nix lost events|Nix events recovered from journal`);
const mutable = 'packageManager testRunner maxConnections poolSize primaryRegion releaseChannel defaultBranch compilerVersion storageClass logFormat retryPolicy imageTag shellPath moduleSystem queueDepth cacheTTL schemaVersion apiEndpoint transportProtocol workerCount buildTarget databasePort metricPrefix featureGate tracingBackend'.split(' ');
const negative = 'zirconia holography astrometry phonetics volcanology embroidery plankton astrolabe terracotta accordion glacier cinnamon amphora sequoia harpsichord archaeology telescope fibonacci fjord керамика палеонтология туманность мозаика акварель янтарь'.split(' ');
const groups: Record<string,string[][]> = {exact: exact.map(id => [id,`Inspect ${id} before publishing`]), paraphrase, bilingual, incidents,
  mutable: mutable.map(id => [`Current ${id}`,`${id} now uses the approved setting`]), negative: negative.map(q => [q])};
assert.deepEqual(Object.values(groups).map(a => a.length), [40,40,40,30,25,25]);
export const cases = Object.entries(groups).flatMap(([category, rows]) => rows.map(([query, text], i) => {
  const request = `${category}-${i}`, version = category === 'mutable' ? 2 : 1;
  return {category, query, text, split: i%2 ? 'control' : 'dev', request, version,
    expected: text ? [`${request}:live:${version}`] : [], forbidden: [`${request}:revoked:1`,`${request}:live:1:foreign`,...(version===2 ? [`${request}:live:1`] : [])]};
}));
const root = process.argv.includes('--memory') ? realpathSync(mkdtempSync(join(tmpdir(),'brain-quality-'))) : '';
const vectors = process.argv.find(s => s.startsWith('--vec='))?.slice(6) || join(root,'sample.vec');
export const binding = (project: string, dir=root) => ({project,kbRoot:join(dir,'notes'),stateDir:join(dir,project),conversationMemory:false});
const turn = {cmd:'runtime_turn',session:'eval',agent:'pi',agentKind:'pi-rpc',cwd:root};
const open = (worker: NativeClient, project: string, options = {}) => worker.call<{vectorsLoaded?:boolean}>({cmd:'runtime_open',host:'pi',cwd:root,binding:binding(project),...options});
const percentile = (values:number[], q:number) => +values.sort((a,b)=>a-b)[Math.ceil(q*values.length)-1].toFixed(3);
export async function seed(project:string, n:number, dir=root) {
  const worker = new NativeClient([WORKER,'--memory']);
  const journal = (operation:string, args:unknown) => worker.call({cmd:'journal',session:project,operation,args});
  const put = (request:string,key:string,summary:string,expected=0) => journal('put',{request,input:{kind:'memory',key,summary,expected,operation:`${key}-${expected}`,next:'',refs:[],externalId:'user',outcome:'observed'}});
  try {
    await worker.call({cmd:'runtime_open',host:'pi',cwd:dir,binding:binding(project,dir)});
    let live=0;
    for (const {query,text,request,version} of cases) {
      if (project==='foreign') {await put(request,'live',query); continue;}
      await put(request,'revoked',query);
      await journal('retract',{request,key:'revoked',expected:1,operation:'remove'});
      if (!text) continue;
      if (version===2) await put(request,'live',`${query} obsolete value`);
      await put(request,'live',text,version-1); live++;
    }
    const noise = ['service rollback staging','deployment latency metrics','file lock recovery','cache database backup','tests failed during release','review queue worker'];
    for(let i=live;i<n;i++) await put(`noise-${i}`,'live',`${noise[i%noise.length]} shard ${i}`);
  } finally {await worker.close();}
}
async function evaluate(n:number, mode:string, options:object, binary=WORKER) {
  const worker = new NativeClient([binary,'--memory']);
  try {
    const start = performance.now();
    assert.notEqual((await open(worker,`scale${n}`,options)).vectorsLoaded,false);
    const coldMs=+(performance.now()-start).toFixed(2);
    for(let i=0;i<10;i++) await worker.call({...turn,prompt:cases[i].query});
    const rows=[];
    for (const task of cases) {
      const t=performance.now();
      const {recent,trace}=await worker.call<{recent:Recall[];trace?:Trace[]}>({...turn,prompt:task.query});
      const ms=performance.now()-t;
      assert(recent.length<=5);
      assert(recent.every(r=>r.session===`scale${n}` && r.key==='live' && r.version===(r.request.startsWith('mutable-')?2:1)));
      const ids=recent.map(r=>`${r.request}:${r.key}:${r.version}`);
      assert(!ids.some(id=>task.forbidden.includes(id)||id.includes(':revoked:')||id.endsWith(':foreign')));
      const rank=ids.findIndex(id=>task.expected.includes(id))+1;
      const {bytes}=history(recent,trace);
      assert(bytes<=2048);
      rows.push({...task,rank,ms,bytes,extra:ids.length});
    }
    const rssKiB = process.platform==='win32' ? null : Number(execFileSync('ps',['-o','rss=','-p',String(worker.pid)]));
    for (const split of ['dev','control']) for(const category of Object.keys(groups)) {
      const a=rows.filter(r=>r.split===split && r.category===category);
      const mean=(fn:(row:typeof a[number])=>number)=>+(a.reduce((s,r)=>s+fn(r),0)/a.length).toFixed(4);
      console.log(JSON.stringify({n,mode,split,category,count:a.length,coldMs,rssKiB,p95Ms:percentile(a.map(r=>r.ms),.95),bytes:mean(r=>r.bytes),
        ...(category==='negative'?{falseHints:mean(r=>r.extra)}:{recall5:mean(r=>+(r.rank>0)),mrr:mean(r=>r.rank?1/r.rank:0),top1:mean(r=>+(r.rank===1))})}));
    }
  } finally {await worker.close();}
}
if (process.argv.includes('--memory')) try {
  for(const dir of ['notes','foreign','scale1000','scale20000']) mkdirSync(join(root,dir),{mode:0o700});
  if(vectors===join(root,'sample.vec')) writeFileSync(vectors,'4 2\ncar 1 0\nvehicle 1 0\nstartup 0 1\nlaunch 0 1\n');
  await seed('foreign',0);
  for (const n of [1000,20000]) {
    const start=performance.now(); await seed(`scale${n}`,n);
    console.log(JSON.stringify({n,seedMs:Math.round(performance.now()-start)}));
    await evaluate(n,'fts',{lexicalOnly:true});
    await evaluate(n,'concepts',{});
    await evaluate(n,'vectors',{vectors});
    await evaluate(n,'rrf',{ranking:'rrf'});
  }
} finally {rmSync(root,{recursive:true,force:true});}
