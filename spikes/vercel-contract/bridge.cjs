// WS <-> TCP bridge, from the first spike (spikes/vercel-ws on branch spike/vercel-backend), with
// two additions for the contract spike: pings are counted (GET / reports them), and the parser
// no longer copies a large message once per TCP chunk.
// /echo echoes; /crabd pipes to 127.0.0.1:$CRABD_PORT.
const http = require('http'), net = require('net'), crypto = require('crypto');
const PORT = +process.env.BRIDGE_PORT || 8080, CRABD = +process.env.CRABD_PORT || 7000;
function frame(op, buf) {
  const n = buf.length; let h;
  if (n < 126) h = Buffer.from([0x80 | op, n]);
  else if (n < 65536) { h = Buffer.alloc(4); h[0] = 0x80 | op; h[1] = 126; h.writeUInt16BE(n, 2); }
  else { h = Buffer.alloc(10); h[0] = 0x80 | op; h[1] = 127; h.writeBigUInt64BE(BigInt(n), 2); }
  return Buffer.concat([h, buf]);
}
function parser(onMsg) {
  let acc = Buffer.alloc(0), parts = [], have = 0, need = 0;
  return (chunk) => {
    parts.push(chunk); have += chunk.length;
    if (have < need) return;
    acc = Buffer.concat([acc, ...parts]); parts = []; have = acc.length; need = 0;
    for (;;) {
      if (acc.length < 2) return;
      const op = acc[0] & 0x0f, masked = acc[1] & 0x80; let len = acc[1] & 0x7f, off = 2;
      if (len === 126) { if (acc.length < 4) return; len = acc.readUInt16BE(2); off = 4; }
      else if (len === 127) { if (acc.length < 10) return; len = Number(acc.readBigUInt64BE(2)); off = 10; }
      const mk = masked ? 4 : 0;
      if (acc.length < off + mk + len) { need = off + mk + len; return; }
      const data = Buffer.from(acc.subarray(off + mk, off + mk + len));
      if (masked) { const m = acc.subarray(off, off + 4); for (let i = 0; i < len; i++) data[i] ^= m[i & 3]; }
      acc = acc.subarray(off + mk + len); have = acc.length;
      onMsg(op, data);
    }
  };
}
let N = 0, PINGS = 0;
const srv = http.createServer((q, s) => s.end('bridge ok pings=' + PINGS + '\n'));
srv.on('upgrade', (req, sock) => {
  const key = crypto.createHash('sha1').update(req.headers['sec-websocket-key'] + '258EAFA5-E914-47DA-95CA-C5AB0DC85B11').digest('base64');
  sock.write('HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ' + key + '\r\n\r\n');
  sock.setNoDelay(true);
  if (req.url.startsWith('/crabd')) {
    const up = net.connect(CRABD, '127.0.0.1'); up.setNoDelay(true);
    const id = ++N; let rx = 0, tx = 0, why = null; const log = (w) => { if (!why) { why = w; console.log(new Date().toISOString(), id, w, 'rx', rx, 'tx', tx); } };
    up.on('data', (d) => { tx += d.length; sock.write(frame(2, d)); });
    up.on('end', () => log('crabd-end')); up.on('close', () => { log('crabd-close'); sock.end(frame(8, Buffer.alloc(0))); }); up.on('error', (e) => { log('crabd-error ' + e.code); sock.destroy(); });
    sock.on('data', parser((op, d) => { if (op === 8) { log('ws-close-frame'); up.end(); } else if (op === 9) { PINGS++; sock.write(frame(10, d)); } else if (op <= 2) { rx += d.length; up.write(d); } else console.log(id, 'op', op); }));
    sock.on('end', () => log('ws-tcp-end')); sock.on('close', () => { log('ws-tcp-close'); up.destroy(); }); sock.on('error', (e) => { log('ws-error ' + e.code); up.destroy(); });
  } else {
    sock.on('data', parser((op, d) => { if (op === 8) sock.destroy(); else if (op === 9) { PINGS++; sock.write(frame(10, d)); } else if (op <= 2) sock.write(frame(op, d)); }));
    sock.on('error', () => {});
  }
});
srv.listen(PORT, '0.0.0.0', () => console.log('bridge listening', PORT));
