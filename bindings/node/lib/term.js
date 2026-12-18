// Human output only. Filesystem arguments and JSON values are never styled.
export const safe = value => String(value).replace(/[\p{Cc}\p{Bidi_Control}\p{Zl}\p{Zp}]/gu, ' ');

const segments = new Intl.Segmenter(undefined, { granularity: 'grapheme' });
function cells(glyph) {
  if (/^[\p{Mark}\p{Cf}]+$/u.test(glyph)) return 0;
  return /[\p{Script=Han}\p{Script=Hiragana}\p{Script=Katakana}\p{Script=Hangul}\p{Emoji_Presentation}\u3000-\u303f\uff01-\uff60\ufe0f]/u.test(glyph) ? 2 : 1;
}

export function width(text) {
  let total = 0;
  for (const { segment } of segments.segment(text)) total += cells(segment);
  return total;
}

export function clip(text, columns) {
  if (columns <= 0) return '';
  if (width(text) <= columns) return text;
  let prefix = '';
  for (const { segment } of segments.segment(text)) {
    columns -= cells(segment);
    if (columns < 1) break;
    prefix += segment;
  }
  return `${prefix}…`;
}

const colors = { heading: 1, muted: 2, accent: 36, selected: '1;36', success: 32, error: 31, warning: 33 };

export function terminal({ lang = 'auto', color = 'auto', 'no-color': plain, json } = {}) {
  const { LC_ALL, LC_MESSAGES, LANG, NO_COLOR, TERM } = process.env;
  const locale = lang === 'auto' ? LC_ALL || LC_MESSAGES || LANG || Intl.DateTimeFormat().resolvedOptions().locale : lang;
  const zh = /^zh(?:[-_.@]|$)/i.test(locale);
  function palette(stream) {
    const enabled = !plain && !json && (color === 'always' ||
      (color === 'auto' && stream.isTTY && TERM !== 'dumb' && !NO_COLOR));
    return enabled ? (role, text) => `\x1b[${colors[role]}m${text}\x1b[0m` : (_, text) => String(text);
  }
  return {
    t: (en, cn) => zh ? cn : en,
    paint: palette(process.stdout),
    error: palette(process.stderr),
    interactive: Boolean(!json && process.stdin.isTTY && process.stdout.isTTY && TERM !== 'dumb'),
  };
}
