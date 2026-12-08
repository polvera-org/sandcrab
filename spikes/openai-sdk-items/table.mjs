// Turns the JSON lines of py/check.py and ts/check.mjs into the Markdown table of RESULTS.md.
// Usage: node table.mjs results.jsonl
import { readFileSync } from 'node:fs';

const rows = readFileSync(process.argv[2], 'utf8').trim().split('\n').map((l) => JSON.parse(l));
const variants = ['ext', 'extq', 'mcp', 'mcpx'];
const head = {
  ext: '`sandcrab:tool_call` + `sandcrab:` event',
  extq: '`sandcrab:tool_call`, core events only',
  mcp: '`mcp_call`, `response.mcp_call.*` events',
  mcpx: '`mcp_call` + one `sandcrab:` event',
};
const mark = { works: 'works', 'loses data': '**loses data**', breaks: '**breaks**' };

const keys = [];
for (const r of rows) {
  const k = `${r.sdk}\u0000${r.op}`;
  if (!keys.includes(k)) keys.push(k);
}
console.log(`| SDK | Operation | ${variants.map((v) => head[v]).join(' | ')} |`);
console.log(`| --- | --- | ${variants.map(() => '---').join(' | ')} |`);
for (const k of keys) {
  const [sdk, op] = k.split('\u0000');
  const cells = variants.map((v) => {
    const r = rows.find((x) => x.sdk === sdk && x.op === op && x.variant === v);
    return r ? mark[r.verdict] : 'n/a';
  });
  console.log(`| ${sdk} | ${op} | ${cells.join(' | ')} |`);
}

const bad = rows.filter((r) => r.verdict !== 'works');
if (bad.length) {
  console.log('\nNot working:');
  for (const r of bad) console.log(`- ${r.sdk}, ${r.op}, ${r.variant}: ${r.verdict}: ${r.detail}`);
}
