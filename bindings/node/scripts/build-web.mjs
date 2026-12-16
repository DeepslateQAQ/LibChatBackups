#!/usr/bin/env node
// Build the browser entry: Rust wasm, wasm-bindgen glue and the pinned
// @sqlite.org/sqlite-wasm distribution copied next to the wrapper modules.

import { spawnSync } from 'node:child_process';
import { createRequire } from 'node:module';
import { fileURLToPath } from 'node:url';
import fs from 'node:fs';
import path from 'node:path';

const here = path.dirname(fileURLToPath(import.meta.url));
const packageRoot = path.resolve(here, '..');
const repoRoot = path.resolve(packageRoot, '..', '..');
const target = path.resolve(repoRoot, process.env.CARGO_TARGET_DIR || 'target',
  'wasm32-unknown-unknown', 'release', 'lcb_wasm.wasm');
const outDir = path.join(packageRoot, 'web', 'pkg');
const vendorDir = path.join(packageRoot, 'web', 'vendor');

function fail(message) {
  console.error(`build-web: ${message}`);
  process.exit(1);
}

function run(command, args) {
  const result = spawnSync(command, args, { cwd: repoRoot, stdio: 'inherit' });
  if (result.error) fail(`${command} failed: ${result.error.message}`);
  if (result.status !== 0) fail(`${command} exited with status ${result.status}`);
}

const cargo = process.env.LCB_CARGO || process.env.CARGO || 'cargo';
const wasmBindgen = process.env.WASM_BINDGEN || 'wasm-bindgen';
const version = spawnSync(wasmBindgen, ['--version'], { cwd: repoRoot, encoding: 'utf8' });
if (version.status !== 0 || !/^wasm-bindgen 0\.2\.130(?:\s|$)/.test(version.stdout)) {
  fail('wasm-bindgen 0.2.130 is required (set WASM_BINDGEN or add it to PATH)');
}

run(cargo, ['build', '--locked', '--release', '--target', 'wasm32-unknown-unknown', '-p', 'lcb-wasm']);
if (!fs.existsSync(target)) fail(`missing ${target}`);

fs.rmSync(outDir, { recursive: true, force: true });
fs.mkdirSync(outDir, { recursive: true });
run(wasmBindgen, [
  target,
  '--target', 'web',
  '--out-dir', outDir,
  '--out-name', 'lcb_wasm',
  '--no-typescript',
]);
for (const required of ['lcb_wasm.js', 'lcb_wasm_bg.wasm']) {
  if (!fs.existsSync(path.join(outDir, required))) fail(`wasm-bindgen did not emit ${required}`);
}

let sqliteDist;
try {
  const require = createRequire(path.join(packageRoot, 'package.json'));
  const manifest = require.resolve('@sqlite.org/sqlite-wasm/package.json');
  sqliteDist = path.join(path.dirname(manifest), 'dist');
} catch (error) {
  fail(`@sqlite.org/sqlite-wasm is not installed in bindings/node (${error.message})`);
}
if (!fs.existsSync(path.join(sqliteDist, 'index.mjs'))) {
  fail('@sqlite.org/sqlite-wasm dist/index.mjs is missing');
}

fs.rmSync(vendorDir, { recursive: true, force: true });
fs.mkdirSync(vendorDir, { recursive: true });
for (const entry of fs.readdirSync(sqliteDist, { withFileTypes: true })) {
  if (!entry.isFile()) continue;
  fs.copyFileSync(path.join(sqliteDist, entry.name), path.join(vendorDir, entry.name));
}
for (const required of ['index.mjs', 'sqlite3.wasm']) {
  if (!fs.existsSync(path.join(vendorDir, required))) fail(`SQLite wasm asset ${required} was not copied`);
}

const wasmBytes = fs.statSync(path.join(outDir, 'lcb_wasm_bg.wasm')).size;
const sqliteBytes = fs.statSync(path.join(vendorDir, 'sqlite3.wasm')).size;
console.log(`build-web: lcb_wasm_bg.wasm ${wasmBytes} bytes; sqlite3.wasm ${sqliteBytes} bytes`);
console.log('build-web: wrote web/pkg and web/vendor');
