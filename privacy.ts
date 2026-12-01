// Exclude only the computational use of “token”, not other credential labels in the same source.
const countingTokens=/(?:расход|бюджет|количество|число|лимит|подсч[её]т|экономия)\s+токенов(?!\s*[:=])|токены\s+(?=в\s+промпте)|\btoken\s+(?:budget|usage|count|bucket|limit)\b|\b(?:count|input|output)\s+tokens\b/giu;
// A lifecycle status with no attached value is operational prose. Leave assignments and payloads intact.
const tokenStatus=/(?<![\p{L}\p{N}_])(?:список\s+токенов\s+(?:ист[её]к|обновл[её]н)|токены\s+(?:истекли|отозваны|обновлены)|tokens\s+(?:(?:have|were)\s+)?(?:expired|revoked|rotated))\s*[.!?]?\s*$/iu;
const credential=/парол|секрет|токен|password|passwd|passphrase|\bpwd\s*[:=]|secret|\btokens?\b|api[ _-]?key|private[ _-]?key|(?:bearer|basic)\s+[\w.+/=-]{8,}|(?:sk-|gh[pousr]_|glpat-|xox[baprs]-|AKIA|AIza|eyJ)[\w.-]{8,}|-----BEGIN [A-Z ]*PRIVATE KEY|:\/\/[^\s/]+:[^\s/]+@/iu;
const email=/[\p{L}\p{N}._%+-]+@[\p{L}\p{N}.-]+\.[\p{L}]{2,}/u;
const isoDate=/\b\d{4}-\d{2}-\d{2}(?:T\d{2}:\d{2}(?::\d{2}(?:\.\d+)?)?(?:Z|[+-]\d{2}:?\d{2})?)?\b/g;
export function sensitive(text:unknown):boolean {
  if(typeof text!=='string')return true;
  if(credential.test(text.replace(countingTokens,'').replace(tokenStatus,'')) || /(?:токен\p{L}*|token\w*)\s*[:=]/iu.test(text) || (text.includes('@')&&email.test(text)))return true;
  const prose=text.replace(isoDate,' ').replace(/\bGitHub Actions run \d{1,20}\b/g,' ');
  for(const [number] of prose.matchAll(/(?<![\p{L}\p{N}_])\+?\d[\d ().-]{6,}\d(?![\p{L}\p{N}_])/gu))if(number.replace(/\D/g,'').length>=10)return true;
  return false;
}
export function optOut(text:unknown):boolean {
  return typeof text==='string' && /не\s+(?:запомина(?:й(?:те)?|ть)|(?:сохраня(?:й(?:те)?|ть)|записыва(?:й(?:те)?|ть))\s+(?:(?:это|его|эту информацию)\s+)?в\s+(?:проектную\s+)?память)|\b(?:do\s+not|don['’]t)\s+(?:remember|memorize|(?:save|store|write|keep)\s+(?:(?:this|that|it)\s+)?(?:to|in|into)\s+(?:(?:project|your|the)\s+)?memory)\b/iu.test(text);
}
export function safeNote(text:unknown):boolean {
  return typeof text==='string' && !!text.trim() && !/[\x00-\x1f\x7f<>]/.test(text) && !sensitive(text) && !optOut(text);
}
