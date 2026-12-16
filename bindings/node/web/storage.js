// Worker-private staging arena exposed synchronously as globalThis.lcbStorage.
//
// Small tasks stay in memory. Once the input plus staged expansion crosses
// 64 MiB, live memory handles are promoted to regions of one OPFS sync-access
// file in a private per-task directory. All bridge methods are synchronous,
// matching the Rust wasm engine's call frame; only initialization and disposal
// are asynchronous.

const MEMORY_LIMIT = 64 * 1024 * 1024;
const CHUNK = 1024 * 1024;

function storageError(code, message) {
  const error = new Error(message);
  error.code = code;
  error.name = 'LcbBridgeError';
  return error;
}

function unavailable() {
  return storageError('storage.unavailable', 'Storage operation was unavailable');
}

function safeInteger(value, min = 0) {
  return typeof value === 'number' && Number.isSafeInteger(value) && value >= min;
}

function randomName() {
  const bytes = new Uint8Array(8);
  crypto.getRandomValues(bytes);
  let hex = '';
  for (const byte of bytes) hex += byte.toString(16).padStart(2, '0');
  return `lcb-task-${hex}`;
}

export class StorageArena {
  constructor() {
    this.handles = new Map();
    this.nextHandle = 1;
    this.memoryUsed = 0;
    this.inputSize = 0;
    this.opfsReady = false;
    this.opfsMode = false;
    this.promoted = false;
    this.root = null;
    this.taskDirName = randomName();
    this.taskDir = null;
    this.sah = null;
    this.nextOffset = 0;
    this.freeRegions = [];
    this.closed = false;
    this.fileReader = typeof FileReaderSync !== 'undefined' ? new FileReaderSync() : null;
  }

  async init() {
    if (typeof navigator === 'undefined' || !navigator.storage?.getDirectory) {
      this.opfsReady = false;
      return;
    }
    try {
      this.root = await navigator.storage.getDirectory();
      this.taskDir = await this.root.getDirectoryHandle(this.taskDirName, { create: true });
      const file = await this.taskDir.getFileHandle('stage.bin', { create: true });
      const sah = await file.createSyncAccessHandle();
      // Ensure the synchronous close path exists; the module worker requires it.
      this.sah = sah;
      this.opfsReady = true;
    } catch {
      if (this.root) {
        try {
          await this.root.removeEntry(this.taskDirName, { recursive: true });
        } catch {}
      }
      this.opfsReady = false;
      this.sah = null;
      this.taskDir = null;
      this.taskDirName = randomName();
    }
  }

  /** Called before each Engine call with the size of the supplied inputs. */
  beginCall(inputBytes) {
    this.inputSize = Math.max(0, Number(inputBytes) || 0);
    if (this.inputSize > MEMORY_LIMIT && this.opfsReady) {
      this.opfsMode = true;
    }
  }

  /** The OPFS directory (relative path from the root) for SQLite's pool. */
  sqliteDirectory() {
    return `${this.taskDirName}/sqlite`;
  }

  registerInput(buffer) {
    if (this.closed) throw unavailable();
    let length;
    if (buffer instanceof Uint8Array) {
      length = buffer.byteLength;
    } else if (buffer instanceof ArrayBuffer) {
      length = buffer.byteLength;
    } else if (buffer && typeof buffer === 'object' && typeof buffer.size === 'number'
      && typeof buffer.slice === 'function') {
      length = buffer.size;
    } else {
      throw storageError('input.invalid', 'Unsupported input buffer');
    }
    const handle = this.nextHandle++;
    this.handles.set(handle, { type: 'input', buffer, length });
    return handle;
  }

  create(forceOpfs = false) {
    if (this.closed) throw unavailable();
    const wantOpfs = forceOpfs === true || this.opfsMode || this.inputSize > MEMORY_LIMIT
      || this.inputSize + this.memoryUsed > MEMORY_LIMIT;
    if (wantOpfs) {
      if (!this.opfsReady) throw unavailable();
      this.opfsMode = true;
      const handle = this.nextHandle++;
      this.handles.set(handle, {
        type: 'staging',
        location: 'opfs',
        mem: null,
        size: 0,
        capacity: 0,
        start: 0,
      });
      return handle;
    }
    const handle = this.nextHandle++;
    this.handles.set(handle, {
      type: 'staging',
      location: 'memory',
      mem: new Uint8Array(0),
      size: 0,
      capacity: 0,
      start: 0,
    });
    return handle;
  }

  read(handleId, offset, dst) {
    const handle = this.handles.get(handleId);
    if (!handle) throw unavailable();
    if (!safeInteger(offset)) throw unavailable();
    if (!(dst instanceof Uint8Array)) throw unavailable();
    if (dst.byteLength === 0) return 0;
    if (handle.type === 'input') {
      const available = Math.max(0, handle.length - offset);
      const count = Math.min(dst.byteLength, available);
      if (count === 0) return 0;
      if (handle.buffer instanceof Uint8Array) {
        dst.set(handle.buffer.subarray(offset, offset + count));
      } else if (handle.buffer instanceof ArrayBuffer) {
        dst.set(new Uint8Array(handle.buffer, offset, count));
      } else {
        try {
          if (!this.fileReader) throw unavailable();
          const buffer = handle.buffer.slice(offset, offset + count);
          const chunk = new Uint8Array(this.fileReader.readAsArrayBuffer(buffer));
          dst.set(chunk.subarray(0, count));
        } catch (error) {
          if (error && error.code) throw error;
          throw unavailable();
        }
      }
      return count;
    }
    const count = Math.min(dst.byteLength, Math.max(0, handle.size - offset));
    if (count === 0) return 0;
    if (handle.location === 'memory') {
      dst.set(handle.mem.subarray(offset, offset + count));
      return count;
    }
    if (!this.sah) throw unavailable();
    try {
      const read = this.sah.read(dst.subarray(0, count), { at: handle.start + offset });
      return Math.min(count, read);
    } catch {
      throw unavailable();
    }
  }

  write(handleId, offset, src) {
    const handle = this.handles.get(handleId);
    if (!handle || handle.type !== 'staging') throw unavailable();
    if (!safeInteger(offset)) throw unavailable();
    if (!(src instanceof Uint8Array)) throw unavailable();
    if (src.byteLength === 0) return 0;
    const end = offset + src.byteLength;
    if (!Number.isSafeInteger(end)) throw unavailable();
    if (handle.location === 'memory') {
      this.#growMemory(handle, end);
      if (handle.location === 'memory') {
        if (offset > handle.size) handle.mem.fill(0, handle.size, offset);
        handle.mem.set(src, offset);
        handle.size = Math.max(handle.size, end);
        return src.byteLength;
      }
    }
    this.#writeOpfs(handle, offset, src);
    handle.size = Math.max(handle.size, end);
    return src.byteLength;
  }

  close(handleId) {
    const handle = this.handles.get(handleId);
    if (!handle) return;
    this.handles.delete(handleId);
    if (handle.type !== 'staging') return;
    if (handle.location === 'memory') {
      this.memoryUsed = Math.max(0, this.memoryUsed - handle.mem.byteLength);
      handle.mem = null;
      return;
    }
    if (handle.capacity > 0) {
      this.#freeRegion(handle.start, handle.capacity);
    }
    handle.capacity = 0;
    handle.start = 0;
  }

  #allocateRegion(capacity) {
    if (capacity <= 0) return 0;
    for (let i = 0; i < this.freeRegions.length; i += 1) {
      const region = this.freeRegions[i];
      if (region.length >= capacity) {
        const start = region.start;
        if (region.length === capacity) {
          this.freeRegions.splice(i, 1);
        } else {
          region.start += capacity;
          region.length -= capacity;
        }
        return start;
      }
    }
    const start = this.nextOffset;
    this.nextOffset += capacity;
    return start;
  }

  #freeRegion(start, length) {
    if (length <= 0) return;
    const regions = this.freeRegions;
    regions.push({ start, length });
    regions.sort((a, b) => a.start - b.start);
    const merged = [];
    for (const region of regions) {
      const last = merged[merged.length - 1];
      if (last && last.start + last.length === region.start) {
        last.length += region.length;
      } else {
        merged.push(region);
      }
    }
    // Return any trailing free space to the bump pointer.
    while (merged.length > 0) {
      const last = merged[merged.length - 1];
      if (last.start + last.length === this.nextOffset) {
        this.nextOffset = last.start;
        merged.pop();
      } else {
        break;
      }
    }
    this.freeRegions = merged;
  }

  #growMemory(handle, needed) {
    if (needed <= handle.mem.byteLength) return;
    let capacity = Math.max(needed, handle.mem.byteLength === 0 ? 65536 : handle.mem.byteLength * 2);
    const extra = capacity - handle.mem.byteLength;
    if (this.opfsMode || this.inputSize > MEMORY_LIMIT
      || this.inputSize + this.memoryUsed + extra > MEMORY_LIMIT
      || this.memoryUsed + extra > MEMORY_LIMIT) {
      this.#promoteAll();
      return;
    }
    const next = new Uint8Array(capacity);
    next.set(handle.mem.subarray(0, handle.size));
    this.memoryUsed += capacity - handle.mem.byteLength;
    handle.mem = next;
    handle.capacity = capacity;
  }

  #promoteAll() {
    if (!this.opfsReady || !this.sah) {
      throw unavailable();
    }
    this.opfsMode = true;
    this.promoted = true;
    for (const handle of this.handles.values()) {
      if (handle.type !== 'staging' || handle.location !== 'memory') continue;
      const bytes = handle.mem.byteLength > 0 && handle.size > 0
        ? handle.mem.subarray(0, handle.size)
        : null;
      const capacity = handle.size;
      const start = this.#allocateRegion(capacity);
      if (bytes && capacity > 0) {
        try {
          const wrote = this.sah.write(bytes, { at: start });
          if (wrote !== capacity) throw unavailable();
        } catch (error) {
          if (error && error.code) throw error;
          throw unavailable();
        }
      }
      this.memoryUsed = Math.max(0, this.memoryUsed - handle.mem.byteLength);
      handle.mem = null;
      handle.location = 'opfs';
      handle.start = start;
      handle.capacity = capacity;
    }
  }

  #relocate(handle, capacity) {
    if (!this.sah) throw unavailable();
    const newStart = this.#allocateRegion(capacity);
    const copy = Math.min(handle.size, handle.capacity);
    if (copy > 0) {
      const buffer = new Uint8Array(Math.min(CHUNK, copy));
      let copied = 0;
      try {
        while (copied < copy) {
          const want = Math.min(buffer.byteLength, copy - copied);
          const view = buffer.subarray(0, want);
          const read = this.sah.read(view, { at: handle.start + copied });
          if (read !== want) throw unavailable();
          const wrote = this.sah.write(view, { at: newStart + copied });
          if (wrote !== want) throw unavailable();
          copied += want;
        }
      } catch (error) {
        this.#freeRegion(newStart, capacity);
        if (error && error.code) throw error;
        throw unavailable();
      }
    }
    if (handle.capacity > 0) this.#freeRegion(handle.start, handle.capacity);
    handle.start = newStart;
    handle.capacity = capacity;
  }

  #writeOpfs(handle, offset, src) {
    if (!this.sah) throw unavailable();
    const needed = offset + src.byteLength;
    if (needed > handle.capacity) {
      const isTail = handle.start + handle.capacity === this.nextOffset;
      if (isTail && handle.capacity > 0) {
        const growBy = needed - handle.capacity;
        handle.capacity = needed;
        this.nextOffset += growBy;
      } else if (handle.capacity === 0) {
        const capacity = Math.max(needed, 65536);
        const start = this.#allocateRegion(capacity);
        handle.start = start;
        handle.capacity = capacity;
      } else {
        const capacity = Math.max(needed, handle.capacity * 2);
        this.#relocate(handle, capacity);
      }
    }
    try {
      if (offset > handle.size) {
        const zeros = new Uint8Array(Math.min(CHUNK, offset - handle.size));
        let filled = handle.size;
        while (filled < offset) {
          const want = Math.min(zeros.byteLength, offset - filled);
          const wrote = this.sah.write(zeros.subarray(0, want), { at: handle.start + filled });
          if (wrote !== want) throw unavailable();
          filled += want;
        }
      }
      if (src.byteLength > 0) {
        const wrote = this.sah.write(src, { at: handle.start + offset });
        if (wrote !== src.byteLength) throw unavailable();
      }
    } catch (error) {
      if (error && error.code) throw error;
      throw unavailable();
    }
  }

  async dispose() {
    this.closed = true;
    for (const handle of this.handles.values()) {
      if (handle.type === 'staging' && handle.location === 'memory') {
        handle.mem = null;
      }
    }
    this.handles.clear();
    this.memoryUsed = 0;
    if (this.sah) {
      try {
        const result = this.sah.close();
        if (result && typeof result.then === 'function') await result;
      } catch {}
      this.sah = null;
    }
    this.opfsReady = false;
    this.taskDir = null;
    if (this.root) {
      try {
        await this.root.removeEntry(this.taskDirName, { recursive: true });
      } catch {}
      this.root = null;
    }
  }
}

export function installStorage(arena) {
  globalThis.lcbStorage = arena;
}
