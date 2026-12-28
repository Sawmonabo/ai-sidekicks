import { useCallback, useContext, useLayoutEffect, useRef, useState } from "react";
import { WorkflowServiceReadyContext } from "../service-ready.js";

import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { readConflictingWorkflowRun } from "#renderer/services/daemon/wire/identifiers.js";
import { useLatestRef } from "#renderer/hooks/useLatestRef.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** Where one call stands: not sent, in flight, refused in the daemon's words, or done. */
export type WorkflowCallState<TResult> =
  | { readonly kind: "idle" }
  | { readonly kind: "sending" }
  | { readonly kind: "refused"; readonly refusal: ExtendedRefusal }
  | { readonly kind: "done"; readonly result: TResult };

/** One call's state and the press that sends it. */
export interface WorkflowCall<TRequest, TResult> {
  readonly state: WorkflowCallState<TResult>;
  /** Send the call; a press while one is in flight is ignored, so one press is one call. */
  readonly take: (request: TRequest) => void;
  /** Clear a settled result when closing the control that displayed it. */
  readonly reset: () => void;
}

/**
 * A hidden Activity keeps its state and tears down its effects. Always settle the control, but
 * only the visible visit that made the call may follow its answer. A start may instead follow
 * the run named by a key conflict. A held start hands its promise to Runs before leaving the
 * control. The control then owns no pending answer, even if it stays mounted in a hidden tab.
 */
export function useWorkflowCall<TRequest, TResult>(
  send: (request: TRequest) => Promise<DaemonReply<TResult>> | "handedOff",
  onDone?: (result: TResult, request: TRequest) => void,
  onExistingRun?: (id: WorkflowRunId) => void,
): WorkflowCall<TRequest, TResult> {
  const [state, setState] = useState<WorkflowCallState<TResult>>({ kind: "idle" });
  const visit = useRef<object | undefined>(undefined);
  const isSending = useRef(false);
  const ready = useContext(WorkflowServiceReadyContext);
  const latestSend = useLatestRef({ send, onExistingRun, ready });
  const latestOnDone = useLatestRef(onDone);
  useLayoutEffect(() => {
    visit.current = {};
    return () => {
      visit.current = undefined;
    };
  }, []);
  const take = useCallback(
    (request: TRequest) => {
      const owner = visit.current;
      if (!owner || !latestSend.current.ready || isSending.current) {
        return;
      }
      isSending.current = true;
      const call = latestSend.current;
      const answer = call.send(request);
      if (answer === "handedOff") {
        isSending.current = false;
        setState({ kind: "idle" });
        return;
      }
      setState({ kind: "sending" });
      void answer.then((reply) => {
        isSending.current = false;
        const canFollow = visit.current === owner;
        if (reply.status === "refused") {
          if (canFollow && latestSend.current.ready && call.onExistingRun !== undefined) {
            const run = readConflictingWorkflowRun(reply.refusal);
            if (run !== undefined) {
              setState({ kind: "idle" });
              call.onExistingRun(run);
              return;
            }
          }
          setState({ kind: "refused", refusal: reply.refusal });
          return;
        }
        setState({ kind: "done", result: reply.value });
        if (canFollow) latestOnDone.current?.(reply.value, request);
      });
    },
    [latestSend, latestOnDone],
  );
  const reset = useCallback(() => {
    if (!isSending.current) setState({ kind: "idle" });
  }, []);
  return { state, take, reset };
}
