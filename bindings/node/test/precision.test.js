import assert from 'node:assert/strict';
import test from 'node:test';

import {
  INTEGER_SAFE_LIMIT,
  isDecimalInteger,
  isUnsafeDecimalInteger,
  makeNumberAllower,
  parseJsonLossless,
  stringifyJsonLossless,
} from '../lib/precision.js';

test('parseJsonLossless keeps unsafe integers as decimal strings', () => {
  const parsed = parseJsonLossless(
    '{"limit":9007199254740992,"above":9007199254740993,"negative":-9007199254740993,' +
      '"safe":9007199254740991,"float":1.5,"exp":1e3,"text":"9007199254740993"}',
  );
  assert.equal(INTEGER_SAFE_LIMIT, 9007199254740992);
  assert.equal(parsed.limit, 9007199254740992);
  assert.equal(parsed.above, '9007199254740993');
  assert.equal(parsed.negative, '-9007199254740993');
  assert.equal(parsed.safe, 9007199254740991);
  assert.equal(parsed.float, 1.5);
  assert.equal(parsed.exp, 1000);
  assert.equal(parsed.text, '9007199254740993');
  assert.equal(typeof parsed.above, 'string');
  assert.equal(typeof parsed.limit, 'number');
});

test('parseJsonLossless handles strings, escapes, nesting and literals', () => {
  const parsed = parseJsonLossless(
    '{"a [x] \\"q\\"":["line\\nbreak","\\u00e9",true,false,null,{"n":18446744073709551615}]}',
  );
  const values = parsed['a [x] "q"'];
  assert.equal(values[0], 'line\nbreak');
  assert.equal(values[1], 'é');
  assert.equal(values[2], true);
  assert.equal(values[3], false);
  assert.equal(values[4], null);
  assert.equal(values[5].n, '18446744073709551615');
});

test('lossless parsing preserves an own __proto__ key without changing inheritance', () => {
  const text = '{"__proto__":{"role":"assistant"},"id":"42"}';
  const parsed = parseJsonLossless(text);
  assert.equal(Object.getPrototypeOf(parsed), Object.prototype);
  assert.equal(parsed.role, undefined);
  assert.equal(stringifyJsonLossless(parsed), text);
});

test('stringifyJsonLossless restores integers only where allowed', () => {
  const value = { created_ms: '9007199254740993', note: '9007199254740993', safe: '123' };
  const quoted = stringifyJsonLossless(value);
  assert.equal(
    quoted,
    '{"created_ms":"9007199254740993","note":"9007199254740993","safe":"123"}',
  );

  const allows = makeNumberAllower(null);
  const restored = stringifyJsonLossless(value, { allows });
  assert.equal(
    restored,
    '{"created_ms":9007199254740993,"note":"9007199254740993","safe":"123"}',
  );
  assert.equal(allows(['safe'], '123'), false);
  assert.equal(allows(['created_ms'], '9007199254740993'), true);
  assert.equal(allows(['note'], '9007199254740993'), false);
});

test('makeNumberAllower follows the previous entity payload', () => {
  const allows = makeNumberAllower({
    created_ms: 5,
    nested: { counter: 7, label: '52' },
    list: [3],
  });
  assert.equal(allows(['nested', 'counter'], '9007199254740993'), true);
  assert.equal(allows(['list', 0], '9007199254740993'), true);
  assert.equal(allows(['nested', 'label'], '52'), false);
  assert.equal(allows(['nested', 'label'], '9007199254740993'), false);
  assert.equal(allows(['unknown'], '9007199254740993'), false);
  // Documented numeric fields are restored even for a new entity.
  assert.equal(allows(['size'], '9007199254740993'), true);
  assert.equal(allows(['position'], '9007199254740993'), true);
});

test('round trip preserves exact integer tokens without BigInt', () => {
  const text = '{"a":-9007199254740993,"b":[900719925474099444,"ok"],"c":true}';
  const value = parseJsonLossless(text);
  assert.equal(typeof value.a, 'string');
  assert.equal(typeof value.b[0], 'string');
  assert.ok(!Object.values(value).some((entry) => typeof entry === 'bigint'));
  const allows = () => true;
  assert.equal(stringifyJsonLossless(value, { allows }), text);
  assert.equal(
    stringifyJsonLossless({ n: '9007199254740993' }, { allows: () => false }),
    '{"n":"9007199254740993"}',
  );
  assert.throws(() => stringifyJsonLossless({ n: 1n }), TypeError);
});

test('decimal integer predicates', () => {
  assert.equal(isDecimalInteger('0'), true);
  assert.equal(isDecimalInteger('-12'), true);
  assert.equal(isDecimalInteger('01'), false);
  assert.equal(isDecimalInteger('1.0'), false);
  assert.equal(isDecimalInteger(' 1'), false);
  assert.equal(isUnsafeDecimalInteger('9007199254740992'), false);
  assert.equal(isUnsafeDecimalInteger('-9007199254740992'), false);
  assert.equal(isUnsafeDecimalInteger('9007199254740993'), true);
  assert.equal(isUnsafeDecimalInteger('-9007199254740993'), true);
  assert.equal(isUnsafeDecimalInteger('18446744073709551615'), true);
});
