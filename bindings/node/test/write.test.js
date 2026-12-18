import assert from 'node:assert/strict';
import { mkdtempSync, readFileSync, rmSync, existsSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { convert, parse, prepare, write } from '../index.js';

const FIXTURE = fileURLToPath(new URL('../../../tests/fixtures/chatgpt-parts', import.meta.url));

test('prepare and write to bytes', async () => {
  const doc = await parse(FIXTURE);
  const plan = await prepare(doc, { format: 'kelivo', strict: false });
  try {
    assert.equal(plan.format, 'kelivo');
    assert.equal(typeof plan.counts, 'object');
    assert.ok(Object.values(plan.counts).every((value) => typeof value === 'number'));
    assert.ok(Array.isArray(plan.diagnostics));

    const result = await write(plan);
    assert.ok(result.bytes instanceof Uint8Array);
    assert.ok(result.bytes.length > 0);
    assert.equal(result.path, undefined);
    assert.deepEqual(result.counts, plan.counts);
    assert.deepEqual(result.diagnostics, plan.diagnostics);

    const written = await parse(result.bytes);
    try {
      assert.equal(written.format, 'kelivo');
      assert.ok((await written.list('conversation', 0, 10)).length >= 1);
    } finally {
      await written.close();
    }
  } finally {
    await plan.close();
    await doc.close();
  }
});

test('auxiliary inputs are protected even through convert and force', async (t) => {
  const dir = mkdtempSync(join(tmpdir(), 'lcb-node-protect-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const target = join(dir, 'existing.zip');
  const options = { format: 'kelivo', strict: false };
  await convert(FIXTURE, undefined, options, target);
  const original = readFileSync(target);
  await assert.rejects(
    convert(FIXTURE, { protectedPaths: [target] }, options, { path: target, force: true }),
    { code: 'output.protected' },
  );
  assert.deepEqual(readFileSync(target), original);
});

test('prepare keeps loss diagnostics and strict write refuses before publishing', async () => {
  const doc = await parse(FIXTURE);
  const plan = await prepare(doc, { format: 'kelivo' });
  const dir = mkdtempSync(join(tmpdir(), 'lcb-node-strict-'));
  const target = join(dir, 'out.zip');
  try {
    assert.equal(plan.diagnostics.some((entry) => entry.severity === 'loss'), true);
    await assert.rejects(
      () => write(plan, { path: target }),
      (error) => {
        assert.equal(error.code, 'convert.lossy');
        assert.ok(Array.isArray(error.diagnostics));
        assert.ok(error.diagnostics.length > 0);
        assert.ok(error.diagnostics.some((entry) => entry.severity === 'loss'));
        return true;
      },
    );
    assert.equal(existsSync(target), false);
  } finally {
    await plan.close();
    await doc.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

test('write to a temporary path and parse the published archive', async () => {
  const dir = mkdtempSync(join(tmpdir(), 'lcb-node-path-'));
  const target = join(dir, 'backup.zip');
  const doc = await parse(FIXTURE);
  const plan = await prepare(doc, { format: 'kelivo', strict: false });
  try {
    const result = await write(plan, { path: target });
    assert.equal(result.path, target);
    await assert.rejects(() => write(plan, { path: target, force: 'false' }), {
      code: 'options.invalid',
    });
    assert.equal(result.bytes, undefined);
    const fileBytes = readFileSync(target);
    assert.ok(fileBytes.length > 0);
    const written = await parse(fileBytes);
    try {
      assert.equal(written.format, 'kelivo');
      const messages = await written.list('message', 0, 100);
      assert.ok(messages.length >= 9);
    } finally {
      await written.close();
    }
  } finally {
    await plan.close();
    await doc.close();
    rmSync(dir, { recursive: true, force: true });
  }
});

test('convert to kelivo bytes', async () => {
  const result = await convert(FIXTURE, { format: 'chatgpt' }, { format: 'kelivo', strict: false });
  assert.ok(result.bytes instanceof Uint8Array);
  assert.equal(typeof result.counts, 'object');
  assert.ok(Array.isArray(result.diagnostics));
  const doc = await parse(result.bytes);
  try {
    assert.equal(doc.format, 'kelivo');
    const conversations = await doc.list('conversation', 0, 100);
    assert.ok(conversations.length >= 2);
    const assets = await doc.list('asset', 0, 100);
    assert.ok(assets.length >= 2);
  } finally {
    await doc.close();
  }
});

test('prepare can merge the same document and concurrent reversed pairs', async (t) => {
  const options = { format: 'kelivo', strict: false };
  const { bytes } = await convert(FIXTURE, undefined, options);
  const left = await parse(bytes);
  t.after(() => left.close());
  const right = await parse(bytes);
  t.after(() => right.close());
  const plans = await Promise.all([
    prepare(left, options, left),
    prepare(left, options, right),
    prepare(right, options, left),
  ]);
  for (const plan of plans) t.after(() => plan.close());
  const merged = await parse((await write(plans[0])).bytes);
  t.after(() => merged.close());
  const ids = async (doc) => (await doc.list('conversation')).map((item) => item.id);
  assert.deepEqual(await ids(merged), await ids(left));
  assert.deepEqual(plans[1].counts, plans[0].counts);
  assert.deepEqual(plans[2].counts, plans[0].counts);
});

test('convert writes to a path and honors base documents', async () => {
  const baseBytes = (
    await convert(FIXTURE, undefined, { format: 'kelivo', strict: false })
  ).bytes;
  const baseDoc = await parse(baseBytes);
  const dir = mkdtempSync(join(tmpdir(), 'lcb-node-merge-'));
  const target = join(dir, 'merged.zip');
  try {
    const result = await convert(
      FIXTURE,
      undefined,
      { format: 'kelivo', strict: false },
      { path: target },
      baseDoc,
    );
    assert.equal(result.path, target);
    const merged = await parse(readFileSync(target));
    try {
      assert.equal(merged.format, 'kelivo');
      assert.ok((await merged.list('conversation', 0, 100)).length >= 1);
    } finally {
      await merged.close();
    }
  } finally {
    await baseDoc.close();
    rmSync(dir, { recursive: true, force: true });
  }
});
