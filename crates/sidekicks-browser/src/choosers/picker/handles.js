// Loaded before document and worker scripts. Chromium's original handles remain
// structured-cloneable. Only the service knows their paths and the picking device.
function installPicker({ binding, database, headless, partSize, capacity, admissionMs }) {
  const send = globalThis[binding];
  if (!send) return;
  delete globalThis[binding];
  if (!globalThis.FileSystemHandle || !globalThis.isSecureContext) return;
  const nextId = globalThis.crypto.randomUUID.bind(globalThis.crypto);
  const pending = new Map();
  const references = new Map();
  const moved = new WeakMap();
  const same = globalThis.FileSystemHandle.prototype.isSameEntry;
  const permission = globalThis.FileSystemHandle.prototype.queryPermission;
  const resolvePath = globalThis.FileSystemDirectoryHandle.prototype.resolve;
  const nativeWritable = globalThis.FileSystemFileHandle.prototype.createWritable;
  const stringify = JSON.stringify;
  let sequence = 0;
  let armed;

  const canceled = () =>
    new globalThis.DOMException("The file operation was canceled.", "AbortError");
  const denied = () => new globalThis.DOMException("The file isn't available.", "NotAllowedError");

  function request(request) {
    return new Promise((resolve, reject) => {
      if (pending.size >= capacity) throw canceled();
      const id = nextId();
      const payload = stringify({ id, request });
      if (payload.length > 2 * partSize) throw canceled();
      const timer = globalThis.setTimeout(() => {
        pending.delete(id);
        reject(canceled());
      }, admissionMs);
      pending.set(id, {
        resolve,
        reject,
        timer,
        picker: request.kind === "choose" || request.kind === "save",
      });
      try {
        send(payload);
      } catch (error) {
        globalThis.clearTimeout(timer);
        pending.delete(id);
        reject(error);
      }
    });
  }

  // Resolve in the originating debugger context only. Never expose the raw outbound
  // binding to page code or leave a callback that can be replaced between replies.
  Object.defineProperty(globalThis, binding, {
    value([id, phase, value]) {
      const call = pending.get(id);
      if (!call) return;
      if (phase === "begin") {
        globalThis.clearTimeout(call.timer);
        return true;
      }
      if (phase === "claimed") {
        return call.handles?.then((handles) => handles.length === value && handles.every(Boolean));
      }
      if (phase === "arm") {
        if (armed || !globalThis.document) return;
        const point = dropPoint();
        if (point) armed = { id, tag: value };
        return point;
      }
      pending.delete(id);
      if (armed?.id === id) armed = undefined;
      if (value === null) call.reject(canceled());
      else if (call.handles) {
        call.handles
          .then(async (handles) => {
            if (handles.length !== value.length || handles.some((handle) => !handle))
              throw canceled();
            const entries = handles.map((handle, i) => [value[i], handle]);
            for (const [key, handle] of entries) references.set(key, handle);
            await remember(entries);
            call.resolve(handles);
          })
          .catch(call.reject);
      } else if (Array.isArray(value) && call.picker) call.reject(canceled());
      else call.resolve(value);
    },
    writable: false,
    configurable: false,
    enumerable: false,
  });

  if (globalThis.document) {
    for (const type of ["dragenter", "dragover", "drop"]) {
      globalThis.addEventListener(type, claim, true);
    }
    for (const name of ["showOpenFilePicker", "showDirectoryPicker", "showSaveFilePicker"]) {
      const original = globalThis[name];
      if (!original) continue;
      const activation = globalThis.navigator.userActivation;
      const active = Object.getOwnPropertyDescriptor(
        Object.getPrototypeOf(activation),
        "isActive",
      ).get;
      globalThis[name] = async function (options = {}) {
        if (!active.call(activation)) {
          throw new globalThis.DOMException("Choose a file from a user action.", "SecurityError");
        }
        if (globalThis.top.origin !== globalThis.origin) throw denied();
        const open = name === "showOpenFilePicker";
        const filters = options?.types?.flatMap(({ accept }) =>
          Object.entries(accept ?? {}).flatMap(([type, extensions]) => [
            type,
            ...[extensions].flat(),
          ]),
        );
        const reply = request(
          name === "showSaveFilePicker"
            ? { kind: "save", name: String(options?.suggestedName ?? "download") }
            : {
                kind: "choose",
                mode: !open
                  ? "selectFolder"
                  : options?.multiple
                    ? "selectMultiple"
                    : "selectSingle",
                accept: filters?.join(",") || undefined,
              },
        );
        const selected = await reply;
        if (selected === "native") return original.call(this, options);
        return open ? selected : selected[0];
      };
    }
  }

  function dropPoint() {
    let frame = globalThis;
    let x = frame.innerWidth / 2;
    let y = frame.innerHeight / 2;
    while (frame.frameElement) {
      const element = frame.frameElement;
      const rect = element.getBoundingClientRect();
      x += rect.left + element.clientLeft;
      y += rect.top + element.clientTop;
      frame = frame.parent;
      if (frame.document.elementFromPoint(x, y) !== element) return;
    }
    if (
      globalThis.document.elementFromPoint(globalThis.innerWidth / 2, globalThis.innerHeight / 2)
        ?.localName === "iframe"
    )
      return;
    return { x, y };
  }

  function claim(event) {
    if (!event.isTrusted) return;
    const tag = event.dataTransfer?.types.find((type) =>
      type.startsWith("application/x-sidekicks-pick-"),
    );
    if (!tag) return;
    event.stopImmediatePropagation();
    event.preventDefault();
    if (tag !== armed?.tag || event.type !== "drop") return;
    const call = pending.get(armed.id);
    if (!call || call.handles) return;
    // Start every read during the drop event, before the drag store is protected.
    call.handles = Promise.all(
      Array.from(event.dataTransfer.items)
        .filter((item) => item.kind === "file")
        .map((item) => item.getAsFileSystemHandle()),
    ).catch(() => []);
  }

  // The database holds only the native references and public ordinals, never an
  // authority token. The service independently checks owner and origin on every edit.
  async function records(mode, use) {
    const db = await new Promise((resolve, reject) => {
      const open = globalThis.indexedDB.open(database, 1);
      open.onupgradeneeded = () => open.result.createObjectStore("handles");
      open.onsuccess = () => resolve(open.result);
      open.onerror = () => reject(open.error);
      open.onblocked = () => reject(canceled());
    });
    try {
      await new Promise((resolve, reject) => {
        const tx = db.transaction("handles", mode);
        tx.oncomplete = resolve;
        tx.onabort = () => reject(tx.error);
        use(tx.objectStore("handles"));
      });
    } finally {
      db.close();
    }
  }

  async function remember(entries) {
    try {
      await records("readwrite", (store) => {
        for (const [id, handle] of entries) store.put(handle, id);
      });
    } catch {
      // A storage-blocked page retains its own live handles in this document.
    }
  }

  async function locate(handle) {
    const current = moved.get(handle);
    const checked = async (root, path) => {
      if (headless && (await permission.call(references.get(root), { mode: "read" })) !== "granted")
        throw denied();
      return { root, path };
    };
    if (current) return checked(current.root, current.path);
    const ids = await request({ kind: "handles" });
    const missing = ids.filter((id) => !references.has(id));
    if (missing.length) {
      try {
        await records("readonly", (store) => {
          for (const id of missing) {
            const read = store.get(id);
            read.onsuccess = () => {
              if (read.result instanceof globalThis.FileSystemHandle)
                references.set(id, read.result);
            };
          }
        });
      } catch {
        // Continue checking current-document handles when site storage is unavailable.
      }
    }
    for (const root of ids) {
      const picked = references.get(root);
      if (!picked) continue;
      if (await same.call(picked, handle)) return checked(root, []);
      if (picked.kind === "directory") {
        const path = await resolvePath.call(picked, handle);
        if (path) return checked(root, path);
      }
    }
  }

  function edit(location, change) {
    return request({ kind: "edit", location, change });
  }

  globalThis.FileSystemFileHandle.prototype.createWritable = async function (options) {
    const location = await locate(this);
    if (!location) return nativeWritable.call(this, options);
    const sink = headless
      ? await staged(location, options)
      : await nativeWritable.call(this, options);
    const stream = new globalThis.WritableStream({
      write: (chunk) => sink.write(chunk),
      abort: (reason) => sink.abort(reason),
      async close() {
        await sink.close();
        if (!headless) await edit(location, { kind: "close" });
      },
    });
    const write = (chunk) => {
      const writer = stream.getWriter();
      try {
        return writer.write(chunk);
      } finally {
        writer.releaseLock();
      }
    };
    Object.setPrototypeOf(stream, globalThis.FileSystemWritableFileStream.prototype);
    Object.defineProperties(stream, {
      write: { value: write },
      seek: { value: (position) => write({ type: "seek", position }) },
      truncate: { value: (size) => write({ type: "truncate", size }) },
    });
    return stream;
  };

  async function staged(location, options) {
    const writer = ++sequence;
    const change = (kind, args) => edit(location, { kind, writer, ...args });
    await change("begin", { keep: Boolean(options?.keepExistingData) });
    let position = 0;
    const offset = (n) => {
      if (!Number.isSafeInteger(n) || n < 0) throw new TypeError("Invalid file offset");
      return n;
    };
    const abort = () => change("abort");
    async function write(chunk) {
      const command =
        chunk !== null &&
        typeof chunk === "object" &&
        !(chunk instanceof globalThis.Blob) &&
        !ArrayBuffer.isView(chunk) &&
        !(chunk instanceof ArrayBuffer);
      if (command) {
        switch (chunk.type) {
          case "seek":
            position = offset(chunk.position);
            return;
          case "truncate": {
            const size = offset(chunk.size);
            await change("truncate", { size });
            position = Math.min(position, size);
            return;
          }
          case "write":
            if (chunk.position != null) position = offset(chunk.position);
            if (chunk.data == null) throw new TypeError("Missing file data");
            chunk = chunk.data;
            break;
          default:
            throw new TypeError("Invalid file operation");
        }
      }
      const bytes = chunk instanceof globalThis.Blob ? chunk : new globalThis.Blob([chunk]);
      for (let start = 0; start < bytes.size; start += partSize) {
        const part = await bytes.slice(start, start + partSize).bytes();
        await change("write", { position, data: part.toBase64() });
        position += part.byteLength;
      }
    }
    return {
      async write(chunk) {
        try {
          await write(chunk);
        } catch (error) {
          await abort().catch(() => {});
          throw error;
        }
      },
      close: () => change("close"),
      abort,
    };
  }

  if (!headless) return;
  const directory = globalThis.FileSystemDirectoryHandle.prototype;
  for (const method of ["getFileHandle", "getDirectoryHandle"]) {
    const original = directory[method];
    directory[method] = async function (name, options) {
      const location = options?.create && (await locate(this));
      if (!location) return original.call(this, name, options);
      await edit(
        { ...location, path: [...location.path, name] },
        { kind: "create", directory: method === "getDirectoryHandle" },
      );
      return original.call(this, name);
    };
  }
  const removeEntry = directory.removeEntry;
  directory.removeEntry = async function (name, options) {
    const location = await locate(this);
    if (!location) return removeEntry.call(this, name, options);
    await edit(
      { ...location, path: [...location.path, name] },
      { kind: "remove", recursive: Boolean(options?.recursive) },
    );
  };

  const prototype = globalThis.FileSystemHandle.prototype;
  const remove = prototype.remove;
  if (remove) {
    prototype.remove = async function (options) {
      const location = await locate(this);
      if (!location) return remove.call(this, options);
      await edit(location, { kind: "remove", recursive: Boolean(options?.recursive) });
    };
  }
  const move = prototype.move;
  if (move) {
    prototype.move = async function (...args) {
      const location = await locate(this);
      if (!location) return move.apply(this, args);
      const rename = typeof args[0] === "string";
      const destination = rename ? undefined : await locate(args[0]);
      if (!rename && destination?.root !== location.root) throw denied();
      const name = rename ? args[0] : (args[1] ?? this.name);
      await edit(location, { kind: "move", destination: destination?.path, name });
      // Native handles still identify their original path after a service-side move.
      if (location.path.length) {
        const parent = destination?.path ?? location.path.slice(0, -1);
        moved.set(this, { root: location.root, path: [...parent, name] });
      }
    };
  }
}

// The host invokes this script with its private configuration as the receiver.
installPicker(this);
