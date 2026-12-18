// Type declarations for @deepslateqaq/lcb.
//
// JSON precision rule
// -------------------
// Application data may contain signed 64-bit integers. JavaScript numbers
// cannot represent every integer above 2^53 exactly, and BigInt is never used
// for document data. Across this API, a JSON integer whose absolute value
// exceeds 2^53 is therefore represented as a plain decimal string:
//
//   * Entity.data, diagnostics and metadata returned from native code keep
//     such integers as decimal strings (for example "9007199254740993").
//     Never call JSON.parse directly on transport payloads if you need exact
//     values; use parseJsonLossless from ./lib/precision.js.
//   * When applying a put edit, a decimal string is restored to an integer
//     token only where the same path in the existing entity payload held a
//     number, or where the leaf field is a documented numeric field
//     (timestamps, sizes, positions, token usage and latency counters).
//     Everywhere else decimal strings remain strings.
//
// Use parseJsonLossless, stringifyJsonLossless and makeNumberAllower for any
// custom JSON that crosses this boundary. All document and plan business
// methods return Promises; format/diagnostics/counts are synchronous getters.
// Errors reject with an Error carrying `code`, `message` and `diagnostics`.

export {
  INTEGER_SAFE_LIMIT,
  DOCUMENTED_NUMERIC_FIELDS,
  isDecimalInteger,
  isUnsafeDecimalInteger,
  parseJsonLossless,
  stringifyJsonLossless,
  makeNumberAllower,
} from './lib/precision.js';
export type { StringifyJsonLosslessOptions } from './lib/precision.js';

export type JsonPrimitive = string | number | boolean | null;
export type JsonValue = JsonPrimitive | JsonValue[] | { [key: string]: JsonValue };

export type Severity = 'info' | 'loss' | 'error';

export interface Diagnostic {
  code: string;
  category: string;
  count: number;
  detail: string;
  severity: Severity;
  path: string | null;
}

export interface Capabilities {
  read: boolean;
  write: boolean;
  versions: string[];
  containers: string[];
  entities: string[];
  encryption: string[];
  legacy: boolean;
}

export interface Format {
  id: string;
  capabilities: Capabilities;
}

export interface Detection {
  id: string;
  matched: boolean;
  evidence: string[];
  container: string;
  format_version: number | null;
  schema_version: number | null;
  requires_password: boolean;
  shared: boolean;
}

/** Binary input; `Buffer` is accepted because it is a `Uint8Array`. Views with byteOffset/byteLength are honored. */
export type Bytes = Uint8Array;

/** A filesystem path: a string or raw POSIX path bytes. A bare Uint8Array is always content, never a path. */
export type PathLike = string | Uint8Array;

export interface NamedInput {
  name: string;
  data: Bytes;
}

export type Input = string | Bytes | { path: PathLike } | NamedInput | { files: NamedInput[] };

export interface ParseOptions {
  format?: string | null;
  password?: string | null;
  /** Additional input paths that write() must not replace, even through aliases. */
  protectedPaths?: (string | Uint8Array)[];
}

export interface WriteOptions {
  format: string;
  legacy?: boolean;
  strict?: boolean;
  exclude_credentials?: boolean;
  allow_plaintext?: boolean;
  password?: string | null;
  encryption?: string | null;
}

/** Omitted output returns bytes; a path publishes atomically unless force is true. */
export type OutputOptions = { path: PathLike; force?: boolean } | string;

export interface DocumentSummary {
  format: string;
  encrypted: boolean;
  counts: Record<string, number>;
  assets: {
    count: number;
    missing: number;
    /** Total stored asset bytes; a decimal string when above 2^53. */
    bytes: number | string;
  };
}

export interface WriteResult {
  bytes?: Uint8Array;
  path?: string;
  counts: Record<string, number>;
  diagnostics: Diagnostic[];
}

export interface Entity {
  kind: string;
  id: string;
  /** Keys use snake_case; integers above 2^53 are decimal strings. */
  data: Record<string, JsonValue>;
}

export type Edit =
  | { op: 'put'; entity: Entity }
  | { op: 'remove'; kind: string; id: string }
  | { op: 'replace_asset'; id: string; bytes: Uint8Array };

/** An Error instance with LibChatBackups details. Closed handles report code `handle.closed`. */
export interface LcbError extends Error {
  code: string;
  diagnostics: Diagnostic[];
  cause?: unknown;
}

export class Document {
  /** Source format ID. Throws after close(). */
  readonly format: string;
  /** Source diagnostics. Throws after close(). */
  readonly diagnostics: Diagnostic[];
  /** Aggregate counts and stored/missing asset sizes without reading asset bytes. */
  summary(): Promise<DocumentSummary>;
  /** Values are copies; out-of-range pages are empty and offset 0 is the first record of the kind. */
  list(kind: string, offset?: number, limit?: number): Promise<Entity[]>;
  get(kind: string, id: string): Promise<Entity>;
  /** Reads a byte range of an asset; omitted length reads to the end. Returns a Uint8Array. */
  readAsset(id: string, offset?: number, length?: number): Promise<Uint8Array>;
  /** Applies a batch atomically; invalid edits roll back and reject with `edit.invalid`. */
  apply(edits: Edit[]): Promise<void>;
  close(): Promise<void>;
}

export class Plan {
  readonly format: string;
  readonly counts: Record<string, number>;
  readonly diagnostics: Diagnostic[];
  close(): Promise<void>;
}

export function formats(): Promise<Format[]>;
export function detect(input: Input): Promise<Detection[]>;
export function parse(input: Input, options?: ParseOptions): Promise<Document>;
export function prepare(document: Document, options: WriteOptions, base?: Document): Promise<Plan>;
export function write(plan: Plan, output?: OutputOptions): Promise<WriteResult>;
export function convert(
  input: Input,
  parseOptions: ParseOptions | undefined,
  options: WriteOptions,
  output?: OutputOptions,
  base?: Document,
): Promise<WriteResult>;
