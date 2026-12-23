import { useCallback } from "react";
import type { GitDiffSummaryResponse } from "@ai-sidekicks/contracts/git/local";
import type { SessionListEntry } from "@ai-sidekicks/contracts/session/directory";
import { WORKING_FOLDER_STREAM } from "#shared/daemon/streams.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import { requestWords } from "#renderer/lib/change-request.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { projectListFeedFor } from "#renderer/services/daemon/project-list.js";
import { useChangeRequests } from "#renderer/services/daemon/session/hooks/useChangeRequests.js";
import { readSessionWorkspace } from "#renderer/services/daemon/session/workspace.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { useProjectList } from "#renderer/store/projects/hooks/useProjectList.js";
import { projectOfSession } from "#renderer/store/projects/list.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { PaneLayoutStore } from "../../pane-layout/store.js";

/** The header button and the command share the same checkout and availability. */
export interface ReviewMenu {
  readonly summary: GitDiffSummaryResponse | undefined;
  readonly reason: string | undefined;
  readonly toggle: () => void;
  readonly request: { readonly label: string; readonly open: () => void } | undefined;
}

/** Keep only line counts in the header, leaving the whole patch to the open pane. */
export function useReviewMenu(
  bridge: PlatformBridge,
  frame: WindowStore,
  layout: PaneLayoutStore,
  store: SessionStore | undefined,
  entry: SessionListEntry | undefined,
): ReviewMenu {
  const clock = useClock();
  const current = useLatestRef(store);
  const project = projectOfSession(useProjectList(projectListFeedFor(bridge)), entry);
  const sessionId =
    entry?.shape === "project" &&
    entry.workflowDefinitionId === undefined &&
    entry.sessionId === store?.sessionId
      ? entry.sessionId
      : undefined;
  const { state, read } = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    sessionId,
    () =>
      sessionId === undefined
        ? undefined
        : new PushDrivenRead<GitDiffSummaryResponse>({
            clock,
            origin: "review-summary",
            shouldRetryFailedReads: true,
            read: async (signal) =>
              unwrapDaemonReply(
                await callDaemon(bridge, "git.diff.summary", { sessionId }, { signal }),
              ),
            subscribe: (refresh) =>
              openReopeningSubscription({
                signal: bridge.transportReconnect,
                subject: WORKING_FOLDER_STREAM,
                clock,
                open: (deliver, ended) =>
                  bridge.daemon.subscribe(WORKING_FOLDER_STREAM, { sessionId }, deliver, ended),
                onFrame: refresh,
                onReopened: refresh,
              }),
          }),
  );
  const host = useChangeRequests(
    bridge,
    sessionId,
    project?.vcsType === "git" ? project.projectId : undefined,
    "summary",
  );
  const newest = host.requests?.find((request) => request.state === "open");
  const summary = state.kind === "loaded" ? state.value : undefined;
  const reason =
    entry?.shape === "chat"
      ? "Chats keep files, not changes. Convert to a project to review changes."
      : state.kind === "failed"
        ? "Couldn't load review · Try again"
        : summary === undefined
          ? "Loading…"
          : summary.files === 0
            ? "Nothing changed in this worktree yet."
            : undefined;
  const open = useCallback(
    async (requestNumber?: number) => {
      if (!store || !sessionId) return;
      const checkout = await readSessionWorkspace(bridge, sessionId);
      if (current.current !== store) return;
      if (checkout.status === "refused")
        return store.composerRequests.postLateRefusal(checkout.refusal);
      if (!checkout.value) {
        read?.refresh("user-request");
        return;
      }
      if (requestNumber !== undefined) store.composerRequests.review({ requestNumber });
      const { sessionsTrackList } = frame.getState();
      if (sessionsTrackList !== undefined) frame.toggleSessionsTrackList(sessionsTrackList);
      frame.paneOpenRequests.request({
        sessionId,
        address: { kind: "diff", entity: checkout.value },
      });
    },
    [store, sessionId, bridge, current, frame, read],
  );
  const toggle = useCallback(() => {
    if (state.kind === "failed") read?.refresh("user-request");
    if (reason !== undefined) return;
    const pane = layout.snapshot().panes.find((pane) => pane.kind === "diff");
    if (pane) layout.close(pane.paneId);
    else void open();
  }, [state.kind, read, reason, layout, open]);
  const words = requestWords(host.hostKind);
  return {
    summary,
    reason,
    toggle,
    request: newest && {
      label: `${words.short} ${words.prefix}${newest.number}`,
      open: () => void open(newest.number),
    },
  };
}
