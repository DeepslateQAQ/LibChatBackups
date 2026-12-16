// Module Worker that hosts the Rust wasm engine, staging arena and SQLite
// shared-access-handle pool. One request is processed at a time.

import initWasm, { Engine, releaseStdLease } from './pkg/lcb_wasm.js';
import { StorageArena } from './storage.js';
import { initSqliteBridge, disposeSqliteBridge } from './sqlite.js';

// A test harness can append ?lcb-block-network=1 to the worker URL and prove
// that every post-initialization request is relative to this origin.
if (new URLSearchParams(self.location.search).has('lcb-block-network')) {
  const originalFetch = self.fetch.bind(self);
  self.fetch = (input, init) => {
    const raw = typeof input === 'string' || input instanceof URL ? String(input) : input.url;
    const url = new URL(raw, self.location.href);
    if (url.origin !== self.location.origin) {
      return Promise.reject(new TypeError('Blocked non-relative URL'));
    }
    return originalFetch(input, init);
  };
}

let engine = null;
let arena = null;
let bootPromise = null;
let booted = false;
let queue = Promise.resolve();
let liveDocs = 0;
let livePlans = 0;
let liveOutputs = 0;

function chain(task) {
  const next = queue.then(task, task);
  queue = next.then(() => {}, () => {});
  return next;
}

function fixedError(code, message) {
  return { code, message, diagnosticsJson: '[]' };
}

function errorPayload(error) {
  if (error && typeof error.code === 'string') {
    const known = typeof error.name === 'string' && (error.name === 'LcbError' || error.name === 'LcbBridgeError');
    const prefixes = [
      'database.', 'storage.', 'input.', 'options.', 'edit.', 'entity.', 'handle.',
      'format.', 'archive.', 'convert.', 'password.', 'encryption.', 'output.',
    ];
    if (known || prefixes.some((prefix) => error.code.startsWith(prefix))) {
      const message = typeof error.message === 'string' && error.message
        ? error.message
        : 'Operation failed';
      const diagnosticsJson = typeof error.diagnosticsJson === 'string'
        ? error.diagnosticsJson
        : '[]';
      return { code: error.code, message, diagnosticsJson };
    }
  }
  return fixedError('storage.unavailable', 'Operation failed');
}

async function setupTask() {
  arena = new StorageArena();
  await arena.init();
  globalThis.lcbStorage = arena;
  try {
    await initSqliteBridge({ directory: arena.sqliteDirectory() });
  } catch {
    // Small non-database operations can still run; database operations will
    // report storage.unavailable through the missing bridge.
  }
}

async function disposeTask() {
  try {
    if (engine) engine.releaseStdLease();
  } catch {}
  try {
    releaseStdLease();
  } catch {}
  try {
    await disposeSqliteBridge();
  } catch {}
  if (arena) {
    try {
      await arena.dispose();
    } catch {}
    arena = null;
  }
  if (globalThis.lcbStorage) globalThis.lcbStorage = undefined;
}

async function resetTask() {
  await disposeTask();
  await setupTask();
}

async function boot() {
  if (!bootPromise) {
    bootPromise = (async () => {
      try {
        await initWasm({ module_or_path: new URL('./pkg/lcb_wasm_bg.wasm', import.meta.url) });
        await setupTask();
        engine = new Engine();
        booted = true;
      } catch (error) {
        bootPromise = null;
        throw error;
      }
    })();
  }
  return bootPromise;
}

function parseJsonField(text) {
  try {
    return JSON.parse(text);
  } catch {
    return null;
  }
}

function updateLiveCounts(op, result) {
  if (!result) return;
  if (op === 'parse') {
    const meta = parseJsonField(result.json);
    if (meta && Number.isSafeInteger(meta.handle)) liveDocs += 1;
  } else if (op === 'prepare') {
    const meta = parseJsonField(result.json);
    if (meta && Number.isSafeInteger(meta.handle)) livePlans += 1;
  } else if (op === 'closeDocument') {
    liveDocs = Math.max(0, liveDocs - 1);
  } else if (op === 'closePlan') {
    livePlans = Math.max(0, livePlans - 1);
  } else if (op === 'write' || op === 'convert') {
    if (Number.isSafeInteger(result.handle)) liveOutputs += 1;
  } else if (op === 'closeOutput') {
    liveOutputs = Math.max(0, liveOutputs - 1);
  }
}

async function handleCall(id, task) {
  try {
    await boot();
    const buffers = [];
    let totalBytes = 0;
    for (const entry of task.buffers || []) {
      if (entry && entry.kind === 'file') {
        buffers.push(entry.file);
        totalBytes += Number(entry.file?.size) || 0;
      } else if (entry && entry.kind === 'bytes') {
        const view = new Uint8Array(entry.buffer);
        buffers.push(view);
        totalBytes += view.byteLength;
      } else if (entry && entry.kind === 'uint8') {
        const view = new Uint8Array(entry.buffer, entry.byteOffset || 0, entry.byteLength ?? entry.buffer.byteLength);
        buffers.push(view);
        totalBytes += view.byteLength;
      } else if (entry && typeof entry.size === 'number') {
        buffers.push(entry);
        totalBytes += entry.size;
      } else {
        buffers.push(entry);
      }
    }
    arena.beginCall(totalBytes);
    const result = engine.call(task.op, task.json, buffers);
    updateLiveCounts(task.op, result);
    const payload = { json: result.json };
    const transfer = [];
    if (result.bytes !== undefined && result.bytes !== null) {
      payload.bytes = result.bytes;
      if (result.bytes.buffer && result.bytes.byteLength > 0) transfer.push(result.bytes.buffer);
    }
    if (result.handle !== undefined) payload.handle = result.handle;
    if (result.length !== undefined) payload.length = result.length;
    self.postMessage({ type: 'result', id, ok: true, ...payload }, transfer);
  } catch (error) {
    try {
      if (engine) engine.releaseStdLease();
    } catch {}
    try {
      releaseStdLease();
    } catch {}
    const payload = errorPayload(error);
    if (liveDocs + livePlans + liveOutputs === 0 && booted) {
      try {
        await resetTask();
      } catch {}
    }
    self.postMessage({ type: 'result', id, ok: false, error: payload });
  }
}

async function handleDispose(id) {
  await disposeTask();
  liveDocs = 0;
  livePlans = 0;
  liveOutputs = 0;
  booted = false;
  bootPromise = null;
  engine = null;
  self.postMessage({ type: 'result', id, ok: true, json: '{}' });
}

self.onmessage = (event) => {
  const message = event.data;
  if (!message || typeof message !== 'object') return;
  if (message.type === 'init') {
    chain(async () => {
      try {
        await boot();
        self.postMessage({ type: 'result', id: message.id, ok: true, json: '{}' });
      } catch (error) {
        self.postMessage({ type: 'result', id: message.id, ok: false, error: errorPayload(error) });
      }
    });
  } else if (message.type === 'call') {
    chain(() => handleCall(message.id, message.task));
  } else if (message.type === 'dispose') {
    chain(() => handleDispose(message.id));
  }
};
