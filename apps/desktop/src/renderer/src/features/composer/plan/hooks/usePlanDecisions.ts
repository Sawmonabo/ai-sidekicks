import { useContext, useLayoutEffect, useRef, useState } from "react";
import { ComposerAnswers } from "../../card-answers.js";
import type { PlanPendingResponse, PlanResolveRequest } from "@ai-sidekicks/contracts/plan";
import type { SessionId } from "@ai-sidekicks/contracts/session/id";

import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import { cardRead } from "#renderer/services/daemon/answers/reading.js";
import { useCardReading } from "#renderer/services/daemon/answers/hooks/useCardReading.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { subscribeToSessionEventKinds } from "#renderer/store/session/events/signal.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { DraftLineCaret } from "../../draft-line/send/controller-contract.js";

/** Follow the whole session's unresolved plans, even when their proposals have scrolled out. */
export function usePlanDecisions(
  bridge: PlatformBridge,
  frame: WindowStore,
  session: SessionStore,
  sessionId: SessionId,
  caret: DraftLineCaret,
  openSession: (sessionId: SessionId) => void,
): PlanDecisions {
  const clock = useClock();
  const answers = useContext(ComposerAnswers);
  const { read } = useWindowTriggeredRead(bridge.transportReconnect, session, sessionId, () =>
    cardRead<PlanPendingResponse>(bridge, {
      clock,
      origin: "session-plans",
      shouldRetryFailedReads: true,
      read: async (signal) =>
        unwrapDaemonReply(await callDaemon(bridge, "plan.pending", { sessionId }, { signal })),
      subscribe: (refresh) =>
        subscribeToSessionEventKinds(
          session,
          [
            "plan.proposed",
            "plan.hold.ended",
            "plan.kept",
            "plan.accepted",
            "plan.handedOff",
            "plan.handOff.failed",
            "plan.handOff.completed",
          ],
          refresh,
        ),
    }),
  );
  const { state, access } = useCardReading(bridge, frame, read);
  const [sending, setSending] = useState<PlanResolveRequest>();
  const [failed, setFailed] = useState<PlanDecisions["failed"]>();
  const [answered, setAnswered] = useState<PlanPendingResponse["waiting"]>();
  const active = useRef<PlanResolveRequest | undefined>(undefined);
  useLayoutEffect(() => {
    // The verdict is durable. A session switch withdraws only the focus and navigation it owed.
    return () => {
      active.current = undefined;
    };
  }, [session]);
  function resolve(request: PlanResolveRequest): void {
    if (active.current !== undefined || !access.current()) return;
    active.current = request;
    setSending(request);
    setFailed(undefined);
    const press = answers?.screen.press({ kind: "plan", id: request.planId });
    const submitted = callDaemon(bridge, "plan.resolve", request);
    void (press?.track(submitted) ?? submitted).then((reply) => {
      if (active.current !== request) return;
      active.current = undefined;
      setSending(undefined);
      read.refresh("terminal-event");
      if (reply.status === "refused") {
        setFailed({ request, refusal: reply.refusal });
        return;
      }
      // The next read may restore this plan after a hand-off ends. Hide only this snapshot.
      if (state.kind === "loaded" && state.value.waiting?.planId === request.planId) {
        setAnswered(state.value.waiting);
      }
      if (request.verdict === "fresh" && reply.value.state === "handedOff") {
        openSession(reply.value.freshSessionId);
      } else if (request.verdict === "keep" && reply.value.state === "open") {
        const position = caret.read();
        if (position) caret.place(position);
      }
    });
  }
  const current =
    state.kind === "loaded" && answered && state.value.waiting === answered
      ? {
          ...state,
          value: { isHandingOff: state.value.isHandingOff, failures: state.value.failures },
        }
      : state;
  return {
    unavailable: access.notice,
    state: current,
    retry: () => read.refresh("user-request"),
    resolve,
    sending,
    failed,
  };
}

interface PlanDecisions {
  readonly unavailable: string | undefined;
  readonly state: PushDrivenReadState<PlanPendingResponse>;
  readonly retry: () => void;
  readonly resolve: (request: PlanResolveRequest) => void;
  readonly sending: PlanResolveRequest | undefined;
  readonly failed: { request: PlanResolveRequest; refusal: ExtendedRefusal } | undefined;
}
