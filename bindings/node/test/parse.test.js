import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { convert, detect, parse } from '../index.js';

const FIXTURE = fileURLToPath(new URL('../../../tests/fixtures/chatgpt-parts', import.meta.url));

function padded(base, offset, filler = 0xaa) {
  const paddedBytes = new Uint8Array(base.length + offset + 7);
  paddedBytes.fill(filler);
  paddedBytes.set(base, offset);
  return paddedBytes.subarray(offset, offset + base.length);
}

test('detect and parse the chatgpt-parts fixture directory', async () => {
  const detections = await detect(FIXTURE);
  const matched = detections.filter((entry) => entry.matched);
  assert.equal(matched.length, 1);
  assert.equal(matched[0].id, 'chatgpt');
  assert.equal(matched[0].shared, false);
  assert.equal(typeof matched[0].container, 'string');

  const doc = await parse(FIXTURE);
  try {
    assert.equal(doc.format, 'chatgpt');
    assert.ok(Array.isArray(doc.diagnostics));
    const conversations = await doc.list('conversation', 0, 10);
    assert.equal(conversations.length, 2);
    const messages = await doc.list('message', 0, 100);
    assert.equal(messages.length, 9);
    const assets = await doc.list('asset', 0, 10);
    assert.deepEqual(assets.map((entry) => entry.id).sort(), ['file-BC2402', 'file_ae1201']);
    assert.ok(messages.every((entry) => entry.kind === 'message' && typeof entry.id === 'string'));
  } finally {
    await doc.close();
  }
});

test('parse accepts a path object and a byte view honoring byteOffset/byteLength', async () => {
  const doc = await parse({ path: FIXTURE });
  try {
    assert.equal(doc.format, 'chatgpt');
  } finally {
    await doc.close();
  }
  const { bytes } = await convert(FIXTURE, undefined, { format: 'kelivo', strict: false });
  assert.ok(bytes instanceof Uint8Array);
  assert.ok(bytes.length > 0);

  const view = padded(bytes, 13);
  const detections = await detect(view);
  assert.ok(detections.some((entry) => entry.matched && entry.id === 'kelivo'));
  const reparsed = await parse(view);
  try {
    assert.equal(reparsed.format, 'kelivo');
    const conversations = await reparsed.list('conversation', 0, 1);
    assert.ok(conversations.length >= 1);
    // A Buffer view with a non-zero byteOffset must be sliced the same way.
    const buffer = Buffer.from(view.buffer, view.byteOffset, view.byteLength);
    const fromBuffer = await parse(buffer);
    try {
      assert.equal(fromBuffer.format, 'kelivo');
    } finally {
      await fromBuffer.close();
    }
  } finally {
    await reparsed.close();
  }
});

test('parse accepts a named byte input from the fixture zip', async () => {
  const { bytes } = await convert(FIXTURE, undefined, { format: 'kelivo', strict: false });
  const named = await parse({ name: 'backup.zip', data: bytes });
  try {
    assert.equal(named.format, 'kelivo');
  } finally {
    await named.close();
  }
});

test('parse rejects bytes that match no format with format.unknown', async () => {
  await assert.rejects(
    () => parse(new Uint8Array([0x00, 0x01, 0x02, 0x03, 0x04])),
    (error) => {
      assert.ok(error instanceof Error);
      assert.equal(error.code, 'format.unknown');
      assert.ok(Array.isArray(error.diagnostics));
      return true;
    },
  );
});

test('fixture asset file is the same size as reported', () => {
  const raw = readFileSync(new URL('../../../tests/fixtures/chatgpt-parts/file_ae1201.dat', import.meta.url));
  assert.equal(raw.length, 69);
});
