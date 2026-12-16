#!/usr/bin/env node
// Build the lcb-node cdylib and place it under native/<platform>-<arch>/.

import { spawnSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync } from 'node:fs';
import { dirname, join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';

const scriptDir = dirname(fileURLToPath(import.meta.url));
const packageDir = resolve(scriptDir, '..');
const repoRoot = resolve(packageDir, '..', '..');

function rid() {
  const platform =
    process.platform === 'darwin' ? 'osx' : process.platform === 'win32' ? 'win' : process.platform;
  const arch = process.arch === 'ia32' ? 'x86' : process.arch;
  return `${platform}-${arch}`;
}

function libraryName() {
  if (process.platform === 'win32') return 'lcb_node.dll';
  if (process.platform === 'darwin') return 'liblcb_node.dylib';
  return 'liblcb_node.so';
}

const cargo = process.env.LCB_CARGO || process.env.CARGO || 'cargo';
const result = spawnSync(cargo, ['build', '--locked', '--release', '-p', 'lcb-node'], {
  cwd: repoRoot,
  stdio: 'inherit',
});
if (result.error) {
  console.error(`build-native: failed to run ${cargo}: ${result.error.message}`);
  process.exit(1);
}
if (result.status !== 0) {
  process.exit(result.status ?? 1);
}

const source = resolve(repoRoot, process.env.CARGO_TARGET_DIR || 'target', 'release', libraryName());
if (!existsSync(source)) {
  console.error(`build-native: expected built library at ${source}`);
  process.exit(1);
}

const targetDir = join(packageDir, 'native', rid());
mkdirSync(targetDir, { recursive: true });
const destination = join(targetDir, 'lcb_node.node');
copyFileSync(source, destination);

console.log(`build-native: wrote ${destination}`);
