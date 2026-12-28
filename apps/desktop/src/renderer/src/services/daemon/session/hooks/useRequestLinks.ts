import { useCallback } from "react";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import type { GitChangeRequestLinksResponse } from "@ai-sidekicks/contracts/git/links";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { PushDrivenRead } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { RestoredReview } from "#renderer/store/window/store.js";

/** The local projection includes requests opened before the visible conversation history. */
export function useRequestLinks(
  bridge: PlatformBridge,
  session: SessionStore,
  sessionId: SessionId,
  enabled: boolean,
  takeLinks?: RestoredReview["takeLinks"],
): {
  readonly links: GitChangeRequestLinksResponse["links"] | undefined;
  readonly failed: boolean;
  readonly retry: (() => void) | undefined;
  readonly refresh: () => void;
} {
  const clock = useClock();
  const { read, state } = useWindowTriggeredRead(
    bridge.transportReconnect,
    session,
    enabled ? sessionId : undefined,
    () =>
      enabled
        ? new PushDrivenRead<GitChangeRequestLinksResponse>({
            clock,
            origin: "request-links",
            shouldRetryFailedReads: true,
            subscribe: (refresh) =>
              subscribeToSessionEventKinds(
                session,
                ["git.settled", "session.notice.posted", "worktree.retired"],
                refresh,
              ),
            read: async (signal, reasons) => {
              const saved = reasons.includes("subscribe")
                ? takeLinks?.(bridge.transportReconnect.connection, sessionId)
                : undefined;
              return (
                saved ??
                unwrapDaemonReply(
                  await callDaemon(bridge, "git.changeRequest.links", { sessionId }, { signal }),
                )
              );
            },
          })
        : undefined,
  );
  const refresh = useCallback(() => read?.refresh("terminal-event"), [read]);
  return {
    links: state.kind === "loaded" ? state.value.links : undefined,
    failed: state.kind === "failed",
    retry:
      state.kind === "failed" && state.retryStanding === "spent"
        ? () => read?.refresh("user-request")
        : undefined,
    refresh,
  };
}
