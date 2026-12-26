// The service's session list, read off `session.list`: the list as it stands when the stream
// opens, the acknowledgment that alone carries the subscription's id, in pages when it outgrows
// one message, then each change to it. A re-open the daemon refuses is handed on as the list being
// lost. The directory can keep its last complete rows on screen while it waits for a replacement.
// A refused open is retried by itself on the shared retry waits until its retries are spent, then
// only when the transport comes back or a reader asks again; the `lost` frame carries where its
// retries stand. A stream that ends is opened again and restates the list.

import type {
  SessionListChange,
  SessionSubscribeResponse,
} from "@ai-sidekicks/contracts/session/directory";

import { SESSION_LIST_STREAM } from "#shared/daemon/streams.js";
import { sessionDirectoryFeeds } from "#renderer/store/session/directory/feeds.js";
import type {
  SessionDirectoryFeed,
  SessionDirectoryFrame,
} from "#renderer/store/session/directory/state.js";
import type { PlatformBridge } from "../../platform/bridge.js";
import { BridgeFeeds, currentListFeed } from "../bridge-feeds.js";

/** The session list shared by readers of this bridge. */
export const sessionDirectoryFeedFor: (bridge: PlatformBridge) => SessionDirectoryFeed =
  new BridgeFeeds((bridge) =>
    currentListFeed<SessionDirectoryFrame>(
      bridge,
      SESSION_LIST_STREAM,
      sessionDirectoryFeeds,
      (payload, isCurrent) => {
        const delivery = payload as SessionSubscribeResponse | SessionListChange;
        return "subscriptionId" in delivery
          ? {
              kind: "list",
              isCurrent,
              sessions: delivery.sessions,
              chatCount: delivery.chatCount,
              isComplete: delivery.isComplete,
            }
          : { kind: "change", change: delivery };
      },
      (refusal, retryStanding) => ({ kind: "lost", refusal, retryStanding }),
    ),
  ).feedFor;
