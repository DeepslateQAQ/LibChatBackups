// @deepslateqaq/lcb Node entry: loads the platform native module and exposes
// lowerCamelCase, Promise-returning operations and handle classes.
//
// Entity payloads cross the native boundary as JSON text and are decoded with
// the shared lossless codec in lib/precision.js, which keeps 64-bit integers
// above 2^53 as decimal strings instead of rounding them through a Number.

import { loadNative } from './lib/native.js';
import {
  makeNumberAllower,
  parseJsonLossless,
  stringifyJsonLossless,
} from './lib/precision.js';

export {
  INTEGER_SAFE_LIMIT,
  DOCUMENTED_NUMERIC_FIELDS,
  isDecimalInteger,
  isUnsafeDecimalInteger,
  parseJsonLossless,
  stringifyJsonLossless,
  makeNumberAllower,
} from './lib/precision.js';

const native = loadNative();

function makeError(code, message, diagnostics = []) {
  const error = new Error(message);
  error.code = code;
  error.diagnostics = diagnostics;
  return error;
}

function normalizeError(error) {
  if (error && typeof error.message === 'string') {
    try {
      const payload = JSON.parse(error.message);
      if (
        payload &&
        typeof payload === 'object' &&
        typeof payload.code === 'string' &&
        typeof payload.message === 'string'
      ) {
        const wrapped = new Error(payload.message);
        wrapped.code = payload.code;
        wrapped.diagnostics = Array.isArray(payload.diagnostics) ? payload.diagnostics : [];
        wrapped.cause = error;
        return wrapped;
      }
    } catch {
      // Fall through to the generic wrapper below.
    }
  }
  const message = error && error.message ? error.message : String(error);
  const wrapped = new Error(message);
  wrapped.code = error && typeof error.code === 'string' ? error.code : 'internal.error';
  wrapped.diagnostics = [];
  wrapped.cause = error;
  return wrapped;
}

async function call(fn) {
  try {
    return await fn();
  } catch (error) {
    throw normalizeError(error);
  }
}

function closedError() {
  return makeError('handle.closed', 'The handle has been closed');
}

function snapshotProperty(fn) {
  let value;
  try {
    value = fn();
  } catch (error) {
    throw normalizeError(error);
  }
  // Some napi getter errors are surfaced as an Error value instead of a throw.
  if (value instanceof Error) throw normalizeError(value);
  return value;
}

function isBytes(value) {
  return value instanceof Uint8Array;
}

function asUint8Array(value) {
  if (value instanceof Uint8Array) return value;
  if (value && value.buffer instanceof ArrayBuffer) {
    return new Uint8Array(value.buffer, value.byteOffset ?? 0, value.byteLength ?? value.length);
  }
  return new Uint8Array(value);
}

function encodeFiles(files) {
  const buffers = [];
  const wire = [];
  for (const file of files) {
    if (!file || typeof file !== 'object') {
      throw makeError('input.invalid', 'Each file input needs a name and data');
    }
    const data = file.data ?? file.bytes;
    if (typeof file.name !== 'string' || !isBytes(data)) {
      throw makeError('input.invalid', 'Each file input needs a name and a Uint8Array');
    }
    wire.push({ name: file.name, buffer_index: buffers.length });
    buffers.push(data);
  }
  if (wire.length === 0) {
    throw makeError('input.invalid', 'The file collection is empty');
  }
  return { json: JSON.stringify({ files: wire }), buffers };
}

function encodePath(path, code, message) {
  if (typeof path === 'string') return path;
  if (isBytes(path)) return Array.from(path);
  throw makeError(code, message);
}

function encodeInput(input) {
  if (typeof input === 'string') {
    return { json: JSON.stringify({ path: input }), buffers: [] };
  }
  if (isBytes(input)) {
    return { json: JSON.stringify({ name: 'input', buffer_index: 0 }), buffers: [input] };
  }
  if (input && typeof input === 'object') {
    if (Array.isArray(input)) return encodeFiles(input);
    if (input.path !== undefined) {
      return {
        json: JSON.stringify({
          path: encodePath(
            input.path,
            'input.invalid',
            'The input path must be a string or Uint8Array',
          ),
        }),
        buffers: [],
      };
    }
    if (Array.isArray(input.files)) return encodeFiles(input.files);
    const data = input.data ?? input.bytes;
    if (isBytes(data)) {
      const name = typeof input.name === 'string' ? input.name : 'input';
      return { json: JSON.stringify({ name, buffer_index: 0 }), buffers: [data] };
    }
  }
  throw makeError(
    'input.invalid',
    'Unsupported input; use a path string, Uint8Array, { name, data } or { files: [{ name, data }] }',
  );
}

function encodeParseOptions(options) {
  if (options === undefined || options === null) return '{}';
  if (typeof options !== 'object' || Array.isArray(options)) {
    throw makeError('options.invalid', 'The parse options must be an object');
  }
  const wire = {};
  for (const key of Object.keys(options)) {
    const value = options[key];
    if (key === 'protectedPaths') {
      if (value === undefined) continue;
      if (!Array.isArray(value)) {
        throw makeError('options.invalid', 'protectedPaths must be an array of paths');
      }
      wire.protectedPaths = value.map((path) =>
        encodePath(
          path,
          'options.invalid',
          'Each protected path must be a string or Uint8Array',
        ),
      );
    } else {
      wire[key] = value;
    }
  }
  return JSON.stringify(wire);
}

function encodeWriteOptions(options) {
  if (!options || typeof options !== 'object' || Array.isArray(options)) {
    throw makeError('options.invalid', 'Write options must be an object with a target format');
  }
  if (typeof options.format !== 'string' || options.format.length === 0) {
    throw makeError('options.invalid', 'Write options require a target format');
  }
  return JSON.stringify(options);
}

function encodeOutput(output) {
  if (output === undefined || output === null) return null;
  if (typeof output === 'string') return JSON.stringify({ path: output, force: false });
  if (output && typeof output === 'object' && !Array.isArray(output) && output.path !== undefined) {
    if (output.force !== undefined && typeof output.force !== 'boolean') {
      throw makeError('options.invalid', 'The force flag must be a boolean');
    }
    const path = encodePath(
      output.path,
      'options.invalid',
      'The output path must be a string or Uint8Array',
    );
    return JSON.stringify({ path, force: output.force });
  }
  throw makeError('options.invalid', 'Output must be omitted, a path string or { path, force }');
}

function invalidEdit(message) {
  return makeError('edit.invalid', message);
}

export class Document {
  /** @private */
  constructor(handle) {
    this._handle = handle;
    const format = snapshotProperty(() => handle.format);
    const diagnosticsText = snapshotProperty(() => handle.diagnosticsJson);
    this._format = format;
    this._diagnostics = parseJsonLossless(diagnosticsText);
    this._closed = false;
  }

  _ensureOpen() {
    if (this._closed) throw closedError();
  }

  get format() {
    this._ensureOpen();
    return this._format;
  }

  get diagnostics() {
    this._ensureOpen();
    return this._diagnostics;
  }

  async list(kind, offset = 0, limit = 100) {
    const text = await call(() => this._handle.list(kind, offset, limit));
    return parseJsonLossless(text);
  }

  async get(kind, id) {
    const text = await call(() => this._handle.get(kind, id));
    return parseJsonLossless(text);
  }

  async summary() {
    this._ensureOpen();
    const text = await call(() => this._handle.summary());
    return parseJsonLossless(text);
  }

  async readAsset(id, offset = 0, length) {
    const count = length === undefined ? Number.MAX_SAFE_INTEGER : length;
    const bytes = await call(() => this._handle.readAsset(id, offset, count));
    return asUint8Array(bytes);
  }

  async apply(edits) {
    if (!Array.isArray(edits)) {
      throw invalidEdit('The edit batch must be an array');
    }
    const buffers = [];
    const pieces = [];
    for (const edit of edits) {
      if (!edit || typeof edit !== 'object') throw invalidEdit('Each edit must be an object');
      if (edit.op === 'put') {
        const entity = edit.entity;
        if (
          !entity ||
          typeof entity !== 'object' ||
          typeof entity.kind !== 'string' ||
          typeof entity.id !== 'string' ||
          !entity.data ||
          typeof entity.data !== 'object' ||
          Array.isArray(entity.data)
        ) {
          throw invalidEdit('A put edit requires an entity with kind, id and object data');
        }
        const found = await call(() => this._handle.findJson(entity.kind, entity.id));
        // Only the old JSON types matter here. Lossless decoding would turn
        // large numeric tokens into strings and hide their original type.
        const existing = found === 'null' ? null : JSON.parse(found).data;
        const allows = makeNumberAllower(existing);
        const dataText = stringifyJsonLossless(entity.data, { allows });
        pieces.push(
          `{"op":"put","entity":{"kind":${JSON.stringify(entity.kind)},"id":${JSON.stringify(entity.id)},"data":${dataText}}}`,
        );
      } else if (edit.op === 'remove') {
        if (typeof edit.kind !== 'string' || typeof edit.id !== 'string') {
          throw invalidEdit('A remove edit requires kind and id');
        }
        pieces.push(
          `{"op":"remove","kind":${JSON.stringify(edit.kind)},"id":${JSON.stringify(edit.id)}}`,
        );
      } else if (edit.op === 'replace_asset') {
        if (typeof edit.id !== 'string' || !isBytes(edit.bytes)) {
          throw invalidEdit('A replace_asset edit requires an id and a Uint8Array');
        }
        pieces.push(
          `{"op":"replace_asset","id":${JSON.stringify(edit.id)},"buffer_index":${buffers.length}}`,
        );
        buffers.push(edit.bytes);
      } else {
        throw invalidEdit('Unknown edit operation');
      }
    }
    const text = `[${pieces.join(',')}]`;
    await call(() => this._handle.apply(text, buffers));
  }

  async close() {
    this._ensureOpen();
    await call(() => this._handle.close());
    this._closed = true;
  }
}

export class Plan {
  /** @private */
  constructor(handle) {
    this._handle = handle;
    const format = snapshotProperty(() => handle.format);
    const countsText = snapshotProperty(() => handle.countsJson);
    const diagnosticsText = snapshotProperty(() => handle.diagnosticsJson);
    this._format = format;
    this._counts = parseJsonLossless(countsText);
    this._diagnostics = parseJsonLossless(diagnosticsText);
    this._closed = false;
  }

  _ensureOpen() {
    if (this._closed) throw closedError();
  }

  get format() {
    this._ensureOpen();
    return this._format;
  }

  get counts() {
    this._ensureOpen();
    return this._counts;
  }

  get diagnostics() {
    this._ensureOpen();
    return this._diagnostics;
  }

  async close() {
    this._ensureOpen();
    await call(() => this._handle.close());
    this._closed = true;
  }
}

function requireDocument(value, label) {
  if (!(value instanceof Document)) {
    throw makeError('input.invalid', `${label} must be a Document handle`);
  }
  return value;
}

function requirePlan(value) {
  if (!(value instanceof Plan)) {
    throw makeError('input.invalid', 'plan must be a Plan handle');
  }
  return value;
}

function writeResult(outcome) {
  const info = parseJsonLossless(outcome.infoJson);
  const result = {
    counts: info.counts ?? {},
    diagnostics: info.diagnostics ?? [],
  };
  if (outcome.bytes !== undefined && outcome.bytes !== null) {
    result.bytes = asUint8Array(outcome.bytes);
  }
  if (typeof info.path === 'string') result.path = info.path;
  return result;
}

export async function formats() {
  const text = await call(() => native.formats());
  return parseJsonLossless(text);
}

export async function detect(input) {
  const wire = encodeInput(input);
  const text = await call(() => native.detect(wire.json, wire.buffers));
  return parseJsonLossless(text);
}

export async function parse(input, options) {
  const wire = encodeInput(input);
  const parseOptions = encodeParseOptions(options);
  const handle = await call(() => native.parse(wire.json, wire.buffers, parseOptions));
  return new Document(handle);
}

export async function prepare(document, options, base = undefined) {
  const doc = requireDocument(document, 'document');
  const baseDoc = base === undefined || base === null ? null : requireDocument(base, 'base');
  const writeOptions = encodeWriteOptions(options);
  const handle = await call(() =>
    native.prepare(doc._handle, baseDoc ? baseDoc._handle : null, writeOptions),
  );
  return new Plan(handle);
}

export async function write(plan, output) {
  const handle = requirePlan(plan);
  const outputText = encodeOutput(output);
  const outcome = await call(() => native.write(handle._handle, outputText));
  return writeResult(outcome);
}

export async function convert(input, parseOptions, options, output, base = undefined) {
  const wire = encodeInput(input);
  const parseText = encodeParseOptions(parseOptions);
  const writeText = encodeWriteOptions(options);
  const outputText = encodeOutput(output);
  const baseDoc = base === undefined || base === null ? null : requireDocument(base, 'base');
  const outcome = await call(() =>
    native.convert(
      wire.json,
      wire.buffers,
      parseText,
      writeText,
      outputText,
      baseDoc ? baseDoc._handle : null,
    ),
  );
  return writeResult(outcome);
}
