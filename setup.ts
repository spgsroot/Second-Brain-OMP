// Operator CLI. No note becomes readable until its reviewed bytes match an explicit approval.
import {createHash,randomUUID} from 'node:crypto';
import {closeSync,constants,existsSync,fstatSync,lstatSync,mkdirSync,openSync,readFileSync,realpathSync,renameSync,rmSync,statSync,writeFileSync} from 'node:fs';
import {homedir} from 'node:os';
import {basename,dirname,join,relative,resolve,sep} from 'node:path';
import {fileURLToPath} from 'node:url';
import {bind,projectPolicy} from './binding';

const usage='bun setup.ts init WORKTREE KB_ROOT [--memory] | review WORKTREE NOTE.md | approve WORKTREE NOTE.md SHA256 | revoke WORKTREE NOTE.md';
function inside(root:string,path:string){return path===root||path.startsWith(root+sep);}
function directory(path:string,privateMode=false){
  mkdirSync(path,{recursive:true,mode:0o700});
  const s=lstatSync(path);if(!s.isDirectory()||realpathSync(path)!==path||(privateMode&&(s.uid!==process.getuid?.()||(s.mode&0o077))))throw Error('Unsafe directory');
}
function source(root:string,id:string){
  if(!id.endsWith('.md')||/[\\\x00-\x1f]/.test(id)||id.split('/').some(s=>!s||s.startsWith('.')))throw Error('Expected a relative Markdown path');
  const path=join(root,id),fd=openSync(path,constants.O_RDONLY|constants.O_NOFOLLOW|constants.O_NONBLOCK);
  try{
    const s=fstatSync(fd),named=lstatSync(path);
    if(!s.isFile()||s.size>8*1024*1024||realpathSync(path)!==path||named.dev!==s.dev||named.ino!==s.ino)throw Error('Unsafe note');
    const bytes=readFileSync(fd);return {text:bytes.toString('utf8'),digest:createHash('sha256').update(bytes).digest('hex')};
  }finally{closeSync(fd);}
}
export function setup(args:string[]):string {
  const [cmd,project,arg,extra]=args;
  if(!project || !arg || args.length>4)throw Error(usage);
  const work=realpathSync(project),policy=projectPolicy(work),key=basename(policy,'.json');
  if(cmd==='init'){
    if(extra && extra!=='--memory')throw Error(usage);
    if(existsSync(policy))throw Error('Policy already exists; use review/approve instead');
    const kb=realpathSync(arg),state=join(homedir(),'.local','share','omp-second-brain',key);
    if(!statSync(work).isDirectory()||!statSync(kb).isDirectory()||[work,kb].some(p=>inside(p,state)||inside(p,policy)))throw Error('State and policy must be outside worktree and KB');
    directory(dirname(policy),true);directory(state,true);directory(join(work,'.omp'));const dir=join(work,'.omp','extensions');directory(dir);
    const loader=join(dir,'second-brain.ts');const src=relative(dir,fileURLToPath(new URL('./extension.ts',import.meta.url)));
    const content=`export { default } from ${JSON.stringify('./'+src)};\n`;
    const existing=existsSync(loader);if(existing && (!lstatSync(loader).isFile() || readFileSync(loader,'utf8')!==content))throw Error('Refusing to overwrite an unrelated loader');
    writeFileSync(policy,JSON.stringify({project:`project-${key.slice(0,16)}`,worktrees:[work],kbRoot:kb,stateDir:state,files:{},...(extra?{conversationMemory:true}:{})},null,2)+'\n',{flag:'wx',mode:0o600});
    try{if(!existing)writeFileSync(loader,content,{flag:'wx',mode:0o644});}catch(error){rmSync(policy);throw error;}
    return policy;
  }
  if(!['review','approve','revoke'].includes(cmd)||(cmd==='approve'?!/^[a-f0-9]{64}$/.test(extra??''):extra!==undefined))throw Error(usage);
  const load=()=>{const p=bind(policy);p.authorize(work);return p.binding;};
  if(cmd==='review'){
    const {text,digest}=source(load().kbRoot,arg);
    // Quote controls so the review itself cannot execute terminal escape sequences.
    return `${JSON.stringify(text)}\nSHA-256: ${digest}`;
  }
  const policyBefore=load();
  const lock=policy+'.lock',fd=openSync(lock,'wx',0o600),tmp=policy+'.'+randomUUID();
  try{
    const b=load();if(b.project!==policyBefore.project||b.kbRoot!==policyBefore.kbRoot)throw Error('Policy changed; review again');
    if(cmd==='approve'){
      if(source(b.kbRoot,arg).digest!==extra)throw Error('Digest mismatch; review the new bytes');
      b.files[arg]=extra;
    }else{
      if(!Object.hasOwn(b.files,arg))throw Error('Note is not approved');delete b.files[arg];
    }
    writeFileSync(tmp,JSON.stringify(b,null,2)+'\n',{mode:0o600,flag:'wx'});renameSync(tmp,policy);
    return `${cmd==='approve'?'Approved':'Revoked'} ${arg}`;
  }finally{closeSync(fd);rmSync(tmp,{force:true});rmSync(lock);}
}
if(import.meta.main){try{console.log(setup(process.argv.slice(2)));}catch(e){console.error(e instanceof Error?e.message:'Setup failed');process.exitCode=1;}}
