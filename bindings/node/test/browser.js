#!/usr/bin/env node
// Browser acceptance test for the packaged @deepslateqaq/lcb/browser entry.
//
// Starts a tiny static server, launches headless Chromium against a test page,
// and waits for the page to POST its result. Chromium and Python 3 are required.

import { spawn, spawnSync } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import http from 'node:http';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const here = path.dirname(fileURLToPath(import.meta.url));
const packageRoot = process.env.LCB_BROWSER_PACKAGE_ROOT
  ? path.resolve(process.env.LCB_BROWSER_PACKAGE_ROOT)
  : path.resolve(here, '..');
const repoRoot = process.env.LCB_REPO_ROOT
  ? path.resolve(process.env.LCB_REPO_ROOT)
  : path.resolve(here, '..', '..', '..');
const roomFixture = path.join(repoRoot, 'tests', 'fixtures', 'historical', 'room34.zip');
const walFixture = path.join(repoRoot, 'tests', 'fixtures', 'room35-wal.zip');
const mime = new Map([
  ['.html', 'text/html; charset=utf-8'],
  ['.js', 'text/javascript; charset=utf-8'],
  ['.mjs', 'text/javascript; charset=utf-8'],
  ['.json', 'application/json; charset=utf-8'],
  ['.wasm', 'application/wasm'],
  ['.zip', 'application/zip'],
]);

function log(...args) {
  console.log(...args);
}

function executable(name) {
  const result = spawnSync(name, ['--version'], { encoding: 'utf8' });
  return result.status === 0 ? name : null;
}

function findChromium() {
  const candidates = [];
  if (process.env.CHROMIUM_BIN) candidates.push(process.env.CHROMIUM_BIN);
  candidates.push('google-chrome-stable', 'chromium', 'chromium-browser', 'google-chrome');
  for (const candidate of candidates) {
    if (path.isAbsolute(candidate) || candidate.includes(path.sep)) {
      try {
        fs.accessSync(candidate, fs.constants.X_OK);
        return candidate;
      } catch {}
      continue;
    }
    const found = executable(candidate);
    if (found) return found;
  }
  return null;
}

function makeBigFixture(directory) {
  if (!fs.existsSync(roomFixture)) {
    throw new Error(`missing fixture ${roomFixture}`);
  }
  const bigZip = path.join(directory, 'big.zip');
  const bigRaw = path.join(directory, 'big.bin');
  const hashFile = path.join(directory, 'big.sha256');
  const collectionDir = path.join(directory, 'collection');
  const listingFile = path.join(directory, 'collection.json');
  const script = `
import hashlib, json, os, random, sys, zipfile
source, bigzip, bigraw, hashfile, collectiondir, listingfile = sys.argv[1:7]
os.makedirs(collectiondir, exist_ok=True)
with zipfile.ZipFile(source) as src, zipfile.ZipFile(bigzip, 'w', zipfile.ZIP_STORED) as dst:
    names = []
    for info in src.infolist():
        data = src.read(info.filename)
        target = os.path.join(collectiondir, info.filename)
        os.makedirs(os.path.dirname(target), exist_ok=True)
        with open(target, 'wb') as fh:
            fh.write(data)
        names.append(info.filename)
        out = zipfile.ZipInfo(info.filename, info.date_time)
        out.external_attr = info.external_attr
        dst.writestr(out, data, compress_type=zipfile.ZIP_STORED)
    digest = hashlib.sha256()
    rnd = random.Random(20261214)
    with open(bigraw, 'wb') as raw:
        for _ in range(80):
            block = rnd.randbytes(1024 * 1024)
            digest.update(block)
            raw.write(block)
    dst.write(bigraw, 'upload/big.bin', compress_type=zipfile.ZIP_STORED)
with open(hashfile, 'w', encoding='ascii') as fh:
    fh.write(digest.hexdigest())
with open(listingfile, 'w', encoding='utf-8') as fh:
    json.dump({'files': sorted(names)}, fh)
`;
  const python = process.env.PYTHON || (process.platform === 'win32' ? 'python' : 'python3');
  const result = spawnSync(python, ['-c', script, roomFixture, bigZip, bigRaw, hashFile,
    collectionDir, listingFile], { encoding: 'utf8' });
  if (result.status !== 0) {
    throw new Error(`fixture generation failed: ${result.stderr || result.stdout}`);
  }
  const sha256 = fs.readFileSync(hashFile, 'utf8').trim();
  const size = fs.statSync(bigRaw).size;
  return { bigZip, bigRaw, sha256, size, collectionDir, listingFile };
}

function testPage() {
  return `<!doctype html>
<meta charset="utf-8">
<title>LibChatBackups browser test</title>
<script type="module">
const checks = [];
const blocked = [];
function check(name, condition, detail) {
  const entry = { name, ok: !!condition };
  if (detail !== undefined) entry.detail = detail;
  checks.push(entry);
  if (!condition) throw new Error('check failed: ' + name + (detail ? ': ' + detail : ''));
}
function bytesEqual(a, b) {
  if (!(a instanceof Uint8Array) || !(b instanceof Uint8Array) || a.byteLength !== b.byteLength) return false;
  for (let i = 0; i < a.byteLength; i++) if (a[i] !== b[i]) return false;
  return true;
}
async function rejects(fn) {
  try { await fn(); } catch (error) { return error; }
  return null;
}
function relative(url) {
  try {
    const parsed = new URL(url, location.href);
    return parsed.origin === location.origin;
  } catch { return false; }
}
const realFetch = window.fetch.bind(window);
window.fetch = (input, init) => {
  const raw = typeof input === 'string' || input instanceof URL ? String(input) : input.url;
  if (!relative(raw)) { blocked.push(raw); return Promise.reject(new TypeError('blocked external fetch')); }
  return realFetch(input, init);
};
const RealXHR = window.XMLHttpRequest;
window.XMLHttpRequest = class extends RealXHR {
  open(method, url, ...rest) {
    if (!relative(url)) { blocked.push(String(url)); throw new TypeError('blocked external XHR'); }
    return super.open(method, url, ...rest);
  }
};
const RealWebSocket = window.WebSocket;
window.WebSocket = class extends RealWebSocket {
  constructor(url, ...rest) {
    if (!relative(url)) { blocked.push(String(url)); throw new TypeError('blocked external WebSocket'); }
    super(url, ...rest);
  }
};
const RealWorker = window.Worker;
let testQuota = false;
let deniedDirectory = null;
window.Worker = class extends RealWorker {
  constructor(url, options) {
    const guarded = new URL(url, location.href);
    guarded.searchParams.set('lcb-block-network', '1');
    if (testQuota) guarded.searchParams.set('lcb-test-quota', '1');
    super(guarded, options);
    if (testQuota) this.addEventListener('message', ({ data }) => {
      if (data.type === 'quota-injected') deniedDirectory = data.directory;
    });
  }
};
function report(body) {
  return realFetch('/report', {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify({ ...body, blocked }),
  });
}
try {
  const api = await import('/browser.js');
  check('browser exports the shared lossless codec', api.parseJsonLossless('9007199254740993') === '9007199254740993');
  await api.init();
  await realFetch('/mark', { method: 'POST' });
  const config = await (await realFetch('/test-config.json')).json();
  const formats = await api.formats();
  const ids = new Set(formats.map((f) => f.id));
  check('formats returns all eight built-ins', formats.length === 8 && ids.has('rikkahub') && ids.has('kelivo') && ids.has('cuplivo') && ids.has('cherry-studio') && ids.has('chatgpt') && ids.has('deepseek') && ids.has('xai') && ids.has('claude'), [...ids].join(','));
  const small = new Uint8Array(await (await realFetch('/fixtures/room34.zip')).arrayBuffer());
  const detections = await api.detect(small);
  check('detect finds RikkaHub', detections.some((d) => d.id === 'rikkahub' && d.matched === true));
  const doc = await api.parse(new File([small], 'room34.zip'));
  check('parse File returns RikkaHub document', doc.format === 'rikkahub');
  check('document diagnostics is an array', Array.isArray(doc.diagnostics));
  const assets = await doc.list('asset', 0, 50);
  check('asset listing contains fixture upload', assets.some((a) => a.id === 'upload/fixture.png'));
  const png = await doc.readAsset('upload/fixture.png');
  check('readAsset default reads whole asset', png.byteLength === 13);
  const pngRange = await doc.readAsset('upload/fixture.png', 2, 5);
  check('readAsset honors offset and length', bytesEqual(pngRange, png.subarray(2, 7)));
  const padded = new Uint8Array(small.byteLength + 64);
  padded.set(small, 32);
  const offsetDoc = await api.parse(padded.subarray(32, 32 + small.byteLength));
  check('Uint8Array input honors byteOffset/byteLength', offsetDoc.format === 'rikkahub');
  await offsetDoc.close();
  const collection = await (await realFetch('/fixtures/collection.json')).json();
  const collectionFiles = [];
  for (const name of collection.files) {
    const bytes = new Uint8Array(await (await realFetch('/fixtures/collection/' + name)).arrayBuffer());
    const file = new File([bytes], name.split('/').pop());
    Object.defineProperty(file, 'webkitRelativePath', { value: 'room34/' + name });
    collectionFiles.push(file);
  }
  check('file collection carries webkitRelativePath', collectionFiles.every((file) => file.webkitRelativePath.startsWith('room34/')));
  const collectionDoc = await api.parse({ files: collectionFiles });
  check('File collection parses a directory tree', collectionDoc.format === 'rikkahub');
  await collectionDoc.close();
  const editDoc = await api.parse(small);
  await editDoc.apply([{
    op: 'put',
    entity: {
      kind: 'preference',
      id: 'browser-edit-test',
      data: { key: 'browser-edit-test', value: 'ok', size: '9007199254740993', note: '9007199254740993' },
    },
  }]);
  const editedPreference = await editDoc.get('preference', 'browser-edit-test');
  check('batch edit inserts a record', editedPreference.data.value === 'ok');
  check('unsafe integer is restored at a documented numeric path and emitted as a string', editedPreference.data.size === '9007199254740993');
  check('unsafe decimal string outside numeric fields stays a string', editedPreference.data.note === '9007199254740993');
  const replacement = new Uint8Array([9, 8, 7, 6]);
  await editDoc.apply([{ op: 'replace_asset', id: 'upload/fixture.png', bytes: replacement }]);
  check('replace_asset changes bytes', bytesEqual(await editDoc.readAsset('upload/fixture.png'), replacement));
  const badEdit = await rejects(() => editDoc.apply([{ op: 'remove', kind: 'preference', id: 'missing' }]));
  check('invalid edit rolls back with edit.invalid', badEdit && badEdit.code === 'edit.invalid');
  check('failed edit leaves the document usable', (await editDoc.get('preference', 'browser-edit-test')).data.value === 'ok');
  await editDoc.close();
  const converted = await api.convert(small, {}, { format: 'kelivo', strict: false });
  check('convert returns kelivo zip bytes', converted.bytes instanceof Uint8Array && converted.bytes[0] === 0x50 && converted.bytes[1] === 0x4b);
  check('convert metadata shapes', typeof converted.counts === 'object' && Array.isArray(converted.diagnostics));
  const convertedDetections = await api.detect(converted.bytes);
  check('converted output detection', convertedDetections.some((d) => d.id === 'kelivo' && d.matched), JSON.stringify(convertedDetections));
  const kelivoDoc = await api.parse(converted.bytes, { format: 'kelivo' });
  check('converted bytes parse as kelivo', kelivoDoc.format === 'kelivo');
  await kelivoDoc.close();
  const lossyPlan = await api.prepare(doc, { format: 'kelivo' });
  let lossyWrites = 0;
  const guardedWritable = new WritableStream({ write() { lossyWrites += 1; } });
  const lossyError = await rejects(() => api.write(lossyPlan, guardedWritable));
  check('strict lossy output rejects before streaming', lossyError && lossyError.code === 'convert.lossy' && lossyWrites === 0);
  await lossyPlan.close();
  const plan = await api.prepare(doc, { format: 'kelivo', strict: false });
  const chunks = [];
  const writable = new WritableStream({
    write(chunk) { chunks.push(structuredClone(chunk, { transfer: [chunk.buffer] })); },
  });
  const streamed = await api.write(plan, writable);
  check('write releases the stream lock', !writable.locked);
  check('streamed write returns metadata', typeof streamed.counts === 'object' && Array.isArray(streamed.diagnostics));
  const total = chunks.reduce((sum, chunk) => sum + chunk.byteLength, 0);
  const combined = new Uint8Array(total);
  let at = 0;
  for (const chunk of chunks) { combined.set(chunk, at); at += chunk.byteLength; }
  check('WritableStream receives a zip', total > 0 && combined[0] === 0x50 && combined[1] === 0x4b);
  await plan.close();
  const invalid = await rejects(() => api.parse(new Uint8Array([1, 2, 3, 4, 5])));
  check('invalid input rejects with code/message/diagnostics', invalid instanceof Error && typeof invalid.code === 'string' && Array.isArray(invalid.diagnostics));
  const merged = await api.convert(small, {}, { format: 'rikkahub', strict: false }, undefined, doc);
  check('convert accepts a base document', merged.bytes instanceof Uint8Array && merged.bytes[0] === 0x50 && merged.bytes[1] === 0x4b);
  const mergedDoc = await api.parse(merged.bytes, { format: 'rikkahub' });
  check('merged output re-parses', mergedDoc.format === 'rikkahub');
  await mergedDoc.close();
  const abortController = new AbortController();
  abortController.abort();
  const aborted = await rejects(() => api.parse(small, { signal: abortController.signal }));
  check('aborted call rejects as operation.cancelled', aborted && aborted.code === 'operation.cancelled' && aborted.name === 'AbortError');
  const [parallelFormats, parallelDoc] = await Promise.all([api.formats(), api.parse(small)]);
  check('concurrent calls serialize', Array.isArray(parallelFormats) && parallelDoc.format === 'rikkahub');
  await parallelDoc.close();
  const secondPlanClose = await rejects(() => plan.close());
  check('closing a plan twice reports handle.closed', secondPlanClose && secondPlanClose.code === 'handle.closed');
  const closedDoc = await api.parse(small);
  await closedDoc.close();
  const useAfterClose = await rejects(() => closedDoc.list('conversation', 0, 10));
  check('using a closed document reports handle.closed', useAfterClose && useAfterClose.code === 'handle.closed');
  const walBlob = await (await realFetch('/fixtures/room35-wal.zip')).blob();
  const walDoc = await api.parse(new File([walBlob], 'room35-wal.zip'));
  check('WAL backup parses as rikkahub', walDoc.format === 'rikkahub');
  const walConversations = await walDoc.list('conversation', 0, 10);
  check('WAL recovery sees the committed conversation only', walConversations.length === 1 && walConversations[0].data.title === 'Wal topic', JSON.stringify(walConversations.map((c) => c.data.title)));
  const walMessages = await walDoc.list('message', 0, 10);
  const walText = walMessages.map((m) => JSON.stringify(m.data.parts)).join(' ');
  check('WAL committed message is present and the uncommitted tail is not applied', walMessages.length === 1 && walText.includes('WAL committed'), String(walMessages.length));
  await walDoc.close();
  const bigBlob = await (await realFetch('/fixtures/big.zip')).blob();
  check('big fixture exceeds 80 MiB', bigBlob.size > 80 * 1024 * 1024, String(bigBlob.size));
  const bigDoc = await api.parse(new File([bigBlob], 'big.zip'));
  check('big attachment backup parses', bigDoc.format === 'rikkahub');
  const bigAsset = await bigDoc.get('asset', 'upload/big.bin');
  const reportedSize = typeof bigAsset.data.size === 'string' ? Number(bigAsset.data.size) : bigAsset.data.size;
  check('attachment size preserved', reportedSize === config.bigSize, String(reportedSize));
  check('attachment SHA-256 verified', bigAsset.data.sha256 === config.bigSha256);
  const root = await navigator.storage.getDirectory();
  let taskDirName = null;
  for await (const name of root.keys()) {
    if (name.startsWith('lcb-task-')) taskDirName = name;
  }
  check('private OPFS task directory exists during big parse', taskDirName !== null);
  let stageSize = 0;
  if (taskDirName) {
    const taskDir = await root.getDirectoryHandle(taskDirName);
    const stageFile = await taskDir.getFileHandle('stage.bin');
    stageSize = (await stageFile.getFile()).size;
  }
  check('80 MiB attachment forced OPFS staging', stageSize >= 64 * 1024 * 1024, String(stageSize));
  const rangeOffset = 5 * 1024 * 1024 + 12345;
  const rangeLength = 1024 * 1024 + 7;
  const actual = await bigDoc.readAsset('upload/big.bin', rangeOffset, rangeLength);
  const expected = new Uint8Array(await (await realFetch('/fixture-range?offset=' + rangeOffset + '&length=' + rangeLength)).arrayBuffer());
  check('large attachment range read matches source bytes', bytesEqual(actual, expected));
  check('no non-relative URL was requested from the page', blocked.length === 0, blocked.join(','));
  await bigDoc.close();
  await doc.close();
  const failedAfterClose = await rejects(() => api.parse(new Uint8Array([1, 2, 3, 4, 5])));
  check('failed call after handles close reports its error', failedAfterClose && typeof failedAfterClose.code === 'string');
  const rootAfterFailure = await navigator.storage.getDirectory();
  const afterFailureDirs = [];
  for await (const name of rootAfterFailure.keys()) {
    if (name.startsWith('lcb-task-')) afterFailureDirs.push(name);
  }
  check('failure with no live handles replaced the OPFS task directory', taskDirName === null || !afterFailureDirs.includes(taskDirName), afterFailureDirs.join(','));
  const recoveredFormats = await api.formats();
  check('diagnostic worker reset keeps the API usable', Array.isArray(recoveredFormats) && recoveredFormats.length === 8);
  const recoveredDoc = await api.parse(small);
  check('diagnostic worker reset reinitializes SQLite', recoveredDoc.format === 'rikkahub');
  await recoveredDoc.close();
  await api.close();
  const rootAfter = await navigator.storage.getDirectory();
  const leftovers = [];
  for await (const name of rootAfter.keys()) {
    if (name.startsWith('lcb-task-')) leftovers.push(name);
  }
  check('close() removed the OPFS task directory', leftovers.length === 0, leftovers.join(','));
  testQuota = true;
  const quotaError = await rejects(() => api.parse(new File([bigBlob], 'big.zip')));
  testQuota = false;
  check('OPFS quota failure reports storage.unavailable', deniedDirectory && quotaError?.code === 'storage.unavailable', quotaError?.code);
  const removed = await rejects(() => root.getDirectoryHandle(deniedDirectory));
  check('failed staging directory was removed', removed?.name === 'NotFoundError');
  const previousDoc = await api.parse(small);
  check('parse recovers after quota failure', previousDoc.format === 'rikkahub');
  const previousPlan = await api.prepare(previousDoc, { format: 'kelivo', strict: false });
  await api.close();
  const currentDoc = await api.parse(small);
  const currentPlan = await api.prepare(currentDoc, { format: 'kelivo', strict: false });
  const staleRead = await rejects(() => previousDoc.list('message'));
  const staleClose = await rejects(() => previousPlan.close());
  check('restarted worker rejects stale documents and plans', staleRead?.code === 'handle.closed' && staleClose?.code === 'handle.closed');
  check('stale close did not release current plan', (await api.write(currentPlan)).bytes?.length > 0);
  await currentPlan.close();
  await currentDoc.close();
  await api.close();
  await report({ ok: true, checks });
} catch (error) {
  await report({
    ok: false,
    checks,
    error: {
      name: error && error.name,
      code: error && error.code,
      message: error && error.message,
    },
  }).catch(() => {});
}
</script>`;
}

function serve({ config, big, reportResolve }) {
  const requests = [];
  let markIndex = null;
  let reported = false;
  const server = http.createServer((req, res) => {
    const requestUrl = req.url || '/';
    requests.push({ method: req.method, url: requestUrl, at: Date.now() });
    const url = new URL(requestUrl, 'http://127.0.0.1');
    if (url.pathname === '/web/worker.js' && url.searchParams.has('lcb-test-quota')) {
      // Fail exactly one write to the worker's staging file. Let SQLite and
      // subsequent tasks use real OPFS, with no hooks in the shipped library.
      res.writeHead(200, { 'content-type': mime.get('.js'), 'cache-control': 'no-store' });
      res.end(`
        import './worker.js';
        const proto = FileSystemSyncAccessHandle.prototype;
        const write = proto.write;
        proto.write = function (...args) {
          if (this !== self.lcbStorage?.sah) return write.apply(this, args);
          proto.write = write;
          self.postMessage({ type: 'quota-injected', directory: self.lcbStorage.taskDirName });
          throw new DOMException('Quota exceeded', 'QuotaExceededError');
        };
      `);
      return;
    }
    if (req.method === 'POST' && url.pathname === '/mark') {
      markIndex = requests.length - 1;
      res.writeHead(204).end();
      return;
    }
    if (req.method === 'POST' && url.pathname === '/report') {
      const chunks = [];
      req.on('data', (chunk) => chunks.push(chunk));
      req.on('end', () => {
        let body = null;
        try {
          body = JSON.parse(Buffer.concat(chunks).toString('utf8'));
        } catch (error) {
          body = { ok: false, error: { message: `bad report: ${error.message}` } };
        }
        if (!reported) {
          reported = true;
          const since = markIndex === null ? requests : requests.slice(markIndex);
          const missingRelative = since.filter((entry) => !entry.url.startsWith('/'));
          reportResolve({ body, requests, since, missingRelative });
        }
        res.writeHead(204).end();
      });
      return;
    }
    if (url.pathname === '/') {
      res.writeHead(200, { 'content-type': mime.get('.html'), 'cache-control': 'no-store' });
      res.end(testPage());
      return;
    }
    if (url.pathname === '/test-config.json') {
      res.writeHead(200, { 'content-type': mime.get('.json'), 'cache-control': 'no-store' });
      res.end(JSON.stringify({ bigSize: big.size, bigSha256: big.sha256 }));
      return;
    }
    if (url.pathname === '/fixtures/room35-wal.zip') {
      if (!fs.existsSync(walFixture)) {
        res.writeHead(404).end();
        return;
      }
      res.writeHead(200, { 'content-type': 'application/zip', 'cache-control': 'no-store' });
      fs.createReadStream(walFixture).pipe(res);
      return;
    }
    if (url.pathname === '/fixtures/room34.zip') {
      if (!fs.existsSync(roomFixture)) {
        res.writeHead(404).end();
        return;
      }
      res.writeHead(200, { 'content-type': 'application/zip', 'cache-control': 'no-store' });
      fs.createReadStream(roomFixture).pipe(res);
      return;
    }
    if (url.pathname === '/fixtures/big.zip') {
      res.writeHead(200, {
        'content-type': 'application/zip',
        'content-length': String(fs.statSync(big.bigZip).size),
        'cache-control': 'no-store',
      });
      fs.createReadStream(big.bigZip).pipe(res);
      return;
    }
    if (url.pathname === '/fixtures/collection.json') {
      res.writeHead(200, { 'content-type': mime.get('.json'), 'cache-control': 'no-store' });
      res.end(fs.readFileSync(big.listingFile));
      return;
    }
    if (url.pathname.startsWith('/fixtures/collection/')) {
      const name = decodeURIComponent(url.pathname.slice('/fixtures/collection/'.length));
      const file = path.resolve(big.collectionDir, `.${path.sep}${name}`);
      if (!file.startsWith(big.collectionDir + path.sep) || !fs.existsSync(file)) {
        res.writeHead(404).end();
        return;
      }
      res.writeHead(200, { 'content-type': 'application/octet-stream', 'cache-control': 'no-store' });
      fs.createReadStream(file).pipe(res);
      return;
    }
    if (url.pathname === '/fixture-range') {
      const offset = Math.max(0, Number(url.searchParams.get('offset')) || 0);
      const length = Math.max(0, Number(url.searchParams.get('length')) || 0);
      const fd = fs.openSync(big.bigRaw, 'r');
      const buffer = Buffer.alloc(length);
      const read = fs.readSync(fd, buffer, 0, length, offset);
      fs.closeSync(fd);
      res.writeHead(200, { 'content-type': 'application/octet-stream', 'cache-control': 'no-store' });
      res.end(buffer.subarray(0, read));
      return;
    }
    if (url.pathname === '/favicon.ico') {
      res.writeHead(204).end();
      return;
    }
    let relative = decodeURIComponent(url.pathname);
    if (relative.includes('\0')) {
      res.writeHead(400).end();
      return;
    }
    const file = path.resolve(packageRoot, `.${relative}`);
    if (!file.startsWith(packageRoot + path.sep)) {
      res.writeHead(404).end();
      return;
    }
    let stat;
    try {
      stat = fs.statSync(file);
    } catch {
      res.writeHead(404).end();
      return;
    }
    if (!stat.isFile()) {
      res.writeHead(404).end();
      return;
    }
    const headers = {
      'content-type': mime.get(path.extname(file)) || 'application/octet-stream',
      'cache-control': 'no-store',
      'cross-origin-opener-policy': 'same-origin',
      'cross-origin-embedder-policy': 'require-corp',
      'cross-origin-resource-policy': 'same-origin',
    };
    res.writeHead(200, headers);
    fs.createReadStream(file).pipe(res);
  });
  return new Promise((resolve) => {
    server.listen(0, '127.0.0.1', () => {
      resolve({
        server,
        port: server.address().port,
        requests,
        big,
        config,
      });
    });
  });
}

async function main() {
  const chromium = findChromium();
  if (!chromium) {
    throw new Error('No Chromium binary found (set CHROMIUM_BIN or add Chrome/Chromium to PATH)');
  }
  if (!fs.existsSync(path.join(packageRoot, 'web', 'pkg', 'lcb_wasm.js'))) {
    throw new Error('web/pkg is missing; run npm run build:web first');
  }
  const temp = fs.mkdtempSync(path.join(os.tmpdir(), 'lcb-browser-'));
  const profile = path.join(temp, 'profile');
  fs.mkdirSync(profile);
  try {
    const big = makeBigFixture(temp);
    let reportResolve;
    const reported = new Promise((resolve) => {
      reportResolve = resolve;
    });
    const site = await serve({ config: null, big, reportResolve });
    const base = `http://127.0.0.1:${site.port}`;
    const browser = spawn(chromium, [
      '--headless=new',
      '--no-sandbox',
      '--disable-gpu',
      '--disable-dev-shm-usage',
      `--user-data-dir=${profile}`,
      '--no-first-run',
      '--no-default-browser-check',
      '--disable-background-networking',
      '--disable-component-update',
      '--disable-default-apps',
      '--disable-extensions',
      '--disable-sync',
      '--metrics-recording-only',
      '--host-resolver-rules=MAP * ~NOTFOUND, EXCLUDE 127.0.0.1',
      `${base}/`,
    ], { stdio: ['ignore', 'pipe', 'pipe'] });
    let stderr = '';
    browser.stderr.on('data', (chunk) => {
      stderr += chunk.toString();
      if (stderr.length > 20000) stderr = stderr.slice(-20000);
    });
    const timeout = new Promise((resolve) => {
      setTimeout(() => resolve(null), 300000).unref?.();
    });
    const outcome = await Promise.race([reported, timeout]);
    try {
      browser.kill('SIGKILL');
    } catch {}
    site.server.close();
    if (!outcome) {
      log('FAIL browser test timed out');
      if (stderr) log(stderr);
      process.exitCode = 1;
      return;
    }
    const { body, since, missingRelative } = outcome;
    const allChecks = Array.isArray(body.checks) ? body.checks : [];
    const failedChecks = allChecks.filter((entry) => !entry.ok && !entry.skipped);
    const skippedChecks = allChecks.filter((entry) => entry.skipped);
    const checksPassed = allChecks.filter((entry) => entry.ok && !entry.skipped).length;
    log(`browser checks passed: ${checksPassed}/${allChecks.length - skippedChecks.length} (skipped ${skippedChecks.length})`);
    for (const entry of allChecks) {
      if (entry.skipped) log(`  SKIPPED: ${entry.name}${entry.detail ? ` (${entry.detail})` : ''}`);
      else if (!entry.ok || entry.detail) log(`  ${entry.ok ? 'PASS' : 'FAILED'}: ${entry.name}${entry.detail ? ` (${entry.detail})` : ''}`);
    }
    const unexpected = since.filter((entry) => !entry.url.startsWith('/')
      || entry.url.includes('://'));
    if (body.ok && failedChecks.length === 0 && missingRelative.length === 0 && unexpected.length === 0) {
      log('PASS browser test');
      return;
    }
    if (!body.ok) {
      log(`FAIL browser test: ${body.error ? JSON.stringify(body.error) : 'page reported failure'}`);
    } else if (unexpected.length > 0) {
      log(`FAIL browser test: non-relative requests: ${unexpected.map((entry) => entry.url).join(', ')}`);
    } else {
      log('FAIL browser test: unexpected relative URL form');
    }
    if (stderr) log(stderr);
    process.exitCode = 1;
  } finally {
    for (let attempt = 0; attempt < 20; attempt += 1) {
      try {
        fs.rmSync(temp, { recursive: true, force: true });
        break;
      } catch {
        await new Promise((resolve) => setTimeout(resolve, 250));
      }
    }
  }
}

main().catch((error) => {
  console.error(`FAIL browser test: ${error.stack || error.message}`);
  process.exitCode = 1;
});
