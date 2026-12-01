// Run from the repository root with Node.js 24 and a local Chrome or Chromium.
import assert from 'node:assert/strict';
import { spawn } from 'node:child_process';
import { once } from 'node:events';
import { copyFile, mkdtemp, rm, writeFile } from 'node:fs/promises';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';

async function firstLine(stream, prefix) {
  for await (const line of createInterface({ input: stream })) {
    if (line.startsWith(prefix)) return line.slice(prefix.length);
  }
  throw new Error('Child process exited during startup');
}

// Commands run one at a time. Chrome also sends events without a command id.
async function connect(url) {
  const ws = new WebSocket(url);
  await once(ws, 'open');
  let id = 0;
  function call(method, params = {}) {
    const current = ++id;
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => finish(new Error(method + ' timed out')), 15000);
      function finish(error, result) {
        clearTimeout(timer);
        ws.removeEventListener('message', receive);
        if (error) reject(error);
        else resolve(result);
      }
      function receive(event) {
        const reply = JSON.parse(event.data);
        if (reply.id === current) finish(reply.error && new Error(reply.error.message), reply.result);
      }
      ws.addEventListener('message', receive);
      ws.send(JSON.stringify({ id: current, method, params }));
    });
  }
  return call;
}

// Headless captures omit the browser decorations. Surround the untouched page content with
// a window and display the actual address only after verifying the route and session redirect.
function framePage() {
  const dark = document.documentElement.dataset.theme === 'dark';
  const windowFrame = document.createElement('div');
  Object.assign(windowFrame.style, {
    height: '100%', overflow: 'hidden', borderRadius: '12px', background: 'var(--bg)',
    boxShadow: '0 6px 26px #0005',
  });
  const bar = document.createElement('div');
  Object.assign(bar.style, {
    background: dark ? '#343432' : '#f5f4f1', padding: '9px 16px', display: 'flex',
    alignItems: 'center', gap: '8px', borderBottom: '1px solid var(--line)',
  });
  for (const color of ['#ee6b60', '#f1bb48', '#65c454']) {
    const dot = document.createElement('span');
    Object.assign(dot.style, { background: color, width: '12px', height: '12px', borderRadius: '50%' });
    bar.append(dot);
  }
  const address = document.createElement('span');
  address.textContent = location.host + location.pathname;
  Object.assign(address.style, {
    margin: '0 8% 0 3%', flex: '1', textAlign: 'center', background: 'var(--panel)',
    border: '1px solid var(--line)', borderRadius: '6px', font: '13px/25px system-ui',
  });
  bar.append(address);
  windowFrame.append(bar, ...document.body.childNodes);
  document.body.append(windowFrame);
  Object.assign(document.body.style, {
    height: '100vh', padding: '28px', background: dark ? '#262624' : '#e8e7e2',
  });
}

// Chrome's screenshots already carry no ancillary chunks here; keep only the critical chunks so
// a browser build cannot add metadata to the committed images.
function stripPngMetadata(input) {
  const signature = Buffer.from([0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a]);
  assert.ok(input.subarray(0, 8).equals(signature), 'capture is a PNG');
  const chunks = [signature];
  let offset = 8;
  let header = false;
  let data = false;
  let end = false;
  while (offset + 12 <= input.length && !end) {
    const length = input.readUInt32BE(offset);
    const type = input.toString('latin1', offset + 4, offset + 8);
    const stop = offset + 12 + length;
    assert.ok(stop <= input.length, 'PNG chunk is complete');
    if (type === 'IHDR' || type === 'IDAT' || type === 'IEND') {
      chunks.push(input.subarray(offset, stop));
      header ||= type === 'IHDR';
      data ||= type === 'IDAT';
      end = type === 'IEND';
    }
    offset = stop;
  }
  assert.ok(header && data && end && offset === input.length, 'PNG has the expected chunks');
  return Buffer.concat(chunks);
}

const demoRoot = '/tmp/second-brain-demo';
const demoVault = join(demoRoot, 'vault');
await rm(demoRoot, { recursive: true, force: true });
const work = await mkdtemp(join('/tmp', 'viewer-'));
let viewer, chrome;
const exits = [];
async function launch(command, args, options) {
  const child = spawn(command, args, options);
  exits.push(new Promise(resolve => child.once('close', resolve)));
  await once(child, 'spawn');
  return child;
}
try {
  const env = { ...process.env };
  delete env.TMPDIR;
  viewer = await launch('cargo', ['run', '--quiet', '--offline', '--locked', '-p', 'sb-ui',
    '--example', 'screenshot-viewer', '--', '--vault', demoVault],
    { env, stdio: ['pipe', 'pipe', 'inherit'] });
  const auth = new URL(await firstLine(viewer.stdout, ''));
  assert.equal(auth.hostname, '127.0.0.1');
  chrome = await launch(process.env.CHROME || '/usr/bin/google-chrome', [
    '--headless', '--disable-gpu', '--disable-background-networking', '--no-first-run',
    '--disable-extensions', '--no-default-browser-check', '--remote-debugging-port=0',
    '--user-data-dir=' + join(work, 'profile'), 'about:blank',
  ], { env: { ...env, HOME: work, XDG_CONFIG_HOME: work, XDG_CACHE_HOME: work },
    stdio: ['ignore', 'ignore', 'pipe'] });
  const endpoint = new URL(await firstLine(chrome.stderr, 'DevTools listening on '));
  const targets = await (await fetch('http://' + endpoint.host + '/json/list')).json();
  const call = await connect(targets.find(t => t.type === 'page').webSocketDebuggerUrl);
  const evaluate = async expression => {
    const { result, exceptionDetails } = await call('Runtime.evaluate',
      { expression, returnByValue: true, awaitPromise: true });
    if (exceptionDetails) throw new Error('Failed to evaluate capture page');
    return result.value;
  };
  await call('Emulation.setDeviceMetricsOverride',
    { width: 1256, height: 960, deviceScaleFactor: 2, mobile: false });
  async function navigate(url, path) {
    await evaluate('window.captureNavigating = true');
    await call('Page.navigate', { url });
    for (let i = 0; i < 100; i++) {
      if (await evaluate(`location.href === ${JSON.stringify(auth.origin + path)} &&
          !window.captureNavigating && document.readyState === 'complete' && !!document.querySelector('main')`)) return;
      await delay(50);
    }
    throw new Error('Viewer did not open ' + path);
  }

  await navigate(auth.href, '/proposals');
  const first = await evaluate("document.querySelector('main ol li a').pathname");
  const bootstrap = auth.searchParams.get('bootstrap');
  assert.ok(bootstrap, 'the viewer printed its bootstrap token');
  const files = [];
  for (const [path, page, theme] of [
    [first, 'proposal', 'light'], [first, 'proposal', 'dark'],
    ['/proposals', 'proposals', 'light'], ['/status', 'status', 'dark'],
  ]) {
    await call('Emulation.setEmulatedMedia',
      { features: [{ name: 'prefers-color-scheme', value: theme }] });
    await navigate(auth.origin + path, path);
    assert.equal(await evaluate("document.documentElement.dataset.theme || 'light'"), theme);
    await evaluate('document.fonts.ready.then(() => true)');
    await evaluate('(' + framePage.toString() + ')()');
    if (path === '/status') {
      const height = await evaluate(`(() => {
        const notes = [...document.querySelectorAll('h2')].find(h => h.textContent === 'Notes');
        const before = notes?.previousElementSibling;
        return before ? Math.ceil(before.getBoundingClientRect().bottom + 44) : 960;
      })()`);
      await call('Emulation.setDeviceMetricsOverride',
        { width: 1256, height, deviceScaleFactor: 2, mobile: false });
      await evaluate('document.fonts.ready.then(() => true)');
      const visible = await evaluate('document.body.textContent');
      assert.ok(visible.includes(demoVault), 'status shows the clean Vault path');
      assert.ok(visible.includes('Initialize starter Vault'), 'status shows the starter commit');
    }
    const visible = await evaluate('document.body.textContent');
    assert.ok(!visible.includes(work), 'capture contains no temporary capture path');
    assert.ok(!visible.includes(bootstrap), 'capture contains no bootstrap token');
    if (path === first) {
      assert.equal(await evaluate("document.querySelector('h1').textContent"), 'Proposal 1 of 3');
      assert.ok(await evaluate(`['pre.diff .add', 'pre.diff .del', 'button.approve', 'button.reject']
        .every(s => document.querySelector(s)?.getBoundingClientRect().bottom <= innerHeight - 28)`));
    }
    const { data } = await call('Page.captureScreenshot', { format: 'png' });
    const png = stripPngMetadata(Buffer.from(data, 'base64'));
    assert.ok(png.length < 3 * 1024 * 1024, 'screenshot stays under 3 MiB');
    const name = 'ui-' + page + '-' + theme + '.png';
    await writeFile(join(work, name), png);
    files.push(name);
  }
  for (const name of files) {
    await copyFile(join(work, name), join('assets', name));
  }
} finally {
  chrome?.kill();
  viewer?.stdin.end();
  await Promise.allSettled(exits);
  await rm(demoRoot, { recursive: true, force: true });
  await rm(work, { recursive: true, force: true });
}
