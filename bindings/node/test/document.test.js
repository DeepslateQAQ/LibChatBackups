import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { parse } from '../index.js';

const FIXTURE = fileURLToPath(new URL('../../../tests/fixtures/chatgpt-parts', import.meta.url));
const ASSET_FILE = new URL('../../../tests/fixtures/chatgpt-parts/file_ae1201.dat', import.meta.url);

async function withDoc(fn) {
  const doc = await parse(FIXTURE);
  try {
    return await fn(doc);
  } finally {
    await doc.close();
  }
}

test('list paginates in source order and returns empty pages out of range', async () => {
  await withDoc(async (doc) => {
    const all = await doc.list('message', 0, 100);
    assert.equal(all.length, 9);
    const page = await doc.list('message', 2, 3);
    assert.equal(page.length, 3);
    assert.deepEqual(
      page.map((entry) => entry.id),
      all.slice(2, 5).map((entry) => entry.id),
    );
    assert.deepEqual(await doc.list('message', 100, 5), []);
    assert.deepEqual(await doc.list('message', 0, 0), []);
    assert.deepEqual(await doc.list('no_such_kind', 0, 10), []);
    assert.equal((await doc.list('conversation', 1, 1))[0].id, 'gpt-sky');
  });
});

test('get returns a copy and reports entity.not_found', async () => {
  await withDoc(async (doc) => {
    const [first] = await doc.list('conversation', 0, 1);
    const fetched = await doc.get('conversation', first.id);
    assert.deepEqual(fetched, first);
    fetched.data.title = 'mutated copy';
    const again = await doc.get('conversation', first.id);
    assert.notEqual(again.data.title, 'mutated copy');
    await assert.rejects(
      () => doc.get('conversation', 'missing-id'),
      (error) => error.code === 'entity.not_found',
    );
  });
});

test('readAsset reads chunks of an asset and returns Uint8Array', async () => {
  await withDoc(async (doc) => {
    const expected = readFileSync(ASSET_FILE);
    const full = await doc.readAsset('file_ae1201', 0, expected.length);
    assert.ok(full instanceof Uint8Array);
    assert.equal(full.length, expected.length);
    assert.deepEqual(Buffer.from(full), expected);
    const chunk = await doc.readAsset('file_ae1201', 5, 11);
    assert.deepEqual(Buffer.from(chunk), expected.subarray(5, 16));
    const tail = await doc.readAsset('file_ae1201', expected.length, 8);
    assert.equal(tail.length, 0);
    const rest = await doc.readAsset('file_ae1201', 60);
    assert.deepEqual(Buffer.from(rest), expected.subarray(60));
    await assert.rejects(
      () => doc.readAsset('missing-asset', 0, 4),
      (error) => error.code === 'entity.not_found',
    );
  });
});

test('apply puts, removes and replaces assets atomically', async () => {
  await withDoc(async (doc) => {
    await doc.apply([
      { op: 'put', entity: { kind: 'preference', id: 'test.note', data: { value: 'hello' } } },
    ]);
    const stored = await doc.get('preference', 'test.note');
    assert.equal(stored.data.value, 'hello');
    assert.equal((await doc.list('preference', 0, 10)).length, 1);

    await doc.apply([{ op: 'remove', kind: 'preference', id: 'test.note' }]);
    await assert.rejects(
      () => doc.get('preference', 'test.note'),
      (error) => error.code === 'entity.not_found',
    );

    const backing = new Uint8Array([0, 0, 9, 8, 7, 6, 5, 0]);
    const replacement = backing.subarray(2, 7);
    await doc.apply([{ op: 'replace_asset', id: 'file_ae1201', bytes: replacement }]);
    const asset = await doc.get('asset', 'file_ae1201');
    assert.equal(asset.data.size, 5);
    const bytes = await doc.readAsset('file_ae1201', 0, 10);
    assert.deepEqual(Array.from(bytes), [9, 8, 7, 6, 5]);
  });
});

test('apply rejects invalid batches and rolls back', async () => {
  await withDoc(async (doc) => {
    const [message] = await doc.list('message', 0, 1);
    const before = await doc.get('message', message.id);
    await assert.rejects(
      () =>
        doc.apply([
          { op: 'put', entity: { kind: 'message', id: message.id, data: { ...before.data, parent_id: 'dangling' } } },
        ]),
      (error) => error.code === 'edit.invalid',
    );
    const after = await doc.get('message', message.id);
    assert.deepEqual(after, before);

    await assert.rejects(
      () => doc.apply([{ op: 'remove', kind: 'preference', id: 'does-not-exist' }]),
      (error) => error.code === 'edit.invalid',
    );
    await assert.rejects(
      () => doc.apply([{ op: 'replace_asset', id: 'missing-asset', bytes: new Uint8Array([1]) }]),
      (error) => error.code === 'edit.invalid',
    );
    await assert.rejects(() => doc.apply([{ op: 'bogus' }]), (error) => error.code === 'edit.invalid');
  });
});

test('64-bit integers round-trip as decimal strings without rounding', async () => {
  await withDoc(async (doc) => {
    const [message] = await doc.list('message', 0, 1);
    assert.equal(typeof message.data.created_us, 'number');
    const large = '9007199254740993';
    assert.notEqual(large, String(Number(large)));

    await doc.apply([
      {
        op: 'put',
        entity: {
          kind: 'message',
          id: message.id,
          data: { ...message.data, created_us: large, note: large },
        },
      },
    ]);
    const stored = await doc.get('message', message.id);
    // Documented numeric field: decimal string was sent as an integer token.
    assert.equal(stored.data.created_us, large);
    // Non-numeric field: decimal string stays a string.
    assert.equal(stored.data.note, large);
    assert.equal(typeof stored.data.created_us, 'string');

    // Round-trip the entity read back from the document unchanged.
    await doc.apply([{ op: 'put', entity: stored }]);
    const again = await doc.get('message', message.id);
    assert.equal(again.data.created_us, large);
    assert.equal(again.data.note, large);
  });
});
