#!/usr/bin/env node
// Automated before-vs-after client performance benchmark comparing pre-Phase 2
// baseline commit (607533ca) against current HEAD working tree via Chrome DevTools
// Protocol (Performance.enable + Performance.getMetrics).
//
// Zero modifications to client/ or server/ source files.
// Uses two isolated ephemeral-port instances of ./server/target/release/virtualtabletop-server
// with isolated temp save dirs, and injects each side's exact room.html bundle
// (plus a tiny read-only window.__bench handle) via CDP Fetch.fulfillRequest so
// baseline includes containerQueryFallback.js without needing a Rust rebuild.

import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { setTimeout as delay } from 'node:timers/promises';

const REPO_ROOT = process.cwd();
const BASELINE_COMMIT = '607533ca';
const BASELINE_WORKTREE = '/tmp/vtt-bench-baseline';
const SERVER_BIN = path.join(REPO_ROOT, 'server/target/release/virtualtabletop-server');
const CHROME_BIN = '/usr/bin/google-chrome';

const WARMUP_ITERS = 1;
const MEASURED_ITERS = 5;

const CLIENT_CSS = [
  'client/css/layout.css',
  'client/css/overlays/misc.css',
  'client/css/overlays/players.css',
  'client/css/overlays/states.css',
  'client/css/overlays/serverrestart.css',
  'client/css/overlays/status.css',
  'client/css/overlays/about.css',
  'client/css/overlays/welcome.css',
  'client/css/widgets/basicwidget.css',
  'client/css/widgets/imagewidget.css',
  'client/css/widgets/button.css',
  'client/css/widgets/canvas.css',
  'client/css/widgets/card.css',
  'client/css/widgets/classes.css',
  'client/css/widgets/deck.css',
  'client/css/widgets/dice.css',
  'client/css/widgets/holder.css',
  'client/css/widgets/label.css',
  'client/css/widgets/line.css',
  'client/css/widgets/pile.css',
  'client/css/widgets/scoreboard.css',
  'client/css/widgets/seat.css',
  'client/css/widgets/spinner.css',
  'client/css/widgets/timer.css',
  'client/css/fonts.css',
  'client/css/custom.css',
];

function clientJsList(includeContainerQueryFallback) {
  return [
    'node_modules/dompurify/dist/purify.js',
    'client/js/domhelpers.js',
    'client/js/calculateLayout.js',
    ...(includeContainerQueryFallback ? ['client/js/containerQueryFallback.js'] : []),
    'client/js/connection.js',
    'client/js/overlays/status.js',
    'client/js/deltamonitor.js',
    'client/js/serverstate.js',
    'client/js/legacymoderegistry.js',
    'client/js/legacymodes.js',
    'client/js/geometry.js',
    'client/js/compute.js',
    'client/js/expression.js',
    'client/js/overlaystate.js',
    'client/js/mousehandling.js',
    'client/js/zoom.js',
    'client/js/tracing.js',
    'client/js/statemanaged.js',
    'client/js/color.js',
    'client/js/symbols.js',
    'client/js/emojivariants.js',
    'client/js/audio.js',
    'client/js/overlays/players.js',
    'client/js/overlays/states.js',
    'client/js/overlays/welcome.js',
    'client/js/widgets/widget.js',
    'client/js/widgets/imagewidget.js',
    'client/js/widgets/basicwidget.js',
    'client/js/widgets/button.js',
    'client/js/widgets/canvas.js',
    'client/js/widgets/card.js',
    'client/js/widgets/deck.js',
    'client/js/widgets/dice.js',
    'client/js/widgets/holder.js',
    'client/js/widgets/label.js',
    'client/js/widgets/line.js',
    'client/js/widgets/pile.js',
    'client/js/widgets/scoreboard.js',
    'client/js/widgets/seat.js',
    'client/js/widgets/spinner.js',
    'client/js/widgets/timer.js',
    'client/js/main.js',
  ];
}

function stripCssComments(css) {
  let out = '';
  let quote = null;
  for (let i = 0; i < css.length; i++) {
    const ch = css[i];
    if (quote) {
      out += ch;
      if (ch === '\\' && i + 1 < css.length) out += css[++i];
      else if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      out += ch;
      continue;
    }
    if (ch === '/' && css[i + 1] === '*') {
      i += 2;
      while (i < css.length && !(css[i - 1] === '*' && css[i] === '/')) i++;
      continue;
    }
    out += ch;
  }
  return out;
}

function stripImportsExports(js) {
  return js
    .replace(/^import\s+[^;]+;\r?\n/gm, '')
    .replace(/^export\s*(?:\*|\{[^}]*\})[^;\n]*;?\r?\n/gm, '')
    .replace(/^export\s+(?=(?:async\s+)?(?:function|class|const|let|var)\b)/gm, '');
}

function buildRoomHtml(rootDir, includeContainerQueryFallback, port) {
  const clientConfig = {
    allowPublicLibraryEdits: false,
    betaServers: {},
    customTab: null,
    libraries: { Games: 'games', Tutorials: 'tutorials' },
    roomNamesCaseSensitive: true,
    serverName: 'VTT Bench',
    urlPrefix: '',
  };
  const css = stripCssComments(
    CLIENT_CSS.map((f) => {
      const full = path.join(rootDir, f);
      if (f === 'client/css/custom.css' && !fs.existsSync(full)) {
        const tpl = path.join(rootDir, 'client/css/custom_template.css');
        return fs.existsSync(tpl) ? fs.readFileSync(tpl, 'utf8') : '';
      }
      return fs.readFileSync(full, 'utf8');
    }).join('')
  );
  const js = clientJsList(includeContainerQueryFallback)
    .map((f) => stripImportsExports(fs.readFileSync(path.join(rootDir, f), 'utf8')))
    .join('\n');
  const benchHook = '\nwindow.__bench = { widgets, receiveDelta, batchStart, batchEnd, resetZoomAndPan, setScale };\n';
  let html = fs.readFileSync(path.join(rootDir, 'client/room.html'), 'utf8');
  html = html.replaceAll(' /*** TITLE ***/ ', 'VTT Bench');
  html = html.replaceAll(' /*** EXTERNAL_URL ***/ ', `http://localhost:${port}`);
  html = html.replaceAll(' /*** URL_PREFIX ***/ ', '');
  html = html.replace(' /*** CSS ***/ ', () => css);
  html = html.replace(' //*** CONFIG ***// ', () => `const config = ${JSON.stringify(clientConfig)};`);
  html = html.replace(' //*** JS ***// ', () => js + benchHook);
  return html;
}

async function getFreePort() {
  return new Promise((resolve, reject) => {
    const srv = net.createServer();
    srv.unref();
    srv.on('error', reject);
    srv.listen(0, '127.0.0.1', () => {
      const addr = srv.address();
      srv.close(() => resolve(addr.port));
    });
  });
}

function createTempServerRoot(sourceRoot, label, port) {
  const tmpRoot = fs.mkdtempSync(path.join(os.tmpdir(), `vtt-bench-root-${label}-`));
  const saveDir = path.join(tmpRoot, 'save');
  fs.mkdirSync(path.join(saveDir, 'assets'), { recursive: true });
  for (const entry of ['assets', 'library', 'node_modules', 'client', 'validator']) {
    const target = path.join(sourceRoot, entry);
    if (fs.existsSync(target)) {
      fs.symlinkSync(target, path.join(tmpRoot, entry));
    }
  }
  fs.copyFileSync(
    path.join(sourceRoot, 'config.template.json'),
    path.join(tmpRoot, 'config.template.json')
  );
  const cfg = {
    serverName: 'VTT Bench',
    port,
    externalURL: `http://localhost:${port}`,
    urlPrefix: '',
    minifyJavascript: false,
    forceTracing: false,
    simulateServerLag: 0,
    customTab: null,
    roomNamesCaseSensitive: true,
    allowPublicLibraryEdits: false,
    adminURL: null,
    directories: {
      library: 'library',
      save: saveDir,
      assets: path.join(saveDir, 'assets'),
    },
    libraries: { Games: 'games', Tutorials: 'tutorials' },
    betaServers: {},
    legacyServers: {},
  };
  fs.writeFileSync(path.join(tmpRoot, 'config.json'), JSON.stringify(cfg, null, 2));
  return tmpRoot;
}

async function waitForHttp(url, timeoutMs = 15000) {
  const start = Date.now();
  while (Date.now() - start < timeoutMs) {
    try {
      const res = await fetch(url);
      if (res.ok) return;
    } catch {}
    await delay(100);
  }
  throw new Error(`Timed out waiting for server at ${url}`);
}

async function startServer(tmpRoot, port) {
  const proc = spawn(SERVER_BIN, ['--root', tmpRoot, '--port', String(port)], {
    stdio: ['ignore', 'pipe', 'pipe'],
  });
  let logs = '';
  proc.stdout.on('data', (d) => { logs += d.toString(); });
  proc.stderr.on('data', (d) => { logs += d.toString(); });
  await waitForHttp(`http://127.0.0.1:${port}/bench-health`);
  return { proc, getLogs: () => logs };
}

class CDPClient {
  constructor(wsUrl) {
    this.ws = new WebSocket(wsUrl);
    this.nextId = 1;
    this.pending = new Map();
    this.listeners = new Map();
    this.ready = new Promise((resolve, reject) => {
      this.ws.addEventListener('open', resolve, { once: true });
      this.ws.addEventListener('error', reject, { once: true });
    });
    this.ws.addEventListener('message', (ev) => {
      const msg = JSON.parse(ev.data);
      if (msg.id && this.pending.has(msg.id)) {
        const { resolve, reject } = this.pending.get(msg.id);
        this.pending.delete(msg.id);
        if (msg.error) reject(new Error(`${msg.error.message} (${msg.error.data || ''})`));
        else resolve(msg.result);
      } else if (msg.method && this.listeners.has(msg.method)) {
        for (const cb of this.listeners.get(msg.method)) cb(msg.params);
      }
    });
  }
  on(method, cb) {
    if (!this.listeners.has(method)) this.listeners.set(method, []);
    this.listeners.get(method).push(cb);
  }
  send(method, params = {}) {
    const id = this.nextId++;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject });
      this.ws.send(JSON.stringify({ id, method, params }));
    });
  }
  async evaluate(expression, awaitPromise = true) {
    const res = await this.send('Runtime.evaluate', {
      expression,
      awaitPromise,
      returnByValue: true,
    });
    if (res.exceptionDetails) {
      throw new Error(`Page eval exception: ${res.exceptionDetails.text} ${res.exceptionDetails.exception?.description || ''}`);
    }
    return res.result?.value;
  }
  close() {
    try { this.ws.close(); } catch {}
  }
}

async function launchChrome() {
  const userDataDir = fs.mkdtempSync(path.join(os.tmpdir(), 'vtt-bench-chrome-'));
  const port = await getFreePort();
  const proc = spawn(CHROME_BIN, [
    '--headless=new',
    '--disable-gpu-sandbox',
    '--no-sandbox',
    '--disable-dev-shm-usage',
    '--disable-background-timer-throttling',
    '--disable-renderer-backgrounding',
    '--disable-extensions',
    '--disable-features=LocalNetworkAccessChecks',
    `--remote-debugging-port=${port}`,
    `--user-data-dir=${userDataDir}`,
    'about:blank',
  ], { stdio: ['ignore', 'pipe', 'pipe'] });

  let targets = null;
  const start = Date.now();
  while (Date.now() - start < 15000) {
    try {
      const res = await fetch(`http://127.0.0.1:${port}/json/list`);
      if (res.ok) {
        targets = await res.json();
        if (targets.some((t) => t.type === 'page')) break;
      }
    } catch {}
    await delay(100);
  }
  if (!targets) throw new Error('Chrome DevTools failed to start');
  const pageTarget = targets.find((t) => t.type === 'page');
  const cdp = new CDPClient(pageTarget.webSocketDebuggerUrl);
  await cdp.ready;
  await cdp.send('Page.enable');
  await cdp.send('Runtime.enable');
  await cdp.send('Network.enable');
  await cdp.send('Performance.enable');
  await cdp.send('Emulation.setDeviceMetricsOverride', {
    width: 1440,
    height: 900,
    deviceScaleFactor: 1,
    mobile: false,
  });
  return { proc, cdp, userDataDir };
}

function metricsToMap(metricsArray) {
  const m = {};
  for (const { name, value } of metricsArray) m[name] = value;
  return m;
}

function diffMetrics(before, after, wallMs) {
  return {
    wallMs,
    layoutCount: (after.LayoutCount || 0) - (before.LayoutCount || 0),
    layoutMs: ((after.LayoutDuration || 0) - (before.LayoutDuration || 0)) * 1000,
    recalcStyleCount: (after.RecalcStyleCount || 0) - (before.RecalcStyleCount || 0),
    recalcStyleMs: ((after.RecalcStyleDuration || 0) - (before.RecalcStyleDuration || 0)) * 1000,
    scriptMs: ((after.ScriptDuration || 0) - (before.ScriptDuration || 0)) * 1000,
    taskMs: ((after.TaskDuration || 0) - (before.TaskDuration || 0)) * 1000,
  };
}

function median(values) {
  const s = [...values].sort((a, b) => a - b);
  const mid = Math.floor(s.length / 2);
  return s.length % 2 ? s[mid] : (s[mid - 1] + s[mid]) / 2;
}

function p95(values) {
  const s = [...values].sort((a, b) => a - b);
  const idx = Math.min(s.length - 1, Math.ceil(s.length * 0.95) - 1);
  return s[idx];
}

function summarizeRuns(runs) {
  return {
    wallMedian: median(runs.map((r) => r.wallMs)),
    wallP95: p95(runs.map((r) => r.wallMs)),
    layoutCount: median(runs.map((r) => r.layoutCount)),
    layoutMs: median(runs.map((r) => r.layoutMs)),
    recalcStyleCount: median(runs.map((r) => r.recalcStyleCount)),
    recalcStyleMs: median(runs.map((r) => r.recalcStyleMs)),
    scriptMs: median(runs.map((r) => r.scriptMs)),
    taskMs: median(runs.map((r) => r.taskMs)),
  };
}

// ---------- Deterministic Synthetic Room States ----------

function stateMeta() {
  return {
    version: 21,
    gameSettings: { legacyModes: {} },
  };
}

function buildBulkReparentState() {
  const state = {
    _meta: stateMeta(),
    hA: { id: 'hA', type: 'holder', x: 100, y: 120, width: 300, height: 300, dropTarget: {}, z: 1 },
    hB: { id: 'hB', type: 'holder', x: 700, y: 120, width: 300, height: 300, dropTarget: {}, z: 2 },
    deck1: {
      id: 'deck1',
      type: 'deck',
      x: 100,
      y: 600,
      cardDefaults: { width: 80, height: 120 },
      faceTemplates: [{ objects: [{ type: 'text', x: 4, y: 4, width: 72, height: 24, dynamicProperties: { value: 'label' } }] }],
      cardTypes: { t1: { label: 'Card' } },
    },
  };
  for (let i = 0; i < 80; i++) {
    state[`c${i}`] = { id: `c${i}`, type: 'card', deck: 'deck1', cardType: 't1', parent: 'hA', x: 4 + (i % 10), y: 4 + Math.floor(i / 10), z: i + 10 };
  }
  return state;
}

function buildDragState() {
  const state = {
    _meta: stateMeta(),
    tok0: { id: 'tok0', type: 'basic', x: 40, y: 40, width: 60, height: 60, movable: true, color: '#cc0000', z: 500 },
  };
  for (let i = 0; i < 40; i++) {
    const col = i % 8;
    const row = Math.floor(i / 8);
    state[`h${i}`] = {
      id: `h${i}`,
      type: 'holder',
      x: 80 + col * 180,
      y: 80 + row * 170,
      width: 140,
      height: 120,
      rotation: i % 2 === 1 ? 30 : 0,
      dropTarget: {},
      z: i + 1,
    };
  }
  return state;
}

function buildZoomPanState() {
  const state = { _meta: stateMeta() };
  for (let i = 0; i < 100; i++) {
    const col = i % 10;
    const row = Math.floor(i / 10);
    state[`w${i}`] = {
      id: `w${i}`,
      type: 'basic',
      x: 50 + col * 150,
      y: 50 + row * 90,
      width: 90,
      height: 60,
      color: i < 10 ? '#1f5ca6' : '#555555',
      ignoreZoom: i < 10,
      z: i + 1,
    };
  }
  return state;
}

function buildInheritGeomState() {
  const state = {
    _meta: stateMeta(),
    root: { id: 'root', type: 'basic', x: 10, y: 10, width: 60, height: 60, text: 'root-v0', color: '#112233', z: 1 },
  };
  for (let m = 0; m < 10; m++) {
    state[`p${m}`] = {
      id: `p${m}`,
      type: 'holder',
      x: 100 + (m % 5) * 280,
      y: 100 + Math.floor(m / 5) * 350,
      width: 240,
      height: 240,
      rotation: 15 + m * 7,
      scale: 0.9 + (m % 3) * 0.1,
      z: m + 2,
    };
    state[`mid${m}`] = {
      id: `mid${m}`,
      type: 'basic',
      inheritFrom: 'root',
      x: 20,
      y: 20,
      width: 40,
      height: 40,
      z: 20 + m,
    };
  }
  for (let l = 0; l < 50; l++) {
    const m = l % 10;
    state[`leaf${l}`] = {
      id: `leaf${l}`,
      type: 'basic',
      inheritFrom: `mid${m}`,
      parent: `p${m}`,
      x: 20 + (l % 5) * 30,
      y: 20 + Math.floor(l / 5) * 20,
      width: 40,
      height: 40,
      rotation: l * 3,
      z: 100 + l,
    };
  }
  return state;
}

function buildCanvasState() {
  const state = {
    _meta: stateMeta(),
    cv1: {
      id: 'cv1',
      type: 'canvas',
      x: 200,
      y: 150,
      width: 400,
      height: 400,
      resolution: 250,
      colorMap: ['#F0F0F0', '#1F5CA6', '#000000', '#FF0000', '#008000', '#FFFF00', '#FFA500', '#FFC0CB', '#800080', '#A52A2A'],
      z: 10,
    },
  };
  // 250 / 10 = 25 -> 625 pixels per region, filled with alternating digits 0..9
  const chars = [];
  for (let x = 0; x < 10; x++) {
    for (let y = 0; y < 10; y++) {
      chars.length = 0;
      for (let i = 0; i < 625; i++) {
        chars.push(String((x + y + i) % 10));
      }
      state.cv1[`c${x}${y}`] = chars.join('');
    }
  }
  return state;
}

function buildResizeState() {
  const state = { _meta: stateMeta() };
  for (let i = 0; i < 10; i++) {
    state[`r${i}`] = { id: `r${i}`, type: 'basic', x: 80 + i * 120, y: 200, width: 80, height: 80, color: '#1f5ca6', z: i + 1 };
  }
  return state;
}

async function putRoomState(port, roomId, stateObj) {
  const res = await fetch(`http://127.0.0.1:${port}/state/${roomId}`, {
    method: 'PUT',
    headers: { 'Content-Type': 'application/json' },
    body: JSON.stringify(stateObj),
  });
  if (!res.ok) {
    throw new Error(`PUT /state/${roomId} failed: ${res.status} ${await res.text()}`);
  }
}

async function loadRoomAndWait(cdp, port, roomId, expectedWidgetId, pageErrors = []) {
  await cdp.send('Emulation.setDeviceMetricsOverride', {
    width: 1440,
    height: 900,
    deviceScaleFactor: 1,
    mobile: false,
  });
  await cdp.send('Page.navigate', { url: `http://localhost:${port}/${roomId}` });
  let ready = false;
  for (let i = 0; i < 100; i++) {
    ready = await cdp.evaluate(`
      Boolean(window.__bench && !document.body.classList.contains('loading') && document.getElementById('w_${expectedWidgetId}'))
    `);
    if (ready) break;
    await delay(100);
  }
  if (!ready) {
    const diag = await cdp.evaluate(`({ hasBench: !!window.__bench, bodyClass: document.body.className, hasWidget: !!document.getElementById('w_${expectedWidgetId}'), status: document.querySelector('#statusOverlay .statusText')?.textContent, widgetsCount: window.__bench?.widgets?.size, href: location.href })`);
    throw new Error(`Timed out loading room ${roomId}: ${JSON.stringify(diag)} logs=${JSON.stringify(pageErrors)}`);
  }
  // Ensure overlay is closed so room interactions aren't blocked
  await cdp.evaluate(`
    (() => {
      if (document.body.classList.contains('overlayActive')) {
        document.getElementById('activeGameButton')?.click();
      }
      return new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
    })()
  `);
}

async function waitRaf(cdp, count = 2) {
  await cdp.evaluate(`new Promise(r => {
    let n = ${count};
    const tick = () => (--n <= 0 ? r() : requestAnimationFrame(tick));
    requestAnimationFrame(tick);
  })`);
}

// ---------- Scenario Runners ----------

async function runScenarioWithMetrics(cdp, runIter, resetIter) {
  const results = [];
  for (let i = 0; i < WARMUP_ITERS + MEASURED_ITERS; i++) {
    if (resetIter) await resetIter(i);
    await waitRaf(cdp, 2);
    const before = metricsToMap((await cdp.send('Performance.getMetrics')).metrics);
    const t0 = performance.now();
    await runIter(i);
    const wallMs = performance.now() - t0;
    const after = metricsToMap((await cdp.send('Performance.getMetrics')).metrics);
    if (i >= WARMUP_ITERS) results.push(diffMetrics(before, after, wallMs));
  }
  return summarizeRuns(results);
}

async function sendWsDelta(port, roomId, deltaObj) {
  await new Promise((resolve, reject) => {
    const ws = new WebSocket(`ws://127.0.0.1:${port}/${roomId}`);
    ws.addEventListener('open', () => {
      ws.send(JSON.stringify({ func: 'room', args: { playerName: 'BenchSender', roomID: roomId } }));
    });
    ws.addEventListener('message', (ev) => {
      const m = JSON.parse(ev.data);
      if (m.func === 'state') {
        ws.send(JSON.stringify({ func: 'delta', args: { id: m.args._meta.deltaID, s: deltaObj } }));
        setTimeout(() => { ws.close(); resolve(); }, 50);
      }
    });
    ws.addEventListener('error', reject);
  });
}

async function benchmarkSide(label, sourceRoot, includeContainerQueryFallback) {
  const port = await getFreePort();
  const tmpRoot = createTempServerRoot(sourceRoot, label, port);
  const customHtml = buildRoomHtml(sourceRoot, includeContainerQueryFallback, port);
  let server = null;
  let chrome = null;
  const pageErrors = [];

  try {
    server = await startServer(tmpRoot, port);
    chrome = await launchChrome();
    const { cdp } = chrome;

    const logs = [];
    cdp.on('Network.webSocketHandshakeResponseReceived', (p) => {
      logs.push(`WS resp: ${p.response?.status} ${p.response?.statusText}`);
    });
    cdp.on('Network.webSocketFrameError', (p) => {
      logs.push(`WS frame err: ${p.errorMessage}`);
    });
    cdp.on('Network.loadingFailed', (p) => {
      logs.push(`Net fail: ${p.errorText} ${p.type}`);
    });
    cdp.on('Network.webSocketCreated', (p) => {
      logs.push(`WS created: ${p.url}`);
    });
    cdp.on('Network.webSocketClosed', (p) => {
      logs.push(`WS closed`);
    });
    cdp.on('Runtime.consoleAPICalled', (params) => {
      logs.push(`${params.type}: ${params.args.map(a => a.value ?? a.description ?? '').join(' ')}`);
    });
    cdp.on('Runtime.exceptionThrown', (params) => {
      const msg = params.exceptionDetails?.exception?.description || params.exceptionDetails?.text || 'unknown';
      pageErrors.push(msg);
      console.error(`[${label}] EXCEPTION:`, msg);
    });

    // Inject the exact side's room.html via CDP Fetch interception on initial room response
    await cdp.send('Fetch.enable', {
      patterns: [{ urlPattern: `http://localhost:${port}/bench-*`, resourceType: 'Document', requestStage: 'Response' }],
    });
    cdp.on('Fetch.requestPaused', async ({ requestId }) => {
      try {
        await cdp.send('Fetch.fulfillRequest', {
          requestId,
          responseCode: 200,
          responseHeaders: [
            { name: 'Content-Type', value: 'text/html; charset=utf-8' },
            { name: 'Cache-Control', value: 'no-store' },
          ],
          body: Buffer.from(customHtml, 'utf8').toString('base64'),
        });
      } catch {}
    });

    const out = {};

    // 1. Bulk Reparent (A19)
    const r1 = 'bench-reparent';
    await putRoomState(port, r1, buildBulkReparentState());
    try {
      await loadRoomAndWait(cdp, port, r1, 'c79', logs);
    } catch (e) {
      console.error(`[${label}] Browser logs:\n${logs.join('\n')}\n[${label}] Page errors:\n${pageErrors.join('\n')}\n[${label}] Server logs:\n${server.getLogs()}`);
      throw e;
    }
    out['1. Bulk Reparent (80 cards)'] = await runScenarioWithMetrics(cdp, async (i) => {
      const target = i % 2 === 0 ? 'hB' : 'hA';
      await cdp.evaluate(`
        (() => {
          const s = {};
          for (let k = 0; k < 80; k++) s['c' + k] = { parent: '${target}' };
          window.__bench.receiveDelta({ s });
          return new Promise(r => requestAnimationFrame(r));
        })()
      `);
    });

    // 2. Drag Across 40 Drop Targets (A20, A11, A18)
    const r2 = 'bench-drag';
    await putRoomState(port, r2, buildDragState());
    await loadRoomAndWait(cdp, port, r2, 'h39');
    out['2. Drag Across 40 Drop Targets'] = await runScenarioWithMetrics(
      cdp,
      async () => {
        await cdp.evaluate(`
          (async () => {
            const t = document.getElementById('w_tok0');
            const rect = t.getBoundingClientRect();
            const roomRect = document.getElementById('roomArea').getBoundingClientRect();
            const startX = rect.left + rect.width / 2;
            const startY = rect.top + rect.height / 2;
            t.dispatchEvent(new MouseEvent('mousedown', { clientX: startX, clientY: startY, bubbles: true, button: 0, buttons: 1 }));
            await new Promise(r => setTimeout(r, 0));
            for (let step = 1; step <= 60; step++) {
              const p = step / 60;
              const x = roomRect.left + roomRect.width * (0.08 + 0.84 * ((step * 7) % 60) / 60);
              const y = roomRect.top + roomRect.height * (0.10 + 0.80 * p);
              window.dispatchEvent(new MouseEvent('mousemove', { clientX: x, clientY: y, bubbles: true, button: 0, buttons: 1 }));
            }
            const endX = roomRect.left + roomRect.width * 0.90;
            const endY = roomRect.top + roomRect.height * 0.88;
            window.dispatchEvent(new MouseEvent('mouseup', { clientX: endX, clientY: endY, bubbles: true, button: 0, buttons: 0 }));
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
          })()
        `);
      },
      async () => {
        await cdp.evaluate(`
          window.__bench.receiveDelta({ s: { tok0: { parent: null, x: 40, y: 40, z: 500, hoverTarget: null, dragging: null } } });
        `);
      }
    );

    // 3. Zoom & Pan Sweep (A17, A18)
    const r3 = 'bench-zoom';
    await putRoomState(port, r3, buildZoomPanState());
    await loadRoomAndWait(cdp, port, r3, 'w99');
    out['3. Zoom & Pan Sweep (100 widgets)'] = await runScenarioWithMetrics(
      cdp,
      async () => {
        await cdp.evaluate(`
          (async () => {
            const area = document.getElementById('roomArea');
            const rect = area.getBoundingClientRect();
            const cx = rect.left + rect.width * 0.5;
            const cy = rect.top + rect.height * 0.5;
            // 30 wheel zoom events (bypass 40ms wheel throttle? dispatch directly to test zoom path)
            const origNow = Date.now;
            let fakeNow = origNow();
            Date.now = () => (fakeNow += 50);
            try {
              for (let i = 0; i < 15; i++)
                area.dispatchEvent(new WheelEvent('wheel', { deltaY: -120, clientX: cx + i * 2, clientY: cy - i, bubbles: true, cancelable: true }));
              for (let i = 0; i < 15; i++)
                area.dispatchEvent(new WheelEvent('wheel', { deltaY: 120, clientX: cx - i, clientY: cy + i * 2, bubbles: true, cancelable: true }));
              // Zoom back in once so pan drag actually pans
              area.dispatchEvent(new WheelEvent('wheel', { deltaY: -120, clientX: cx, clientY: cy, bubbles: true, cancelable: true }));
              area.dispatchEvent(new WheelEvent('wheel', { deltaY: -120, clientX: cx, clientY: cy, bubbles: true, cancelable: true }));
            } finally {
              Date.now = origNow;
            }
            // 30-step pan drag starting on empty space in #topSurface
            const surface = document.getElementById('topSurface');
            surface.dispatchEvent(new MouseEvent('mousedown', { clientX: rect.left + 10, clientY: rect.top + 10, bubbles: true, button: 0, buttons: 1 }));
            for (let i = 1; i <= 30; i++) {
              document.body.dispatchEvent(new MouseEvent('mousemove', { clientX: rect.left + 10 - i * 4, clientY: rect.top + 10 - i * 3, bubbles: true, button: 0, buttons: 1 }));
            }
            document.body.dispatchEvent(new MouseEvent('mouseup', { clientX: rect.left - 110, clientY: rect.top - 80, bubbles: true, button: 0, buttons: 0 }));
            await new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
          })()
        `);
      },
      async () => {
        await cdp.evaluate(`window.__bench.resetZoomAndPan();`);
      }
    );

    // 4. Inheritance & Geometry Read Storm (A28)
    const r4 = 'bench-inherit';
    await putRoomState(port, r4, buildInheritGeomState());
    await loadRoomAndWait(cdp, port, r4, 'leaf49');
    out['4. Inherit & Geom Read Storm (1,000 reads)'] = await runScenarioWithMetrics(cdp, async (i) => {
      await cdp.evaluate(`
        (() => {
          const { widgets, receiveDelta } = window.__bench;
          receiveDelta({ s: { root: { text: 'v${i}', color: '${i % 2 ? '#aa0000' : '#0000aa'}' } } });
          let sink = 0;
          for (let r = 0; r < 1000; r++) {
            const w = widgets.get('leaf' + (r % 50));
            const t = w.get('text');
            const c = w.get('color');
            const ax = w.get('_absoluteX');
            const cy = w.get('_centerAbsoluteY');
            sink += (t ? t.length : 0) + (c ? c.length : 0) + ax + cy;
          }
          return sink;
        })()
      `);
    });

    // 5. Canvas Full Redraw (A24)
    const r5 = 'bench-canvas';
    await putRoomState(port, r5, buildCanvasState());
    await loadRoomAndWait(cdp, port, r5, 'cv1');
    const paletteA = ['#F0F0F0', '#1F5CA6', '#000000', '#FF0000', '#008000', '#FFFF00', '#FFA500', '#FFC0CB', '#800080', '#A52A2A'];
    const paletteB = ['#101010', '#00AAFF', '#EEEEEE', '#FF6600', '#00CC66', '#FFEE33', '#CC44FF', '#44FFCC', '#663399', '#336699'];
    out['5. Canvas Full Redraw (250×250)'] = await runScenarioWithMetrics(cdp, async (i) => {
      const palette = i % 2 === 0 ? paletteB : paletteA;
      await cdp.evaluate(`
        (() => {
          window.__bench.receiveDelta({ s: { cv1: { colorMap: ${JSON.stringify(palette)} } } });
          return new Promise(r => requestAnimationFrame(() => requestAnimationFrame(r)));
        })()
      `);
    });

    // 6. Viewport Resize & Toolbar Compaction (A21, A30)
    const r6 = 'bench-resize';
    await putRoomState(port, r6, buildResizeState());
    await loadRoomAndWait(cdp, port, r6, 'r9');
    const widths = [1440, 1200, 960, 720, 1024, 1440];
    out['6. Viewport Resize & Toolbar (6 steps)'] = await runScenarioWithMetrics(cdp, async () => {
      for (const width of widths) {
        await cdp.send('Emulation.setDeviceMetricsOverride', {
          width,
          height: 900,
          deviceScaleFactor: 1,
          mobile: false,
        });
        await waitRaf(cdp, 2);
      }
    });

    if (pageErrors.length) {
      console.error(`[${label}] Page exceptions:`, pageErrors);
    }

    return { label, results: out, pageErrors };
  } finally {
    if (chrome) {
      chrome.cdp.close();
      try { chrome.proc.kill('SIGKILL'); } catch {}
      try { fs.rmSync(chrome.userDataDir, { recursive: true, force: true }); } catch {}
    }
    if (server) {
      if (process.env.DEBUG_BENCH) console.error(`[${label}] Server logs:\n${server.getLogs()}`);
      try { server.proc.kill('SIGKILL'); } catch {}
    }
    try { fs.rmSync(tmpRoot, { recursive: true, force: true }); } catch {}
  }
}

function fmt(n, digits = 2) {
  return Number.isFinite(n) ? n.toFixed(digits) : 'n/a';
}

function pctChange(base, head) {
  if (base === 0 && head === 0) return '0.0%';
  if (base === 0) return '+∞';
  const pct = ((head - base) / base) * 100;
  return `${pct > 0 ? '+' : ''}${pct.toFixed(1)}%`;
}

function printMarkdownReport(baseline, head) {
  console.log(`\n# Client Performance Benchmark: \`${BASELINE_COMMIT}\` vs. \`HEAD\`\n`);
  console.log(`- Warmup: ${WARMUP_ITERS} iteration (discarded) | Measured: ${MEASURED_ITERS} iterations per scenario (median reported; P95 for Wall Time)`);
  console.log(`- Server: \`./server/target/release/virtualtabletop-server\` (ephemeral ports, isolated temp \`save\` dirs)`);
  console.log(`- Baseline page errors: ${baseline.pageErrors.length} | HEAD page errors: ${head.pageErrors.length}\n`);

  const metricDefs = [
    ['wallMedian', 'Wall Time median (ms)', 2],
    ['wallP95', 'Wall Time P95 (ms)', 2],
    ['layoutCount', 'ΔLayoutCount', 0],
    ['layoutMs', 'ΔLayoutDuration (ms)', 2],
    ['recalcStyleCount', 'ΔRecalcStyleCount', 0],
    ['recalcStyleMs', 'ΔRecalcStyleDuration (ms)', 2],
    ['scriptMs', 'ΔScriptDuration (ms)', 2],
    ['taskMs', 'ΔTaskDuration (ms)', 2],
  ];

  for (const scenarioName of Object.keys(baseline.results)) {
    const b = baseline.results[scenarioName];
    const h = head.results[scenarioName];
    console.log(`## ${scenarioName}\n`);
    console.log(`| Metric | Baseline (\`${BASELINE_COMMIT}\`) | HEAD | Δ % |`);
    console.log(`| --- | ---: | ---: | ---: |`);
    for (const [key, label, digits] of metricDefs) {
      console.log(`| ${label} | ${fmt(b[key], digits)} | ${fmt(h[key], digits)} | ${pctChange(b[key], h[key])} |`);
    }
    console.log('');
  }
}

async function main() {
  try {
    console.error(`Running baseline benchmark (${BASELINE_COMMIT})...`);
    const baseline = await benchmarkSide('baseline', BASELINE_WORKTREE, true);
    console.error(`Running HEAD benchmark (${REPO_ROOT})...`);
    const head = await benchmarkSide('head', REPO_ROOT, false);
    printMarkdownReport(baseline, head);
    // Also dump raw JSON to stdout stderr? No, keep stdout clean Markdown!
  } finally {
    console.error(`Cleaning up temporary worktree ${BASELINE_WORKTREE}...`);
    try {
      execFileSync('git', ['worktree', 'remove', '--force', BASELINE_WORKTREE], { stdio: 'inherit' });
    } catch {}
  }
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
