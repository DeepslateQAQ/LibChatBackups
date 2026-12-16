/** Integers whose absolute value exceeds this are carried as decimal strings. */
export const INTEGER_SAFE_LIMIT: number;

/** Documented numeric entity fields that accept a decimal string on input. */
export const DOCUMENTED_NUMERIC_FIELDS: Set<string>;

export function isDecimalInteger(text: string): boolean;
export function isUnsafeDecimalInteger(text: string): boolean;

/**
 * Parse JSON text without rounding integers. Every integer literal whose
 * absolute value exceeds 2^53 becomes a plain decimal string. JSON.parse is
 * never used for numbers.
 */
export function parseJsonLossless(text: string): unknown;

export interface StringifyJsonLosslessOptions {
  /**
   * Called for each decimal-string leaf. Return true to emit the string as a
   * raw JSON integer token (only allowed for unsafe integers, |n| > 2^53).
   * `path` is the array of property names/indices from the value root.
   */
  allows?: (path: Array<string | number>, text: string) => boolean;
}

/**
 * Serialize a value to JSON text without BigInt. Unsafe decimal strings are
 * emitted as integer tokens only where `options.allows(path, text)` permits.
 */
export function stringifyJsonLossless(value: unknown, options?: StringifyJsonLosslessOptions): string;

/**
 * Build the `allows` predicate implementing the boundary rule: a decimal
 * string is restored to an integer only where the same path in the previous
 * entity payload held a number, or where the leaf field is a documented
 * numeric field.
 */
export function makeNumberAllower(
  existingData: unknown,
): (path: Array<string | number>, text: string) => boolean;
