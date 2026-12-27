// A browser owns its selected files and completed downloads for one machine view.
// Only a session or an authorized page may take a pick. No filesystem path crosses the wire.
import type { ArtifactManifest } from "@ai-sidekicks/contracts/artifacts/manifest";
import {
  PREVIEW_FILE_PART_MAX_BYTES,
  type PreviewScreencastSaveAcknowledgeRequest,
} from "@ai-sidekicks/contracts/preview/methods";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import { readArtifactWindow } from "../artifacts/payload-read.js";
import { callDaemon } from "../daemon/reply.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { chooseFiles, chooseForPage } from "./files/choose.js";
import { Downloads } from "./files/downloads.js";
import { coverPick, previewPick } from "./files/picture.js";
import { writeUpload } from "./files/upload.js";

export type { BrowserPick } from "./files/picture.js";

/** Browser capabilities bound to the current machine's lifetime. */
export interface WebFiles {
  pick(): Promise<readonly File[]>;
  upload: typeof writeUpload;
  preview: typeof previewPick;
  cover: typeof coverPick;
  chooseForPage: typeof chooseForPage;
  saveFile(save: PageSave, signal?: AbortSignal): Promise<void>;
  saveArtifact(
    bridge: PlatformBridge,
    manifest: ArtifactManifest,
    name: string,
    signal: AbortSignal,
  ): Promise<void>;
  close(): void;
}

/** Device-side write bound to its exact page, optional session and save. */
export interface PageSave extends PreviewScreencastSaveAcknowledgeRequest {
  readonly fileName: string;
  readonly folderPath?: string;
  readonly size: number;
  /** The page streams exactly this save, closing only on its last part and erroring on disconnect. */
  readonly parts?: ReadableStream<Uint8Array>;
}

/** Keep storage and object URLs private to the selected host. */
export function createWebFiles(): WebFiles {
  const lifetime = new AbortController();
  const downloads = new Downloads();
  const active = (signal?: AbortSignal): AbortSignal =>
    signal ? AbortSignal.any([signal, lifetime.signal]) : lifetime.signal;
  return {
    pick: () => chooseFiles(lifetime.signal, "selectMultiple"),
    upload: (bridge, session, file, id, signal) =>
      writeUpload(bridge, session, file, id, active(signal)),
    preview: (file, offset, signal) => previewPick(file, offset, active(signal)),
    cover: async (file, expected, boxes) => {
      lifetime.signal.throwIfAborted();
      const covered = await coverPick(file, expected, boxes);
      lifetime.signal.throwIfAborted();
      return covered;
    },
    chooseForPage: (destination, chooser, signal) =>
      chooseForPage(destination, chooser, active(signal)),
    async saveFile({ parts, fileName, size }, signal) {
      const owner = active(signal);
      if (!parts) throw new Error("Missing download stream.");
      const reader = parts.getReader();
      try {
        await downloads.save(
          {
            name: fileName,
            size,
            async next() {
              return (await reader.read()).value;
            },
          },
          owner,
        );
      } catch (error) {
        void reader.cancel().catch(() => {
          /* Keep the original transfer failure. */
        });
        throw error;
      } finally {
        reader.releaseLock();
      }
    },
    async saveArtifact(bridge, manifest, name, signal) {
      const owner = active(signal);
      let version: number | undefined;
      const { id, size } = manifest;
      const read = async (offset: number): Promise<Uint8Array | undefined> => {
        if (offset === size && version !== undefined) return undefined;
        const result = await readArtifactWindow(
          (request) => callDaemon(bridge, "artifact.read", request, { signal: owner }),
          id,
          version,
          offset,
          PREVIEW_FILE_PART_MAX_BYTES,
        );
        if (result.status === "refused") throw new RefusalError(result.refusal);
        const { reply, bytes } = result.value;
        if (
          reply.manifest.id !== id ||
          reply.manifest.sessionId !== manifest.sessionId ||
          reply.manifest.digest !== manifest.digest ||
          reply.manifest.size !== size
        )
          throw new Error("File changed.");
        version = reply.versionNumber;
        return size === 0 ? undefined : bytes;
      };
      await downloads.save({ name, size, next: read }, owner);
    },
    close() {
      lifetime.abort();
      downloads.close();
    },
  };
}
