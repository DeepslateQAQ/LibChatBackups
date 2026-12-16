import assert from 'node:assert/strict';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { convert, parse, prepare } from '../index.js';

const FIXTURE = fileURLToPath(new URL('../../../tests/fixtures/chatgpt-parts', import.meta.url));

function checkError(error, code) {
  assert.ok(error instanceof Error);
  assert.equal(error.code, code);
  assert.equal(typeof error.message, 'string');
  assert.ok(error.message.length > 0);
  assert.equal(error.message.startsWith('{'), false);
  assert.ok(Array.isArray(error.diagnostics));
  return true;
}

test('native errors propagate code, message and diagnostics', async () => {
  await assert.rejects(
    () => parse(new Uint8Array([1, 2, 3, 4])),
    (error) => checkError(error, 'format.unknown'),
  );

  const doc = await parse(FIXTURE);
  try {
    await assert.rejects(
      () => prepare(doc, { format: 'chatgpt' }),
      (error) => checkError(error, 'format.read_only'),
    );
    await assert.rejects(
      () => convert(FIXTURE, undefined, { format: 'chatgpt' }),
      (error) => checkError(error, 'format.read_only'),
    );
    await assert.rejects(
      () => doc.get('message', 'missing'),
      (error) => checkError(error, 'entity.not_found'),
    );
    await assert.rejects(
      () => doc.apply([{ op: 'remove', kind: 'message', id: 'missing' }]),
      (error) => checkError(error, 'edit.invalid'),
    );
    await assert.rejects(
      () => prepare(doc, { format: 'not-a-format' }),
      (error) => checkError(error, 'format.unknown'),
    );
    await assert.rejects(
      () => prepare(doc, {}),
      (error) => checkError(error, 'options.invalid'),
    );
  } finally {
    await doc.close();
  }
});

test('closed handles report handle.closed and double close rejects', async () => {
  const doc = await parse(FIXTURE);
  await doc.close();
  await assert.rejects(() => doc.close(), (error) => checkError(error, 'handle.closed'));
  await assert.rejects(
    () => doc.list('message', 0, 10),
    (error) => checkError(error, 'handle.closed'),
  );
  await assert.rejects(
    () => doc.get('conversation', 'gpt-trail'),
    (error) => checkError(error, 'handle.closed'),
  );
  await assert.rejects(
    () => doc.readAsset('file_ae1201', 0, 1),
    (error) => checkError(error, 'handle.closed'),
  );
  await assert.rejects(
    () => doc.apply([]),
    (error) => checkError(error, 'handle.closed'),
  );
  assert.throws(() => doc.format, (error) => checkError(error, 'handle.closed'));
  await assert.rejects(
    () => prepare(doc, { format: 'kelivo', strict: false }),
    (error) => checkError(error, 'handle.closed'),
  );

  const live = await parse(FIXTURE);
  const plan = await prepare(live, { format: 'kelivo', strict: false });
  await plan.close();
  await assert.rejects(() => plan.close(), (error) => checkError(error, 'handle.closed'));
  const { write } = await import('../index.js');
  await assert.rejects(() => write(plan), (error) => checkError(error, 'handle.closed'));
  assert.throws(() => plan.counts, (error) => checkError(error, 'handle.closed'));
  await live.close();
});
