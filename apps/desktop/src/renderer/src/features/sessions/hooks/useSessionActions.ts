import { createContext, useContext, useLayoutEffect, useMemo, useRef, useState } from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionGroupId } from "@ai-sidekicks/contracts/session/groups";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { isRetiredSession } from "../rows/lifecycle.js";
import type { SessionStart } from "../start.js";

/** One field at a time, on the row that opened it or in the header of the addressed view. */
export type SessionEdit =
  | { kind: "rename"; sessionId: SessionId; source: "header" | "row" }
  | { kind: "convert"; sessionId: SessionId; source: "header" | "row"; initialPath?: string }
  | { kind: "newGroup"; row: Extract<SessionListEntry, { shape: "project" }> }
  | { kind: "renameGroup"; groupId: SessionGroupId };

interface SessionActions extends Pick<SessionStart["context"], "bridge" | "frameStore"> {
  readonly edit: SessionEdit | undefined;
  readonly setEdit: React.Dispatch<React.SetStateAction<SessionEdit | undefined>>;
  readonly dragging: React.RefObject<SessionListEntry | undefined>;
  readonly perform: (request: Promise<DaemonReply<unknown>>) => void;
}

/** The session header and list share one edit and the window's refusal banner. */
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
        sessionStoreRegistry.close(sessionId);
        if (next === undefined) {
          const composer = findComposerRenderers();
          if (composer !== undefined) draftStore.clear(composer.draftKey(sessionId));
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
        const refusal = sessionStoreRegistry.requestRefresh(sessionId, "user-request");
        if (refusal !== undefined) frameStore.raiseRefusalBanner(refusal);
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
      perform(request: Promise<DaemonReply<unknown>>) {
        void request.then((reply) => {
          if (reply.status === "refused") {
            frameStore.raiseRefusalBanner(reply.refusal);
          }
        });
      },
    }),
    [bridge, frameStore, edit],
  );
}
