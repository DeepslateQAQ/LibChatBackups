// Compile-only checks for browser.d.ts; run with `npm run test:types`.
import {
  Document,
  Plan,
  close,
  convert,
  detect,
  init,
  parse,
  prepare,
  write,
  type BrowserOutput,
  type BrowserWriteResult,
  type Diagnostic,
} from '../browser.js';

async function check(): Promise<void> {
  await init();
  const controller = new AbortController();
  const matches = await detect(new File([], 'backup.zip'), { signal: controller.signal });
  const selected: FileList = new DataTransfer().files;
  await detect(selected);
  void matches;
  const doc: Document = await parse(new Uint8Array([1, 2, 3]), {
    format: 'chatgpt',
    signal: controller.signal,
  });
  const plan: Plan = await prepare(doc, { format: 'kelivo', strict: false });
  const stream = new WritableStream<Uint8Array>();
  const asStream: BrowserWriteResult = await write(plan, stream);
  const asWritable: BrowserWriteResult = await write(plan, {
    writable: stream,
    signal: controller.signal,
  });
  const asBytes: BrowserWriteResult = await write(plan);
  const output: BrowserOutput = { writable: stream };
  const converted: BrowserWriteResult = await convert(
    new Uint8Array([1]),
    { signal: controller.signal },
    { format: 'kelivo', strict: false },
    output,
  );
  const diagnostics: Diagnostic[] = asStream.diagnostics;
  const maybeBytes: Uint8Array | undefined = asBytes.bytes;
  await doc.close();
  await plan.close();
  await close();
  void asWritable;
  void converted;
  void diagnostics;
  void maybeBytes;
}

void check;
