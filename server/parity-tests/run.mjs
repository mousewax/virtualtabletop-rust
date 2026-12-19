// Differential parity harness: compares the Rust server against an external reference Node.js
// server (e.g. running in another container) and verifies wire-protocol parity across HTTP & WS.
//
// Usage:
//   NODE_URL=http://127.0.0.1:8272 node server/parity-tests/run.mjs
//   NODE_URL=http://127.0.0.1:8272 RUST_URL=http://127.0.0.1:8273 node server/parity-tests/run.mjs
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { spawn } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import WebSocket from 'ws';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const repoRoot = path.resolve(__dirname, '../..');
const rustBin = path.join(repoRoot, 'server/target/debug/virtualtabletop-server');

const BROWSER_UA = 'Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 Chrome/130.0.0.0 Safari/537.36';

async function waitForServer(baseUrl, label, logs = () => '') {
  for (let i = 0; i < 150; i++) {
    try {
      const res = await fetch(`${baseUrl}/api/widgets`);
      if (res.ok) return;
    } catch {}
    await new Promise(r => setTimeout(r, 100));
  }
  throw new Error(`${label} failed to respond at ${baseUrl}.\nLogs:\n${logs()}`);
}

function startProc(cmd, args, env, label) {
  let out = '';
  const child = spawn(cmd, args, { cwd: repoRoot, env: { ...process.env, ...env } });
  child.stdout.on('data', d => { out += d; });
  child.stderr.on('data', d => { out += d; });
  return { child, logs: () => out, label };
}

function toWsUrl(baseUrl, urlPath = '/') {
  return `${baseUrl.replace(/^http/, 'ws')}${urlPath}`;
}

function wsConnect(baseUrl, urlPath = '/') {
  return new Promise((resolve, reject) => {
    const ws = new WebSocket(toWsUrl(baseUrl, urlPath));
    const queue = [];
    const waiters = [];
    ws.on('message', raw => {
      const msg = JSON.parse(String(raw));
      if (waiters.length) {
        const idx = waiters.findIndex(w => !w.func || w.func === msg.func);
        if (idx !== -1) {
          const [waiter] = waiters.splice(idx, 1);
          clearTimeout(waiter.timer);
          return waiter.resolve(msg);
        }
      }
      queue.push(msg);
    });
    ws.recv = (func = null, timeoutMs = 5000) => {
      const qIdx = queue.findIndex(m => !func || m.func === func);
      if (qIdx !== -1) return Promise.resolve(queue.splice(qIdx, 1)[0]);
      return new Promise((res, rej) => {
        const timer = setTimeout(() => rej(new Error(`WS timeout waiting for ${func} (${baseUrl})`)), timeoutMs);
        waiters.push({ func, resolve: res, timer });
      });
    };
    ws.sendEvent = (func, args) => ws.send(JSON.stringify({ func, args }));
    ws.once('open', () => resolve(ws));
    ws.once('error', reject);
  });
}

async function runParityChecks(nodeUrl, rustUrl) {
  const results = [];
  async function check(name, fn) {
    await fn();
    results.push(name);
    console.log(`  PASS  ${name}`);
  }

  await check('GET / returns 302 redirect to 4-char room ID', async () => {
    for (const url of [nodeUrl, rustUrl]) {
      const res = await fetch(`${url}/`, { redirect: 'manual' });
      assert.equal(res.status, 302);
      const loc = res.headers.get('location');
      assert.match(loc, /^[a-z0-9]{4}$/);
    }
  });

  await check('GET /:room returns text/html with identical client config keys', async () => {
    const extractKeys = async url => {
      const res = await fetch(`${url}/paritycheck`, { headers: { 'User-Agent': BROWSER_UA } });
      assert.equal(res.status, 200);
      assert.match(res.headers.get('content-type'), /^text\/html/);
      const html = await res.text();
      const match = html.match(/const config\s*=\s*(\{.*?\});/s);
      assert.ok(match, `missing inline config at ${url}`);
      return Object.keys(JSON.parse(match[1])).sort();
    };
    assert.deepEqual(await extractKeys(rustUrl), await extractKeys(nodeUrl));
  });

  await check('GET /:room invalid chars matches literal message', async () => {
    const [nr, rr] = await Promise.all([
      fetch(`${nodeUrl}/bad!id`, { headers: { 'User-Agent': BROWSER_UA } }),
      fetch(`${rustUrl}/bad!id`, { headers: { 'User-Agent': BROWSER_UA } }),
    ]);
    assert.equal(rr.status, nr.status);
    assert.equal(await rr.text(), await nr.text());
  });

  await check('GET /edit.js X-Server-Start and 409 mismatch parity', async () => {
    for (const url of [nodeUrl, rustUrl]) {
      const res = await fetch(`${url}/edit.js`);
      assert.equal(res.status, 200);
      assert.ok(res.headers.get('x-server-start'));
      const mismatch = await fetch(`${url}/edit.js?serverStart=1`);
      assert.equal(mismatch.status, 409);
    }
  });

  await check('GET /fonts.css and /scripts/fflate and /api/emojiVariants and /api/widgets parity', async () => {
    const [nf, rf] = await Promise.all([
      fetch(`${nodeUrl}/fonts.css`),
      fetch(`${rustUrl}/fonts.css`),
    ]);
    assert.equal(rf.status, nf.status);
    assert.equal(rf.headers.get('cache-control'), nf.headers.get('cache-control'));

    const [ns, rs] = await Promise.all([
      fetch(`${nodeUrl}/scripts/fflate`),
      fetch(`${rustUrl}/scripts/fflate`),
    ]);
    assert.equal(rs.status, ns.status);
    assert.equal(rs.headers.get('content-type'), ns.headers.get('content-type'));

    const [ne, re] = await Promise.all([
      fetch(`${nodeUrl}/api/emojiVariants`).then(r => r.json()),
      fetch(`${rustUrl}/api/emojiVariants`).then(r => r.json()),
    ]);
    assert.deepEqual([...re].sort(), [...ne].sort());

    const [nw, rw] = await Promise.all([
      fetch(`${nodeUrl}/api/widgets`).then(r => r.json()),
      fetch(`${rustUrl}/api/widgets`).then(r => r.json()),
    ]);
    assert.deepEqual(rw, nw);
  });

  await check('GET /api/library/decks matches deck count and entry schema', async () => {
    const [nd, rd] = await Promise.all([
      fetch(`${nodeUrl}/api/library/decks`).then(r => r.json()),
      fetch(`${rustUrl}/api/library/decks`).then(r => r.json()),
    ]);
    assert.equal(rd.length, nd.length, `deck count mismatch: rust=${rd.length} node=${nd.length}`);
    assert.deepEqual(Object.keys(rd[0]).sort(), Object.keys(nd[0]).sort());
  });

  await check('PUT /asset, GET /assets/:name, and POST /assetcheck parity', async () => {
    const png = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 11, 22, 33, 44]);
    const [np, rp] = await Promise.all([
      fetch(`${nodeUrl}/asset`, { method: 'PUT', headers: { 'Content-Type': 'application/octet-stream' }, body: png }).then(r => r.text()),
      fetch(`${rustUrl}/asset`, { method: 'PUT', headers: { 'Content-Type': 'application/octet-stream' }, body: png }).then(r => r.text()),
    ]);
    assert.equal(rp, np);
    const assetName = rp.replace('/assets/', '');

    const [ng, rg] = await Promise.all([
      fetch(`${nodeUrl}${rp}`),
      fetch(`${rustUrl}${rp}`),
    ]);
    assert.equal(rg.status, ng.status);
    assert.equal(rg.headers.get('content-type'), ng.headers.get('content-type'));
    assert.equal(rg.headers.get('cache-control'), ng.headers.get('cache-control'));

    const payload = JSON.stringify([assetName, '999_1']);
    const [nc, rc] = await Promise.all([
      fetch(`${nodeUrl}/assetcheck`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: payload }).then(r => r.json()),
      fetch(`${rustUrl}/assetcheck`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: payload }).then(r => r.json()),
    ]);
    assert.deepEqual(rc, nc);
  });

  await check('PUT /api/widgets 403 and POST /api/decksFromLink SSRF 400 parity', async () => {
    const [nw, rw] = await Promise.all([
      fetch(`${nodeUrl}/api/widgets`, { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: '{}' }),
      fetch(`${rustUrl}/api/widgets`, { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: '{}' }),
    ]);
    assert.equal(rw.status, nw.status);
    assert.equal(await rw.text(), await nw.text());

    const [nl, rl] = await Promise.all([
      fetch(`${nodeUrl}/api/decksFromLink`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ link: 'http://localhost/x' }) }),
      fetch(`${rustUrl}/api/decksFromLink`, { method: 'POST', headers: { 'Content-Type': 'application/json' }, body: JSON.stringify({ link: 'http://localhost/x' }) }),
    ]);
    assert.equal(rl.status, nl.status);
    assert.equal(await rl.text(), await nl.text());
  });

  await check('PUT /state/:room, GET /state/:room, GET /state/:room/false, and OPTIONS CORS parity', async () => {
    const roomState = JSON.stringify({ _meta: { version: 24 }, w1: { id: 'w1', x: 5 } });
    for (const url of [nodeUrl, rustUrl]) {
      const opt = await fetch(`${url}/state/pstate`, { method: 'OPTIONS' });
      assert.equal(opt.status, 200);
      assert.equal(opt.headers.get('access-control-allow-origin'), '*');
      const put = await fetch(`${url}/state/pstate`, { method: 'PUT', headers: { 'Content-Type': 'application/json' }, body: roomState });
      assert.equal(await put.text(), 'OK');
    }
    const [ns, rs] = await Promise.all([
      fetch(`${nodeUrl}/state/pstate`).then(r => r.json()),
      fetch(`${rustUrl}/state/pstate`).then(r => r.json()),
    ]);
    assert.deepEqual(rs, ns);

    const [nf, rf] = await Promise.all([
      fetch(`${nodeUrl}/state/pstate/false`).then(r => r.json()),
      fetch(`${rustUrl}/state/pstate/false`).then(r => r.json()),
    ]);
    assert.deepEqual(rf, nf);
  });

  await check('WebSocket handshake, delta sync, conflict resync, and malformed JSON parity', async () => {
    for (const [label, url] of [['node', nodeUrl], ['rust', rustUrl]]) {
      const a = await wsConnect(url, '/');
      const aStart = await a.recv('serverStart');
      assert.equal(typeof aStart.args, 'number', `${label} serverStart`);
      a.sendEvent('room', { roomID: 'wsparity', playerName: 'Alice' });
      await a.recv('sessionID');
      await a.recv('state');

      const b = await wsConnect(url, '/game/any/path');
      await b.recv('serverStart');
      b.sendEvent('room', { roomID: 'wsparity', playerName: 'Bob' });
      await b.recv('sessionID');
      await b.recv('state');

      a.sendEvent('delta', { id: 0, deltaSendId: 'dc1', s: { w1: { id: 'w1', x: 10 } } });
      const dc = await a.recv('deltaConfirm');
      assert.equal(dc.args.id, 'dc1', `${label} deltaConfirm`);
      const bd1 = await b.recv('delta');
      assert.equal(bd1.args.id, 1, `${label} delta id 1`);
      assert.equal(bd1.args.s.w1.x, 10);

      // Force conflict from Bob (stale id 0 vs server delta 1)
      a.sendEvent('delta', { id: 1, s: { w1: { x: 20 } } });
      await b.recv('delta');
      b.sendEvent('delta', { id: 0, s: { w1: { x: 99 } } });
      const resync = await b.recv('state');
      assert.equal(resync.args.w1.x, 20, `${label} conflict resync`);

      // Malformed JSON -> internal_error
      const bad = await wsConnect(url, '/');
      await bad.recv('serverStart');
      bad.send('{broken');
      const err = await bad.recv('internal_error');
      assert.equal(err.args, 'unknown', `${label} malformed json`);

      a.close();
      b.close();
      bad.close();
    }
  });

  console.log(`\nAll ${results.length} Node-vs-Rust parity checks PASSED.`);
}

async function main() {
  const nodeUrl = process.env.NODE_URL?.replace(/\/+$/, '');
  if (!nodeUrl) {
    console.error('Set NODE_URL to a running reference Node.js server (e.g. NODE_URL=http://127.0.0.1:8272 node server/parity-tests/run.mjs).');
    process.exit(1);
  }

  let rustUrl = process.env.RUST_URL?.replace(/\/+$/, '');
  let rustProc = null;
  let rustSave = null;

  if (!rustUrl) {
    rustSave = fs.mkdtempSync(path.join(os.tmpdir(), 'vtt-parity-rust-'));
    const rustPort = 18372;
    rustUrl = `http://127.0.0.1:${rustPort}`;
    rustProc = startProc(rustBin, [], { PORT: String(rustPort), VTT_SAVE_DIR: rustSave }, 'rust');
  }

  try {
    await Promise.all([
      waitForServer(nodeUrl, 'node'),
      waitForServer(rustUrl, 'rust', rustProc?.logs),
    ]);
    await runParityChecks(nodeUrl, rustUrl);
  } finally {
    if (rustProc) {
      await new Promise(res => {
        if (rustProc.child.exitCode !== null) return res();
        rustProc.child.once('exit', res);
        rustProc.child.kill('SIGTERM');
      });
    }
    if (rustSave) {
      try { fs.rmSync(rustSave, { recursive: true, force: true }); } catch {}
    }
  }
}

main().catch(err => {
  console.error(err);
  process.exit(1);
});
