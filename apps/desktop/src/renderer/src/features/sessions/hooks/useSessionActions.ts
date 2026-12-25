import { createContext, useContext, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionGroupId } from "@ai-sidekicks/contracts/session/groups";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { DaemonParams } from "#shared/daemon/method-bindings.js";

import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { isRetiredSession } from "../rows/lifecycle.js";
import type { SessionStart } from "../start.js";

/** One field at a time, on the row that opened it or in the header of the addressed view. */
export type SessionEdit =
  | { kind: "rename"; sessionId: SessionId; source: "header" | "row" }
  | { kind: "convert"; sessionId: SessionId; source: "header" | "row"; initialPath?: string }
  | { kind: "newGroup"; row: Extract<SessionListEntry, { shape: "project" }> }
  | { kind: "renameGroup"; groupId: SessionGroupId };

// The header, row and drag gesture all use the same words for the same press.
const ACTS = {
  "session.pin": "pin session",
  "session.unpin": "unpin session",
  "session.mute": "mute notifications",
  "session.unmute": "unmute notifications",
  "session.archive": "archive session",
  "session.reactivate": "unarchive session",
  "session.close": "close session",
  "session.recovery.delete": "delete session",
  "session.recovery.continue": "continue from here",
  "session.group.move": "move session",
  "session.group.ungroup": "ungroup sessions",
};

type LocalAnswer = (answer: Refusal | undefined) => boolean;

interface SessionActions extends Pick<SessionStart["context"], "bridge" | "frameStore"> {
  readonly edit: SessionEdit | undefined;
  readonly setEdit: React.Dispatch<React.SetStateAction<SessionEdit | undefined>>;
  readonly dragging: React.RefObject<SessionListEntry | undefined>;
  perform<Method extends keyof typeof ACTS>(
    method: Method,
    request: DaemonParams<Method>,
    local?: LocalAnswer,
  ): boolean;
}

/** The session header and list share one edit and one dispatch for actions without an editor. */
export const SessionActionsContext: React.Context<SessionActions | undefined> = createContext<
  SessionActions | undefined
>(undefined);

/** Read the controls of the window the person acted in. */
export function useSessionActions(): SessionActions {
  const actions = useContext(SessionActionsContext);
  if (actions === undefined) {
    throw new Error("No session actions are registered for this view.");
  }
  return actions;
}

/** Release views only on a change to a complete list, so a later deliberate read stays open. */
export function useWindowSessionActions({
  bridge,
  frameStore,
  sessionStoreRegistry,
  draftStore,
}: SessionStart["context"]): SessionActions {
  const { directory } = useAttention();
  const previous = useRef<readonly SessionListEntry[]>([]);
  const [edit, setEdit] = useState<SessionEdit>();
  const dragging = useRef<SessionListEntry | undefined>(undefined);
  useLayoutEffect(() => {
    if (directory.status !== "served") {
      return;
    }
    const last = previous.current;
    previous.current = directory.sessions;
    const current = new Map(directory.sessions.map((row) => [row.sessionId, row]));
    for (const { sessionId, state, historyDamage } of last) {
      const next = current.get(sessionId);
      if (next === undefined || (next.state !== state && isRetiredSession(next))) {
        frameStore.dropSessionView(sessionId);
        // A retired session still owns its unsent draft and any message on the way back.
        if (next === undefined) {
          sessionStoreRegistry.close(sessionId);
          frameStore.toasts.forgetSession(sessionId);
          const composer = findComposerRenderers();
          if (composer !== undefined) draftStore.forgetSession(composer.draftKey(sessionId));
        }
        setEdit((held) => {
          if (held === undefined || held.kind === "renameGroup") return held;
          const editingId = held.kind === "newGroup" ? held.row.sessionId : held.sessionId;
          return editingId === sessionId ? undefined : held;
        });
      } else if (
        historyDamage !== undefined &&
        next.historyDamage === undefined &&
        sessionStoreRegistry.has(sessionId)
      ) {
        sessionStoreRegistry.requestRefresh(sessionId, "user-request");
      }
    }
  }, [directory, frameStore, sessionStoreRegistry, draftStore]);
  return useMemo(
    () => ({
      bridge,
      frameStore,
      edit,
      setEdit,
      dragging,
      perform<Method extends keyof typeof ACTS>(
        method: Method,
        request: DaemonParams<Method>,
        local?: LocalAnswer,
      ): boolean {
        const sessionId = "sessionId" in request ? request.sessionId : undefined;
        const groupId = "sessionId" in request ? undefined : request.groupId;
        // Delete and Continue are mutually exclusive, including across the menu and the header.
        // A later move may choose a different group while the first move is still settling.
        const recovery =
          method === "session.recovery.delete" || method === "session.recovery.continue";
        const actions = frameStore.toasts.pendingActs(sessionId);
        const key = JSON.stringify([recovery ? "recovery" : method, groupId]);
        const claim =
          method === "session.group.move"
            ? actions.supersedeAndClaim(frameStore, key)
            : actions.claim(frameStore, key);
        if (!claim) return false;
        void callDaemon(bridge, method, request).then((reply) => {
          if (!claim.isCurrent) return;
          claim.release();
          const refusal = reply.status === "refused" ? reply.refusal : undefined;
          const act = ACTS[method];
          const drawn = local?.(refusal && { ...refusal, detail: refusedActWords(act, refusal) });
          frameStore.reportAct(act, drawn ? undefined : refusal, sessionId, groupId);
        });
        return true;
      },
    }),
    [bridge, frameStore, edit],
  );
}
