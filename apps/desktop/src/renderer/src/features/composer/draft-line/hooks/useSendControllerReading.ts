// What the send bar draws of the composer's send controller, read where it is drawn: the controller
// is held by the composer for its acts, and only the component calling this re-renders when an act
// publishes.

import { useSyncExternalStore } from "react";

import { useSubjectScopedSourceValue } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { SendControllerReadings, SendControllerStatus } from "../send/controller-contract.js";
import { renderableRefusal } from "../send/settlement.js";

/** What the send bar draws about the acts on its session's draft. */
export interface SendControllerReading {
  /** What the bar renders while a send is traveling from THIS draft. */
  readonly status: SendControllerStatus;
  /**
   * The last refusal a command or a file's copy raised, or the composer's own, until the next act
   * settles. A message that failed is no refusal here: it comes back into the line, and its line
   * stands in the transcript.
   */
  readonly refusal: Refusal | undefined;
  /**
   * The refusal a command's answer brought after its line cleared, held for the session whichever
   * session is in view, until the next key or edit in the line or the next act settles. It draws
   * in place of `refusal`, on one line.
   */
  readonly lateRefusal: ExtendedRefusal | undefined;
}

/** Subscribe the calling component to what the controller publishes, and read it. */
export function useSendControllerReading(readings: SendControllerReadings): SendControllerReading {
  const status = useSubjectScopedSourceValue(readings.status);
  const refusalsByOperation = useSubjectScopedSourceValue(readings.refusals);
  const { composerRequests } = readings;
  const lateRefusal = useSyncExternalStore(
    composerRequests.subscribe,
    composerRequests.lateRefusalSnapshot,
  );
  return { status, refusal: renderableRefusal(refusalsByOperation), lateRefusal };
}
