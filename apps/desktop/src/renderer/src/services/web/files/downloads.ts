import { FILE_PATH_MAX_LEN } from "@ai-sidekicks/contracts/free-form-string";
import { PREVIEW_FILE_PART_MAX_BYTES } from "@ai-sidekicks/contracts/preview/methods";
import type { WorkerPort } from "#renderer/lib/worker-port.js";
import { settleUnlessAbandoned } from "#renderer/lib/reads/scope.js";
import type { DiskReply, DiskRequest } from "./messages.js";
import { folder, lockName, remove, sweep } from "./opfs.js";

/** One browser download at a time. Retain only the last completed file until the next save. */
export class Downloads {
  #turn: Promise<void> = sweep().catch(() => {
    /* Retry stale entries on the next startup. */
  });
  #release: (() => Promise<void>) | undefined;
  #closed = false;

  public async save(save: Save, signal: AbortSignal): Promise<void> {
    const prior = this.#turn;
    const done = Promise.withResolvers<void>();
    this.#turn = done.promise;
    try {
      await prior;
      signal.throwIfAborted();
      if (this.#closed) throw new Error("Download closed.");
      const release = this.#release;
      this.#release = undefined;
      await release?.();
      await this.#receive(save, signal);
    } finally {
      done.resolve();
    }
  }

  public close(): void {
    this.#closed = true;
    void this.#release?.().catch(() => {
      /* A closed tab's files are reaped on startup. */
    });
    this.#release = undefined;
  }

  async #receive(save: Save, signal: AbortSignal): Promise<void> {
    const directory = await folder();
    const name = crypto.randomUUID();
    const started = Promise.withResolvers<void>();
    const release = Promise.withResolvers<void>();
    const finished: Promise<void> = navigator.locks.request(lockName(name), async () => {
      let url: string | undefined;
      try {
        signal.throwIfAborted();
        const file = await directory.getFileHandle(name, { create: true });
        await receive(file, save, signal);
        const complete = await file.getFile();
        signal.throwIfAborted();
        if (this.#closed || complete.size !== save.size) throw new Error("Incomplete download.");
        if (save.confirm) {
          await save.confirm();
          signal.throwIfAborted();
        }
        url = URL.createObjectURL(complete);
        const link = document.createElement("a");
        link.href = url;
        link.download = downloadName(save.name);
        document.body.append(link);
        try {
          link.click();
        } finally {
          link.remove();
        }
        this.#release = () => {
          release.resolve();
          return finished;
        };
        started.resolve();
        await release.promise;
      } finally {
        if (url) URL.revokeObjectURL(url);
        await remove(directory, name);
      }
    });
    void finished.catch(started.reject);
    await started.promise;
  }
}

type DiskWorker = WorkerPort<DiskRequest, DiskReply>;

function write(worker: DiskWorker, request: DiskRequest): Promise<void> {
  return new Promise((resolve, reject) => {
    const fail = (): void => reject(new Error("Couldn't save this file."));
    worker.onmessage = ({ data }) => (data.ok ? resolve() : fail());
    worker.onerror = worker.onmessageerror = fail;
    worker.postMessage(request, request.kind === "write" ? [request.bytes.buffer] : []);
  });
}

function downloadName(name: string): string {
  const leaf = name.split(/[/\\]/u).findLast((part) => part.trim() !== "") ?? "";
  const normalized = leaf
    .replace(/[\p{Cc}\p{Cf}]/gu, "")
    .normalize("NFC")
    .trim();
  return Array.from(normalized).slice(0, FILE_PATH_MAX_LEN).join("") || "attachment";
}

interface Save {
  readonly name: string;
  readonly size: number;
  /** Pull just one part from the channel. A missing part interrupts the save. */
  readonly next: (offset: number, signal: AbortSignal) => Promise<Uint8Array | undefined>;
  /** A shared file can lose its viewing session's hold during the last write. */
  readonly confirm?: () => Promise<void>;
}

async function receive(file: FileSystemFileHandle, save: Save, signal: AbortSignal): Promise<void> {
  const worker: DiskWorker = new Worker(new URL("./worker.ts", import.meta.url), {
    type: "module",
    name: "download",
  });
  try {
    await write(worker, { kind: "open", file });
    let offset = 0;
    for (;;) {
      let bytes: Uint8Array<ArrayBuffer>;
      try {
        signal.throwIfAborted();
        const result = await settleUnlessAbandoned(save.next(offset, signal), signal);
        const part = result.status === "abandoned" ? undefined : result.value;
        signal.throwIfAborted();
        if (part === undefined && offset === save.size) break;
        if (
          !part?.length ||
          part.length > PREVIEW_FILE_PART_MAX_BYTES ||
          part.length > save.size - offset
        )
          throw new Error("Incomplete download.");
        offset += part.length;
        // Wire attachments may share a larger backing message. Never detach a sibling.
        bytes =
          part.buffer instanceof ArrayBuffer && part.buffer.byteLength === part.length
            ? new Uint8Array(part.buffer)
            : part.slice();
      } catch (error) {
        await write(worker, { kind: "discard" });
        throw error;
      }
      await write(worker, { kind: "write", bytes });
    }
    await write(worker, { kind: "finish" });
  } finally {
    worker.terminate();
  }
}
