import type { DiskReply, DiskRequest } from "./messages.js";

// Only dedicated workers have synchronous file access. The renderer uses DOM types.
interface DiskHandle {
  truncate(size: number): void;
  write(bytes: Uint8Array<ArrayBuffer>, options: { at: number }): number;
  flush(): void;
  close(): void;
}

interface WorkerScope {
  addEventListener(type: "message", listener: (event: MessageEvent<DiskRequest>) => void): void;
  postMessage(reply: DiskReply): void;
}

function serve(scope: WorkerScope): void {
  let handle: DiskHandle | undefined;
  let offset = 0;

  function release(): void {
    const pending = handle;
    handle = undefined;
    pending?.close();
  }

  async function run(request: DiskRequest): Promise<void> {
    if (request.kind === "open") {
      const file = request.file as FileSystemFileHandle & {
        createSyncAccessHandle(): Promise<DiskHandle>;
      };
      handle = await file.createSyncAccessHandle();
      handle.truncate(0);
      offset = 0;
    } else if (request.kind === "discard") {
      release();
    } else if (!handle) {
      throw new Error("No download is open.");
    } else if (request.kind === "finish") {
      handle.flush();
      release();
    } else {
      const { bytes } = request;
      let written = 0;
      while (written < bytes.length) {
        const size = handle.write(bytes.subarray(written), { at: offset });
        if (!size || size < 0 || size > bytes.length - written)
          throw new Error("Incomplete write.");
        written += size;
        offset += size;
      }
    }
  }

  scope.addEventListener("message", ({ data }) => {
    void run(data).then(
      () => {
        scope.postMessage({ ok: true });
      },
      () => {
        try {
          release();
        } finally {
          scope.postMessage({ ok: false });
        }
      },
    );
  });
}

serve(globalThis as unknown as WorkerScope);
