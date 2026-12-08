// Spike #22: does the official OpenAI TypeScript SDK carry our sandbox tool-call item?
//
// Same operations and output as ../py/check.py, plus the two TS-only paths the SDK README points callers
// to for function calling: `toResponseInputItems()` for manual history, and `ResponsesToolRunner`.
// Runs against the stub only. One JSON line per operation: {sdk, shape, op, verdict, detail}.
//
// Usage: node check.mjs <stub base url> <ext|mcp>

import OpenAI from 'openai';
import { toResponseInputItems } from 'openai/lib/responses/ResponseInputItems';
import { ResponsesToolRunner } from 'openai/helpers/responses-tool-runner';
import { VERSION } from 'openai/version';

const [BASE, SHAPE] = process.argv.slice(2);
const client = new OpenAI({ baseURL: `${BASE}/${SHAPE}/v1`, apiKey: 'stub-not-a-key', maxRetries: 0, timeout: 10_000 });

const EXT = SHAPE.startsWith('ext');
const TYPE = EXT ? 'sandcrab:tool_call' : 'mcp_call';
const OUTPUT = 'README.md\nsrc\n';
const ARGS = JSON.stringify({ command: 'ls' });
// Events the caller must see: the extension event where the stub sends one, the SDK-known mcp events.
const EXPECT = [
  ...(SHAPE === 'ext' || SHAPE === 'mcpx' ? ['sandcrab:tool_call.output.delta'] : []),
  ...(EXT ? [] : ['response.mcp_call.completed']),
];
const missing = (types) => EXPECT.filter((e) => !types.includes(e));
const expected = EXPECT.length ? EXPECT.join(', ') : 'core events only';
const WEATHER = {
  type: 'function',
  name: 'get_weather',
  description: 'Weather of a city.',
  parameters: { type: 'object', properties: { city: { type: 'string' } }, required: ['city'], additionalProperties: false },
  strict: true,
};

class Lost extends Error {}

function checkItem(item, where) {
  const want = { type: TYPE, name: 'bash', arguments: ARGS, output: OUTPUT, exit_code: 0, ...(EXT ? {} : { server_label: 'sandcrab' }) };
  const got = Object.fromEntries(Object.keys(want).map((k) => [k, item?.[k]]));
  if (JSON.stringify(got) !== JSON.stringify(want)) throw new Lost(`${where}: ${JSON.stringify(got)}`);
}

function sandboxOf(output) {
  const found = output.find((i) => i.type === TYPE);
  if (!found) throw new Lost(`no ${TYPE} in output (types: ${output.map((i) => i.type)})`);
  return found;
}

async function stubLog() {
  return (await fetch(`${BASE}/_log`)).json();
}

const firstCall = (output) => {
  const call = output.find((i) => i.type === 'function_call');
  if (!call) throw new Lost('no function_call in output');
  return call;
};

const ops = {
  async create() {
    const r = await client.responses.create({ model: 'sandcrab-agent', input: 'list files' });
    checkItem(sandboxOf(r.output), 'create');
    if (r.output_text !== 'Listed 2 files.') throw new Lost(`output_text ${JSON.stringify(r.output_text)}`);
    return 'item kept as plain JSON; output_text ok';
  },

  async 'stream (raw events)'() {
    const types = [];
    let final;
    for await (const e of await client.responses.create({ model: 'sandcrab-agent', input: 'list files', stream: true })) {
      types.push(e.type);
      if (e.type === 'response.completed') final = e.response;
    }
    if (missing(types).length) throw new Lost(`${missing(types)} not delivered; got ${types}`);
    checkItem(sandboxOf(final.output), 'response.completed');
    return `${types.length} events incl. ${expected}; final item intact`;
  },

  async 'stream helper'() {
    const types = [];
    let text = '';
    const stream = client.responses.stream({ model: 'sandcrab-agent', input: 'list files' });
    stream.on('response.output_text.delta', (e) => (text += e.delta));
    for await (const e of stream) types.push(e.type);
    const final = await stream.finalResponse();
    checkItem(sandboxOf(final.output), 'finalResponse');
    if (text !== 'Listed 2 files.' || final.output_text !== 'Listed 2 files.') throw new Lost(`text ${text} / ${final.output_text}`);
    if (missing(types).length) throw new Lost(`final item ok but the helper did not pass on ${missing(types)}`);
    return `final item intact; text deltas ok; ${expected} passed on`;
  },

  async retrieve() {
    const created = await client.responses.create({ model: 'sandcrab-agent', input: 'list files' });
    const r = await client.responses.retrieve(created.id);
    checkItem(sandboxOf(r.output), 'retrieve');
    return 'item intact';
  },

  async 'retrieve + stream resume'() {
    const created = await client.responses.create({ model: 'sandcrab-agent', input: 'list files' });
    const stream = client.responses.stream({ response_id: created.id, starting_after: 2 });
    for await (const _ of stream);
    const final = await stream.finalResponse();
    checkItem(sandboxOf(final.output), 'resumed finalResponse');
    return 'resumed after seq 2; final item intact';
  },

  async 'cancel (background)'() {
    const queued = await client.responses.create({ model: 'sandcrab-agent', input: 'list files', background: true });
    const r = await client.responses.cancel(queued.id);
    if (r.status !== 'cancelled') throw new Lost(`status ${r.status}`);
    checkItem(sandboxOf(r.output), 'cancel');
    return 'status cancelled; item kept';
  },

  async 'function call: previous_response_id'() {
    const r1 = await client.responses.create({ model: 'sandcrab-agent', input: 'weather?', tools: [WEATHER] });
    checkItem(sandboxOf(r1.output), 'turn 1');
    const call = firstCall(r1.output);
    const r2 = await client.responses.create({
      model: 'sandcrab-agent',
      previous_response_id: r1.id,
      tools: [WEATHER],
      input: [{ type: 'function_call_output', call_id: call.call_id, output: '{"sky":"sunny"}' }],
    });
    if (r2.output_text !== 'It is sunny in Lisbon.') throw new Lost(`turn 2 text ${r2.output_text}`);
    return 'previous_response_id + function_call_output; sandbox item only shown, never sent back';
  },

  async 'function call: explicit history (raw output)'() {
    const history = [{ role: 'user', content: 'weather?' }];
    const r1 = await client.responses.create({ model: 'sandcrab-agent', input: history, tools: [WEATHER] });
    const call = firstCall(r1.output);
    const input = [...history, ...r1.output, { type: 'function_call_output', call_id: call.call_id, output: '{"sky":"sunny"}' }];
    const r2 = await client.responses.create({ model: 'sandcrab-agent', input, tools: [WEATHER] });
    if (r2.output_text !== 'It is sunny in Lisbon.') throw new Lost(`turn 2 text ${r2.output_text}`);
    const sent = (await stubLog()).at(-1).body.input;
    const echoed = sent.find((i) => i.type === TYPE);
    if (!echoed) throw new Lost(`sandbox item not sent back; sent ${sent.map((i) => i.type)}`);
    checkItem(echoed, 'sent back');
    return `output items appended as they are; ${TYPE} sent back intact`;
  },

  async 'function call: explicit history (toResponseInputItems, README way)'() {
    const history = [{ role: 'user', content: 'weather?' }];
    const r1 = await client.responses.create({ model: 'sandcrab-agent', input: history, tools: [WEATHER] });
    const call = firstCall(r1.output);
    const input = [...history, ...toResponseInputItems(r1.output), { type: 'function_call_output', call_id: call.call_id, output: '{"sky":"sunny"}' }];
    const r2 = await client.responses.create({ model: 'sandcrab-agent', input, tools: [WEATHER] });
    if (r2.output_text !== 'It is sunny in Lisbon.') throw new Lost(`turn 2 text ${r2.output_text}`);
    const sent = (await stubLog()).at(-1).body.input;
    const echoed = sent.find((i) => i.type === TYPE);
    if (!echoed) throw new Lost(`sandbox item dropped by toResponseInputItems; sent ${sent.map((i) => i.type)}`);
    checkItem(echoed, 'sent back');
    return `${TYPE} normalized and sent back intact`;
  },

  async 'function call: ResponsesToolRunner'() {
    return runner([WEATHER]);
  },
};

if (!EXT) {
  // The runner only accepts an mcp_call whose server_label the caller declared as an `mcp` tool. Try that too:
  // it means every caller must send a tool entry for our sandbox, which the server would have to accept.
  ops['function call: ResponsesToolRunner + declared mcp tool'] = () =>
    runner([WEATHER, { type: 'mcp', server_label: 'sandcrab', server_url: 'https://sandcrab.invalid/mcp', require_approval: 'never' }]);
  // Smaller declarations, no server_url: which fields does the runner need? The serve API could take the
  // smallest one as "use the sandbox tools".
  ops['function call: ResponsesToolRunner + mcp tool, label only'] = () =>
    runner([WEATHER, { type: 'mcp', server_label: 'sandcrab' }]);
  ops['function call: ResponsesToolRunner + mcp tool, label + require_approval never'] = () =>
    runner([WEATHER, { type: 'mcp', server_label: 'sandcrab', require_approval: 'never' }]);
}

async function runner(tools) {
  const seen = [];
  const r = new ResponsesToolRunner({
    functions: [{ tool: WEATHER, execute: (args) => (seen.push(args), '{"sky":"sunny"}') }],
  });
  const final = await r.run(client, { model: 'sandcrab-agent', input: [{ role: 'user', content: 'weather?' }], tools: tools.filter((t) => t !== WEATHER) });
  if (final.output_text !== 'It is sunny in Lisbon.') throw new Lost(`final text ${final.output_text}`);
  const sent = (await stubLog()).at(-1).body.input;
  const echoed = sent.find((i) => i.type === TYPE);
  if (!echoed) throw new Lost(`runner ran get_weather (${JSON.stringify(seen)}) but dropped ${TYPE} from the replayed history`);
  checkItem(echoed, 'replayed by runner');
  return `runner ran get_weather(${JSON.stringify(seen[0])}) and replayed ${TYPE} intact`;
}

for (const [name, fn] of Object.entries(ops)) {
  let verdict, detail;
  try {
    detail = await fn();
    verdict = 'works';
  } catch (e) {
    verdict = e instanceof Lost ? 'loses data' : 'breaks';
    detail = e instanceof Lost ? e.message : `${e.constructor.name}: ${e.message}`;
  }
  console.log(JSON.stringify({ sdk: `typescript openai ${VERSION}`, shape: TYPE, variant: SHAPE, op: name, verdict, detail }));
}
