// A session's tool servers as the daemon reports them, followed through
// `session.mcpServer.subscribe`, which delivers the whole list now and again after each change
// with whom a switch reaches, and the switch sent through `session.mcpServer.enabled.update`. A
// refused stream is handed on as the list being lost, with where the caller's retries stand: a
// refused open is retried by itself on the shared retry waits until they are spent.

import type {
  McpServerSwitchScope,
  SessionMcpServer,
  SessionMcpServerEnabledUpdateResponse,
  SessionMcpServerList,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { SESSION_MCP_SERVER_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { Clock } from "#renderer/lib/clock.js";
import type { ReadRetries, RetryStanding } from "#renderer/lib/reads/refresh/retries.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon, type DaemonReply } from "./reply.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";

/**
 * One delivery: the session's tool servers and whom a switch reaches, or word that the list could
 * not be read, with why and where its retries stand.
 */
export type SessionMcpServerFrame =
  | {
      readonly kind: "listed";
      readonly servers: readonly SessionMcpServer[];
      readonly switchScope: McpServerSwitchScope;
    }
  | {
      readonly kind: "lost";
      readonly refusal: Refusal;
      readonly retryStanding: RetryStanding;
    };

/**
 * Follow one session's tool servers, handing each frame on, until the handle releases it.
 * `retries`, the caller's and kept across its follows, bounds the timed retries after a refusal;
 * `clock` times their waits.
 */
export function followSessionMcpServers(
  bridge: PlatformBridge,
  sessionId: SessionId,
  retries: ReadRetries,
  clock: Clock,
  onFrame: (frame: SessionMcpServerFrame) => void,
): Unsubscribe {
  return openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: SESSION_MCP_SERVER_STREAM,
    firstOpenFailure: "refuseAndRetry",
    clock,
    retries,
    open: (deliver, onEnded) =>
      bridge.daemon.subscribe(SESSION_MCP_SERVER_STREAM, { sessionId }, deliver, onEnded),
    onFrame: (payload: unknown) => {
      const list = payload as SessionMcpServerList;
      onFrame({ kind: "listed", servers: list.servers, switchScope: list.switchScope });
    },
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        // The retries note each refusal before it arrives here, so a refusal has a standing.
        onFrame({ kind: "lost", refusal, retryStanding: retries.standing! });
      }
    },
  });
}

/** Switch one tool server on or off, for the session alone or for its project as the list says. */
export async function updateSessionMcpServerEnabled(
  bridge: PlatformBridge,
  sessionId: SessionId,
  serverName: string,
  enabled: boolean,
): Promise<DaemonReply<SessionMcpServerEnabledUpdateResponse>> {
  return await callDaemon(bridge, "session.mcpServer.enabled.update", {
    sessionId,
    serverName,
    enabled,
  });
}
