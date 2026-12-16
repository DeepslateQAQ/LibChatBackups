// Declarations for the `@deepslateqaq/lcb/browser` entry.
//
// The shared API, types and JSON precision rule (including the decimal-string
// representation of 64-bit integers above 2^53) are declared in ./index.d.ts;
// this file adds the browser-only initialization, cleanup and output forms.
//
// Initialize once with `await init()`; every operation then runs in a module
// Worker over packaged WASM. Paths are unavailable in the browser: output is
// either returned bytes or streamed to a WritableStream. Local files are
// accepted as File objects or a file collection with webkitRelativePath.

export * from './index.js';

import type {
  Detection,
  Diagnostic,
  Document,
  Input,
  ParseOptions,
  Plan,
  WriteOptions,
} from './index.js';

/** Browser inputs use in-memory data and local File objects, never filesystem paths. */
export type BrowserInput =
  | Exclude<Input, string | { path: string }>
  | ArrayBuffer
  | File
  | File[]
  | FileList
  | { files: File[] | FileList };

export type BrowserParseOptions = ParseOptions & { signal?: AbortSignal };
export type BrowserWriteOptions = WriteOptions & { signal?: AbortSignal };

/**
 * Browser output: omitted returns bytes; a WritableStream (or an object with a
 * writable) streams a fully validated archive. Paths are rejected.
 */
export type BrowserOutput =
  | undefined
  | null
  | WritableStream<Uint8Array>
  | { writable: WritableStream<Uint8Array>; signal?: AbortSignal }
  | { signal?: AbortSignal };

export interface BrowserWriteResult {
  /** Present when bytes were returned instead of streamed. */
  bytes?: Uint8Array;
  counts: Record<string, number>;
  diagnostics: Diagnostic[];
}

/** Load the packaged Rust WASM and SQLite WASM from relative URLs; idempotent. */
export function init(): Promise<void>;

/** Cancel pending work, close handles, delete the task directory and stop the Worker. */
export function close(): Promise<void>;

export function detect(input: BrowserInput, options?: { signal?: AbortSignal }): Promise<Detection[]>;

export function parse(input: BrowserInput, options?: BrowserParseOptions): Promise<Document>;

export function prepare(
  document: Document,
  options: BrowserWriteOptions,
  base?: Document,
): Promise<Plan>;

export function write(plan: Plan, output?: BrowserOutput): Promise<BrowserWriteResult>;

export function convert(
  input: BrowserInput,
  parseOptions: BrowserParseOptions | undefined,
  options: BrowserWriteOptions,
  output?: BrowserOutput,
  base?: Document,
): Promise<BrowserWriteResult>;
