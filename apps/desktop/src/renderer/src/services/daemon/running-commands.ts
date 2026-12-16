// The commands an agent started in one session and that still run, followed through
// `agent.command.subscribe`. A stream loss clears the set before another command can be targeted.

import type { AgentCommandSubscribeFrame } from "@ai-sidekicks/contracts/command";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import { RUNNING_COMMAND_STREAM } from "#shared/daemon/streams.js";
import type { Unsubscribe } from "#shared/preload-api.js";
import type { PlatformBridge } from "../platform/bridge.js";
import { openReopeningSubscription } from "../transport/reopening-subscription.js";

/** Follow one session's running commands, handing each set on, until the handle releases it. */
export function followRunningCommands(
  bridge: PlatformBridge,
  sessionId: SessionId,
  onFrame: (frame: RunningCommandsFrame) => void,
): Unsubscribe {
  return openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: RUNNING_COMMAND_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, onEnded) =>
      bridge.daemon.subscribe(RUNNING_COMMAND_STREAM, { sessionId }, deliver, (cause) => {
        onFrame({ kind: "lost" });
        onEnded(cause);
      }),
    onFrame: (payload) => onFrame(payload as AgentCommandSubscribeFrame),
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) {
        onFrame({ kind: "lost" });
      }
    },
  });
}

/** A change in the running set, fresh output, or a gap that invalidates both. */
type RunningCommandsFrame = AgentCommandSubscribeFrame | { readonly kind: "lost" };
