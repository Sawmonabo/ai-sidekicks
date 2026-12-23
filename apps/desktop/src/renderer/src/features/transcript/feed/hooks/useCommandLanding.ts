import { useCallback } from "react";
import type { CommandId } from "@ai-sidekicks/contracts/command";
import type { EventCursor, SessionId } from "@ai-sidekicks/contracts/session/id";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { readSentMessages } from "#renderer/services/daemon/session/sent-messages.js";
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
): CommandLanding & {
  readonly locate: (id: CommandId | undefined) => void;
  readonly stepAsk: (cursor: EventCursor | undefined, direction: "older" | "newer") => void;
} {
  const bridge = usePlatformBridge();
  const announce = useAnnounce();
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
  const stepAsk = useCallback(
    (cursor: EventCursor | undefined, direction: "older" | "newer") => {
      if (readChildPage !== undefined || (cursor === undefined && direction === "newer")) return;
      const round = scope.openRound();
      void readSentMessages(bridge, store.sessionId, cursor, round.signal, {
        direction,
        field: "firstWords",
      }).then((reply) => {
        if (!round.isCurrent) return;
        if (reply.status === "refused") {
          publish({ refusal: reply.refusal, isAsk: true });
          return;
        }
        const message = reply.value.messages[0];
        if (!message) return;
        publish({ cursor: message.cursor, isAsk: true });
        announce(message.text);
      });
    },
    [announce, bridge, readChildPage, scope, store, publish],
  );
  return { ...value, locate, stepAsk };
}

interface CommandLanding {
  readonly cursor?: EventCursor;
  readonly isAsk?: boolean;
  readonly refusal?: Refusal;
}
