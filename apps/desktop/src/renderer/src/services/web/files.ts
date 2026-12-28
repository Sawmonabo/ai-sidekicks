// A browser owns its selected files and completed downloads for one machine view.
// Only a session or an authorized page may take a pick. No filesystem path crosses the wire.
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import {
  PREVIEW_FILE_PART_MAX_BYTES,
  type PreviewScreencastSaveAcknowledgeRequest,
} from "@ai-sidekicks/contracts/preview/methods";
import { RefusalError } from "#renderer/lib/refusal/contract.js";
import {
  matchesSelectedArtifact,
  readArtifactWindow,
  type ArtifactReadCall,
  type SelectedArtifact,
} from "../artifacts/payload-read.js";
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
    exportSessionId: SessionId,
    selected: SelectedArtifact,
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
    async saveArtifact(bridge, exportSessionId, selected, name, signal) {
      const owner = active(signal);
      const {
        manifest: { id: artifactId, size },
        versionNumber: version,
      } = selected;
      const read: ArtifactReadCall = (request) =>
        callDaemon(bridge, "artifact.read", { ...request, exportSessionId }, { signal: owner });
      await downloads.save(
        {
          name,
          size,
          async next(offset) {
            // Even an empty file needs a served range containing its zero bytes.
            if (offset === size && size !== 0) return undefined;
            const result = await readArtifactWindow(
              read,
              artifactId,
              version,
              offset,
              PREVIEW_FILE_PART_MAX_BYTES,
              selected,
            );
            if (result.status === "refused") throw new RefusalError(result.refusal);
            return size === 0 ? undefined : result.value.bytes;
          },
          async confirm() {
            const result = await read({ artifactId, version, payloadSelection: { kind: "none" } });
            if (result.status === "refused") throw new RefusalError(result.refusal);
            if (!matchesSelectedArtifact(result.value, selected)) throw new Error("File changed.");
          },
        },
        owner,
      );
    },
    close() {
      lifetime.abort();
      downloads.close();
    },
  };
}
