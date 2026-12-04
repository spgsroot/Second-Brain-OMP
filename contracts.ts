import type {SearchPacket} from './kb';

// Paths select the shared store; they do not grant per-agent permissions.
export type Binding = {
  project: string; worktrees?: string[]; stateDir: string;
  conversationMemory?: boolean;
  kbRoot: string;
};
export type Source = {id:string; revision:string; text:string};
export type Kb = {
  search(query:string):Promise<SearchPacket>;
  read(id:string, revision?:string):Promise<Source>;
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
  requests():Promise<string[]>;
  recall(query:string):Promise<Entry[]>;
  list(request:string):Promise<Entry[]>;
  read(request:string,key:string):Promise<Entry|null>;
  put(request:string,session:string,input:Put,readVersion?:number):Promise<Entry>;
  retract(request:string,key:string,expected:number,session:string,operation:string):Promise<void>;
  close():Promise<void>;
};
