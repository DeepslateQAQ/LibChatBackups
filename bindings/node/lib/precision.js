// Lossless JSON codec shared by the Node and browser entries of
// @deepslateqaq/lcb.
//
// Application data may contain signed 64-bit integers. JavaScript numbers
// cannot represent every integer above 2^53 exactly, and BigInt is never used
// for document data, so 64-bit integers crossing the boundary travel as plain
// decimal strings:
//
//   * decoding JSON text turns an integer literal whose absolute value
//     exceeds 2^53 into a plain decimal string (never a rounded Number),
//   * encoding restores such a decimal string to a JSON integer token only
//     where the caller allows it: the same path in the existing entity held a
//     number, or the leaf field is a documented numeric field.
//
// JSON.parse is used only to decode individual string literals, never numbers.

/** Integers whose absolute value exceeds this are carried as decimal strings. */
export const INTEGER_SAFE_LIMIT = 9007199254740992; // 2^53

const DECIMAL_INTEGER = /^-?(?:0|[1-9][0-9]*)$/;
const LIMIT_DIGITS = '9007199254740992';

/**
 * Documented numeric fields from the shared entity model: timestamps, sizes,
 * positions, token usage and latency counters. A decimal string in one of
 * these fields is restored to an integer token on input.
 */
export const DOCUMENTED_NUMERIC_FIELDS = new Set([
  'created_ms', 'updated_ms', 'finished_ms', 'started_ms', 'last_used_ms', 'completed_ms',
  'created_us', 'updated_us', 'finished_us', 'started_us', 'last_used_us', 'completed_us',
  'created_raw', 'updated_raw', 'finished_raw', 'started_raw', 'completed_raw',
  'position', 'generation_time_ms', 'step_count', 'version', 'duration_ms',
  'last_summarized_count', 'truncate_slot', 'last_memory_extracted_order',
  'shell_compatibility_mode', 'size', 'mtime',
  'prompt', 'completion', 'cached', 'total',
  'prompt_tokens', 'completion_tokens', 'input_tokens', 'output_tokens',
  'total_tokens', 'cached_tokens', 'reasoning_tokens', 'token_count',
]);

export function isDecimalInteger(text) {
  return typeof text === 'string' && DECIMAL_INTEGER.test(text);
}

/** True when `text` is a decimal integer literal whose magnitude exceeds 2^53. */
export function isUnsafeDecimalInteger(text) {
  if (!isDecimalInteger(text)) return false;
  const digits = text[0] === '-' ? text.slice(1) : text;
  if (digits.length !== LIMIT_DIGITS.length) return digits.length > LIMIT_DIGITS.length;
  return digits > LIMIT_DIGITS;
}

/**
 * Parse JSON text without rounding integers. Every integer literal whose
 * absolute value exceeds 2^53 becomes a plain decimal string. All other
 * values follow JSON.parse semantics.
 */
export function parseJsonLossless(text) {
  if (typeof text !== 'string') {
    throw new TypeError('parseJsonLossless expects a string');
  }
  const length = text.length;
  let index = 0;

  const fail = (message) => {
    throw new SyntaxError(`${message} at position ${index}`);
  };

  const skipWhitespace = () => {
    while (index < length) {
      const code = text.charCodeAt(index);
      if (code === 0x20 || code === 0x09 || code === 0x0a || code === 0x0d) index += 1;
      else break;
    }
  };

  const parseString = () => {
    const start = index;
    index += 1; // opening quote
    while (index < length) {
      const code = text.charCodeAt(index);
      if (code === 0x22) {
        index += 1;
        return JSON.parse(text.slice(start, index));
      }
      if (code === 0x5c) {
        index += 2;
        continue;
      }
      if (code < 0x20) fail('Unescaped control character in string');
      index += 1;
    }
    fail('Unterminated string');
  };

  const parseNumber = () => {
    const match = /^-?(?:0|[1-9][0-9]*)(?:\.[0-9]+)?(?:[eE][+-]?[0-9]+)?/.exec(
      text.slice(index),
    );
    if (!match) fail('Invalid number');
    const token = match[0];
    index += token.length;
    const isInteger = token.indexOf('.') === -1 && token.indexOf('e') === -1 && token.indexOf('E') === -1;
    if (isInteger && isUnsafeDecimalInteger(token)) return token;
    return Number(token);
  };

  const parseValue = () => {
    skipWhitespace();
    if (index >= length) fail('Unexpected end of input');
    const code = text.charCodeAt(index);
    if (code === 0x7b) {
      index += 1;
      const object = {};
      skipWhitespace();
      if (text.charCodeAt(index) === 0x7d) {
        index += 1;
        return object;
      }
      for (;;) {
        skipWhitespace();
        if (text.charCodeAt(index) !== 0x22) fail('Expected an object key');
        const key = parseString();
        skipWhitespace();
        if (text.charCodeAt(index) !== 0x3a) fail('Expected a colon');
        index += 1;
        const value = parseValue();
        if (key === '__proto__') {
          // Like JSON.parse, create a data property without invoking the prototype setter.
          Object.defineProperty(object, key, { value, enumerable: true, writable: true, configurable: true });
        } else {
          object[key] = value;
        }
        skipWhitespace();
        const next = text.charCodeAt(index);
        if (next === 0x2c) {
          index += 1;
          continue;
        }
        if (next === 0x7d) {
          index += 1;
          return object;
        }
        fail('Expected a comma or closing brace');
      }
    }
    if (code === 0x5b) {
      index += 1;
      const array = [];
      skipWhitespace();
      if (text.charCodeAt(index) === 0x5d) {
        index += 1;
        return array;
      }
      for (;;) {
        array.push(parseValue());
        skipWhitespace();
        const next = text.charCodeAt(index);
        if (next === 0x2c) {
          index += 1;
          continue;
        }
        if (next === 0x5d) {
          index += 1;
          return array;
        }
        fail('Expected a comma or closing bracket');
      }
    }
    if (code === 0x22) return parseString();
    if (code === 0x74) {
      if (text.startsWith('true', index)) {
        index += 4;
        return true;
      }
      fail('Invalid literal');
    }
    if (code === 0x66) {
      if (text.startsWith('false', index)) {
        index += 5;
        return false;
      }
      fail('Invalid literal');
    }
    if (code === 0x6e) {
      if (text.startsWith('null', index)) {
        index += 4;
        return null;
      }
      fail('Invalid literal');
    }
    if (code === 0x2d || (code >= 0x30 && code <= 0x39)) return parseNumber();
    fail('Unexpected token');
  };

  const value = parseValue();
  skipWhitespace();
  if (index !== length) fail('Unexpected trailing content');
  return value;
}

/**
 * Serialize a JSON value. `options.allows(path, text)` is consulted for every
 * decimal-string leaf; when it returns true the string is emitted as a raw
 * integer token (only possible for unsafe integers, so safe integers never
 * silently become strings). Paths are arrays of property names and indices
 * from the value root.
 */
export function stringifyJsonLossless(value, options = {}) {
  const allows = typeof options.allows === 'function' ? options.allows : () => false;
  const stack = new Set();

  const encode = (current, path) => {
    if (current === null) return 'null';
    const type = typeof current;
    if (type === 'string') {
      if (isUnsafeDecimalInteger(current) && allows(path, current)) return current;
      return JSON.stringify(current);
    }
    if (type === 'number') {
      return Number.isFinite(current) ? JSON.stringify(current) : 'null';
    }
    if (type === 'boolean') return current ? 'true' : 'false';
    if (type === 'bigint') {
      throw new TypeError('BigInt values are not supported in document data');
    }
    if (type === 'undefined' || type === 'function' || type === 'symbol') return undefined;
    if (Array.isArray(current)) {
      if (stack.has(current)) throw new TypeError('Converting circular structure to JSON');
      stack.add(current);
      const parts = current.map((item, index) => {
        const encoded = encode(item, path.concat(index));
        return encoded === undefined ? 'null' : encoded;
      });
      stack.delete(current);
      return `[${parts.join(',')}]`;
    }
    if (type === 'object') {
      if (stack.has(current)) throw new TypeError('Converting circular structure to JSON');
      stack.add(current);
      const parts = [];
      for (const key of Object.keys(current)) {
        const encoded = encode(current[key], path.concat(key));
        if (encoded === undefined) continue;
        parts.push(`${JSON.stringify(key)}:${encoded}`);
      }
      stack.delete(current);
      return `{${parts.join(',')}}`;
    }
    throw new TypeError(`Unsupported JSON value type: ${type}`);
  };

  const encoded = encode(value, []);
  if (encoded === undefined) throw new TypeError('Cannot serialize undefined as JSON');
  return encoded;
}

function collectNumericPaths(value, path, paths, seen) {
  if (value === null || typeof value !== 'object') return;
  if (seen.has(value)) return;
  seen.add(value);
  if (Array.isArray(value)) {
    for (let index = 0; index < value.length; index += 1) {
      const item = value[index];
      const childPath = path.concat(index);
      if (typeof item === 'number') paths.add(JSON.stringify(childPath));
      else collectNumericPaths(item, childPath, paths, seen);
    }
    return;
  }
  for (const key of Object.keys(value)) {
    const item = value[key];
    const childPath = path.concat(key);
    if (typeof item === 'number') paths.add(JSON.stringify(childPath));
    else collectNumericPaths(item, childPath, paths, seen);
  }
}

/**
 * Build the `allows` predicate for a put whose previous payload is
 * `existingData` (or null for a new record). A decimal string is restored to
 * an integer only where the previous payload held a number, or where the leaf
 * field is a documented numeric field.
 */
export function makeNumberAllower(existingData) {
  const numericPaths = new Set();
  collectNumericPaths(existingData, [], numericPaths, new Set());
  return (path, text) => {
    if (!isUnsafeDecimalInteger(text)) return false;
    if (numericPaths.has(JSON.stringify(path))) return true;
    const leaf = path.length > 0 ? path[path.length - 1] : null;
    return typeof leaf === 'string' && DOCUMENTED_NUMERIC_FIELDS.has(leaf);
  };
}
