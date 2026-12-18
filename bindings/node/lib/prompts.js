import { emitKeypressEvents } from 'node:readline';
import { safe, clip, width } from './term.js';

export class Cancelled extends Error {
  constructor(message = 'Cancelled') {
    super(message);
    this.name = 'Cancelled';
  }
}

export class Prompts {
  constructor(ui) {
    this.ui = ui;
    this.input = process.stdin;
    this.output = process.stdout;
    this.queue = [];
    this.waiters = [];
    this.ended = false;
    this.closed = false;
    this.initialRaw = Boolean(this.input.isRaw);

    emitKeypressEvents(this.input);
    this.onKey = (text, key) => {
      if (this.closed) return;
      this.push({
        text: typeof text === 'string' ? text : '',
        key: key ? { ...key } : {},
      });
    };
    this.onEnd = () => {
      if (this.closed || this.ended) return;
      this.ended = true;
      this.push({ cancel: true });
    };
    this.onError = () => this.onEnd();
    this.input.on('keypress', this.onKey);
    this.input.on('end', this.onEnd);
    this.input.on('close', this.onEnd);
    this.input.on('error', this.onError);
    this.input.resume();
  }

  tr(en, zh) {
    return this.ui.t(en, zh);
  }

  paint(role, text) {
    return this.ui.paint(role, text);
  }

  cancelled() {
    return new Cancelled(this.tr('Cancelled', '已取消'));
  }

  push(event) {
    const waiter = this.waiters.shift();
    if (waiter) waiter.resolve(event);
    else this.queue.push(event);
  }

  next(signal) {
    if (signal?.aborted) return Promise.resolve({ cancel: true });
    if (this.queue.length) return Promise.resolve(this.queue.shift());
    if (this.ended) return Promise.resolve({ cancel: true });
    return new Promise(resolve => {
      let settled = false;
      let onAbort;
      const waiter = {
        resolve: event => {
          if (settled) return;
          settled = true;
          if (onAbort) signal.removeEventListener('abort', onAbort);
          resolve(event);
        },
      };
      if (signal) {
        onAbort = () => {
          if (settled) return;
          settled = true;
          const index = this.waiters.indexOf(waiter);
          if (index >= 0) this.waiters.splice(index, 1);
          resolve({ cancel: true });
        };
        signal.addEventListener('abort', onAbort, { once: true });
      }
      this.waiters.push(waiter);
    });
  }

  isCancelKey(key, text) {
    const name = key?.name;
    return (
      name === 'escape' ||
      (key?.ctrl && (name === 'c' || name === 'd')) ||
      text === '\x03' ||
      text === '\x04' ||
      text === '\x1b'
    );
  }

  isEnter(key, text) {
    const name = key?.name;
    return (
      name === 'return' ||
      name === 'enter' ||
      name === 'newline' ||
      text === '\r' ||
      text === '\n' ||
      text === '\r\n'
    );
  }

  setRaw(on) {
    if (
      this.input.isTTY &&
      typeof this.input.setRawMode === 'function' &&
      typeof this.input.isRaw === 'boolean'
    ) {
      this.input.setRawMode(on);
    }
  }

  async pick(choices, preferred) {
    const items = Array.isArray(choices) ? choices : [];
    const out = this.output;
    const input = this.input;
    const label = this.tr('Target app:', '目标应用:');
    const hint = this.tr(
      '↑↓/Tab move · type to filter · Enter select · Esc cancel',
      '↑↓/Tab 移动 · 输入筛选 · Enter 选择 · Esc 取消',
    );
    const noMatches = this.tr('No matches', '无匹配项');
    const initial = items.findIndex(item => item.id === preferred);

    let query = '';
    let matches = items;
    let index = initial >= 0 ? initial : 0;
    let rows = 0;
    let chosen;

    const columns = () => Math.max(1, (out.columns || 80) - 1);
    const pageSize = () => Math.max(1, Math.min(7, (out.rows || 24) - 3));
    const erase = () => `\r${rows > 1 ? `\x1b[${rows - 1}A` : ''}\x1b[J`;

    const filter = next => {
      query = next;
      const search = query.trim().toLowerCase();
      matches = search
        ? items.filter(({ id, name }) =>
            [id, name].some(value =>
              String(value).toLowerCase().includes(search),
            ),
          )
        : items;
      index = 0;
      if (search) {
        const exact = matches.findIndex(
          item => String(item.id).toLowerCase() === search,
        );
        if (exact >= 0) index = exact;
      } else if (initial >= 0) {
        index = initial;
      }
    };

    const draw = () => {
      const cols = columns();
      const count = `${matches.length ? index + 1 : 0}/${matches.length}`;
      const base = `? ${label}`;
      const countPart = `  ${count}`;
      const space = cols - width(base) - width(countPart);
      let head;
      if (space >= 1) {
        const shown = query ? clip(query, space) : clip(hint, space);
        head = `${this.paint('success', '?')} ${this.paint('heading', label)} ${
          query
            ? this.paint('accent', shown)
            : this.paint('muted', shown)
        }${this.paint('muted', countPart)}`;
      } else {
        head = this.paint(
          'heading',
          clip(`${base}${query ? ` ${query}` : ''}${countPart}`, cols),
        );
      }
      const lines = [head];
      if (!matches.length) {
        lines.push(
          this.paint('warning', clip(`  ${noMatches}`, cols)),
        );
      } else {
        const size = pageSize();
        const top = Math.max(
          0,
          Math.min(index - Math.floor(size / 2), matches.length - size),
        );
        const idWidth = Math.max(
          ...matches.map(item => width(safe(String(item.id)))),
        );
        for (let i = top; i < Math.min(top + size, matches.length); i++) {
          const id = safe(String(matches[i].id));
          const name = safe(String(matches[i].name));
          const padding = ' '.repeat(Math.max(0, idWidth - width(id)));
          const text =
            cols >= idWidth + 12 ? `${id}${padding}  ${name}` : id;
          const line = clip(`${i === index ? '>' : ' '} ${text}`, cols);
          lines.push(
            i === index ? this.paint('selected', line) : line,
          );
        }
      }
      out.write((rows ? erase() : '') + lines.join('\r\n'));
      rows = lines.length;
    };

    const wasRaw = Boolean(input.isRaw);
    const controller = new AbortController();
    const abort = () => controller.abort();
    const resize = () => draw();

    try {
      this.setRaw(true);
      input.resume();
      out.write('\x1b[?25l');
      out.on('resize', resize);
      process.once('SIGINT', abort);
      process.once('SIGTERM', abort);
      draw();

      for (;;) {
        const event = await this.next(controller.signal);
        if (!event || event.cancel) throw this.cancelled();
        const key = event.key || {};
        const text = event.text || '';
        const name = key.name;
        if (this.isCancelKey(key, text)) throw this.cancelled();

        if (this.isEnter(key, text)) {
          if (matches[index]) {
            chosen = matches[index].id;
            break;
          }
          continue;
        }
        if (
          name === 'up' ||
          name === 'backtab' ||
          (key.ctrl && name === 'p') ||
          (key.shift && name === 'tab')
        ) {
          if (matches.length) {
            index = (index + matches.length - 1) % matches.length;
          }
          draw();
          continue;
        }
        if (name === 'down' || name === 'tab' || (key.ctrl && name === 'n')) {
          if (matches.length) index = (index + 1) % matches.length;
          draw();
          continue;
        }
        if (name === 'home') {
          index = 0;
          draw();
          continue;
        }
        if (name === 'end') {
          index = Math.max(0, matches.length - 1);
          draw();
          continue;
        }
        if (name === 'pageup') {
          index = Math.max(0, index - pageSize());
          draw();
          continue;
        }
        if (name === 'pagedown') {
          index = Math.min(Math.max(0, matches.length - 1), index + pageSize());
          draw();
          continue;
        }
        if (name === 'backspace' || text === '\x7f' || text === '\b') {
          if (query) {
            filter(Array.from(query).slice(0, -1).join(''));
            draw();
          }
          continue;
        }
        if ((key.ctrl && name === 'u') || text === '\x15') {
          if (query) {
            filter('');
            draw();
          }
          continue;
        }
        if (key.ctrl || key.meta) continue;

        if (text) {
          if (
            /^[1-4]$/.test(text) &&
            Number(text) <= matches.length
          ) {
            index = Number(text) - 1;
            draw();
            continue;
          }
          const clean = text === ' ' ? ' ' : safe(text);
          if (clean && query.length < 100) {
            filter((query + clean).slice(0, 100));
            draw();
          }
        }
      }
    } finally {
      process.off('SIGINT', abort);
      process.off('SIGTERM', abort);
      out.off('resize', resize);
      this.setRaw(wasRaw);
      out.write((rows ? erase() : '') + '\x1b[?25h');
    }

    const item = items.find(candidate => candidate.id === chosen);
    const name = safe(String(item?.name ?? chosen));
    const room = Math.max(1, columns() - width(label) - 4);
    out.write(
      `${this.paint('success', '?')} ${this.paint('heading', label)} ${this.paint(
        'accent',
        clip(name, room),
      )}\n`,
    );
    return chosen;
  }

  async confirm(question) {
    const out = this.output;
    const input = this.input;
    const textQuestion = String(question ?? '');
    const prompt = `${this.paint('success', '?')} ${this.paint(
      'heading',
      textQuestion,
    )} ${this.paint('muted', '[y/N]')} `;
    const wasRaw = Boolean(input.isRaw);
    const controller = new AbortController();
    const abort = () => controller.abort();
    let buffer = '';
    let finished = false;

    try {
      this.setRaw(true);
      input.resume();
      process.once('SIGINT', abort);
      process.once('SIGTERM', abort);
      out.write(prompt);

      for (;;) {
        const event = await this.next(controller.signal);
        if (!event || event.cancel) throw this.cancelled();
        const key = event.key || {};
        const text = event.text || '';
        const name = key.name;
        if (this.isCancelKey(key, text)) throw this.cancelled();
        if (this.isEnter(key, text)) {
          finished = true;
          out.write('\r\n');
          const value = buffer.trim().toLowerCase();
          return (
            value === 'y' ||
            value === 'yes' ||
            value === '是'
          );
        }
        if (name === 'backspace' || text === '\x7f' || text === '\b') {
          if (buffer) {
            const chars = Array.from(buffer);
            const removed = chars.pop();
            buffer = chars.join('');
            const cells = Math.max(1, width(removed));
            out.write(
              '\b'.repeat(cells) + ' '.repeat(cells) + '\b'.repeat(cells),
            );
          }
          continue;
        }
        if ((key.ctrl && name === 'u') || text === '\x15') {
          if (buffer) {
            const cells = Array.from(buffer).reduce(
              (sum, char) => sum + Math.max(1, width(char)),
              0,
            );
            buffer = '';
            out.write(
              '\b'.repeat(cells) + ' '.repeat(cells) + '\b'.repeat(cells),
            );
          }
          continue;
        }
        if (key.ctrl || key.meta) continue;
        if (text && !/[\r\n]/.test(text)) {
          const clean = safe(text);
          if (clean && buffer.length < 16) {
            buffer += clean;
            out.write(clean);
          }
        }
      }
    } finally {
      process.off('SIGINT', abort);
      process.off('SIGTERM', abort);
      this.setRaw(wasRaw);
      if (!finished) out.write('\n');
    }
  }

  async password(label) {
    const out = this.output;
    const input = this.input;
    const textLabel = String(label ?? '');
    const prompt = `${this.paint('success', '?')} ${this.paint(
      'heading',
      textLabel,
    )} `;
    const wasRaw = Boolean(input.isRaw);
    const controller = new AbortController();
    const abort = () => controller.abort();
    let value = '';
    let finished = false;

    try {
      this.setRaw(true);
      input.resume();
      process.once('SIGINT', abort);
      process.once('SIGTERM', abort);
      out.write(prompt);

      for (;;) {
        const event = await this.next(controller.signal);
        if (!event || event.cancel) throw this.cancelled();
        const key = event.key || {};
        const text = event.text || '';
        const name = key.name;
        if (this.isCancelKey(key, text)) throw this.cancelled();
        if (this.isEnter(key, text)) {
          finished = true;
          out.write('\r\n');
          return value;
        }
        if (name === 'backspace' || text === '\x7f' || text === '\b') {
          value = Array.from(value).slice(0, -1).join('');
          continue;
        }
        if ((key.ctrl && name === 'u') || text === '\x15') {
          value = '';
          continue;
        }
        if (key.ctrl || key.meta) continue;
        for (const char of text) {
          if (char === '\r' || char === '\n') {
            finished = true;
            out.write('\r\n');
            return value;
          }
          if (char >= ' ' && char !== '\x7f') value += char;
        }
      }
    } finally {
      process.off('SIGINT', abort);
      process.off('SIGTERM', abort);
      this.setRaw(wasRaw);
      if (!finished) out.write('\n');
    }
  }

  close() {
    if (this.closed) return;
    this.closed = true;
    this.input.off('keypress', this.onKey);
    this.input.off('end', this.onEnd);
    this.input.off('close', this.onEnd);
    this.input.off('error', this.onError);
    while (this.waiters.length) {
      this.waiters.shift().resolve({ cancel: true });
    }
    this.queue.length = 0;
    try {
      if (this.input.isTTY && this.input.isRaw) {
        this.setRaw(this.initialRaw);
      }
    } catch {
      // Terminal already gone; nothing left to restore.
    }
    this.input.pause();
  }
}
