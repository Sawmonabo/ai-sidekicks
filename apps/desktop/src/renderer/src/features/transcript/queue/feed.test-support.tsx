// Shared fixtures for the queue-feed suites: row shapes, stubbed calls, a probe and the mounts.

import { useEffect, type ReactElement } from "react";
import { act, render } from "@testing-library/react";
import type {
  AgentQueueItemCancelRequest,
  AgentQueueItemCreateRequest,
  AgentQueueItemReorderRequest,
  QueueItemId,
  QueueItemSummary,
  RunQueueStreamFrame,
} from "@ai-sidekicks/contracts/run/queue";
import { encodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";

import { bridgeWrapper } from "#test/helpers/app/frame-fixtures.js";
import { createFixture } from "#test/helpers/fixture/bridge.js";
import { settleScheduledRead } from "#test/helpers/scheduled-read.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useQueueFeed } from "./feed.js";
import type { QueueCalls, QueueFeed } from "./reading.js";

/** The session most cases read. */
export const SESSION_ID = "0a1b2c3d-4e5f-4061-8273-9a4b5c6d7e8f";
/** A second session, for cases that need two readings apart. */
export const SECOND_SESSION_ID = "8b7a6959-4837-4726-8514-3f2e1d0c9b8a";
/** The queue item the single-row cases use. */
export const QUEUE_ITEM_ID = "7c6b5a49-3827-4615-9403-2e1d0c9b8a77";
/** The first of two distinct queue items. */
export const QUEUE_ITEM_A = "1a2b3c4d-5e6f-4071-8283-94a5b6c7d8e9";
/** The second of two distinct queue items. */
export const QUEUE_ITEM_B = "2b3c4d5e-6f70-4182-9394-a5b6c7d8e9f0";

/**
 * One message row of the contract's type, at one state, one `updatedAt` and one place; a
 * not-delivered row carries a failed delivery as its reason.
 */
export function queueRow(
  id: string,
  state: Exclude<QueueItemSummary["state"], "handedBack">,
  updatedAt: string,
  position = 0,
): QueueItemSummary {
  const message = {
    kind: "message",
    id: id as QueueItemId,
    position,
    content: "Also run the linter",
    isSentNow: false,
    createdAt: "2026-09-02T09:00:00.000Z",
    updatedAt,
  } as const;
  return state === "notDelivered"
    ? { ...message, state, notDeliveredReason: { kind: "failed", cause: "startFailed" } }
    : { ...message, state };
}

/** A queued row, as the tail or the snapshot carries it. */
export const QUEUED_ROW: QueueItemSummary = queueRow(
  QUEUE_ITEM_ID,
  "queued",
  "2026-09-02T09:00:00.000Z",
);

/**
 * The fixture bridge with its engine's frozen clock and stub queue calls that record what they
 * were asked. The record is live: each member is an array the calls append to, so a case
 * destructures at the top and asserts at the bottom.
 */
export function queueFeedBridge(snapshot: readonly QueueItemSummary[] = []): {
  bridge: PlatformBridge;
  clock: Clock;
  queueCalls: QueueCalls;
  deliver: (item: QueueItemSummary) => void;
  deliverFrame: (frame: RunQueueStreamFrame) => void;
  tailedSessionIds: readonly string[];
  listedSessionIds: readonly string[];
  cancellations: readonly AgentQueueItemCancelRequest[];
  retryRequests: readonly AgentQueueItemCreateRequest[];
  reorderRequests: readonly AgentQueueItemReorderRequest[];
} {
  const tailedSessionIds: string[] = [];
  const listedSessionIds: string[] = [];
  const cancellations: AgentQueueItemCancelRequest[] = [];
  const retryRequests: AgentQueueItemCreateRequest[] = [];
  const reorderRequests: AgentQueueItemReorderRequest[] = [];
  const tails = new Set<(frame: RunQueueStreamFrame) => void>();
  const deliverFrame = (frame: RunQueueStreamFrame): void => {
    for (const onFrame of tails) {
      onFrame(frame);
    }
  };
  const { bridge, engine } = createFixture();
  return {
    bridge,
    clock: engine.clock,
    queueCalls: {
      list: async (sessionId) => {
        listedSessionIds.push(sessionId);
        return snapshot;
      },
      tail: (sessionId, onFrame) => {
        tailedSessionIds.push(sessionId);
        tails.add(onFrame);
        return () => {
          tails.delete(onFrame);
        };
      },
      cancel: async (request) => {
        cancellations.push(request);
      },
      retry: async (request) => {
        retryRequests.push(request);
        return {
          state: "queued",
          queueItemId: request.clientIdempotencyKey as string as QueueItemId,
          createdAt: "2026-09-02T09:00:00.000Z",
        };
      },
      reorder: async (request) => {
        reorderRequests.push(request);
      },
    },
    deliver: (item) => {
      // One change per frame, at a cursor no case reads.
      deliverFrame({ changes: [{ cursor: encodeEventCursor(0), item }] });
    },
    deliverFrame,
    tailedSessionIds,
    listedSessionIds,
    cancellations,
    retryRequests,
    reorderRequests,
  };
}

/** Reports the feed out of the tree, so a case reads the hook's own answer. */
export function QueueFeedProbe(props: {
  readonly bridge: PlatformBridge;
  readonly sessionId: string;
  readonly queueCalls: QueueCalls;
  readonly onFeed: (feed: QueueFeed) => void;
}): null {
  const feed = useQueueFeed(props.bridge, props.sessionId, props.queueCalls);
  const { onFeed } = props;
  useEffect(() => {
    onFeed(feed);
  }, [feed, onFeed]);
  return null;
}

/**
 * Mounts one view on a fresh reading, settles the snapshot, and returns the feed it reads and
 * the cancels, retries and reorders the stub calls recorded.
 */
export async function openFeed(snapshot: readonly QueueItemSummary[] = []): Promise<{
  deliver: (item: QueueItemSummary) => void;
  latest: () => QueueFeed;
  cancellations: readonly AgentQueueItemCancelRequest[];
  retryRequests: readonly AgentQueueItemCreateRequest[];
  reorderRequests: readonly AgentQueueItemReorderRequest[];
}> {
  const { bridge, clock, queueCalls, deliver, cancellations, retryRequests, reorderRequests } =
    queueFeedBridge(snapshot);
  let held: QueueFeed | undefined;
  render(
    <QueueFeedProbe
      bridge={bridge}
      sessionId={SESSION_ID}
      queueCalls={queueCalls}
      onFeed={(feed) => (held = feed)}
    />,
    { wrapper: bridgeWrapper(bridge, clock) },
  );
  await settleScheduledRead(clock);
  return {
    deliver: (item) => {
      act(() => {
        deliver(item);
      });
    },
    latest: () => {
      if (held === undefined) {
        throw new Error("the queue feed reported nothing, so there is no reading to assert");
      }
      return held;
    },
    cancellations,
    retryRequests,
    reorderRequests,
  };
}

/** Two views on one bridge, each asking the hook its own question. */
export function TwoQueueReaders(props: {
  readonly bridge: PlatformBridge;
  readonly queueCalls: QueueCalls;
  readonly firstSessionId: string;
  readonly secondSessionId: string;
}): ReactElement {
  return (
    <>
      <QueueFeedProbe
        bridge={props.bridge}
        sessionId={props.firstSessionId}
        queueCalls={props.queueCalls}
        onFeed={() => undefined}
      />
      <QueueFeedProbe
        bridge={props.bridge}
        sessionId={props.secondSessionId}
        queueCalls={props.queueCalls}
        onFeed={() => undefined}
      />
    </>
  );
}
