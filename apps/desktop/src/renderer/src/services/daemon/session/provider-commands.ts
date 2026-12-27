import type { SessionProviderCommandList } from "@ai-sidekicks/contracts/session/controls/methods";

import { SESSION_PROVIDER_COMMAND_STREAM } from "#shared/daemon/streams.js";
import { refuse, type Refusal } from "#renderer/lib/refusal/contract.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** A session publishes its whole inventory at open and after each change. */
export type ProviderCommandReadState =
  | { readonly phase: "not-checked" }
  | { readonly phase: "not-loaded" }
  | { readonly phase: "served"; readonly list: SessionProviderCommandList }
  | { readonly phase: "refused"; readonly refusal: Refusal };

/** Follows the same session through sleep and resume, including while there is no live run. */
export function followProviderCommands(
  bridge: PlatformBridge,
  id: string,
  publish: (state: ProviderCommandReadState) => void,
): () => void {
  const sessionId = readSessionId(id);
  if (sessionId === undefined) {
    publish({
      phase: "refused",
      refusal: refuse("composer-command-discovery", "session-unparsable", "Couldn't load commands"),
    });
    return () => undefined;
  }
  return openReopeningSubscription({
    signal: bridge.transportReconnect,
    subject: SESSION_PROVIDER_COMMAND_STREAM,
    firstOpenFailure: "refuseAndRetry",
    open: (deliver, end) =>
      bridge.daemon.subscribe(SESSION_PROVIDER_COMMAND_STREAM, { sessionId }, deliver, (reason) => {
        // Retire the last process's list during the reconnect delay.
        publish({ phase: "not-loaded" });
        end(reason);
      }),
    onFrame: (frame: unknown) => {
      const list = frame as SessionProviderCommandList;
      if (list.sessionId === sessionId) publish({ phase: "served", list });
    },
    onReopenRefusal: (refusal) => {
      if (refusal !== undefined) publish({ phase: "refused", refusal });
    },
  });
}
