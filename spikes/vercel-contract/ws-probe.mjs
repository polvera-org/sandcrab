// WebSocket probe for a sandbox port URL. No dependency: a raw RFC 6455 client over TLS, so
// that pings, frame sizes and close events are under our control and visible.
//
//   node ws-probe.mjs idle <conn-file> <path> --label L [--ping-secs N] [--max-secs M] [--crabd]
//   node ws-probe.mjs size <conn-file> <path> --sizes 65536,1048576,...
//
// <conn-file> holds "<https url of the port> <crabd token hex>" (0600). Neither value is ever
// printed. `idle` sends nothing at all unless --ping-secs is given; with --crabd it first sends
// the crabd `auth` and `hello` frames, and a crabd `ping` at the end to prove the connection.
import tls from 'node:tls';
import fs from 'node:fs';
import crypto from 'node:crypto';

const [mode, connFile, path, ...rest] = process.argv.slice(2);
const opt = (name, dflt) => { const i = rest.indexOf('--' + name); return i < 0 ? dflt : rest[i + 1]; };
const flag = (name) => rest.includes('--' + name);
const [portUrl, crabdToken] = fs.readFileSync(connFile, 'utf8').trim().split(/\s+/);
const host = new URL(portUrl).host;
const label = opt('label', mode);
const T0 = Date.now();
const log = (event, extra = {}) => console.log(JSON.stringify({ t: +((Date.now() - T0) / 1000).toFixed(1), at: new Date().toISOString(), label, event, ...extra }));

function encode(op, payload) {
  const n = payload.length; let head;
  if (n < 126) head = Buffer.from([0x80 | op, 0x80 | n]);
  else if (n < 65536) { head = Buffer.alloc(4); head[0] = 0x80 | op; head[1] = 0x80 | 126; head.writeUInt16BE(n, 2); }
  else { head = Buffer.alloc(10); head[0] = 0x80 | op; head[1] = 0x80 | 127; head.writeBigUInt64BE(BigInt(n), 2); }
  const mask = crypto.randomBytes(4);
  const out = Buffer.allocUnsafe(n);
  for (let i = 0; i < n; i++) out[i] = payload[i] ^ mask[i & 3];
  return Buffer.concat([head, mask, out]);
}

// Connects and upgrades. Calls on.frame(op, fin, payload) per frame, on.end(how) once.
function connect(on) {
  return new Promise((resolve, reject) => {
    const sock = tls.connect({ host, port: 443, servername: host, ALPNProtocols: ['http/1.1'] });
    sock.setNoDelay(true);
    const key = crypto.randomBytes(16).toString('base64');
    let chunks = [], size = 0, upgraded = false, ended = false;
    const end = (how, extra) => { if (!ended) { ended = true; on.end?.(how, extra); } };
    const take = (n) => { const all = chunks.length === 1 ? chunks[0] : Buffer.concat(chunks); chunks = [all.subarray(n)]; size -= n; return all.subarray(0, n); };
    const peek = (n) => { if (chunks.length > 1 && chunks[0].length < n) chunks = [Buffer.concat(chunks)]; return chunks[0]; };
    sock.on('secureConnect', () => sock.write(`GET ${path} HTTP/1.1\r\nHost: ${host}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: ${key}\r\nSec-WebSocket-Version: 13\r\n\r\n`));
    sock.on('data', (d) => {
      chunks.push(d); size += d.length;
      if (!upgraded) {
        const all = Buffer.concat(chunks); const i = all.indexOf('\r\n\r\n');
        if (i < 0) return;
        const head = all.subarray(0, i).toString('latin1');
        const status = +head.split(' ')[1];
        chunks = [all.subarray(i + 4)]; size = chunks[0].length;
        if (status !== 101) {
          // Header names only, plus the body: values may carry ids.
          const names = head.split('\r\n').slice(1).map((l) => l.split(':')[0].toLowerCase());
          reject(Object.assign(new Error('upgrade refused'), { status, names, body: chunks[0].toString('utf8').slice(0, 300) }));
          sock.destroy(); return;
        }
        upgraded = true;
        resolve({ sock, send: (op, p) => sock.write(encode(op, p)), headerNames: head.split('\r\n').slice(1).map((l) => l.split(':')[0].toLowerCase()) });
      }
      for (;;) {
        if (size < 2) return;
        const h = peek(14);
        const fin = !!(h[0] & 0x80), op = h[0] & 0x0f; let len = h[1] & 0x7f, off = 2;
        if (len === 126) { if (size < 4) return; len = h.readUInt16BE(2); off = 4; }
        else if (len === 127) { if (size < 10) return; len = Number(h.readBigUInt64BE(2)); off = 10; }
        if (size < off + len) return;
        take(off); const payload = Buffer.from(take(len));
        if (op === 8) end('close-frame', { code: payload.length >= 2 ? payload.readUInt16BE(0) : null, reason: payload.subarray(2).toString('utf8').slice(0, 120) });
        on.frame?.(op, fin, payload);
      }
    });
    sock.on('end', () => end('tcp-fin'));
    sock.on('error', (e) => { end('tcp-error', { code: e.code }); reject(e); });
    sock.on('close', () => end('tcp-close'));
  });
}

const crabdFrame = (obj) => { const b = Buffer.from(JSON.stringify(obj)); const h = Buffer.alloc(4); h.writeUInt32BE(b.length); return Buffer.concat([h, b]); };

async function idle() {
  const pingSecs = +opt('ping-secs', 0), maxSecs = +opt('max-secs', 2400), crabd = flag('crabd');
  let pongs = 0, pingsSent = 0, serverPings = 0, timer = null, over = false, replies = [];
  const done = new Promise((resolve) => {
    connect({
      frame: (op, fin, p) => {
        if (op === 10) pongs++;
        else if (op === 9) { serverPings++; ws?.send(10, p); }
        else if (op === 2 || op === 0) replies.push(p);
        else if (op === 1) replies.push(p);
      },
      end: (how, extra) => { if (!over) { over = true; clearInterval(timer); log('closed', { how, ...extra, pingsSent, pongs, serverPings }); resolve(); } },
    }).then(async (c) => {
      ws = c; log('open', { pingSecs, crabd });
      if (crabd) {
        c.send(2, crabdFrame({ jsonrpc: '2.0', id: 0, method: 'auth', params: { token: crabdToken } }));
        c.send(2, crabdFrame({ jsonrpc: '2.0', id: 1, method: 'hello', params: {} }));
        await new Promise((r) => setTimeout(r, 2000));
        const text = Buffer.concat(replies).toString('utf8'); replies = [];
        log('crabd-hello', { authOk: text.includes('"id":0,"result"'), version: (text.match(/"crabd_version":"([^"]+)"/) || [])[1], protocol: (text.match(/"protocol_version":"([^"]+)"/) || [])[1], error: (text.match(/"error":\{[^}]*\}/) || [])[0] });
      }
      if (pingSecs > 0) timer = setInterval(() => { c.send(9, Buffer.from('p')); pingsSent++; }, pingSecs * 1000);
      // Progress line every 5 minutes, so the log shows the connection was alive until when.
      const progress = setInterval(() => { if (over) clearInterval(progress); else log('alive', { pingsSent, pongs, serverPings }); }, 300000);
      setTimeout(async () => {
        if (over) return;
        // Prove the connection still carries data after the idle time.
        replies = [];
        c.send(2, crabd ? crabdFrame({ jsonrpc: '2.0', id: 2, method: 'ping', params: {} }) : Buffer.from('still-here'));
        await new Promise((r) => setTimeout(r, 3000));
        log('final-check', { answered: Buffer.concat(replies).length > 0, pingsSent, pongs, serverPings });
        over = true; clearInterval(timer); clearInterval(progress);
        c.send(8, Buffer.from([0x03, 0xe8])); setTimeout(() => { c.sock.destroy(); resolve(); }, 1000);
      }, maxSecs * 1000);
    }).catch((e) => { log('connect-failed', { status: e.status, names: e.names, body: e.body, code: e.code }); resolve(); });
  });
  let ws = null;
  await done;
}

async function size() {
  for (const n of opt('sizes', '65536').split(',').map(Number)) {
    const payload = crypto.randomBytes(n);
    const want = crypto.createHash('sha256').update(payload).digest('hex');
    const t = Date.now();
    await new Promise((resolve) => {
      let got = [], frames = 0, settled = false;
      const finish = (result) => { if (!settled) { settled = true; log('size', { bytes: n, ms: Date.now() - t, ...result }); resolve(); } };
      connect({
        frame: (op, fin, p) => {
          if (op > 2) return;
          got.push(p); frames++;
          const total = got.reduce((a, b) => a + b.length, 0);
          if (total >= n) { const ok = crypto.createHash('sha256').update(Buffer.concat(got)).digest('hex') === want; finish({ echoed: ok, framesBack: frames }); ws.sock.destroy(); }
        },
        end: (how, extra) => finish({ echoed: false, closed: how, ...extra, bytesBack: got.reduce((a, b) => a + b.length, 0) }),
      }).then((c) => { ws = c; c.send(2, payload); setTimeout(() => { finish({ echoed: false, timeout: true, bytesBack: got.reduce((a, b) => a + b.length, 0) }); c.sock.destroy(); }, 120000); })
        .catch((e) => finish({ echoed: false, connectFailed: e.status ?? e.code }));
      let ws = null;
    });
  }
}

await (mode === 'size' ? size() : idle());
process.exit(0);
