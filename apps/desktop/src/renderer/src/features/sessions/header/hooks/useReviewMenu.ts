import { useCallback, useEffect, useMemo, useRef } from "react";
import type { SubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { ReviewMenu } from "../panes.js";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { requestIdentity, requestWords } from "#renderer/lib/change-request.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useWorkingChanges } from "#renderer/services/daemon/session/hooks/useWorkingChanges.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import { openReview } from "#renderer/services/daemon/session/open-changes.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectOfSession } from "#renderer/store/projects/list.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import { useSessionViews } from "#renderer/store/window/hooks/useSessionViews.js";
import type { PaneLayoutStore } from "../../pane-layout/store.js";

/** Keep only line counts in the header, leaving the whole patch to the open pane. */
export function useReviewMenu(
  bridge: PlatformBridge,
  frame: WindowStore,
  layout: PaneLayoutStore,
  store: SessionStore | undefined,
  entry: SessionListEntry | undefined,
  isDirectoryCurrent: (() => boolean) | undefined,
  copies: SubjectScopedState<boolean>,
): ReviewMenu {
  const button = useRef<HTMLButtonElement>(null);
  const project = projectOfSession(useProjectList(projectListFeedFor(bridge)), entry);
  const sessionId =
    entry?.shape === "project" &&
    entry.workflowDefinitionId === undefined &&
    entry.sessionId === store?.sessionId
      ? entry.sessionId
      : undefined;
  const { state, refresh, retry } = useWorkingChanges(bridge, store, sessionId, false);
  const current = useLatestRef({ store, sessionId, isDirectoryCurrent });
  const canReview = useCallback(() => {
    const latest = current.current;
    return (
      !!sessionId &&
      latest.sessionId === sessionId &&
      latest.store === store &&
      latest.isDirectoryCurrent?.() === true
    );
  }, [current, sessionId, store]);
  const { isCommandTarget } = useSessionViews();
  const scope = useReadScope(store ?? frame, isCommandTarget ? sessionId : undefined);
  const host = useChangeRequests(
    bridge,
    sessionId,
    project?.vcsType === "git" ? project.repoMountId : undefined,
    "summary",
  );
  const newest = requestIdentity(
    host.hostKind,
    host.requests?.find((request) => request.state === "open"),
  );
  const summary = state.kind === "loaded" ? state.value : undefined;
  const failure = state.kind === "failed" ? "Couldn't load review" : undefined;
  const reason =
    entry?.shape === "chat"
      ? "Chats keep files, not changes. Convert to a project to review changes."
      : retry
        ? undefined
        : summary === undefined
          ? (failure ?? "Loading…")
          : summary.files === 0 && project?.vcsType !== "git"
            ? "Nothing changed in this worktree yet."
            : undefined;
  const open = useCallback(
    async (destination: Parameters<typeof openReview>[4]) => {
      if (!store || !sessionId || !canReview()) return;
      const owner = scope.openRound();
      const { lastOpened, focusedPaneId } = layout.snapshot();
      const { sessionsTrackList, isModalDialogOpen } = frame.getState();
      const document = button.current?.ownerDocument;
      const origin = document?.activeElement;
      const refusal = await openReview(bridge, store, frame, owner.signal, destination, {
        isCurrent: () => {
          const latest = layout.snapshot();
          if (
            !owner.isCurrent ||
            !canReview() ||
            frame.getState().sessionsTrackList !== sessionsTrackList ||
            latest.lastOpened !== lastOpened ||
            (focusedPaneId !== undefined && latest.focusedPaneId !== focusedPaneId)
          )
            return false;
          return (
            document?.activeElement === origin ||
            (isModalDialogOpen && (!origin?.isConnected || origin === document?.body))
          );
        },
        restoreFocus: () => button.current?.focus({ preventScroll: true }),
        refresh,
      });
      if (owner.isCurrent && canReview()) frame.reportAct("open Review", refusal, sessionId);
    },
    [store, sessionId, bridge, canReview, frame, layout, refresh, scope],
  );
  const { value: pending, publish } = copies;
  useEffect(() => {
    if (!pending) return;
    if (store && isCommandTarget && entry?.shape === "chat") return;
    publish(false);
    if (isCommandTarget && canReview()) void open("changes");
  }, [pending, publish, store, isCommandTarget, entry, canReview, open]);

  const toggle = useCallback(() => {
    if (reason !== undefined || !canReview()) return;
    if (retry) {
      retry();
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
    else void open("resume");
  }, [reason, retry, layout, open, canReview]);
  const words = requestWords(host.hostKind);
  return useMemo(
    () => ({
      button,
      summary,
      reason,
      failure: failure ? { label: failure, retry: retry ? toggle : undefined } : undefined,
      run: toggle,
      request: newest && {
        label: `${words.short} ${words.prefix}${newest.number}`,
        open: () => void open({ request: newest }),
      },
    }),
    [summary, reason, failure, retry, toggle, newest, words.short, words.prefix, open],
  );
}
