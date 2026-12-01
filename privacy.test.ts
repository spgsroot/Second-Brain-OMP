import {expect,test} from 'bun:test';
import {optOut,safeNote,sensitive} from './privacy';

test('Ops dates and LLM vocabulary remain usable',()=>{
  for(const s of ['Релиз откатили 2026-12-01, проверь версию','Сократи расход токенов в промпте','The token budget for 2026-12-01T04:03:02Z is lower'])expect(safeNote(s)).toBe(true);
  for(const s of ['список токенов истёк','Токены истекли.','Tokens were revoked.'])expect(safeNote(s)).toBe(true);
});
test('a harmless phrase cannot clear a credential elsewhere in the source',()=>{
  const value='test'+'-value-123456';
  const url=new URL('https://example.invalid/path');url.username='fixture';url.password=value;
  for(const s of ['Сократи расход токенов. токен: '+value,'мой пароль '+value,'token: '+value,'ghp_'+'a'.repeat(32),'-----BEGIN '+'PRIVATE KEY-----',url.href,'me'+'@example.invalid','+1 (202) 555-0199'])expect(sensitive(s)).toBe(true);
  for(const s of ['токен доступа: '+value,'токены истекли: '+value,'password: '+value+'. Tokens were revoked.'])expect(sensitive(s)).toBe(true);
});
test('distinguish the object of a save request',()=>{
  for(const s of ['не сохраняй файл, покажи дифф',"don't save the draft yet",'do not save the file to disk'])expect(optOut(s)).toBe(false);
  for(const s of ['не запоминай','не сохраняй это в память','do not remember',"don't save this to memory"])expect(optOut(s)).toBe(true);
});
