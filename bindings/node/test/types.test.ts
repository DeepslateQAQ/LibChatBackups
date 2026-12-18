// Compile-only checks for index.d.ts; run with `npm run test:types`.
import {
  convert,
  detect,
  formats,
  parse,
  prepare,
  write,
  Document,
  Plan,
  type Diagnostic,
  type Edit,
  type Entity,
  type Format,
  type LcbError,
  type WriteOptions,
} from '../index.js';
import {
  INTEGER_SAFE_LIMIT,
  makeNumberAllower,
  parseJsonLossless,
  parseJsonLossless as entryParseJsonLossless,
  stringifyJsonLossless,
} from '../index.js';

async function check(): Promise<void> {
  const list: Format[] = await formats();
  if (list.length === 0) throw new Error('no formats');

  const detections = await detect(new Uint8Array([1, 2, 3]));
  const input = { name: 'chatgpt.zip', data: new Uint8Array(0) };
  const document: Document = await parse(input, { format: null, password: null });
  const stats = await document.summary();
  const documentCounts: Record<string, number> = stats.counts;
  const size: number | string = stats.assets.bytes;
  void [documentCounts, size];
  const format: string = document.format;
  const diagnostics: Diagnostic[] = document.diagnostics;
  const pages: Entity[] = await document.list('message', 0, 10);
  const one: Entity = await document.get(pages[0].kind, pages[0].id);
  const bytes: Uint8Array = await document.readAsset(one.id, 0, 4);
  const edits: Edit[] = [
    { op: 'put', entity: { kind: 'message', id: 'm1', data: { created_ms: 1 } } },
    { op: 'remove', kind: 'message', id: 'm2' },
    { op: 'replace_asset', id: one.id, bytes: new Uint8Array([9]) },
  ];
  await document.apply(edits);

  const options: WriteOptions = {
    format: 'kelivo',
    strict: false,
    exclude_credentials: false,
    allow_plaintext: false,
  };
  const plan: Plan = await prepare(document, options);
  const planFormat: string = plan.format;
  const counts: Record<string, number> = plan.counts;
  const planDiagnostics: Diagnostic[] = plan.diagnostics;
  const result = await write(plan, undefined);
  if (result.bytes) {
    const written: Uint8Array = result.bytes;
    void written;
  }
  const toPath = await convert(
    new Uint8Array([0]),
    undefined,
    { format: 'kelivo' },
    { path: '/tmp/unused.zip', force: false },
  );
  await convert({ path: new Uint8Array([97]) }, { protectedPaths: ['key.txt'] }, options,
    { path: new Uint8Array([98]), force: true });
  const toBase = await convert(
    new Uint8Array([0]),
    { format: 'chatgpt' },
    { format: 'kelivo' },
    undefined,
    document,
  );
  await plan.close();
  await document.close();

  const allows = makeNumberAllower({ created_ms: 1 });
  const allowsCheck: boolean = allows(['created_ms'], '9007199254740993');
  const text: string = stringifyJsonLossless({ n: '9007199254740993' }, { allows });
  const value: unknown = parseJsonLossless(text);
  const entryValue: unknown = entryParseJsonLossless('9007199254740993');
  void entryValue;
  const typeError: LcbError = new Error('x') as LcbError;
  typeError.code = 'edit.invalid';
  void format;
  void diagnostics;
  void bytes;
  void planFormat;
  void counts;
  void planDiagnostics;
  void toPath;
  void toBase;
  void allowsCheck;
  void value;
  void INTEGER_SAFE_LIMIT;
}

void check;
