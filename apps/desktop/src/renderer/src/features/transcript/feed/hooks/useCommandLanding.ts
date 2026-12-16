import { useCallback } from "react";
import type { CommandId } from "@ai-sidekicks/contracts/command";
import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Locate a command whose opening the virtual transcript released, only while this visit lasts. */
export function useCommandLanding(
  store: SessionStore,
  visit: string,
  readChildPage: ((afterCursor: EventCursor) => void) | undefined,
): CommandLanding & { readonly locate: (id: CommandId | undefined) => void } {
  const bridge = usePlatformBridge();
  const { value, publish } = useSubjectScopedState<CommandLanding>(store, visit, () => ({}));
  const scope = useReadScope(store, visit);
  const locate = useCallback(
    (commandId: CommandId | undefined) => {
      const round = scope.openRound();
      publish({});
      if (commandId === undefined) return;
      void callDaemon(
        bridge,
        "agent.command.locate",
        {
          sessionId: heldIdAsWireId<SessionId>(store.sessionId),
          commandId,
        },
        { signal: round.signal },
      ).then((reply) => {
        if (!round.isCurrent) return;
        if (reply.status === "refused") {
          publish({ refusal: reply.refusal });
          return;
        }
        if (readChildPage === undefined) {
          publish({ cursor: reply.value.cursor });
        } else {
          readChildPage(reply.value.afterCursor);
        }
      });
    },
    [bridge, store, publish, scope, readChildPage],
  );
  return { ...value, locate };
}

interface CommandLanding {
  readonly cursor?: EventCursor;
  readonly refusal?: Refusal;
}
