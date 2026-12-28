import { useEffect } from "react";

import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { readTurnInput } from "#renderer/services/daemon/session/turn-input.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import type { SessionStoreState } from "#renderer/store/session/state.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { SystemMessageContent } from "../content.js";

/** The check a press repeats after reading the input. Only the daemon can tell a withdrawn
 * automatic opening from a person's removed message. Never retain input from that check. */
export function useRetryableTurn(
  session: SessionStore,
  retry: Retry,
  enabled: boolean,
): (() => boolean) | undefined {
  const bridge = usePlatformBridge();
  const { runId, expectedRunVersion } = retry.turn;
  const select = (state: SessionStoreState) => enabled && retryCandidate(state, retry);
  const candidate = useSessionStore(session, select);
  const check =
    typeof candidate === "string"
      ? structuralKey([runId, String(expectedRunVersion), candidate])
      : undefined;
  const { value: confirmed, publish } = useSubjectScopedState<boolean>(session, check, () => false);
  useEffect(() => {
    if (check === undefined) return;
    void readTurnInput(bridge, session, { runId, expectedRunVersion }).then(
      (input) => publish(input !== undefined),
      () => publish(false),
    );
  }, [bridge, session, check, runId, expectedRunVersion, publish]);
  if (!candidate || (check !== undefined && !confirmed)) return undefined;
  return () => select(session.snapshot()) === candidate;
}

// A single removed opening after a quota failure needs confirmation. Every other newer
// lead that counts as current immediately retires the actions.
function retryCandidate(state: SessionStoreState, retry: Retry): boolean | string {
  const runs = state.partitions.run;
  const { runId } = retry.turn;
  const held = runs[runId];
  if (
    !state.initialized ||
    state.isReplaying ||
    state.degradedCause ||
    held?.state !== "failed" ||
    held.runFacts?.isRewound ||
    held.body?.["parentRunId"] !== undefined
  )
    return false;
  let removed: string | undefined;
  for (const run of Object.values(runs)) {
    if (
      run.id <= runId ||
      run.body?.["parentRunId"] !== undefined ||
      run.body?.["agentId"] === undefined ||
      (run.state === "failed" && run.body["previousState"] === "starting")
    )
      continue;
    if (
      removed !== undefined ||
      retry.cause.cause !== "planAllowanceExhausted" ||
      run.state !== "stopped" ||
      run.body["trigger"] !== "messagesRemoved"
    )
      return false;
    removed = run.id;
  }
  return removed ?? true;
}

type Retry = NonNullable<SystemMessageContent["retry"]>;
