// One session's held draft, followed from the daemon and saved to it for as long as the composer
// is mounted: leaving the session unmounts the holder and saves at once, and so does the window
// closing.

import { useEffect, useMemo, useSyncExternalStore } from "react";
import type { ChildHandle } from "@ai-sidekicks/contracts/agent/tree";

import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import type { Clock } from "#renderer/lib/clock.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { followSessionDraft } from "#renderer/services/daemon/session-draft.js";
import { heldIdAsWireId, readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { temporaryInput, type DraftStore } from "#renderer/store/drafts.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { canEditSession, listedSessionOf } from "#renderer/store/session/directory/state.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import { stagingCallsOver } from "../attachments/hooks/useComposerStaging.js";
import { ComposerStaging } from "../attachments/staging.js";
import { composerDraftKey, steerDraftKey } from "../draft-line/draft-key.js";
import type { DraftLineCaret } from "../draft-line/send/controller-contract.js";
import { readSendReceipts } from "../draft-line/send/dispatch.js";
import { ComposerHeldDraft } from "../held-draft/holder.js";
import type { HeldDraftReading } from "../held-draft/files.js";

/** The holder of one session's held draft, and what it holds now. */
export interface HeldDraftBinding extends SessionComposition {
  readonly reading: HeldDraftReading;
}

/** The session's message and copying files, retained while the view is away. */
export interface SessionComposition {
  readonly heldDraft: ComposerHeldDraft;
  readonly staging: ComposerStaging | undefined;
}

const COMPOSITION = new HeldValueKey<SessionComposition>();

/** The first press and the mounted composer share one owner for each session's files. */
export function sessionComposition(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
  draftStore: DraftStore,
  clock: Clock,
  child?: string,
): SessionComposition {
  return sessionStore.heldValues.valueOf(COMPOSITION, () => {
    const sessionId = readSessionId(sessionStore.sessionId);
    const childHandle = child === undefined ? undefined : heldIdAsWireId<ChildHandle>(child);
    const draftKey =
      child === undefined
        ? composerDraftKey(sessionStore.sessionId)
        : steerDraftKey(sessionStore.sessionId, child);
    const heldDraft: ComposerHeldDraft = new ComposerHeldDraft({
      draftStore,
      draftKey,
      ...(sessionId === undefined
        ? {}
        : {
            saving: {
              clock,
              follow: (take) => followSessionDraft(bridge, sessionId, childHandle, clock, take),
              takeEditedPress: (held) => sessionStore.sentMessages.takeEditedPress(held),
              save: async (draft, expectedRevision, unanswered) => {
                // A reopened draft has no local press history. Never persist a confirmed
                // message as fresh input while reconnecting or closing the window.
                if (unanswered.length > 0) {
                  const { confirmed, refusal } = await readSendReceipts(bridge, unanswered);
                  if (confirmed.size > 0) {
                    sessionStore.sentMessages.confirm(confirmed);
                    return undefined;
                  }
                  // A second press or a draft stream update may have changed ownership.
                  if (!heldDraft.matchesSave(draft, unanswered)) return undefined;
                  if (refusal) return { status: "refused", refusal };
                }
                return callDaemon(bridge, "session.draft.update", {
                  sessionId,
                  ...(childHandle === undefined ? {} : { childHandle }),
                  draft,
                  expectedRevision,
                });
              },
            },
          }),
    });
    const staging =
      sessionId === undefined || child !== undefined
        ? undefined
        : new ComposerStaging(stagingCallsOver(bridge, sessionId), heldDraft, () =>
            crypto.randomUUID(),
          );
    const input = temporaryInput(sessionStore.heldValues);
    input.draft = () => (heldDraft.hasUnsavedChanges ? draftStore.read(draftKey)?.text : undefined);
    input.hasChanges = () =>
      sessionId === undefined
        ? hasDraft(heldDraft, staging)
        : heldDraft.hasUnsavedChanges || hasPendingFiles(staging);
    sessionStore.composerRequests.holdDraft({
      canAppend: () => {
        if (sessionId === undefined) return true;
        const directory = sessionDirectoryFeeds.stateOf(sessionDirectoryFeedFor(bridge));
        const row = listedSessionOf(directory, sessionId, "lastListed");
        return !!row && canEditSession(row);
      },
      flush: async () => (heldDraft.hasUnsavedChanges ? heldDraft.flush() : undefined),
      restoreMessage: (handBack) => heldDraft.restoreMessage(handBack),
      hasAttachment: (id) => heldDraft.hasAttachment(id),
      subscribe: heldDraft.subscribe,
      hasDraft: () => hasDraft(heldDraft, staging),
      dispose: () => heldDraft.dispose(),
    });
    return { heldDraft, staging };
  });
}

/** Contents being copied still need protection from an automatic restore. */
export function hasDraft(held: ComposerHeldDraft, staging: ComposerStaging | undefined): boolean {
  return held.hasContent || hasPendingFiles(staging);
}

/** Follow the open session's draft for the life of this composer. */
export function useHeldDraft(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
  draftStore: DraftStore,
  lineCaret: DraftLineCaret,
  child?: string,
): HeldDraftBinding {
  const clock = useClock();
  const ownerWindow = useOwnerWindow();
  const { sessionId } = sessionStore;
  const { heldDraft, staging } = useMemo(
    () => sessionComposition(bridge, sessionStore, draftStore, clock, child),
    [bridge, clock, draftStore, sessionStore, child],
  );
  useEffect(() => {
    const wireSessionId = readSessionId(sessionId);
    if (wireSessionId === undefined) {
      return undefined;
    }
    heldDraft.start();
    const saveOnClose = (): void => {
      heldDraft.saveNow();
    };
    ownerWindow.addEventListener("pagehide", saveOnClose);
    return () => {
      ownerWindow.removeEventListener("pagehide", saveOnClose);
      heldDraft.stop();
    };
  }, [bridge, sessionId, heldDraft, ownerWindow]);
  const reading = useSyncExternalStore(heldDraft.subscribe, heldDraft.snapshot);
  useEffect(() => {
    if (heldDraft.hasReturnedCaret) {
      lineCaret.place(() =>
        sessionStore.composerRequests.editSnapshot() === undefined
          ? heldDraft.takeReturnedCaret()
          : undefined,
      );
    }
  }, [heldDraft, lineCaret, reading, sessionStore]);
  return { heldDraft, staging, reading };
}

function hasPendingFiles(staging: ComposerStaging | undefined): boolean {
  return (staging?.snapshot().pending.length ?? 0) > 0 || staging?.picking !== undefined;
}
