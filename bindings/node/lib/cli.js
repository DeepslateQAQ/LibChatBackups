// An example client of the public Node API. No command parsing, terminal I/O
// or process exit handling is needed in the addon.
import { lstat, readFile, stat } from 'node:fs/promises';
import { dirname, parse as splitPath } from 'node:path';
import pkg from '../package.json' with { type: 'json' };
import { help, parseCommand, UsageError } from './commands.js';
import { Cancelled, Prompts } from './prompts.js';
import { appName, diagnostics, message, preview, showDetection, showFormats, showView, success } from './report.js';
import { safe, terminal } from './term.js';

function check(condition, message) {
  if (!condition) throw new UsageError(message);
}

async function passwordFile(path, t) {
  if (!path) return undefined;
  let bytes;
  try {
    bytes = await readFile(path);
    // Remove exactly one line ending, never whitespace in the password.
    const text = new TextDecoder('utf-8', { fatal: true, ignoreBOM: true }).decode(bytes);
    const password = text.replace(/\r?\n$/, '');
    check(password, t('Empty password file', '口令文件为空'));
    return password;
  } catch (error) {
    if (error instanceof UsageError) throw error;
    throw new UsageError(`${t('Cannot read UTF-8 password file', '无法读取 UTF-8 口令文件')}: ${path}`);
  } finally {
    bytes?.fill(0);
  }
}

async function metadata(path, t, base = false) {
  const info = await stat(path, { throwIfNoEntry: false }).catch(error => {
    if (error.code !== 'ENOENT') throw error;
  });
  check(info?.isFile() || (!base && info?.isDirectory()), base
    ? t('--merge-into requires a backup file', '--merge-into 需要一个备份文件')
    : `${t('Cannot open source file or directory', '无法打开源文件或目录')}: ${path}`);
  return info;
}

// For a byte path, latin1 is a reversible one-byte mapping for path operations.
const pathText = path => Buffer.isBuffer(path) ? path.toString('latin1') : path;
const likePath = (path, text) => Buffer.isBuffer(path) ? Buffer.from(text, 'latin1') : text;

function defaultOutput(source, directory, format, legacy, encrypted) {
  const { dir, name, base } = splitPath(pathText(source));
  const stem = directory ? base : name;
  const leaf = `${stem}.${format}${legacy ? '.legacy' : ''}.${encrypted ? 'kbackup' : 'zip'}`;
  const sep = process.platform === 'win32' ? '\\' : '/';
  return likePath(source, dir && !dir.endsWith(sep) ? `${dir}${sep}${leaf}` : dir + leaf);
}

async function destinationExists(path, ui, force) {
  const { t } = ui;
  const parent = likePath(path, dirname(pathText(path)));
  const parentInfo = await stat(parent).catch(error => {
    if (error.code !== 'ENOENT') throw error;
  });
  check(parentInfo?.isDirectory(), `${t('Output directory does not exist', '输出目录不存在')}: ${parent}`);
  const file = await lstat(path).catch(error => {
    if (error.code !== 'ENOENT') throw error;
  });
  check(!file?.isDirectory(), `${t('Output is a directory', '输出路径是一个目录')}: ${path}`);
  check(!file || force || ui.interactive, `${path} ${t('already exists. Use --force to replace it.', '已存在，使用 --force 覆盖。')}`);
  return Boolean(file);
}

async function chooseTarget(ctx, hits, encrypted) {
  const { api, ui, prompts, values: flags } = ctx;
  const { t } = ui;
  const available = await api.formats();
  const writable = available.filter(entry => entry.capabilities.write);
  const algorithm = flags.encryption ?? (encrypted ? 'aes256gcm' : undefined);
  const supports = cap => !algorithm || cap.encryption.includes(algorithm);
  if (flags.to) {
    const target = writable.find(entry => entry.id === flags.to);
    check(target, `${flags.to} ${t('is not writable. See lcb formats.', '不可写，请运行 lcb formats。')}`);
    check(!flags.legacy || target.capabilities.legacy, `${target.id} ${t('does not support', '不支持')} --legacy`);
    check(supports(target.capabilities), `${target.id} ${t('does not support', '不支持')} ${algorithm}`);
    return target.id;
  }
  const choices = writable.filter(({ capabilities: cap }) => (!flags.legacy || cap.legacy) && supports(cap))
    .map(({ id }) => ({ id, name: appName(id) }));
  check(choices.length, t('No target supports these options', '没有支持这些选项的目标应用'));
  const preferred = [flags.from, ...hits.map(hit => hit.id), 'kelivo'].find(id => choices.some(choice => choice.id === id));
  return prompts.pick(choices, preferred ?? choices[0].id);
}

async function openBackup(ctx, source, hits, format, base = false) {
  const { api, ui: { t, interactive }, prompts, values: flags } = ctx;
  const flag = base ? 'base-password-file' : 'password-file';
  let password = await passwordFile(flags[flag], t);
  if (!password && hits.some(item => item.requires_password)) {
    check(interactive, `${t('Encrypted backup requires', '加密备份需要')} --${flag}`);
    password = await prompts.password(base ? t('Merge base password', '底包口令') : t('Backup password', '源备份口令'));
  }
  // Auxiliary files must be reserved by the same atomic publisher as the
  // source and merge base, even when the user supplies --force and an alias.
  const protectedPaths = [flags['password-file'], flags['output-password-file'], flags['base-password-file']].filter(Boolean);
  return api.parse({ path: source }, { format, password, protectedPaths });
}

async function convert(ctx, info, hits, document) {
  const { api, ui, prompts, values: flags, source } = ctx;
  const { t, interactive } = ui;
  const basePath = flags['merge-into'];
  check(!flags['base-password-file'] || basePath, t('--base-password-file requires --merge-into', '--base-password-file 需要 --merge-into'));
  let password = await passwordFile(flags['output-password-file'], t);
  check(!flags['allow-plaintext'] || !(password || flags.encryption),
    t('--allow-plaintext conflicts with output encryption', '--allow-plaintext 与输出加密选项互斥'));
  if (basePath) await metadata(basePath, t, true);
  const baseHits = basePath ? await api.detect({ path: basePath }) : [];
  const encryptedInput = [...hits, ...baseHits].some(item => item.requires_password);
  const encrypt = Boolean(password || flags.encryption || (encryptedInput && !flags['allow-plaintext']));
  check(!encrypt || password || interactive, t('Supply --output-password-file to re-encrypt or explicitly use --allow-plaintext',
    '请提供 --output-password-file 重新加密，或用 --allow-plaintext 显式输出明文'));
  const format = await chooseTarget(ctx, hits, encrypt);
  const algorithm = encrypt ? flags.encryption ?? 'aes256gcm' : undefined;
  const output = flags.output ?? defaultOutput(source, info.isDirectory(), format, flags.legacy, encrypt);
  const replaced = await destinationExists(output, ui, flags.force);
  if (basePath) check(baseHits.some(item => item.id === format), `--merge-into ${t('must match target', '底包必须匹配目标格式')} ${format}`);
  if (encrypt && !password) {
    password = await prompts.password(t('Output password', '输出口令'));
    check(password === await prompts.password(t('Repeat output password', '再次输入输出口令')),
      t('Passwords do not match', '两次输出口令不一致'));
  }
  const base = basePath ? await openBackup(ctx, basePath, baseHits, format, true) : undefined;
  try {
    const plan = await api.prepare(document, {
      format, password, encryption: algorithm, legacy: flags.legacy, strict: flags.strict ?? false,
      exclude_credentials: flags['exclude-credentials'], allow_plaintext: flags['allow-plaintext'],
    }, base);
    try {
      let force = Boolean(flags.force);
      if (interactive) {
        preview(ui, document.format, plan, output, algorithm, flags.legacy);
        if (replaced && !force) {
          if (!await prompts.confirm(`${safe(output)} ${t('already exists. Replace it?', '已存在，覆盖？')}`)) throw new Cancelled();
          force = true;
        }
        if (!await prompts.confirm(t('Write the converted backup?', '确认写入转换后的备份？'))) throw new Cancelled();
      }
      const result = await api.write(plan, { path: output, force });
      if (flags.json) console.log(JSON.stringify({ ...result, format, encryption: algorithm ?? null, legacy: Boolean(flags.legacy) }));
      else success(ui, result, { format, algorithm, replaced });
    } finally {
      await plan.close();
    }
  } finally {
    await base?.close();
  }
}

async function run(ctx) {
  const { command, source, values: flags, ui, api } = ctx;
  if (command === 'formats') {
    const entries = await api.formats();
    return flags.json ? console.log(JSON.stringify(entries)) : showFormats(ui, entries);
  }
  const info = await metadata(source, ui.t);
  if (command === 'convert') {
    check(flags.to || ui.interactive, ui.t('Non-interactive conversion requires --to <id>. See lcb formats.',
      '非交互转换需要 --to <id>，请运行 lcb formats 查看可用目标。'));
  }
  const hits = await api.detect({ path: source });
  if (command === 'detect') return flags.json ? console.log(JSON.stringify(hits)) : showDetection(ui, hits);
  if (ui.interactive && command === 'convert') showDetection(ui, hits);
  const document = await openBackup(ctx, source, hits, flags.from);
  try {
    if (command === 'view') {
      const summary = await document.summary();
      return flags.json ? console.log(JSON.stringify(summary)) : showView(ui, summary);
    }
    await convert(ctx, info, hits, document);
  } finally {
    await document.close();
  }
}

// A consumer such as head can finish first. Let cleanup run and preserve
// the command's own exit status, even when its diagnostic pipe closes.
function handlePipeError(error) {
  if (error.code !== 'EPIPE') throw error;
}

export async function main(program) {
  process.stdout.on('error', handlePipeError);
  process.stderr.on('error', handlePipeError);
  const ui = terminal();
  let prompts;
  try {
    const args = parseCommand(process.argv.slice(2), ui);
    if (args.version) return console.log(`${program}, version ${pkg.version}`);
    if (args.help) return console.log(help(ui, program, args.command));
    if (args.deprecated) console.error(`to-${args.deprecated} ${ui.t('is deprecated; use', '已弃用；请改用')} lcb SOURCE --to ${args.deprecated}`);
    // Help and version work even on a machine without the native addon.
    const api = await import('../index.js');
    if (ui.interactive && ['view', 'convert'].includes(args.command)) prompts = new Prompts(ui);
    await run({ ...args, ui, api, prompts });
  } catch (error) {
    const { t } = ui;
    if (error instanceof Cancelled) {
      console.error(t('Cancelled. No output written.', '已取消，未写入任何文件。'));
      process.exitCode = 130;
      return;
    }
    const usage = error instanceof UsageError || ['options.invalid', 'format.read_only', 'merge.format_mismatch',
      'encryption.unsupported', 'encryption.plaintext_forbidden', 'password.required'].includes(error.code);
    const code = error.code ? `[${safe(error.code)}] ` : '';
    const detail = error.code === 'format.unknown'
      ? t('Could not identify the backup. Check the input or run lcb formats.', '无法识别备份，请检查输入或运行 lcb formats 查看支持的格式。')
      : message(t, error.message);
    console.error(`${ui.error('error', t('error', '错误'))} ${program}: ${code}${detail}`);
    diagnostics(ui, error.diagnostics);
    if (error.code === 'output.protected') console.error(t('Choose another output with -o.', '请用 -o 另选输出文件。'));
    else if (error.code === 'convert.lossy') console.error(t('Review the losses before removing --strict.', '确认可接受上述损失后再去掉 --strict。'));
    else if (error.code === 'format.ambiguous') console.error(t('Choose the source with --from.', '请使用 --from 指定来源。'));
    else if (usage) console.error(`  ${t('See', '查看帮助：')} ${program} help <command>`);
    process.exitCode = usage ? 2 : 1;
  } finally {
    prompts?.close();
  }
}
