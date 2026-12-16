// Synchronous SQLite bridge backed by @sqlite.org/sqlite-wasm's OPFS
// shared-access-handle pool. Exposed to the Rust engine as globalThis.lcbSqlite.
//
// Errors are reduced to fixed StorageError codes and messages; SQL text and row
// values never appear in thrown messages.

import sqlite3InitModule from './vendor/index.mjs';

const HEADER_OFFSET_DATA = 4096;
const IMPORT_CHUNK = 1024 * 1024;
const POOL_NAME = 'lcb-sahpool';
const POOL_CAPACITY = 16;
const FORBIDDEN_FUNCTIONS = new Set(['load_extension', 'fts3_tokenizer', 'readfile', 'writefile']);
const INSPECTION_PRAGMAS = new Set([
  'table_info', 'table_xinfo', 'table_list', 'index_list', 'index_info', 'index_xinfo',
  'foreign_key_list', 'foreign_key_check', 'integrity_check', 'quick_check',
]);
const STATE_PRAGMAS = new Set([
  'user_version', 'application_id', 'schema_version', 'data_version', 'page_size',
  'page_count', 'journal_mode', 'encoding', 'foreign_keys', 'query_only',
  'trusted_schema', 'compile_options',
]);
const MESSAGES = {
  'database.invalid': 'Invalid SQLite database',
  'database.constraint': 'SQLite constraint violation',
  'database.read_only': 'Operation denied on a source database',
  'database.value': 'Invalid SQLite value',
  'database.columns': 'Duplicate SQL result column',
  'database.parameters': 'Wrong SQL parameter count',
  'database.trigger': 'Unrecognized SQLite trigger',
  'database.integrity': 'SQLite integrity check failed',
  'database.foreign_key': 'SQLite foreign key check failed',
  'database.transaction': 'Unfinished SQLite transaction',
  'database.seal': 'Could not seal SQLite database',
  'database.sqlite': 'SQLite operation failed',
  'storage.unavailable': 'SQLite storage unavailable',
};

let sqlite3 = null;
let pool = null;
let initialized = false;
let nextDbId = 1;
let nextCursorId = 1;
const databases = new Map();
const cursors = new Map();
const capturedSahs = [];

function errorFor(code, message) {
  const safeCode = Object.prototype.hasOwnProperty.call(MESSAGES, code) ? code : 'database.sqlite';
  const error = new Error(message || MESSAGES[safeCode]);
  error.code = safeCode;
  error.name = 'LcbBridgeError';
  return error;
}

function mapThrown(error, fallback = 'database.sqlite') {
  if (error && error.name === 'LcbBridgeError') return error;
  if (error && typeof error.resultCode === 'number') {
    const base = error.resultCode & 0xff;
    if (base === 11 || base === 26) return errorFor('database.invalid');
    if (base === 19) return errorFor('database.constraint');
    if (base === 8 || base === 23 || base === 3) return errorFor('database.read_only');
    if (base === 7 || base === 10 || base === 13 || base === 14) return errorFor('storage.unavailable');
    return errorFor('database.sqlite');
  }
  if (error && (error.name === 'QuotaExceededError' || error.name === 'NoModificationAllowedError'
    || error.name === 'InvalidStateError')) {
    return errorFor('storage.unavailable');
  }
  return errorFor(fallback);
}

function wrap(defaultCode, body) {
  try {
    return body();
  } catch (error) {
    throw mapThrown(error, defaultCode);
  }
}

function requireReady() {
  if (!initialized || !sqlite3 || !pool) throw errorFor('storage.unavailable');
  return sqlite3;
}

function getDb(id) {
  const record = databases.get(id);
  if (!record) throw errorFor('storage.unavailable');
  return record;
}

function scanSahPath(sah) {
  try {
    const header = new Uint8Array(512);
    const read = sah.read(header, { at: 0 });
    if (read <= 0) return null;
    const end = header.indexOf(0);
    if (end <= 0) return null;
    return new TextDecoder().decode(header.subarray(0, end));
  } catch {
    return null;
  }
}

function findSah(path) {
  for (const sah of capturedSahs) {
    if (scanSahPath(sah) === path) return sah;
  }
  return null;
}

function skipQuoted(sql, index, quote) {
  let i = index + 1;
  while (i < sql.length) {
    if (sql[i] === quote) {
      if (sql[i + 1] === quote) {
        i += 2;
        continue;
      }
      return i + 1;
    }
    i += 1;
  }
  return sql.length;
}

function skipSpaceAndComments(sql, index) {
  let i = index;
  while (i < sql.length) {
    const ch = sql[i];
    if (ch === ' ' || ch === '\t' || ch === '\n' || ch === '\r' || ch === '\f') {
      i += 1;
      continue;
    }
    if (ch === '-' && sql[i + 1] === '-') {
      const nl = sql.indexOf('\n', i + 2);
      i = nl < 0 ? sql.length : nl + 1;
      continue;
    }
    if (ch === '/' && sql[i + 1] === '*') {
      const end = sql.indexOf('*/', i + 2);
      i = end < 0 ? sql.length : end + 2;
      continue;
    }
    break;
  }
  return i;
}

function rejectForbiddenFunctions(sql) {
  if (typeof sql !== 'string') throw errorFor('database.sqlite');
  const length = sql.length;
  let i = 0;
  while (i < length) {
    const ch = sql[i];
    if (ch === "'" || ch === '"' || ch === '`') {
      i = skipQuoted(sql, i, ch);
      continue;
    }
    if (ch === '[') {
      const end = sql.indexOf(']', i + 1);
      i = end < 0 ? length : end + 1;
      continue;
    }
    if (ch === '-' && sql[i + 1] === '-') {
      const nl = sql.indexOf('\n', i + 2);
      i = nl < 0 ? length : nl + 1;
      continue;
    }
    if (ch === '/' && sql[i + 1] === '*') {
      const end = sql.indexOf('*/', i + 2);
      i = end < 0 ? length : end + 2;
      continue;
    }
    if ((ch >= 'a' && ch <= 'z') || (ch >= 'A' && ch <= 'Z') || ch === '_') {
      let j = i + 1;
      while (j < length) {
        const c = sql[j];
        if ((c >= 'a' && c <= 'z') || (c >= 'A' && c <= 'Z') || (c >= '0' && c <= '9') || c === '_' || c === '$') {
          j += 1;
        } else {
          break;
        }
      }
      const word = sql.slice(i, j).toLowerCase();
      if (FORBIDDEN_FUNCTIONS.has(word)) {
        const next = skipSpaceAndComments(sql, j);
        if (sql[next] === '(') {
          throw errorFor('database.read_only');
        }
      }
      i = j;
      continue;
    }
    i += 1;
  }
}

function decodeArgs(argsJson) {
  let raw;
  try {
    raw = JSON.parse(argsJson);
  } catch {
    throw errorFor('database.value');
  }
  if (!Array.isArray(raw)) throw errorFor('database.parameters');
  return raw.map((value) => {
    if (value === null) return null;
    if (typeof value === 'number') {
      if (!Number.isFinite(value)) throw errorFor('database.value');
      return value;
    }
    if (typeof value === 'string') return value;
    if (typeof value === 'object' && !Array.isArray(value)) {
      const keys = Object.keys(value);
      if (keys.length === 1 && keys[0] === '$int64' && typeof value.$int64 === 'string') {
        if (!/^-?(?:0|[1-9][0-9]*)$/.test(value.$int64)) throw errorFor('database.value');
        try {
          return BigInt(value.$int64);
        } catch {
          throw errorFor('database.value');
        }
      }
      if (keys.length === 1 && keys[0] === '$blob' && Array.isArray(value.$blob)) {
        const bytes = new Uint8Array(value.$blob.length);
        for (let i = 0; i < value.$blob.length; i += 1) {
          const byte = value.$blob[i];
          if (!Number.isInteger(byte) || byte < 0 || byte > 255) throw errorFor('database.value');
          bytes[i] = byte;
        }
        return bytes;
      }
    }
    throw errorFor('database.value');
  });
}

function quoteJsonString(text) {
  return JSON.stringify(text);
}

function serializeValue(value) {
  if (value === null) return 'null';
  if (typeof value === 'bigint') return value.toString();
  if (typeof value === 'number') {
    if (!Number.isFinite(value)) throw errorFor('database.value');
    return JSON.stringify(value);
  }
  if (typeof value === 'string') return quoteJsonString(value);
  if (value instanceof Uint8Array) {
    let out = '{"$blob":[';
    for (let i = 0; i < value.byteLength; i += 1) {
      if (i > 0) out += ',';
      out += String(value[i]);
    }
    out += ']}';
    return out;
  }
  throw errorFor('database.value');
}

function columnIndex(stmt) {
  const columns = stmt.getColumnNames();
  const seen = new Set();
  for (const column of columns) {
    if (seen.has(column)) throw errorFor('database.columns');
    seen.add(column);
  }
  return columns;
}

function serializeRow(columns, stmt) {
  let out = '{';
  for (let i = 0; i < columns.length; i += 1) {
    if (i > 0) out += ',';
    out += `${quoteJsonString(columns[i])}:${serializeValue(stmt.get(i))}`;
  }
  out += '}';
  return out;
}

function prepareBound(record, sql, argsJson) {
  rejectForbiddenFunctions(sql);
  let stmt;
  try {
    stmt = record.db.prepare(sql);
  } catch (error) {
    throw mapThrown(error);
  }
  try {
    const args = decodeArgs(argsJson);
    if (stmt.parameterCount !== args.length) throw errorFor('database.parameters');
    if (args.length > 0) stmt.bind(args);
    return stmt;
  } catch (error) {
    try {
      stmt.finalize();
    } catch {}
    throw mapThrown(error);
  }
}

function configureRecord(db, id, name) {
  const capi = sqlite3.capi;
  try {
    if (capi.SQLITE_DBCONFIG_ENABLE_FKEY) {
      capi.sqlite3_db_config(db.pointer, capi.SQLITE_DBCONFIG_ENABLE_FKEY, 1);
    }
  } catch {}
  return { id, name, db, authorizer: null };
}

function createEmptyPoolFile(name) {
  const seed = new pool.OpfsSAHPoolDb(name);
  try {
    seed.exec('PRAGMA user_version=0');
  } finally {
    seed.close();
  }
}

function importLarge(name, handle, length) {
  const storage = globalThis.lcbStorage;
  if (!storage) throw errorFor('storage.unavailable');
  if (!Number.isSafeInteger(length) || length < 0) throw errorFor('database.invalid');
  createEmptyPoolFile(name);
  const sah = findSah(name);
  if (!sah) throw errorFor('storage.unavailable');
  const chunk = new Uint8Array(IMPORT_CHUNK);
  let offset = 0;
  try {
    while (offset < length) {
      const want = Math.min(chunk.byteLength, length - offset);
      const view = chunk.subarray(0, want);
      const got = storage.read(handle, offset, view);
      if (!Number.isInteger(got) || got <= 0 || got > want) throw errorFor('database.invalid');
      const wrote = sah.write(view.subarray(0, got), { at: HEADER_OFFSET_DATA + offset });
      if (wrote !== got) throw errorFor('storage.unavailable');
      offset += got;
    }
    sah.truncate(HEADER_OFFSET_DATA + length);
    if (length >= 20) {
      // Match importDb: force rollback-journal file format bytes.
      sah.write(new Uint8Array([1, 1]), { at: HEADER_OFFSET_DATA + 18 });
    }
    sah.flush();
  } catch (error) {
    if (error && error.name === 'LcbBridgeError') throw error;
    if (error && (error.name === 'QuotaExceededError' || error.name === 'NoModificationAllowedError')) {
      throw errorFor('storage.unavailable');
    }
    throw errorFor('storage.unavailable');
  }
}

function installAuthorizer(record) {
  const capi = sqlite3.capi;
  const dbConfigs = [
    ['SQLITE_DBCONFIG_TRUSTED_SCHEMA', 0],
    ['SQLITE_DBCONFIG_DEFENSIVE', 1],
    ['SQLITE_DBCONFIG_ENABLE_TRIGGER', 0],
    ['SQLITE_DBCONFIG_ENABLE_VIEW', 0],
    ['SQLITE_DBCONFIG_ENABLE_FTS3_TOKENIZER', 0],
  ];
  for (const [name, value] of dbConfigs) {
    const constant = capi[name];
    if (constant !== undefined) {
      try {
        capi.sqlite3_db_config(record.db.pointer, constant, value);
      } catch {}
    }
  }
  const OK = capi.SQLITE_OK;
  const DENY = capi.SQLITE_DENY;
  const actionSelect = capi.SQLITE_SELECT;
  const actionRead = capi.SQLITE_READ;
  const actionRecursive = capi.SQLITE_RECURSIVE ?? 33;
  const actionFunction = capi.SQLITE_FUNCTION;
  const actionPragma = capi.SQLITE_PRAGMA;
  const actionUpdate = capi.SQLITE_UPDATE;
  const authorizer = (pV, action, arg1, arg2) => {
    try {
      if (action === actionSelect || action === actionRead || action === actionRecursive) return OK;
      if (action === actionFunction) {
        const name = String(arg2 || '').toLowerCase();
        return FORBIDDEN_FUNCTIONS.has(name) ? DENY : OK;
      }
      if (action === actionPragma) {
        const name = String(arg1 || '').toLowerCase();
        if (INSPECTION_PRAGMAS.has(name)) return OK;
        const noValue = arg2 === 0 || arg2 === null || arg2 === undefined || arg2 === '';
        return STATE_PRAGMAS.has(name) && noValue ? OK : DENY;
      }
      if (action === actionUpdate) {
        return String(arg1 || '').toLowerCase() === 'sqlite_master' ? OK : DENY;
      }
      return DENY;
    } catch {
      return DENY;
    }
  };
  capi.sqlite3_set_authorizer(record.db.pointer, authorizer, 0);
  record.authorizer = authorizer;
}

function bridgeObject() {
  return {
    open(id, bytes, wal) {
      wrap('database.invalid', () => {
        requireReady();
        if (!Number.isSafeInteger(id) || databases.has(id)) throw errorFor('database.sqlite');
        const name = `/lcb-db-${id}.db`;
        try {
          if (bytes === null || bytes === undefined
            || (bytes instanceof Uint8Array && bytes.byteLength === 0)) {
            createEmptyPoolFile(name);
          } else if (bytes instanceof Uint8Array) {
            pool.importDb(name, bytes);
          } else if (typeof bytes === 'object' && typeof bytes.handle === 'number'
            && typeof bytes.length === 'number') {
            importLarge(name, bytes.handle, bytes.length);
          } else {
            throw errorFor('database.invalid');
          }
          const db = new pool.OpfsSAHPoolDb(name);
          databases.set(id, configureRecord(db, id, name));
        } catch (error) {
          if (error && error.name === 'LcbBridgeError') {
            try {
              pool.unlink(name);
            } catch {}
            throw error;
          }
          if (error && (error.name === 'QuotaExceededError' || error.name === 'NoModificationAllowedError')) {
            throw errorFor('storage.unavailable');
          }
          if (error && typeof error.message === 'string'
            && /pool is full|No available handles|not available|OPFS/i.test(error.message)) {
            throw errorFor('storage.unavailable');
          }
          // Invalid database bytes or a failed pool import.
          if (error && typeof error.resultCode === 'number') throw mapThrown(error, 'database.invalid');
          throw errorFor(globalThis.lcbStorage ? 'database.invalid' : 'storage.unavailable');
        }
      });
    },
    close(id) {
      wrap('storage.unavailable', () => {
        const record = databases.get(id);
        if (!record) return;
        databases.delete(id);
        try {
          record.db.close();
        } catch (error) {
          throw mapThrown(error);
        }
        try {
          if (pool) pool.unlink(record.name);
        } catch {}
      });
    },
    exec(id, sql) {
      return wrap('database.sqlite', () => {
        requireReady();
        const record = getDb(id);
        rejectForbiddenFunctions(sql);
        record.db.exec(sql);
        return Number(record.db.changes());
      });
    },
    batch(id, sql) {
      return wrap('database.sqlite', () => {
        requireReady();
        const record = getDb(id);
        rejectForbiddenFunctions(sql);
        record.db.exec(sql);
      });
    },
    begin(id) {
      return wrap('database.sqlite', () => {
        requireReady();
        getDb(id).db.exec('BEGIN');
      });
    },
    commit(id) {
      return wrap('database.sqlite', () => {
        requireReady();
        getDb(id).db.exec('COMMIT');
      });
    },
    rollback(id) {
      return wrap('database.sqlite', () => {
        requireReady();
        getDb(id).db.exec('ROLLBACK');
      });
    },
    autocommit(id) {
      return wrap('database.sqlite', () => {
        requireReady();
        const record = getDb(id);
        return !!sqlite3.capi.sqlite3_get_autocommit(record.db.pointer);
      });
    },
    protectSource(id) {
      return wrap('database.read_only', () => {
        requireReady();
        const record = getDb(id);
        installAuthorizer(record);
      });
    },
    query(id, sql, argsJson) {
      return wrap('database.sqlite', () => {
        requireReady();
        const record = getDb(id);
        const stmt = prepareBound(record, sql, argsJson);
        try {
          const columns = columnIndex(stmt);
          const parts = [];
          while (stmt.step()) {
            parts.push(serializeRow(columns, stmt));
          }
          return `[${parts.join(',')}]`;
        } catch (error) {
          throw mapThrown(error);
        } finally {
          try {
            stmt.finalize();
          } catch {}
        }
      });
    },
    run(id, sql, argsJson) {
      return wrap('database.sqlite', () => {
        requireReady();
        const record = getDb(id);
        const stmt = prepareBound(record, sql, argsJson);
        try {
          while (stmt.step()) {
            // Consume rows of statements with RETURNING so all side effects finish.
          }
          return Number(record.db.changes());
        } finally {
          try {
            stmt.finalize();
          } catch {}
        }
      });
    },
    cursor(id, sql, argsJson, batchSize) {
      return wrap('database.sqlite', () => {
        requireReady();
        const record = getDb(id);
        if (!Number.isSafeInteger(batchSize) || batchSize <= 0) throw errorFor('database.value');
        const stmt = prepareBound(record, sql, argsJson);
        try {
          const columns = columnIndex(stmt);
          const cursorId = nextCursorId++;
          cursors.set(cursorId, {
            id: cursorId,
            dbId: id,
            stmt,
            columns,
            batchSize,
            done: false,
          });
          return cursorId;
        } catch (error) {
          try {
            stmt.finalize();
          } catch {}
          throw mapThrown(error);
        }
      });
    },
    nextBatch(cursorId) {
      return wrap('database.sqlite', () => {
        requireReady();
        const cursor = cursors.get(cursorId);
        if (!cursor) throw errorFor('storage.unavailable');
        if (cursor.done) return null;
        const parts = [];
        try {
          while (parts.length < cursor.batchSize) {
            if (!cursor.stmt.step()) {
              cursor.done = true;
              try {
                cursor.stmt.finalize();
              } catch {}
              cursor.stmt = null;
              break;
            }
            parts.push(serializeRow(cursor.columns, cursor.stmt));
          }
        } catch (error) {
          try {
            cursor.stmt?.finalize();
          } catch {}
          cursor.done = true;
          cursor.stmt = null;
          throw mapThrown(error);
        }
        if (parts.length === 0) return null;
        return `[${parts.join(',')}]`;
      });
    },
    closeCursor(cursorId) {
      wrap('storage.unavailable', () => {
        const cursor = cursors.get(cursorId);
        if (!cursor) return;
        cursors.delete(cursorId);
        if (cursor.stmt && !cursor.done) {
          try {
            cursor.stmt.finalize();
          } catch {}
          cursor.stmt = null;
          cursor.done = true;
        }
      });
    },
    exportChunk(id, offset, length) {
      return wrap('storage.unavailable', () => {
        requireReady();
        const record = getDb(id);
        if (!Number.isSafeInteger(offset) || offset < 0
          || !Number.isSafeInteger(length) || length < 0) {
          throw errorFor('storage.unavailable');
        }
        const sah = findSah(record.name);
        if (sah) {
          let size = 0;
          try {
            size = Math.max(0, sah.getSize() - HEADER_OFFSET_DATA);
          } catch (error) {
            throw mapThrown(error, 'storage.unavailable');
          }
          const count = Math.max(0, Math.min(length, size - offset));
          if (count === 0) return new Uint8Array(0);
          const out = new Uint8Array(count);
          let read;
          try {
            read = sah.read(out, { at: HEADER_OFFSET_DATA + offset });
          } catch (error) {
            throw mapThrown(error, 'storage.unavailable');
          }
          return read >= count ? out : out.subarray(0, Math.max(0, read));
        }
        const full = pool.exportFile(record.name);
        const count = Math.max(0, Math.min(length, full.byteLength - offset));
        return full.slice(offset, offset + count);
      });
    },
  };
}

export async function initSqliteBridge({ directory } = {}) {
  if (initialized) return;
  if (!directory) throw errorFor('storage.unavailable');
  if (!sqlite3) {
    sqlite3 = await sqlite3InitModule({ print() {}, printErr() {} });
    sqlite3.config.warn = () => {};
    sqlite3.config.error = () => {};
    sqlite3.config.log = () => {};
  }
  const proto = globalThis.FileSystemFileHandle && globalThis.FileSystemFileHandle.prototype;
  const original = proto && proto.createSyncAccessHandle;
  capturedSahs.length = 0;
  let installed = false;
  try {
    if (proto && typeof original === 'function') {
      try {
        proto.createSyncAccessHandle = function patched(...args) {
          const result = original.apply(this, args);
          return Promise.resolve(result).then((sah) => {
            capturedSahs.push(sah);
            return sah;
          });
        };
        installed = true;
      } catch {
        installed = false;
      }
    }
    pool = await sqlite3.installOpfsSAHPoolVfs({
      name: POOL_NAME,
      directory,
      initialCapacity: POOL_CAPACITY,
      clearOnInit: true,
      verbosity: 0,
    });
  } catch (error) {
    throw mapThrown(error, 'storage.unavailable');
  } finally {
    if (installed) {
      try {
        proto.createSyncAccessHandle = original;
      } catch {}
    }
  }
  globalThis.lcbSqlite = bridgeObject();
  initialized = true;
}

export async function disposeSqliteBridge() {
  for (const cursor of cursors.values()) {
    if (cursor.stmt && !cursor.done) {
      try {
        cursor.stmt.finalize();
      } catch {}
    }
  }
  cursors.clear();
  for (const record of databases.values()) {
    try {
      record.db.close();
    } catch {}
  }
  databases.clear();
  if (pool) {
    try {
      await pool.removeVfs();
    } catch {}
  }
  pool = null;
  capturedSahs.length = 0;
  initialized = false;
  if (globalThis.lcbSqlite) globalThis.lcbSqlite = undefined;
}

export function sqliteBridgeReady() {
  return initialized;
}
