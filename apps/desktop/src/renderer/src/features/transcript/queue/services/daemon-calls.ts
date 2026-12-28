// The calls one session's queue reading makes, over the daemon: the list, the live tail, a cancel,
// a retry and a reorder. A refused call rejects with the daemon's refusal, which the reading and
// the row's control draw; the tail is opened again when it ends, and the window's returning edge
// reads the list again for what the gap hid.

import type { ChildHandle } from "@ai-sidekicks/contracts/agent/tree";
import { decodeEventCursor, encodeEventCursor } from "@ai-sidekicks/contracts/session/event-cursor";
import {
  START_OF_LOG_POSITION,
  type EventCursor,
  type SessionId,
} from "@ai-sidekicks/contracts/session/id";
import type { RunQueueStreamFrame } from "@ai-sidekicks/contracts/run/queue";

import { RUN_QUEUE_EVENT_STREAM } from "#shared/daemon/streams.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { cancelQueueItem } from "#renderer/services/daemon/session/turn-input.js";
import { subscribeDaemon } from "#renderer/services/daemon/streams.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";
import { HeldValueKey } from "#renderer/store/session/held-values.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { QueueCalls } from "../reading.js";
import { handBackOf } from "../item-words.js";

interface QueueCursor {
  afterCursor: EventCursor;
  // Until the replay passes the original session snapshot, only these local presses can
  // need drafts back. The replay may span several stream or view lifetimes.
  replay: { readonly through: number; readonly pendingIds: ReadonlySet<string> } | undefined;
}

function firstCursor(session: SessionStore): QueueCursor {
  const { cursor, transcriptHead, streamAfterCursor } = session.snapshot();
  const pendingIds = new Set<string>();
  for (const send of session.sentMessages.snapshot()) {
    if (send.kind !== "sent") continue;
    pendingIds.add(send.clientIdempotencyKey ?? send.key);
    if (send.queueItemId !== undefined) pendingIds.add(send.queueItemId);
  }
  const through = streamAfterCursor === undefined ? cursor : decodeEventCursor(streamAfterCursor);
  const start = pendingIds.size > 0 ? transcriptHead.cursor : streamAfterCursor;
  const afterCursor = start ?? encodeEventCursor(START_OF_LOG_POSITION);
  return {
    afterCursor,
    replay: decodeEventCursor(afterCursor) < through ? { through, pendingIds } : undefined,
  };
}

// A stream can leave while its session stays open. Each queue resumes after its own last frame.
const QUEUE_CURSORS = new HeldValueKey<Map<ChildHandle | undefined, QueueCursor>>();

/** One session's lead or child queue calls through `bridge`. */
export function queueCallsThroughDaemon(
  bridge: PlatformBridge,
  sessionStore: SessionStore,
  childHandle?: ChildHandle,
): QueueCalls {
  const queue = childHandle === undefined ? {} : { childHandle };
  const cursors = sessionStore.heldValues.valueOf(
    QUEUE_CURSORS,
    () => new Map<ChildHandle | undefined, QueueCursor>(),
  );
  return {
    ...queue,
    onItem: (item) => {
      const { sentMessages, composerRequests } = sessionStore;
      sentMessages.observeItem(item);
      if (item.kind !== "message" || item.state !== "handedBack") return;
      const owner = sentMessages.beginHandBack(item.id);
      if (!owner) return;
      // Claim synchronously, before the frame advances its cursor. The last transcript may
      // leave before React paints this frame. The held draft still receives and saves it.
      void composerRequests.returnToDraft({
        ...handBackOf(item, sentMessages.takePress(item)),
        saveFailureOwner: owner,
      });
    },
    list: async (sessionId) =>
      unwrapDaemonReply(
        await callDaemon(bridge, "agent.queueItem.list", {
          ...queue,
          sessionId: heldIdAsWireId<SessionId>(sessionId),
        }),
      ).items,
    tail: (sessionId, onFrame) => {
      const openTail = (): (() => void) => {
        // A first send can finish before the transcript mounts. Replay from the start of the held
        // window for that send, otherwise follow the session from the cursor it has already read.
        const position = cursors.get(childHandle) ?? firstCursor(sessionStore);
        cursors.set(childHandle, position);
        return openReopeningSubscription<RunQueueStreamFrame>({
          signal: bridge.transportReconnect,
          subject: RUN_QUEUE_EVENT_STREAM,
          firstOpenFailure: "reopenOnReconnect",
          open: (deliver, onEnded) => {
            return subscribeDaemon(
              bridge,
              {
                method: RUN_QUEUE_EVENT_STREAM,
                request: {
                  ...queue,
                  sessionId: heldIdAsWireId<SessionId>(sessionId),
                  afterCursor: position.afterCursor,
                },
              },
              (frame) => deliver(frame as RunQueueStreamFrame),
              onEnded,
            );
          },
          onFrame: (frame) => {
            const newest = frame.changes.at(-1)!;
            const { replay } = position;
            // A previous visit's returned drafts must not replace today's. Only the sends this
            // window has just made can owe a hand-back from before its first read.
            const [first, ...rest] = frame.changes.filter(
              ({ cursor, item }) =>
                item.state !== "handedBack" ||
                replay === undefined ||
                decodeEventCursor(cursor) > replay.through ||
                replay.pendingIds.has(item.id) ||
                (item.clientIdempotencyKey !== undefined &&
                  replay.pendingIds.has(item.clientIdempotencyKey)),
            );
            if (first !== undefined) {
              onFrame({ changes: [first, ...rest] });
            }
            position.afterCursor = newest.cursor;
            if (replay && decodeEventCursor(newest.cursor) >= replay.through) {
              position.replay = undefined;
            }
          },
        });
      };
      if (sessionStore.snapshot().initialized) {
        return openTail();
      }
      let release = sessionStore.readable.subscribe((state) => {
        if (state.initialized) {
          release();
          release = openTail();
        }
      });
      return () => release();
    },
    cancel: async (request) => {
      unwrapDaemonReply(await cancelQueueItem(bridge, { ...request, ...queue }));
    },
    retry: async (request) =>
      childHandle === undefined
        ? unwrapDaemonReply(await callDaemon(bridge, "agent.queueItem.create", request))
        : unwrapDaemonReply(
            await callDaemon(bridge, "agent.childRun.steer", {
              sessionId: request.sessionId,
              childHandle,
              clientIdempotencyKey: request.clientIdempotencyKey,
              content: request.content,
              ...(request.replacesQueueItemId === undefined
                ? {}
                : { replacesQueueItemId: request.replacesQueueItemId }),
            }),
          ),
    reorder: async (request) => {
      unwrapDaemonReply(
        await callDaemon(bridge, "agent.queueItem.reorder", { ...request, ...queue }),
      );
    },
  };
}
