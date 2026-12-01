import {createHash} from 'node:crypto';
import {realpathSync} from 'node:fs';
import {relative,resolve,sep} from 'node:path';
import {safeNote,sensitive} from './privacy';

type ToolResult={toolName:string;toolCallId:string;input:Record<string,unknown>;isError:boolean;content:readonly {type:string;text?:string}[]};
export type Observation={source:string;receipt:string;callId:string;terminal:boolean;externalId:string};
const sha=(text:string)=>createHash('sha256').update(text).digest('hex');

// Issue receipts only for recognized results from this turn. Never journal command output or source code.
export function observe(event:ToolResult,cwd:string,session:string):Observation|undefined {
  if(!['bash','read'].includes(event.toolName) || !/^[\w.:-]{1,256}$/.test(event.toolCallId??''))return;
  const body=event.content.map(p=>p.type==='text'?p.text:'').join('\n');
  if(!body || body.length>256_000)return;
  let source:string,terminal=false,externalId='';
  if(event.toolName==='read'){
    const path=String(event.input.path??'').match(/^([^:\n]+\.(?:[cm]?[jt]sx?|py|rs|go|java|cpp|hpp|c|h|sh|toml))(?::[\w,+:-]+)?$/i)?.[1];
    if(event.isError || !path || sensitive(body))return;
    const abs=resolve(cwd,path),rel=relative(cwd,abs);
    if(!rel || rel.startsWith('..'+sep) || rel.split(sep).some(p=>p.startsWith('.') || p==='node_modules') || !safeNote(rel))return;
    try{if(realpathSync(abs)!==abs)return;}catch{return;}
    source=`Read ${rel}; result sha256 ${sha(body)}`;
  }else{
    const cmd=String(event.input.command??'').trim();
    if(cmd.length>160)return;
    if(/^(?:bun test|cargo test|pytest)(?: [\w./-]+)*$/.test(cmd)){
      if(!safeNote(cmd)||sensitive(body))return;
      const failed=/\b[1-9]\d* (?:fail|failed|errors?)\b/i.test(body);
      if(!failed && (event.isError || !/\b[1-9]\d* (?:pass|passed)\b/i.test(body)))return;
      source=`Tests ${failed?'failed':'passed'}: ${cmd}`;terminal=true;
    }else{
      const run=cmd.match(/^gh run view (\d{1,20}) --json databaseId,status,conclusion$/);
      if(event.isError || !run)return;
      // The requested numeric run ID can look like a phone. Screen the remaining text, including stderr.
      if(sensitive(body.replace(/"databaseId"\s*:\s*\d+(?=\s*[,}])/g,'"databaseId":0')))return;
      const json=body.trimEnd().replace(/(?:\r?\n+\[(?:took \d+(?:\.\d+)?(?:ms|s)|next call: set -e off)\])+$/u,'');
      let row;try{row=JSON.parse(json);}catch{return;}
      if(typeof row!=='object'||!row || Array.isArray(row)||Object.keys(row).some(k=>!['databaseId','status','conclusion'].includes(k)))return;
      if(String(row.databaseId)!==run[1] || !['queued','in_progress','pending','requested','waiting','completed'].includes(row.status))return;
      terminal=row.status==='completed';
      if(!terminal && row.conclusion!=='' && row.conclusion!==null)return;
      if(terminal && !['success','failure','cancelled','timed_out','skipped','neutral','action_required','stale','startup_failure'].includes(row.conclusion))return;
      externalId=run[1];source=`GitHub Actions run ${externalId}: ${row.status}${terminal?' ('+row.conclusion+')':''}`;
    }
  }
  return {source,terminal,externalId,callId:event.toolCallId,receipt:sha(JSON.stringify([session,event.toolCallId,event.toolName,source]))};
}
