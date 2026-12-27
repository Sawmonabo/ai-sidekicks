import { useEffect, useReducer } from "react";
import type { RunRecoveryPrompt, RunStateStreamFrame } from "@ai-sidekicks/contracts/run/control";
import type { RunSafetyBufferingUpdatedPayload } from "@ai-sidekicks/contracts/session/controls/events";
import { RUN_STATE_EVENT_STREAM } from "#shared/daemon/streams.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ComposerProps } from "#renderer/registries/composer/registry.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { openReopeningSubscription } from "#renderer/services/transport/reopening-subscription.js";

/** Recovery survives a rejoin. A safety check belongs only to this live subscription. */
export interface RunNotices {
  readonly first: RunRecoveryPrompt | undefined;
  readonly failure: Refusal | undefined;
  readonly holds: ReadonlyMap<string, RunSafetyBufferingUpdatedPayload>;
}

/** One run stream supplies the recovery question and the lead's working line. */
export function useRunNotices({
  bridge,
  sessionStore,
}: Pick<ComposerProps, "bridge" | "sessionStore">): RunNotices {
  const clock = useClock();
  const [revision, reopen] = useReducer((value: number) => value + 1, 0);
  const { value, publish } = useSubjectScopedState<RunNotices>(
    bridge,
    sessionStore.sessionId,
    () => ({ first: undefined, failure: undefined, holds: new Map() }),
  );
  useEffect(() => {
    const questions = new Map<string, RunRecoveryPrompt>();
    const holds = new Map<string, RunSafetyBufferingUpdatedPayload>();
    const reset = (): void => {
      questions.clear();
      holds.clear();
      publish({ first: undefined, failure: undefined, holds: new Map() });
    };
    return openReopeningSubscription({
      signal: bridge.transportReconnect,
      subject: RUN_STATE_EVENT_STREAM,
      firstOpenFailure: "refuseAndRetry",
      clock,
      open: (deliver, onEnded) => {
        reset();
        return bridge.daemon.subscribe(
          RUN_STATE_EVENT_STREAM,
          { sessionId: heldIdAsWireId(sessionStore.sessionId) },
          deliver,
          (end) => {
            reset();
            onEnded(end);
          },
        );
      },
      onFrame: (payload) => {
        const frame = payload as RunStateStreamFrame;
        if (frame.kind === "behind") {
          reset();
          reopen();
          return;
        }
        const previous = questions.values().next().value;
        let changed = false;
        for (const { event } of frame.changes) {
          if ("active" in event && "turnId" in event) {
            if (event.active) {
              holds.set(event.runId, event);
              changed = true;
            } else if (holds.get(event.runId)?.turnId === event.turnId) {
              holds.delete(event.runId);
              changed = true;
            }
          } else if ("recovery" in event) {
            questions.set(event.recovery.runId, event);
          } else if ("choice" in event) {
            questions.delete(event.runId);
          } else if ("newState" in event && event.newState === "interrupted") {
            const held = questions.get(event.runId);
            if (held && held.recovery.question.kind !== "terminalChanged") {
              questions.set(event.runId, { ...held, interrupted: true });
            }
          }
        }
        const first = questions.values().next().value;
        if (changed || first !== previous)
          publish({ first, failure: undefined, holds: new Map(holds) });
      },
      onReopenRefusal: (failure) => publish((current) => ({ ...current, failure })),
    });
  }, [bridge, sessionStore, clock, revision, publish]);
  return value;
}
