import { existsSync } from 'node:fs';
import { createRequire } from 'node:module';
import { join } from 'node:path';

const require = createRequire(import.meta.url);

export function loadNative() {
  const platform = { darwin: 'osx', win32: 'win' }[process.platform] ?? process.platform;
  const rid = `${platform}-${process.arch}`;
  for (const dir of new Set([rid, `${process.platform}-${process.arch}`])) {
    const path = join(import.meta.dirname, '..', 'native', dir, 'lcb_node.node');
    if (existsSync(path)) return require(path);
  }
  const error = new Error(
    `The LibChatBackups native module is missing for ${rid} (expected native/${rid}/lcb_node.node). ` +
      'Use a supported package or build from source with "npm run build:native".',
  );
  error.code = 'native.not_found';
  error.diagnostics = [];
  throw error;
}
