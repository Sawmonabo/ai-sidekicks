import { useCallback, useMemo, useSyncExternalStore } from "react";
import type {
  ChangeRequestFrame,
  ChangeRequestIdentity,
  ChangeRequestReadDepth,
} from "@ai-sidekicks/contracts/git/hosting";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";
import { CHANGE_REQUEST_STREAM } from "#shared/daemon/streams.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { BridgeFeeds } from "#renderer/services/daemon/bridge-feeds.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { SharedFeed } from "#renderer/store/shared-feed.js";

interface Reading {
  readonly failed: boolean;
  readonly exhausted?: boolean;
  readonly frame?: ChangeRequestFrame;
}

const feeds = new BridgeFeeds(() => new Map<string, SharedFeed<Reading, Reading>>());

/** The header and Review share a branch feed. An explicit request stays with its repository. */
export function useChangeRequests(
  bridge: PlatformBridge,
  sessionId: SessionId | undefined,
  subject: string | ChangeRequestIdentity | undefined,
  depth: ChangeRequestReadDepth,
) {
  const clock = useClock();
  const identity = typeof subject === "object" ? subject : undefined;
  const hostKind = identity?.hostKind;
  const url = identity?.url;
  const number = identity?.number;
  const request = useMemo(
    () => (hostKind && url && number !== undefined ? { hostKind, url, number } : undefined),
    [hostKind, url, number],
  );
  const key =
    subject === undefined || sessionId === undefined
      ? undefined
      : JSON.stringify([sessionId, depth, request ?? subject]);
  const held = feeds.feedFor(bridge);
  const watch = useCallback(
    (changed: () => void) => {
      if (key === undefined || sessionId === undefined) return () => undefined;
      const reader =
        held.get(key) ??
        new SharedFeed<Reading, Reading>(
          (publish) => {
            const retries = new ReadRetries(clock);
            return openReopeningSubscription<ChangeRequestFrame>({
              signal: bridge.transportReconnect,
              subject: CHANGE_REQUEST_STREAM,
              clock,
              firstOpenFailure: "refuseAndRetry",
              retries,
              open: (deliver, ended) =>
                bridge.daemon.subscribe(
                  CHANGE_REQUEST_STREAM,
                  { sessionId, depth, ...(request && { request }) },
                  deliver,
                  ended,
                ),
              // Only the daemon may retain the last reading across a host failure.
              onFrame: (frame) => publish({ frame, failed: frame.lastReadFailedAt !== undefined }),
              onReopenRefusal: (refusal) => {
                if (refusal !== undefined)
                  publish({ failed: true, exhausted: retries.standing === "spent" });
              },
            });
          },
          {
            initial: { failed: false },
            open: () => (previous, next) => (next.frame ? next : { ...previous, ...next }),
          },
        );
      held.set(key, reader);
      const release = reader.watch(changed);
      return () => {
        release();
        if (!reader.hasReaders && held.get(key) === reader) held.delete(key);
      };
    },
    [bridge, sessionId, clock, depth, held, key, request],
  );
  const value = useSyncExternalStore(watch, () =>
    key === undefined ? undefined : held.get(key)?.state,
  );
  return {
    hostKind: value?.frame?.hostKind,
    readAt: value?.frame?.readAt,
    requests: value?.frame?.requests,
    received: value?.frame !== undefined,
    detail:
      value?.frame?.depth === "full"
        ? value.frame.requests.find((item) => item.url === url && item.number === number)
        : undefined,
    failed: value?.failed ?? false,
    retry: value?.exhausted && key ? () => held.get(key)?.reread() : undefined,
  };
}
