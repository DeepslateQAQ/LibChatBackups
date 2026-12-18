import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import { parse } from '../index.js';
import { diagnostics } from '../lib/report.js';
import { terminal } from '../lib/term.js';

const FIXTURE = fileURLToPath(
  new URL('../../../tests/fixtures/historical/kelivo-json1.zip', import.meta.url),
);
const ENTRYPOINTS = [
  ['lcb', fileURLToPath(new URL('../cli.js', import.meta.url))],
  ['rikkelivo', fileURLToPath(new URL('../rikkelivo.js', import.meta.url))],
];
const SOURCE_NAME = '备份 文件.zip';

function tempDir(t) {
  const dir = mkdtempSync(join(tmpdir(), 'lcb-node-cli-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  return dir;
}

function copySource(dir, name = SOURCE_NAME) {
  const path = join(dir, name);
  copyFileSync(FIXTURE, path);
  return path;
}

function runCli(entry, args, cwd, env = {}) {
  const defaults = { ...process.env, TERM: 'dumb' };
  for (const key of ['NO_COLOR', 'LC_ALL', 'LC_MESSAGES', 'LANG']) delete defaults[key];
  const result = spawnSync(process.execPath, [entry, ...args], {
    cwd,
    encoding: 'utf8',
    env: { ...defaults, LC_ALL: 'C.UTF-8', ...env },
    stdio: ['ignore', 'pipe', 'pipe'],
    timeout: 15000,
  });
  assert.equal(result.error, undefined, `spawn failed: ${result.error}`);
  assert.equal(result.signal, null, `terminated by ${result.signal}`);
  return result;
}

function parseJsonOutput(result) {
  assert.equal(result.status, 0, result.stderr);
  assert.doesNotMatch(result.stdout, /\x1b\[/);
  return JSON.parse(result.stdout);
}

test('localized diagnostics keep distinct reasons, counts and safe fallback text', (t) => {
  const lines = [];
  t.mock.method(console, 'error', line => lines.push(line));
  const loss = { severity: 'loss', code: 'unsupported_data', category: 'memory', count: 2 };
  const path = "A memory document's custom path could not be retained.";
  const items = [
    { severity: 'info', code: 'value_defaulted', category: 'memory', count: 6,
      detail: 'A memory creation time was derived from its update time.' },
    { ...loss, detail: path }, { ...loss, detail: path },
    { ...loss, detail: 'A memory with blank content was omitted.' },
    { ...loss, category: 'future', detail: 'New\x1b[31m reason' },
    { ...loss, category: 'media usage', detail: 'Drift 8 cannot store the media_request_id field.' },
  ];
  const render = lang => {
    lines.length = 0;
    diagnostics(terminal({ lang, color: 'never' }), items);
    return lines.join('\n');
  };
  const zh = render('zh');
  assert.match(zh, /\[value_defaulted\].*更新时间.* × 6/);
  assert.match(zh, /损失\[记忆\] × 6/);
  assert.match(zh, /\[unsupported_data\].*路径.* × 4/);
  assert.match(zh, /\[unsupported_data\].*空.* × 2/);
  assert.match(zh, /New \[31m reason/);
  assert.match(zh, /Drift 8 无法存储 media_request_id 字段/);
  assert.doesNotMatch(zh, /\x1b|A memory/);
  const en = render('en');
  assert.ok(en.includes(`${path} × 4`));
  assert.match(en, /Drift 8 cannot store the media_request_id field/);
  assert.doesNotMatch(en, /\p{Script=Han}/u);
});

for (const [name, entry] of ENTRYPOINTS) {
  test(`${name} converts a source with spaces and Unicode in its filename`, async (t) => {
    const dir = tempDir(t);
    copySource(dir);
    const output = join(dir, '转换 结果.zip');
    const result = runCli(entry, [SOURCE_NAME, '--to', 'rikkahub', '-o', '转换 结果.zip'], dir);
    assert.equal(result.status, 0, result.stderr);

    const doc = await parse(output);
    try {
      assert.equal(doc.format, 'rikkahub');
      assert.ok((await doc.list('conversation', 0, 10)).length > 0);
    } finally {
      await doc.close();
    }
  });

  test(`${name} refuses to overwrite protected inputs even with --force`, (t) => {
    const dir = tempDir(t);
    const source = copySource(dir);
    const original = readFileSync(source);

    const direct = runCli(
      entry,
      [SOURCE_NAME, '--to', 'kelivo', '-o', SOURCE_NAME, '--force'],
      dir,
    );
    assert.equal(direct.status, 1);
    assert.match(direct.stderr, /output\.protected/);
    assert.deepEqual(readFileSync(source), original);

    const base = copySource(dir, 'base.zip');
    const baseOriginal = readFileSync(base);
    const merge = runCli(
      entry,
      [SOURCE_NAME, '--to', 'kelivo', '--merge-into', 'base.zip', '-o', 'base.zip', '--force'],
      dir,
    );
    assert.equal(merge.status, 1);
    assert.match(merge.stderr, /output\.protected/);
    assert.deepEqual(readFileSync(base), baseOriginal);
  });

  test(`${name} reports usage errors with exit code 2`, (t) => {
    const dir = tempDir(t);
    copySource(dir);

    const missingSource = runCli(entry, ['--to', 'kelivo'], dir);
    assert.equal(missingSource.status, 2);
    assert.match(missingSource.stderr, /SOURCE/);

    const missingTarget = runCli(entry, [SOURCE_NAME], dir);
    assert.equal(missingTarget.status, 2);

    const unwritableTarget = runCli(entry, [SOURCE_NAME, '--to', 'chatgpt'], dir);
    assert.equal(unwritableTarget.status, 2);
  });

  test(`${name} exposes per-command help and rejects invalid subjects`, (t) => {
    const dir = tempDir(t);
    const convertHelp = runCli(entry, ['help', 'convert'], dir);
    assert.equal(convertHelp.status, 0, convertHelp.stderr);
    assert.equal(convertHelp.stderr, '');
    assert.match(convertHelp.stdout, /--to\b/);
    assert.match(convertHelp.stdout, /--merge-into\b/);

    const flagged = runCli(entry, ['convert', '--help'], dir);
    assert.equal(flagged.status, 0, flagged.stderr);
    assert.match(flagged.stdout, /--to\b/);

    const formatsHelp = runCli(entry, ['formats', '--help'], dir);
    assert.equal(formatsHelp.status, 0, formatsHelp.stderr);
    assert.match(formatsHelp.stdout, /--json\b/);
    assert.doesNotMatch(formatsHelp.stdout, /--merge-into\b/);

    const viewHelp = runCli(entry, ['view', '--help'], dir);
    assert.equal(viewHelp.status, 0, viewHelp.stderr);
    assert.doesNotMatch(viewHelp.stdout, /--merge-into\b/);
    assert.doesNotMatch(viewHelp.stdout, /--to\b/);

    const root = runCli(entry, ['--help'], dir);
    assert.equal(root.status, 0, root.stderr);
    assert.match(root.stdout, /convert/);
    assert.doesNotMatch(root.stdout, /--merge-into\b/);

    for (const args of [['help', 'unknown'], ['help', 'convert', 'view']]) {
      const invalid = runCli(entry, args, dir);
      assert.equal(invalid.status, 2);
      assert.equal(invalid.stdout, '');
      assert.notEqual(invalid.stderr, '');
    }
  });

  test(`${name} applies global --lang before and after commands`, (t) => {
    const dir = tempDir(t);
    const before = runCli(entry, ['--lang', 'zh', 'help', 'convert'], dir);
    const after = runCli(entry, ['help', 'convert', '--lang', 'zh'], dir);
    for (const result of [before, after]) {
      assert.equal(result.status, 0, result.stderr);
      assert.equal(result.stderr, '');
      assert.match(result.stdout, /\p{Script=Han}/u);
      assert.doesNotMatch(result.stdout, /\x1b\[/);
    }
    assert.equal(before.stdout, after.stdout);

    const en = runCli(entry, ['help', 'convert', '--lang', 'en'], dir, {
      LC_ALL: 'zh_CN.UTF-8',
    });
    assert.equal(en.status, 0, en.stderr);
    assert.doesNotMatch(en.stdout, /\p{Script=Han}/u);

    const auto = runCli(entry, ['help', 'convert'], dir, { LC_ALL: 'zh_CN.UTF-8' });
    assert.equal(auto.status, 0, auto.stderr);
    assert.match(auto.stdout, /\p{Script=Han}/u);
  });

  test(`${name} honors color flags and NO_COLOR for human output`, (t) => {
    const dir = tempDir(t);
    const forced = runCli(entry, ['--color=always', 'help', 'convert', '--lang', 'en'], dir);
    assert.equal(forced.status, 0, forced.stderr);
    assert.match(forced.stdout, /\x1b\[/);

    const disabled = runCli(
      entry,
      ['help', 'convert', '--no-color', '--lang', 'en'],
      dir,
    );
    assert.equal(disabled.status, 0, disabled.stderr);
    assert.doesNotMatch(disabled.stdout, /\x1b\[/);

    const envDisabled = runCli(entry, ['help', 'convert', '--lang', 'en'], dir, {
      NO_COLOR: '1',
      TERM: 'xterm-256color',
    });
    assert.equal(envDisabled.status, 0, envDisabled.stderr);
    assert.doesNotMatch(envDisabled.stdout, /\x1b\[/);
  });

  test(`${name} formats --json exposes registry capabilities`, (t) => {
    const dir = tempDir(t);
    const formats = parseJsonOutput(
      runCli(entry, ['--color=always', 'formats', '--json'], dir),
    );
    assert.ok(Array.isArray(formats) && formats.length > 0);
    for (const format of formats) {
      assert.equal(typeof format.id, 'string');
      assert.ok(format.id.length > 0);
      assert.equal(typeof format.capabilities?.write, 'boolean');
    }
    const kelivo = formats.find(({ id }) => id === 'kelivo');
    const chatgpt = formats.find(({ id }) => id === 'chatgpt');
    assert.ok(kelivo);
    assert.equal(kelivo.capabilities.write, true);
    assert.ok(chatgpt);
    assert.equal(chatgpt.capabilities.write, false);
  });

  test(`${name} detect --json returns candidate ids`, (t) => {
    const dir = tempDir(t);
    copySource(dir);
    const detections = parseJsonOutput(
      runCli(entry, ['detect', SOURCE_NAME, '--json', '--color=always'], dir),
    );
    assert.ok(Array.isArray(detections) && detections.length > 0);
    for (const detection of detections) assert.equal(typeof detection.id, 'string');
    assert.ok(detections.some(({ id }) => id === 'kelivo' || id === 'cuplivo'));
  });

  test(`${name} view --json reports counts without ANSI or chat data`, (t) => {
    const dir = tempDir(t);
    copySource(dir);
    const result = runCli(
      entry,
      ['view', SOURCE_NAME, '--json', '--color=always', '--lang', 'zh'],
      dir,
      { LC_ALL: 'zh_CN.UTF-8' },
    );
    const view = parseJsonOutput(result);
    assert.equal(typeof view.format, 'string');
    assert.equal(view.counts.conversation, 2);
    assert.equal(view.counts.message, 6);
    for (const text of ['Conversation one', 'Conversation two', 'question']) {
      assert.ok(!result.stdout.includes(text), `view leaked ${text}`);
    }
  });

  test(`${name} convert --json prints a machine-readable summary`, (t) => {
    const dir = tempDir(t);
    copySource(dir);
    const summary = parseJsonOutput(
      runCli(
        entry,
        ['convert', SOURCE_NAME, '-t', 'kelivo', '-o', 'out.zip', '--json', '--color=always'],
        dir,
      ),
    );
    assert.equal(summary.format, 'kelivo');
    assert.equal(summary.counts.conversation, 2);
    assert.equal(summary.counts.message, 6);
    assert.ok(existsSync(join(dir, 'out.zip')));
  });
}
