// One definition for parsing and for command-local help. Paths stay separate
// from textual flags so a Linux filename need not be valid UTF-8.
import { readFileSync } from 'node:fs';
import { terminal, safe, width } from './term.js';

export class UsageError extends Error {}

const globalFlags = {
  help: ['h', '', 'Show help', '查看帮助'],
  version: ['v', '', 'Print the installed version', '显示版本'],
  lang: ['', 'locale', 'Language: auto, en, zh', '语言：auto、en、zh'],
  color: ['', 'mode', 'Color: auto, always, never', '颜色：auto、always、never'],
  'no-color': ['', '', 'Disable color', '禁用颜色'],
};
const output = { json: ['', '', 'Print JSON without prompts or color', '输出 JSON，不交互、不着色'] };
const input = {
  from: ['', 'id', 'Select the source format', '指定来源格式'],
  'password-file': ['', 'path', 'Read the source password from a file', '从文件读取源口令'],
};
const conversion = {
  to: ['t', 'id', 'Target format; omit to choose interactively', '目标格式，省略时交互选择'],
  output: ['o', 'path', 'Save here instead of next to the source', '输出位置，默认保存在源文件旁'],
  force: ['f', '', 'Allow replacing the output file', '允许覆盖已有输出'],
  'merge-into': ['', 'path', 'Merge with another backup; save separately', '合并已有备份，结果另存'],
  legacy: ['', '', 'Write a legacy backup', '写出旧版备份'],
  strict: ['', '', 'Stop if conversion would lose data', '存在数据损失时停止'],
  'exclude-credentials': ['', '', 'Remove saved credentials', '移除已保存的凭据'],
};
const encryption = {
  'base-password-file': ['', 'path', 'Read the merge base password', '读取底包口令'],
  'output-password-file': ['', 'path', 'Encrypt with the password in this file', '使用文件中的口令加密输出'],
  encryption: ['', 'algorithm', 'aes256gcm or chacha20poly1305', 'aes256gcm 或 chacha20poly1305'],
  'allow-plaintext': ['', '', 'Explicitly allow decrypted output', '允许将加密备份写成明文'],
};
const commands = {
  formats: { label: ['List available formats', '列出可用格式和读写能力'], flags: output, examples: ['formats', 'formats --json'] },
  detect: { label: ['Identify a backup without decrypting it', '识别备份格式，无需解密'], flags: output,
    examples: ['detect backup.kbackup', 'detect export/ --json'] },
  view: { label: ['Inspect a backup without exposing messages', '查看备份统计，不显示聊天内容'], flags: { ...input, ...output },
    examples: ['view export/', 'view backup.kbackup --password-file key.txt'] },
  convert: { label: ['Convert or merge backups', '转换或合并备份'], flags: { ...conversion, ...input, ...output },
    examples: ['convert backup.zip', 'convert export/ -t kelivo -o chat.zip', 'convert chat.zip --to rikkahub --merge-into base.zip'] },
};
const flags = { ...globalFlags, ...input, ...conversion, ...encryption, ...output };
const shorts = new Map(Object.entries(flags).filter(([, [short]]) => short).map(([id, [short]]) => [short, id]));
shorts.set('V', 'version');

export function help(ui, program, command) {
  const { t, paint } = ui;
  const topic = commands[command];
  const lines = [topic ? t(...topic.label) : t('Inspect and convert AI chat backups', '查看和转换 AI 聊天备份')];
  function section(title, entries) {
    lines.push('', paint('heading', title));
    const indent = Math.max(...entries.map(([key]) => key.length));
    for (const [key, description] of entries) {
      const column = `  ${key.padEnd(indent)}  `;
      const wrap = process.stdout.isTTY && width(column + description) >= process.stdout.columns;
      lines.push(`  ${paint('accent', key.padEnd(indent))}${wrap ? '\n      ' : '  '}${description}`);
    }
  }
  const flagRows = spec => Object.entries(spec).map(([id, [short, arg, en, zh]]) => [
    `${short ? `-${short}, ` : '    '}--${id}${arg ? ` <${arg}>` : ''}`, t(en, zh),
  ]);
  lines.push('', paint('heading', t('Usage', '用法')));
  if (topic) {
    lines.push(`  ${program} ${command}${command === 'formats' ? '' : ' SOURCE'} [flags]`);
    section(t('Flags', '选项'), flagRows(topic.flags));
    if (command === 'convert') section(t('Encryption', '加密'), flagRows(encryption));
  } else {
    lines.push(`  ${program} <command> [flags]`, `  ${program} SOURCE [OPTIONS]`);
    section(t('Commands', '命令'), [
      ...Object.entries(commands).map(([id, cmd]) => [id, t(...cmd.label)]),
      ['help', t('Show help for a command', '查看命令帮助')],
    ]);
  }
  section(t('Global flags', '全局选项'), flagRows(globalFlags));
  lines.push('', paint('heading', t('Examples', '示例')));
  for (const example of topic?.examples ?? ['view backup.zip', 'convert backup.zip --to kelivo']) {
    lines.push(`  ${paint('muted', '$')} ${program} ${example}`);
  }
  if (!topic) lines.push('', `  ${program} SOURCE --to <FORMAT>`, `  ${paint('accent', `${program} help <command>`)}`);
  return lines.join('\n');
}

// process.argv substitutes U+FFFD for invalid bytes. Only recover an original
// argument when the entire suffix matches, including any literal U+FFFD names.
function pathReader(args) {
  if (process.platform !== 'linux' || !args.some(arg => arg.includes('\ufffd'))) return (_, text) => text;
  const raw = readFileSync('/proc/self/cmdline', 'latin1').split('\0').slice(-args.length - 1, -1);
  const bytes = raw.map(arg => Buffer.from(arg, 'latin1'));
  if (!args.every((arg, i) => bytes[i]?.toString() === arg)) throw new UsageError('Cannot recover original file paths');
  return (i, text, skip = 0) => {
    const path = bytes[i].subarray(skip);
    return text.includes('\ufffd') && !path.equals(Buffer.from(text)) ? path : text;
  };
}

export function parseCommand(args, ui) {
  const pathAt = pathReader(args);
  const values = Object.create(null);
  const paths = [];
  let command, deprecated, helpTopic = false;
  const fail = (en, zh) => { throw new UsageError(ui.t(en, zh)); };
  for (let i = 0; i < args.length; i++) {
    const arg = args[i];
    if (arg === '--') {
      // Keep the source-first grammar: quote one path, not the remaining flags.
      if (++i === args.length) fail('Expected a path after --', '-- 后需要一个路径');
      paths.push(pathAt(i, args[i]));
    } else if (!arg.startsWith('-') || arg === '-') {
      if (!command && !paths.length && Object.hasOwn(commands, arg)) command = arg;
      else if (!command && !paths.length && arg === 'help' && !helpTopic) helpTopic = true;
      else if (helpTopic) fail(`Unknown help topic: ${arg}`, `未知帮助主题：${arg}`);
      else if (!command && !paths.length && ['to-kelivo', 'to-rikkahub'].includes(arg)) {
        deprecated = arg.slice(3);
        command = 'convert';
      } else paths.push(pathAt(i, arg));
    } else {
      const long = arg.startsWith('--');
      const split = long ? arg.indexOf('=') : -1;
      const id = long ? arg.slice(2, split < 0 ? undefined : split) : shorts.get(arg[1]);
      if (!Object.hasOwn(flags, id)) fail(`Unknown flag: ${arg.split('=')[0]}`, `未知选项：${arg.split('=')[0]}`);
      const [, type] = flags[id];
      let skip = long ? split + 1 : arg.length > 2 ? 2 : 0;
      if (!type) {
        if (skip) fail(`--${id} takes no value`, `--${id} 不接受值`);
        values[id] = true;
      } else {
        const text = skip ? arg.slice(skip) : args[++i];
        if (!text || (!skip && text.startsWith('-') && text !== '-')) fail(`--${id} requires a value`, `--${id} 需要一个值`);
        values[id] = type === 'path' ? pathAt(i, text, skip) : text.toLowerCase();
      }
      if (Object.hasOwn(globalFlags, id) || id === 'json') Object.assign(ui, terminal(values));
    }
  }
  if (values.lang && !['auto', 'zh', 'en'].includes(values.lang)) fail('Use --lang auto, en or zh', '--lang 只能是 auto、en 或 zh');
  if (values.color && !['auto', 'always', 'never'].includes(values.color)) fail('Use --color auto, always or never', '--color 只能是 auto、always 或 never');
  if (values.color && values['no-color']) fail('Choose --color or --no-color', '--color 和 --no-color 不能同时使用');
  if (values.version) return { version: true };
  if (helpTopic || values.help || (!command && !paths.length && (ui.interactive || args.length) &&
      Object.keys(values).every(key => Object.hasOwn(globalFlags, key)))) return { help: true, command };
  command ??= 'convert';
  for (const key of Object.keys(values)) {
    if (!Object.hasOwn(globalFlags, key) && !Object.hasOwn(commands[command].flags, key) &&
        !(command === 'convert' && Object.hasOwn(encryption, key))) {
      fail(`${command} does not accept --${key}`, `${command} 不接受 --${key}`);
    }
  }
  if (deprecated) {
    if (values.to) fail(`to-${deprecated} does not accept --to`, `to-${deprecated} 不接受 --to`);
    values.to = deprecated;
    if (paths.length === 2 && !values.output) values.output = paths.pop();
  }
  if (command === 'formats') {
    if (paths.length) fail('formats takes no input', 'formats 不接受输入文件');
  } else if (paths.length !== 1 || !paths[0].length) {
    fail(`${command} requires one SOURCE path`, `${command} 需要一个 SOURCE 路径`);
  }
  return { command, source: paths[0], values, deprecated };
}
