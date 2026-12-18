import { safe } from './term.js';
import zh from './diagnostics.zh.json' with { type: 'json' };

// Several distinct losses share the same code and category. Translate the
// complete source message only at display time; keep unknown details intact.
export function message(t, text) {
  const prefix = 'Room column, default or primary key mismatch';
  if (text.startsWith(`${prefix}: `)) {
    return safe(t(text, `${zh.messages[prefix]}：${text.slice(prefix.length + 2)}`));
  }
  const field = /^Drift 8 cannot store the ([a-z_][a-z_0-9]*) field\.$/.exec(text);
  if (field) return t(text, zh.messages['Drift 8 cannot store the {name} field.'].replace('{name}', field[1]));
  return safe(Object.hasOwn(zh.messages, text) ? t(text, zh.messages[text]) : text);
}

const names = new Map(Object.entries({
  rikkahub: 'RikkaHub', kelivo: 'Kelivo', cuplivo: 'Cuplivo', 'cherry-studio': 'Cherry Studio',
  chatgpt: 'ChatGPT', deepseek: 'DeepSeek', xai: 'Grok', claude: 'Claude',
}));
export const appName = id => names.get(id) ?? safe(id);

export function showFormats({ paint, t }, entries) {
  for (const writable of [true, false]) {
    const group = entries.filter(({ capabilities }) => capabilities.write === writable);
    if (!group.length) continue;
    if (!writable) console.log();
    console.log(paint('heading', writable ? t('Read and write', '可读写') : t('Import only', '仅导入')));
    for (const { id, capabilities: cap } of group) {
      const features = [cap.legacy && t('legacy', '旧版'), cap.encryption.length && t('encryption', '加密')].filter(Boolean);
      console.log(`  ${paint('accent', id.padEnd(15))} ${appName(id).padEnd(15)} ${paint('muted', features.join(' · '))}`.trimEnd());
    }
  }
}

export function showDetection({ paint, t }, hits) {
  const ids = hits.map(hit => appName(hit.id)).join(' / ');
  const first = hits[0];
  const details = [safe(first.container)];
  if (first.format_version != null) details.push(`v${first.format_version}`);
  if (first.schema_version != null) details.push(`${t('schema', '数据库版本')} ${first.schema_version}`);
  if (hits.some(hit => hit.requires_password)) details.push(t('encrypted', '已加密'));
  console.log(`${paint('success', '✓')} ${paint('heading', t('Detected', '检测结果'))}  ${paint('accent', ids)}  ${paint('muted', details.join(' · '))}`);
  if (hits.length > 1) console.log(`  ${t('Choose the source with', '用以下参数指定来源：')} --from ${hits.map(hit => hit.id).join('|')}`);
}

const labels = [
  ['conversation', 'chats', '会话'], ['message', 'messages', '消息'], ['asset', 'files', '文件'],
  ['assistant', 'assistants', '助手'], ['memory', 'memories', '记忆'], ['provider', 'providers', '提供商'],
  ['preference', 'settings', '设置'],
];

function totals({ paint, t }, counts) {
  const fields = labels.filter(([kind]) => counts[kind]).map(([kind, en, zh]) =>
    `${paint('heading', counts[kind])} ${t(en, zh)}`);
  return fields.join(paint('muted', '  ·  ')) || t('No records', '没有记录');
}

export function showView(ui, { format, encrypted, counts, assets }) {
  const { paint, t } = ui;
  const state = encrypted ? t('encrypted', '已加密') : t('unencrypted', '未加密');
  console.log(`${paint('heading', appName(format))}  ${paint('muted', state)}`);
  console.log(`  ${totals(ui, counts)}`);
  if (assets.count || assets.missing) {
    console.log(`  ${t('Attachments', '附件')}  ${assets.bytes} B  ·  ${assets.missing} ${t('missing', '项缺失')}`);
  }
}

export function preview(ui, source, plan, output, algorithm, legacy) {
  const { paint, t } = ui;
  const target = appName(plan.format) + (legacy ? t(' (legacy)', '（旧版）') : '');
  console.log(`\n${paint('heading', t('Preview', '转换预览'))}  ${appName(source)} → ${paint('accent', target)}`);
  console.log(`  ${totals(ui, plan.counts)}`);
  console.log(`  ${paint('muted', t('Output', '输出'))}  ${safe(output)}`);
  console.log(`  ${paint('muted', t('Encryption', '加密'))}  ${algorithm || t('none', '无')}`);
  diagnostics(ui, plan.diagnostics);
}

export function success(ui, result, options) {
  const { paint, t, interactive } = ui;
  const state = options.replaced ? t('replaced the output only', '仅替换已有输出') : t('created a new file', '新建输出');
  console.log(`${paint('success', '✓')} ${t('Converted to', '转换完成')} ${paint('accent', appName(options.format))}  ${safe(result.path)}`);
  if (!interactive) {
    console.log(`  ${totals(ui, result.counts)}`);
    diagnostics(ui, result.diagnostics);
    console.error(`${t('Encryption', '加密')}: ${options.algorithm || t('none', '无')}`);
  }
  console.error(`${t('Output', '覆盖范围')}: ${state}`);
}

// Render once per category, preserving counts and distinct reasons, not one
// warning per affected message. Diagnostics and hints never enter JSON stdout.
export function diagnostics({ error: paint, t }, items = []) {
  const losses = new Map();
  for (const { severity, category, count, detail, code } of items) {
    if (!count) continue;
    if (severity === 'info') {
      console.error(`  ${paint('muted', `[${safe(code)}]`)} ${message(t, detail)} × ${count}`);
    } else if (severity === 'loss') {
      if (!losses.has(category)) losses.set(category, new Map());
      const group = losses.get(category);
      const key = `[${code}] ${detail}`;
      const entry = group.get(key);
      if (entry) entry.count += count;
      else group.set(key, { code, detail, count });
    }
  }
  if (losses.size) console.error(`${paint('warning', '!')} ${t('Conversion losses', '损失提示')} ${paint('muted', t('(affected items, not lost messages)', '（按受影响项计数，并非丢失的消息数）'))}`);
  for (const [category, group] of losses) {
    const total = [...group.values()].reduce((sum, item) => sum + item.count, 0);
    const label = Object.hasOwn(zh.categories, category) ? t(category, zh.categories[category]) : category;
    console.error(`  ${paint('warning', `${t('loss', '损失')}[${safe(label)}]`)} × ${total}`);
    for (const { code, detail, count } of group.values()) {
      console.error(`    ${paint('muted', `[${safe(code)}]`)} ${message(t, detail)}${group.size > 1 ? ` × ${count}` : ''}`);
    }
  }
}
