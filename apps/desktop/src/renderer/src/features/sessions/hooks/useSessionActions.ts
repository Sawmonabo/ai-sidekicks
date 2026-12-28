import {
  createContext,
  useCallback,
  useContext,
  useLayoutEffect,
  useMemo,
  useRef,
  useState,
} from "react";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import type { SessionGroupId } from "@ai-sidekicks/contracts/session/groups";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { DaemonParams } from "#shared/daemon/method-bindings.js";

import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { findComposerRenderers } from "#renderer/registries/composer/registry.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { sessionDirectoryFeedFor } from "#renderer/services/daemon/session/list-feed.js";
import { useAttention } from "#renderer/store/attention/hooks/useAttention.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import { useMainProcessState } from "#renderer/store/window/hooks/useMainProcessState.js";
import { serviceBootStageOf } from "#renderer/store/window/main-process-state.js";
import {
  canConvertSession,
  canEditSession,
  canInspectTransfer,
  isRetiredSession,
  listedSessionOf,
  type SessionDirectoryState,
} from "#renderer/store/session/directory/state.js";
import { canDeleteSession } from "../rows/lifecycle.js";
import type { SessionStart } from "../start.js";

/** One field at a time, on the row that opened it or in the header of the addressed view. */
export type SessionEdit =
  | { kind: "rename"; sessionId: SessionId; source: "header" | "row" }
  | { kind: "transfer"; sessionId: SessionId }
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

interface SessionActions extends Pick<
  SessionStart["context"],
  "bridge" | "frameStore" | "sessionStoreRegistry"
> {
  readonly isServiceUnreachable: boolean;
  readonly isDirectoryCurrent: () => boolean;
  readonly canApplyEdit: (edit: SessionEdit) => boolean;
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
  const feed = sessionDirectoryFeedFor(bridge);
  const { connection } = useMainProcessState(frameStore);
  const isServiceUnreachable =
    connection.kind !== "unreported" && serviceBootStageOf(connection) !== "answered";
  const isDirectoryCurrent = useCallback(
    () => !isServiceUnreachable && sessionDirectoryFeeds.isCurrent(feed, directory),
    [feed, directory, isServiceUnreachable],
  );
  const canApplyEdit = useCallback(
    (target: SessionEdit) => isDirectoryCurrent() && matchesEditTarget(target, directory),
    [directory, isDirectoryCurrent],
  );
  const previousFeed = useRef(feed);
  const previous = useRef<readonly SessionListEntry[]>([]);
  const [edit, setEdit] = useState<SessionEdit>();
  const dragging = useRef<SessionListEntry | undefined>(undefined);
  useLayoutEffect(() => {
    if (feed !== previousFeed.current) {
      previousFeed.current = feed;
      previous.current = [];
      dragging.current = undefined;
      setEdit(undefined);
    }
    if (directory.status !== "served" || !isDirectoryCurrent()) {
      dragging.current = undefined;
      return;
    }
    const last = previous.current;
    previous.current = directory.sessions;
    const current = new Map(directory.sessions.map((row) => [row.sessionId, row]));
    // A replacement can revoke an edit without changing the row's id or lifecycle state.
    setEdit((held) => (held && matchesEditTarget(held, directory) ? held : undefined));
    for (const { sessionId, state, historyDamage, frozen } of last) {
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
      } else if (
        ((historyDamage !== undefined && next.historyDamage === undefined) ||
          (frozen && !next.frozen)) &&
        sessionStoreRegistry.has(sessionId)
      ) {
        sessionStoreRegistry.requestRefresh(sessionId, "user-request");
      }
    }
  }, [directory, feed, frameStore, sessionStoreRegistry, draftStore, isDirectoryCurrent]);
  // Registered commands outlive a directory update. Keep their dispatch stable and check
  // the last committed listing when they run.
  const committed = useLatestRef({ feed, isDirectoryCurrent, directory, canApplyEdit });
  const dispatch = useMemo<Pick<SessionActions, "setEdit" | "perform">>(
    () => ({
      setEdit(next) {
        // A retained editor can always be dismissed, even while the list is offline.
        if (
          typeof next !== "object" ||
          (committed.current.feed === feed && committed.current.canApplyEdit(next))
        )
          setEdit(next);
      },
      perform<Method extends keyof typeof ACTS>(
        method: Method,
        request: DaemonParams<Method>,
        local?: LocalAnswer,
      ): boolean {
        if (committed.current.feed !== feed || !committed.current.isDirectoryCurrent())
          return false;
        const sessionId = "sessionId" in request ? request.sessionId : undefined;
        if (sessionId !== undefined) {
          const row = listedSessionOf(committed.current.directory, sessionId);
          if (!row || row.frozen) return false;
          if (method === "session.recovery.delete") {
            if (!canDeleteSession(row)) return false;
          } else if (method === "session.recovery.continue") {
            if (row.historyDamage?.state !== "degraded") return false;
          } else if (method === "session.reactivate") {
            if (row.state !== "archived" || row.historyDamage) return false;
          } else if (!canEditSession(row)) return false;
        }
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
    [bridge, frameStore, committed, feed],
  );
  return useMemo(
    () => ({
      bridge,
      frameStore,
      sessionStoreRegistry,
      edit,
      dragging,
      isDirectoryCurrent,
      canApplyEdit,
      isServiceUnreachable,
      ...dispatch,
    }),
    [
      bridge,
      frameStore,
      sessionStoreRegistry,
      edit,
      isDirectoryCurrent,
      canApplyEdit,
      isServiceUnreachable,
      dispatch,
    ],
  );
}

function matchesEditTarget(edit: SessionEdit, directory: SessionDirectoryState): boolean {
  if (directory.status !== "served") return false;
  if (edit.kind === "renameGroup")
    return directory.sessions.some(
      (row) =>
        row.shape === "project" && row.group?.groupId === edit.groupId && !isRetiredSession(row),
    );
  const row = listedSessionOf(
    directory,
    edit.kind === "newGroup" ? edit.row.sessionId : edit.sessionId,
  );
  if (!row) return false;
  if (edit.kind === "transfer") return canInspectTransfer(row);
  if (edit.kind === "convert") return canConvertSession(row);
  return (
    canEditSession(row) &&
    (edit.kind !== "newGroup" || (row.shape === "project" && row.projectId === edit.row.projectId))
  );
}
