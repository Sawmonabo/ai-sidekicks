import { useCallback, useMemo, useRef } from "react";
import type { ReviewMenu } from "../panes.js";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { requestWords } from "#renderer/lib/change-request.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useWorkingChanges } from "#renderer/services/daemon/session/hooks/useWorkingChanges.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectOfSession } from "#renderer/store/projects/list.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { PaneLayoutStore } from "../../pane-layout/store.js";

/** Keep only line counts in the header, leaving the whole patch to the open pane. */
export function useReviewMenu(
  bridge: PlatformBridge,
  frame: WindowStore,
  layout: PaneLayoutStore,
  store: SessionStore | undefined,
  entry: SessionListEntry | undefined,
): ReviewMenu {
  const current = useLatestRef(store);
  const button = useRef<HTMLButtonElement>(null);
  const project = projectOfSession(useProjectList(projectListFeedFor(bridge)), entry);
  const sessionId =
    entry?.shape === "project" &&
    entry.workflowDefinitionId === undefined &&
    entry.sessionId === store?.sessionId
      ? entry.sessionId
      : undefined;
  const { state, read } = useWorkingChanges(bridge, store, sessionId, false);
  const scope = useReadScope(store ?? frame, sessionId);
  const host = useChangeRequests(
    bridge,
    sessionId,
    project?.vcsType === "git" ? project.projectId : undefined,
    "summary",
  );
  const newest = host.requests?.find((request) => request.state === "open");
  const summary = state.kind === "loaded" ? state.value : undefined;
  const canRetry = state.kind === "failed" && sessionId !== undefined;
  const reason =
    entry?.shape === "chat"
      ? "Chats keep files, not changes. Convert to a project to review changes."
      : canRetry
        ? undefined
        : summary === undefined
          ? "Loading…"
          : summary.files === 0
            ? "Nothing changed in this worktree yet."
            : undefined;
  const open = useCallback(
    async (requestNumber?: number) => {
      if (!store || !sessionId) return;
      const owner = scope.openRound();
      await frame.paneOpenRequests.readFileOpen(sessionId, owner.signal, async (signal) => {
        const checkout = await readSessionWorkspace(bridge, sessionId, { signal });
        if (signal.aborted || current.current !== store) return;
        if (checkout.status === "refused")
          return store.composerRequests.postLateRefusal(checkout.refusal);
        if (!checkout.value) {
          read?.refresh("user-request");
          return;
        }
        store.composerRequests.review(requestNumber === undefined ? "changes" : { requestNumber });
        const { sessionsTrackList } = frame.getState();
        if (sessionsTrackList !== undefined) frame.toggleSessionsTrackList(sessionsTrackList);
        frame.paneOpenRequests.request({
          sessionId,
          address: { kind: "diff", entity: checkout.value },
          restoreFocus: () => button.current?.focus({ preventScroll: true }),
        });
      });
    },
    [store, sessionId, bridge, current, frame, read, scope],
  );
  const toggle = useCallback(() => {
    if (canRetry) {
      read?.refresh("user-request");
      return;
    }
    const pane = layout
      .snapshot()
      .panes.find(
        (pane) =>
          pane.kind === "diff" &&
          (pane.entity?.kind === "workspace" || pane.entity?.kind === "worktree"),
      );
    if (pane) layout.close(pane.paneId);
    else void open();
  }, [canRetry, read, layout, open]);
  const words = requestWords(host.hostKind);
  return useMemo(
    () => ({
      button,
      summary,
      reason,
      canRetry,
      run: toggle,
      request: newest && {
        label: `${words.short} ${words.prefix}${newest.number}`,
        open: () => void open(newest.number),
      },
    }),
    [summary, reason, canRetry, toggle, newest, words.short, words.prefix, open],
  );
}
