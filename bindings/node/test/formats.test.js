import assert from 'node:assert/strict';
import test from 'node:test';

import { formats } from '../index.js';

const EXPECTED_IDS = [
  'rikkahub',
  'kelivo',
  'cuplivo',
  'cherry-studio',
  'chatgpt',
  'deepseek',
  'xai',
  'claude',
];

test('formats lists every built-in codec with capabilities', async () => {
  const list = await formats();
  assert.ok(Array.isArray(list));
  for (const id of EXPECTED_IDS) {
    const found = list.find((entry) => entry.id === id);
    assert.ok(found, `missing format ${id}`);
    assert.equal(typeof found.capabilities.read, 'boolean');
    assert.equal(typeof found.capabilities.write, 'boolean');
    assert.ok(Array.isArray(found.capabilities.entities));
  }
  const writable = list.filter((entry) => entry.capabilities.write).map((entry) => entry.id);
  assert.deepEqual(writable.sort(), ['cherry-studio', 'cuplivo', 'kelivo', 'rikkahub']);
  const chatgpt = list.find((entry) => entry.id === 'chatgpt');
  assert.equal(chatgpt.capabilities.read, true);
  assert.equal(chatgpt.capabilities.write, false);
});
