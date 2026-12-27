// The composer's file staging: files dropped or pasted over the composer, or picked with Attach,
// reach the daemon as main's tokens or as streamed uploads, and it holds them with the
// session. A dropped file's token is main's; a pasted picture is written to a file first. A
// folder picked in Review enters the draft as a mention. Outside folders cannot be staged.

import { useCallback, useSyncExternalStore } from "react";

import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { DraftStore } from "#renderer/store/drafts.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { fileMention } from "#renderer/store/session/mentions.js";
import { draggedFolder } from "#renderer/store/session/folder-drag.js";
import type { ComposerHeldDraft } from "../../held-draft/holder.js";
import type { DraftLineCaret } from "../../draft-line/send/controller-contract.js";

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
  draft?: {
    readonly session: SessionStore;
    readonly draftStore: DraftStore;
    readonly draftKey: string;
    readonly heldDraft: ComposerHeldDraft;
    readonly lineCaret: DraftLineCaret;
  },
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
            ref: bridge.files ? file : () => tokenFor(bridge, file, source),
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
  const isDraggingFiles = useAttachmentDropTarget({
    region,
    onFilesChosen,
    reviewFolder: (transfer, isDrop) => {
      if (!draft || !region.current || !staging) return false;
      const { session, draftKey, draftStore, heldDraft, lineCaret } = draft;
      const folder = draggedFolder(session, transfer);
      const workspace = heldDraft.snapshot().extras.workspaceId;
      if (!folder || (workspace !== undefined && workspace !== folder.checkout.workspaceId))
        return false;
      const line = draftLineIn(region.current);
      if (!line || line.disabled || line.readOnly || line.closest("[inert]")) return false;
      if (!isDrop) return true;
      const text = draftStore.read(draftKey)?.text ?? "";
      if (line.value !== text) return false;
      const left = text.slice(0, line.selectionEnd);
      const right = text.slice(left.length);
      const before = left + (/\S$/u.test(left) ? " " : "") + fileMention(folder.path) + " ";
      const value = before + (right.startsWith(" ") ? right.slice(1) : right);
      draftStore.write(draftKey, value);
      heldDraft.updateMentions(value, { fileMentions: [folder.path] });
      lineCaret.place(
        () =>
          line.isConnected && line.value === value
            ? {
                selectionStart: before.length,
                selectionEnd: before.length,
                textLength: value.length,
              }
            : undefined,
        true,
      );
      return true;
    },
  });
  const pickFiles = useCallback(() => {
    if (staging === undefined) {
      return;
    }
    // The native picker hands keyboard focus back to the control that had it on entry.
    if (region.current) draftLineIn(region.current)?.focus({ preventScroll: true });
    staging.choose(async () => {
      if (bridge.files) {
        const files = await bridge.files.pick();
        return files.map((file) => ({ name: file.name, ref: file, sizeBytes: file.size }));
      }
      if (!bridge.native.showOpenDialog) throw new Error("Couldn't pick files.");
      return (await bridge.native.showOpenDialog({ purpose: "attachFiles" })).refs;
    });
  }, [bridge, staging, region]);
  return staging === undefined ? undefined : { staging, snapshot, isDraggingFiles, pickFiles };
}

/** The two staging calls over the daemon for one session. */
export function stagingCallsOver(bridge: PlatformBridge, sessionId: SessionId): StagingCalls {
  const files = bridge.files;
  return {
    ...(files
      ? {
          upload: (file: File, id: string, signal: AbortSignal) =>
            files.upload(bridge, sessionId, file, id, signal),
        }
      : {}),
    add: async ([first, ...rest]) =>
      await callDaemon(bridge, "session.attachment.add", { sessionId, items: [first, ...rest] }),
    remove: async (target) =>
      await callDaemon(bridge, "session.attachment.remove", { sessionId, ...target }),
  };
}

/** Main's token for one offered file: a dropped file's own, or a pasted picture written out. */
async function tokenFor(
  bridge: PlatformBridge,
  file: File,
  source: FileSource,
): Promise<FilePathRef> {
  if (source === "paste" && file.type.startsWith("image/")) {
    if (!bridge.native.savePastedImage) throw new Error("Couldn't paste this picture.");
    return await bridge.native.savePastedImage(await file.arrayBuffer());
  }
  if (!bridge.native.getDroppedFileRef) throw new Error("Couldn't use this file.");
  return await bridge.native.getDroppedFileRef(file);
}

function subscribeToNothing(): () => void {
  return () => undefined;
}

function readNothingStaging(): ComposerStagingSnapshot {
  return NOTHING_STAGING;
}
