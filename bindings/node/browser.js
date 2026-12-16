// Browser entry for @deepslateqaq/lcb.
//
// await init() starts a module Worker that loads the packaged Rust wasm engine
// and the SQLite wasm build from relative URLs. All operations are serialized
// through that Worker and return Promises like the Node entry.

import {
  parseJsonLossless,
  stringifyJsonLossless,
  makeNumberAllower,
} from './lib/precision.js';
export * from './lib/precision.js';

const DOCUMENT_TOKEN = Symbol('document');
const PLAN_TOKEN = Symbol('plan');

let worker = null;
let ready = false;
let initPromise = null;
let taskQueue = Promise.resolve();
let generation = 0;
let nextRequestId = 1;
let pending = new Map();
let cancelled = new Map();
let closing = null;

function makeError(code, message, diagnostics = []) {
  const error = new Error(message);
  error.name = 'Error';
  error.code = code;
  error.diagnostics = diagnostics;
  return error;
}

function handleClosed() {
  return makeError('handle.closed', 'The handle has been closed');
}

function abortError() {
  const error = makeError('operation.cancelled', 'The operation was cancelled');
  error.name = 'AbortError';
  return error;
}

function errorFromPayload(payload) {
  let diagnostics = [];
  if (payload && typeof payload.diagnosticsJson === 'string' && payload.diagnosticsJson !== '[]') {
    try {
      const parsed = parseJsonLossless(payload.diagnosticsJson);
      if (Array.isArray(parsed)) diagnostics = parsed;
    } catch {
      diagnostics = [];
    }
  } else if (payload && Array.isArray(payload.diagnostics)) {
    diagnostics = payload.diagnostics;
  }
  const code = payload && typeof payload.code === 'string' ? payload.code : 'storage.unavailable';
  const message = payload && typeof payload.message === 'string' && payload.message
    ? payload.message
    : 'Operation failed';
  return makeError(code, message, diagnostics);
}

function isBlobLike(value) {
  return !!value && typeof value === 'object'
    && typeof value.size === 'number'
    && typeof value.slice === 'function'
    && !(value instanceof Uint8Array)
    && !(value instanceof ArrayBuffer);
}

function toUint8Array(value) {
  if (value instanceof Uint8Array) return value;
  if (value instanceof ArrayBuffer) return new Uint8Array(value);
  if (ArrayBuffer.isView(value)) {
    return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
  }
  return new Uint8Array(0);
}

function packBuffer(value) {
  if (isBlobLike(value)) {
    return { wire: { kind: 'file', file: value }, transfer: null };
  }
  if (value instanceof Uint8Array) {
    // Copy only the live view; byteOffset and byteLength are honored.
    const copy = new Uint8Array(value);
    return { wire: { kind: 'bytes', buffer: copy.buffer }, transfer: copy.buffer };
  }
  if (value instanceof ArrayBuffer) {
    const copy = new Uint8Array(value).slice();
    return { wire: { kind: 'bytes', buffer: copy.buffer }, transfer: copy.buffer };
  }
  throw makeError('input.invalid', 'Unsupported input buffer');
}

function rawRequest(payload, transfer = [], signal = null, meta = null) {
  return new Promise((resolve, reject) => {
    if (!worker) {
      reject(makeError('storage.unavailable', 'The browser worker is not initialized'));
      return;
    }
    if (signal && signal.aborted) {
      reject(abortError());
      return;
    }
    const id = nextRequestId++;
    const onAbort = () => {
      const entry = pending.get(id);
      if (!entry) return;
      pending.delete(id);
      if (meta) cancelled.set(id, meta);
      reject(abortError());
    };
    if (signal) signal.addEventListener('abort', onAbort, { once: true });
    pending.set(id, {
      resolve: (message) => {
        if (signal) signal.removeEventListener('abort', onAbort);
        resolve(message);
      },
      reject: (error) => {
        if (signal) signal.removeEventListener('abort', onAbort);
        reject(error);
      },
    });
    try {
      worker.postMessage({ id, ...payload }, transfer);
    } catch (error) {
      pending.delete(id);
      if (signal) signal.removeEventListener('abort', onAbort);
      reject(makeError('storage.unavailable', 'Could not send the worker request'));
    }
  });
}

function sendFireAndForget(message) {
  if (!worker) return;
  try {
    worker.postMessage({ id: nextRequestId++, ...message });
  } catch {}
}

function cleanupResultHandle(meta, message) {
  if (!meta || !message || !message.ok) return;
  let handle = null;
  let closeOp = null;
  if (meta.op === 'parse') {
    try {
      const parsed = JSON.parse(message.json);
      if (Number.isSafeInteger(parsed.handle)) {
        handle = parsed.handle;
        closeOp = 'closeDocument';
      }
    } catch {}
  } else if (meta.op === 'prepare') {
    try {
      const parsed = JSON.parse(message.json);
      if (Number.isSafeInteger(parsed.handle)) {
        handle = parsed.handle;
        closeOp = 'closePlan';
      }
    } catch {}
  } else if ((meta.op === 'write' || meta.op === 'convert') && meta.stream
    && Number.isSafeInteger(message.handle)) {
    handle = message.handle;
    closeOp = 'closeOutput';
  }
  if (handle !== null && closeOp) {
    sendFireAndForget({
      type: 'call',
      task: { op: closeOp, json: JSON.stringify({ handle }), buffers: [] },
    });
  }
}

function handleWorkerMessage(event) {
  const message = event.data;
  if (!message || typeof message !== 'object') return;
  const entry = pending.get(message.id);
  if (entry) {
    pending.delete(message.id);
    if (message.ok) entry.resolve(message);
    else entry.reject(errorFromPayload(message.error));
    return;
  }
  if (cancelled.has(message.id)) {
    const meta = cancelled.get(message.id);
    cancelled.delete(message.id);
    cleanupResultHandle(meta, message);
  }
}

function handleWorkerFailure() {
  const error = makeError('storage.unavailable', 'The browser worker failed');
  const failed = worker;
  generation += 1;
  worker = null;
  ready = false;
  initPromise = null;
  if (failed) {
    try {
      failed.terminate();
    } catch {}
  }
  for (const [id, entry] of pending) {
    pending.delete(id);
    entry.reject(error);
  }
  cancelled.clear();
}

async function engineCall(op, request, buffers = [], options = {}) {
  const { signal = null, stringifyOptions = null, meta = null } = options;
  const json = stringifyJsonLossless(request, stringifyOptions || {});
  const wireBuffers = [];
  const transfer = [];
  for (const buffer of buffers) {
    const packed = packBuffer(buffer);
    wireBuffers.push(packed.wire);
    if (packed.transfer) transfer.push(packed.transfer);
  }
  const response = await rawRequest(
    { type: 'call', task: { op, json, buffers: wireBuffers } },
    transfer,
    signal,
    meta || { op, stream: false },
  );
  const parsed = typeof response.json === 'string' ? parseJsonLossless(response.json) : null;
  return {
    meta: parsed,
    bytes: response.bytes !== undefined ? toUint8Array(response.bytes) : undefined,
    handle: response.handle,
    length: response.length,
  };
}

function splitParseOptions(options) {
  if (options === undefined || options === null) return { value: {}, signal: null };
  if (typeof options !== 'object' || Array.isArray(options)) {
    throw makeError('options.invalid', 'The parse options must be an object');
  }
  const { signal, ...rest } = options;
  return { value: rest, signal: signal || null };
}

function splitWriteOptions(options) {
  if (!options || typeof options !== 'object' || Array.isArray(options)) {
    throw makeError('options.invalid', 'Write options must be an object with a target format');
  }
  if (typeof options.format !== 'string' || options.format.length === 0) {
    throw makeError('options.invalid', 'Write options require a target format');
  }
  const { signal, ...rest } = options;
  return { value: rest, signal: signal || null };
}

function isFileList(value) {
  if (typeof FileList !== 'undefined' && value instanceof FileList) return true;
  return !!value && typeof value === 'object' && typeof value.length === 'number'
    && typeof value.item === 'function';
}

function normalizeFileEntry(entry, index) {
  if (isBlobLike(entry)) {
    const relative = typeof entry.webkitRelativePath === 'string' && entry.webkitRelativePath
      ? entry.webkitRelativePath
      : null;
    return {
      name: relative || entry.name || `file-${index}`,
      data: entry,
      webkitRelativePath: relative,
    };
  }
  if (entry && typeof entry === 'object') {
    const relative = typeof entry.webkitRelativePath === 'string' && entry.webkitRelativePath
      ? entry.webkitRelativePath
      : null;
    let data = entry.data;
    if (data === undefined && entry.file !== undefined) data = entry.file;
    if (data === undefined && isBlobLike(entry)) data = entry;
    if (isBlobLike(data) || data instanceof Uint8Array || data instanceof ArrayBuffer) {
      const name = relative || entry.name || (isBlobLike(data) ? data.name : null) || `file-${index}`;
      return { name, data, webkitRelativePath: relative };
    }
  }
  throw makeError('input.invalid', 'Unsupported input file');
}

function normalizeFiles(items) {
  const entries = items.map((item, index) => normalizeFileEntry(item, index));
  if (entries.length === 0) {
    throw makeError('input.invalid', 'The file collection is empty');
  }
  // A directory picker supplies paths prefixed by the selected directory name;
  // native directory inputs are relative to the selected root, so strip it.
  if (entries.length > 0 && entries.every((entry) => entry.webkitRelativePath
    && entry.webkitRelativePath.includes('/'))) {
    const parts = entries.map((entry) => entry.webkitRelativePath.split('/'));
    const top = parts[0][0];
    if (parts.every((segments) => segments.length >= 2 && segments[0] === top)) {
      for (let i = 0; i < entries.length; i += 1) {
        entries[i].name = parts[i].slice(1).join('/');
      }
    }
  }
  const buffers = [];
  const descriptors = [];
  for (const entry of entries) {
    if (!entry.name) throw makeError('input.invalid', 'A file name is required');
    descriptors.push({ name: entry.name, buffer_index: buffers.length });
    buffers.push(entry.data);
  }
  return { descriptor: { files: descriptors }, buffers };
}

function normalizeInput(input) {
  if (input === null || input === undefined) {
    throw makeError('input.invalid', 'An input is required');
  }
  if (isBlobLike(input)) {
    return {
      descriptor: { name: input.name || 'input', buffer_index: 0 },
      buffers: [input],
    };
  }
  if (input instanceof Uint8Array || input instanceof ArrayBuffer) {
    return { descriptor: { name: 'input', buffer_index: 0 }, buffers: [input] };
  }
  if (Array.isArray(input) || isFileList(input)) {
    return normalizeFiles(Array.from(input));
  }
  if (typeof input === 'object') {
    if (input.path !== undefined) {
      throw makeError('storage.unavailable', 'Local paths are unavailable in the browser');
    }
    if (input.files !== undefined) {
      if (!Array.isArray(input.files) && !isFileList(input.files)) {
        throw makeError('input.invalid', 'Invalid file collection');
      }
      return normalizeFiles(Array.from(input.files));
    }
    const data = input.data !== undefined ? input.data : input.bytes;
    if (data !== undefined) {
      if (!(isBlobLike(data) || data instanceof Uint8Array || data instanceof ArrayBuffer)) {
        throw makeError('input.invalid', 'Unsupported input data');
      }
      const name = typeof input.name === 'string' && input.name ? input.name : 'input';
      return { descriptor: { name, buffer_index: 0 }, buffers: [data] };
    }
    if (typeof input.name === 'string') {
      throw makeError('input.invalid', 'Input data is required');
    }
  }
  throw makeError('input.invalid', 'Unsupported input');
}

async function ensureInitialized() {
  if (closing) await closing;
  if (worker && ready) return;
  if (initPromise) return initPromise;
  await init();
}

function runSerialized(task, signal = null) {
  if (signal && signal.aborted) return Promise.reject(abortError());
  const myGeneration = generation;
  const execute = async () => {
    if (myGeneration !== generation) throw abortError();
    if (signal && signal.aborted) throw abortError();
    await ensureInitialized();
    if (myGeneration !== generation) throw abortError();
    if (signal && signal.aborted) throw abortError();
    return task();
  };
  const result = taskQueue.then(execute, execute);
  taskQueue = result.then(() => {}, () => {});
  return result;
}

/**
 * Initialize the module Worker and load the packaged Rust and SQLite wasm
 * from relative URLs. Safe to call more than once.
 */
export async function init() {
  if (closing) await closing;
  if (worker && ready) return;
  if (initPromise) return initPromise;
  const url = new URL('./web/worker.js', import.meta.url);
  const created = new Worker(url, { type: 'module', name: 'lcb-browser' });
  worker = created;
  ready = false;
  initPromise = (async () => {
    created.onmessage = handleWorkerMessage;
    created.onerror = () => {
      if (worker === created) handleWorkerFailure();
    };
    created.onmessageerror = () => {
      if (worker === created) handleWorkerFailure();
    };
    try {
      await rawRequest({ type: 'init' }, [], null, { op: 'init' });
      if (worker === created) ready = true;
    } catch (error) {
      // close() owns termination while it waits for the worker to dispose its files.
      if (!closing) {
        created.terminate();
        if (worker === created) worker = null;
      }
      throw error;
    } finally {
      initPromise = null;
    }
  })();
  return initPromise;
}

/** Cancel pending work, close handles, delete the OPFS task directory and stop the Worker. */
export async function close() {
  if (closing) return closing;
  const created = worker;
  const myGeneration = generation;
  generation += 1;
  const cancel = abortError();
  for (const [id, entry] of pending) {
    pending.delete(id);
    entry.reject(cancel);
  }
  cancelled.clear();
  if (!created) {
    worker = null;
    ready = false;
    initPromise = null;
    taskQueue = Promise.resolve();
    return;
  }
  closing = (async () => {
    const disposeId = nextRequestId++;
    const disposed = new Promise((resolve) => {
      pending.set(disposeId, {
        resolve: () => resolve(),
        reject: () => resolve(),
      });
    });
    try {
      created.postMessage({ type: 'dispose', id: disposeId });
    } catch {
      pending.delete(disposeId);
    }
    await Promise.race([
      disposed,
      new Promise((resolve) => setTimeout(resolve, 10000)),
    ]);
    pending.delete(disposeId);
    try {
      created.terminate();
    } catch {}
    if (worker === created) {
      worker = null;
      ready = false;
      initPromise = null;
    }
    if (myGeneration === generation - 1) {
      taskQueue = Promise.resolve();
    }
  })();
  try {
    await closing;
  } finally {
    closing = null;
  }
}

function outputConfig(output) {
  if (output === undefined || output === null) return { mode: 'bytes' };
  if (typeof output === 'string') {
    throw makeError('storage.unavailable', 'Local paths are unavailable in the browser');
  }
  if (typeof WritableStream !== 'undefined' && output instanceof WritableStream) {
    return { mode: 'stream', writable: output };
  }
  if (typeof output === 'object') {
    if (output.path !== undefined) {
      throw makeError('storage.unavailable', 'Local paths are unavailable in the browser');
    }
    const signal = output.signal || null;
    if (output.writable !== undefined) {
      if (typeof WritableStream === 'undefined' || !(output.writable instanceof WritableStream)) {
        throw makeError('options.invalid', 'A WritableStream is required');
      }
      return { mode: 'stream', writable: output.writable, signal };
    }
    if (output.stream === true) {
      throw makeError('options.invalid', 'A WritableStream is required');
    }
    return { mode: 'bytes', signal };
  }
  throw makeError('options.invalid', 'Invalid output');
}

async function finishStream(meta, response, writable, signal) {
  const handle = response.handle;
  if (!Number.isSafeInteger(handle)) {
    throw makeError('storage.unavailable', 'Output stream handle is missing');
  }
  const streamGeneration = generation;
  const checkCancelled = () => {
    if (streamGeneration !== generation || signal?.aborted) throw abortError();
  };
  const total = Number(response.length ?? meta.length ?? 0);
  let writer = null;
  try {
    checkCancelled();
    writer = writable.getWriter();
    let offset = 0;
    while (offset < total) {
      checkCancelled();
      const want = Math.min(1024 * 1024, total - offset);
      const chunk = await engineCall('readOutput', { handle, offset, length: want }, [], { signal });
      const bytes = chunk.bytes;
      if (!bytes || bytes.byteLength === 0) {
        throw makeError('storage.unavailable', 'Output stream ended early');
      }
      // A sink may transfer the chunk and detach its buffer before resolving.
      offset += bytes.byteLength;
      await writer.write(bytes);
    }
    checkCancelled();
    await writer.close();
  } catch (error) {
    if (writer) {
      try {
        await writer.abort(error);
      } catch {}
    }
    throw error;
  } finally {
    writer?.releaseLock();
    if (streamGeneration === generation) {
      try {
        await engineCall('closeOutput', { handle }, []);
      } catch {}
    }
  }
  return { counts: meta.counts || {}, diagnostics: meta.diagnostics || [] };
}

// WASM handle numbers start over when the worker is recreated. A handle from
// a previous worker must never operate on a new worker's document or plan.
class WorkerHandle {
  #generation = generation;

  constructor(handle) {
    this._handle = handle;
  }

  get _closed() {
    return this._handle === null || this.#generation !== generation;
  }
}

export class Document extends WorkerHandle {
  constructor(token, handle, format, diagnostics) {
    if (token !== DOCUMENT_TOKEN) throw new TypeError('Documents are returned by parse()');
    super(handle);
    this._format = format;
    this._diagnostics = diagnostics;
  }

  get format() {
    if (this._closed) throw handleClosed();
    return this._format;
  }

  get diagnostics() {
    if (this._closed) throw handleClosed();
    return this._diagnostics;
  }

  async list(kind, offset = 0, limit = 100) {
    if (this._closed) throw handleClosed();
    if (typeof kind !== 'string') throw makeError('input.invalid', 'A kind is required');
    return runSerialized(async () => {
      if (this._closed) throw handleClosed();
      const response = await engineCall('list', {
        handle: this._handle,
        kind,
        offset,
        limit,
      });
      return response.meta || [];
    });
  }

  async get(kind, id) {
    if (this._closed) throw handleClosed();
    if (typeof kind !== 'string' || typeof id !== 'string') {
      throw makeError('input.invalid', 'A kind and id are required');
    }
    return runSerialized(async () => {
      if (this._closed) throw handleClosed();
      const response = await engineCall('get', { handle: this._handle, kind, id });
      return response.meta;
    });
  }

  async readAsset(id, offset = 0, length, options = {}) {
    if (this._closed) throw handleClosed();
    if (typeof id !== 'string') throw makeError('input.invalid', 'An asset id is required');
    const signal = options && options.signal ? options.signal : null;
    return runSerialized(async () => {
      if (this._closed) throw handleClosed();
      let resolvedLength = length;
      if (resolvedLength === undefined || resolvedLength === null) {
        const asset = await engineCall('get', {
          handle: this._handle,
          kind: 'asset',
          id,
        }, [], { signal });
        let size = asset.meta && asset.meta.data ? asset.meta.data.size : undefined;
        if (typeof size === 'string' && /^(?:0|[1-9][0-9]*)$/.test(size)) size = Number(size);
        if (typeof size !== 'number' || !Number.isFinite(size)) {
          throw makeError('input.invalid', 'Asset size is missing');
        }
        const numericOffset = typeof offset === 'string' ? Number(offset) : offset;
        resolvedLength = Math.max(0, Math.floor(size - (Number.isFinite(numericOffset) ? numericOffset : 0)));
      }
      const response = await engineCall('readAsset', {
        handle: this._handle,
        id,
        offset,
        length: resolvedLength,
      }, [], { signal });
      return response.bytes || new Uint8Array(0);
    }, signal);
  }

  async apply(edits, options = {}) {
    if (this._closed) throw handleClosed();
    if (!Array.isArray(edits)) throw makeError('edit.invalid', 'Edits must be an array');
    const signal = options && options.signal ? options.signal : null;
    return runSerialized(async () => {
      if (this._closed) throw handleClosed();
      const allowers = new Map();
      const normalizedEdits = [];
      const buffers = [];
      for (let index = 0; index < edits.length; index += 1) {
        const edit = edits[index];
        if (!edit || typeof edit !== 'object') {
          throw makeError('edit.invalid', 'Invalid edit request');
        }
        if (edit.op === 'put') {
          const entity = edit.entity;
          if (entity && typeof entity === 'object'
            && typeof entity.kind === 'string' && typeof entity.id === 'string') {
            let existing = null;
            try {
              const response = await engineCall('get', {
                handle: this._handle,
                kind: entity.kind,
                id: entity.id,
              }, [], { signal });
              existing = response.meta ? response.meta.data : null;
            } catch (error) {
              if (!(error && error.code === 'entity.not_found')) throw error;
            }
            allowers.set(index, makeNumberAllower(existing));
          }
          normalizedEdits.push(edit);
        } else if (edit.op === 'remove') {
          normalizedEdits.push(edit);
        } else if (edit.op === 'replace_asset') {
          const bytes = edit.bytes;
          if (!(bytes instanceof Uint8Array) && !(bytes instanceof ArrayBuffer)) {
            throw makeError('edit.invalid', 'replace_asset requires bytes');
          }
          const bufferIndex = buffers.length;
          buffers.push(bytes);
          normalizedEdits.push({
            op: 'replace_asset',
            id: edit.id,
            buffer_index: bufferIndex,
          });
        } else {
          normalizedEdits.push(edit);
        }
      }
      const request = { handle: this._handle, edits: normalizedEdits };
      await engineCall('apply', request, buffers, {
        signal,
        stringifyOptions: {
          allows(path, text) {
            if (path.length >= 5 && path[0] === 'edits' && path[2] === 'entity' && path[3] === 'data') {
              const editIndex = path[1];
              const allow = allowers.get(editIndex);
              if (allow) return allow(path.slice(4), text);
            }
            return false;
          },
        },
      });
    }, signal);
  }

  async close() {
    if (this._closed) throw handleClosed();
    return runSerialized(async () => {
      if (this._closed) throw handleClosed();
      await engineCall('closeDocument', { handle: this._handle });
      this._handle = null;
    });
  }
}

export class Plan extends WorkerHandle {
  constructor(token, handle, format, counts, diagnostics) {
    if (token !== PLAN_TOKEN) throw new TypeError('Plans are returned by prepare()');
    super(handle);
    this._format = format;
    this._counts = counts;
    this._diagnostics = diagnostics;
  }

  get format() {
    if (this._closed) throw handleClosed();
    return this._format;
  }

  get counts() {
    if (this._closed) throw handleClosed();
    return this._counts;
  }

  get diagnostics() {
    if (this._closed) throw handleClosed();
    return this._diagnostics;
  }

  async close() {
    if (this._closed) throw handleClosed();
    return runSerialized(async () => {
      if (this._closed) throw handleClosed();
      await engineCall('closePlan', { handle: this._handle });
      this._handle = null;
    });
  }
}

function requireDocument(document) {
  if (!(document instanceof Document)) throw makeError('input.invalid', 'A Document is required');
  if (document._closed) throw handleClosed();
  return document;
}

function requirePlan(plan) {
  if (!(plan instanceof Plan)) throw makeError('input.invalid', 'A Plan is required');
  if (plan._closed) throw handleClosed();
  return plan;
}

export async function formats() {
  return runSerialized(async () => {
    const response = await engineCall('formats', {});
    return response.meta || [];
  });
}

export async function detect(input, options = {}) {
  const { signal } = splitParseOptions(options);
  const normalized = normalizeInput(input);
  return runSerialized(async () => {
    const response = await engineCall(
      'detect',
      { input: normalized.descriptor },
      normalized.buffers,
      { signal },
    );
    return response.meta || [];
  }, signal);
}

export async function parse(input, options = {}) {
  const { value: parseOptions, signal } = splitParseOptions(options);
  const normalized = normalizeInput(input);
  return runSerialized(async () => {
    const response = await engineCall(
      'parse',
      { input: normalized.descriptor, options: parseOptions },
      normalized.buffers,
      { signal, meta: { op: 'parse', stream: false } },
    );
    const meta = response.meta || {};
    return new Document(
      DOCUMENT_TOKEN,
      meta.handle,
      meta.format,
      Array.isArray(meta.diagnostics) ? meta.diagnostics : [],
    );
  }, signal);
}

export async function prepare(document, options, base = undefined) {
  const doc = requireDocument(document);
  const { value: writeOptions, signal } = splitWriteOptions(options);
  let baseHandle = null;
  if (base !== undefined && base !== null) {
    baseHandle = requireDocument(base)._handle;
  }
  return runSerialized(async () => {
    if (doc._closed) throw handleClosed();
    const response = await engineCall(
      'prepare',
      {
        handle: doc._handle,
        base: baseHandle,
        options: writeOptions,
      },
      [],
      { signal, meta: { op: 'prepare', stream: false } },
    );
    const meta = response.meta || {};
    return new Plan(
      PLAN_TOKEN,
      meta.handle,
      meta.format,
      meta.counts || {},
      Array.isArray(meta.diagnostics) ? meta.diagnostics : [],
    );
  }, signal);
}

export async function write(plan, output = undefined) {
  const p = requirePlan(plan);
  const config = outputConfig(output);
  return runSerialized(async () => {
    if (p._closed) throw handleClosed();
    const stream = config.mode === 'stream';
    const response = await engineCall(
      'write',
      { handle: p._handle, stream },
      [],
      { signal: config.signal, meta: { op: 'write', stream } },
    );
    const meta = response.meta || {};
    if (!stream) {
      return {
        bytes: response.bytes || new Uint8Array(0),
        counts: meta.counts || {},
        diagnostics: Array.isArray(meta.diagnostics) ? meta.diagnostics : [],
      };
    }
    return finishStream(meta, response, config.writable, config.signal);
  }, config.signal);
}

export async function convert(input, parseOptions, options, output = undefined, base = undefined) {
  const parseSplit = splitParseOptions(parseOptions);
  const writeSplit = splitWriteOptions(options);
  const config = outputConfig(output);
  const signal = config.signal || writeSplit.signal || parseSplit.signal || null;
  const normalized = normalizeInput(input);
  let baseHandle = null;
  if (base !== undefined && base !== null) {
    baseHandle = requireDocument(base)._handle;
  }
  return runSerialized(async () => {
    const stream = config.mode === 'stream';
    const response = await engineCall(
      'convert',
      {
        input: normalized.descriptor,
        parse_options: parseSplit.value,
        options: writeSplit.value,
        stream,
        base: baseHandle,
      },
      normalized.buffers,
      { signal, meta: { op: 'convert', stream } },
    );
    const meta = response.meta || {};
    if (!stream) {
      return {
        bytes: response.bytes || new Uint8Array(0),
        counts: meta.counts || {},
        diagnostics: Array.isArray(meta.diagnostics) ? meta.diagnostics : [],
      };
    }
    return finishStream(meta, response, config.writable, signal);
  }, signal);
}
