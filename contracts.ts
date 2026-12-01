import type {SearchPacket} from './kb';

// Project paths and source revisions are supplied by the operator, never by model tools.
export type Binding = {
  project: string; worktrees: string[]; stateDir: string;
  conversationMemory?: boolean;
  kbRoot: string; files: Record<string,string>;
};
// files maps approved relative Markdown paths to lowercase SHA-256 of exact file bytes.
export type Source = {id:string; revision:string; text:string};
export type Kb = {
  search(query:string):Promise<SearchPacket>;
  read(id:string, revision:string):Promise<Source>;
  close():Promise<void>;
};
export type Provenance = {basis:'user-report'|'tool-observation'|'agent-hypothesis'; source:string; receipt:string; callId?:string};
export type Ref = {id:string; revision:string};
export type Entry = {
  kind:'checkpoint'|'candidate'|'memory'; key:string; version:number; request:string; session:string;
  outcome:'unknown'|'observed'; summary:string; next:string; refs:Ref[]; externalId:string;
  provenance?:Provenance;
};
export type Put = Omit<Entry,'version'|'session'|'request'> & {expected:number; operation:string};
export type Journal = {
  requests():string[];
  recall(query:string):Entry[];
  list(request:string):Entry[];
  read(request:string,key:string):Entry|null;
  put(request:string,session:string,input:Put,readVersion?:number):Entry;
  retract(request:string,key:string,expected:number,session:string,operation:string):void;
  close():void;
};
