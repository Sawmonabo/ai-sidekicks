// The composer's file staging: files dropped or pasted over the composer, or picked with Attach,
// reach the daemon as main's tokens for their paths, and the daemon copies and holds them with the
// session. A dropped file's token is main's; a pasted picture is written to a file first. A
// dropped folder is never offered, since an agent reads a folder where it is.

import { useCallback, useSyncExternalStore } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import type { FilePathRef } from "#shared/preload-api.js";
import { draftLineIn } from "../../draft-line/caret.js";
import {
  type ComposerStaging,
  NOTHING_STAGING,
  type ComposerStagingSnapshot,
  type StagingCalls,
} from "../staging.js";
import {
  useAttachmentDropTarget,
  type ChosenFile,
  type FileSource,
} from "./useAttachmentDropTarget.js";

/** What the strip draws and the acts it offers, and whether a file drag is over the composer. */
export interface ComposerStagingBinding {
  readonly staging: ComposerStaging;
  readonly snapshot: ComposerStagingSnapshot;
  readonly isDraggingFiles: boolean;
  /** Open the system's file picker and stage what the person picks. */
  readonly pickFiles: () => void;
}

/** Route drop, paste and Attach to the same view's staging, including before its first send. */
export function useComposerStaging(
  bridge: PlatformBridge,
  staging: ComposerStaging | undefined,
  region: React.RefObject<HTMLElement | null>,
): ComposerStagingBinding | undefined {
  const snapshot = useSyncExternalStore(
    staging?.subscribe ?? subscribeToNothing,
    staging?.snapshot ?? readNothingStaging,
  );
  const onFilesChosen = useCallback(
    (chosen: readonly ChosenFile[], source: FileSource) => {
      if (staging === undefined) {
        return;
      }
      staging.stage(
        chosen
          .filter((each) => !each.isFolder)
          .map(({ file }) => ({
            name: file.name,
            sizeBytes: file.size,
            ref: () => tokenFor(bridge, file, source),
          })),
        chosen
          .filter((each) => each.isFolder)
          .map(({ file }) => ({
            name: file.name,
            cause: { kind: "folder" },
          })),
      );
    },
    [bridge, staging],
  );
  const isDraggingFiles = useAttachmentDropTarget({ region, onFilesChosen });
  const pickFiles = useCallback(() => {
    if (staging === undefined) {
      return;
    }
    // The native picker hands keyboard focus back to the control that had it on entry.
    if (region.current) draftLineIn(region.current)?.focus({ preventScroll: true });
    staging.choose(
      async () => (await bridge.native.showOpenDialog({ purpose: "attachFiles" })).refs,
    );
  }, [bridge, staging, region]);
  return staging === undefined ? undefined : { staging, snapshot, isDraggingFiles, pickFiles };
}

/** The two staging calls over the daemon for one session. */
export function stagingCallsOver(bridge: PlatformBridge, sessionId: SessionId): StagingCalls {
  return {
    add: async ([first, ...rest]) =>
      await callDaemon(bridge, "session.attachment.add", {
        sessionId,
        items: [
          { kind: "file", ...first },
          ...rest.map((item) => ({ kind: "file" as const, ...item })),
        ],
      }),
    remove: async (artifactId) =>
      await callDaemon(bridge, "session.attachment.remove", { sessionId, artifactId }),
  };
}

/** Main's token for one offered file: a dropped file's own, or a pasted picture written out. */
async function tokenFor(
  bridge: PlatformBridge,
  file: File,
  source: FileSource,
): Promise<FilePathRef> {
  return source === "paste" && file.type.startsWith("image/")
    ? await bridge.native.savePastedImage(await file.arrayBuffer())
    : await bridge.native.getDroppedFileRef(file);
}

function subscribeToNothing(): () => void {
  return () => undefined;
}

function readNothingStaging(): ComposerStagingSnapshot {
  return NOTHING_STAGING;
}
