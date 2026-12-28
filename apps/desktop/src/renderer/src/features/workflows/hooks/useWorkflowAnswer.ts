import { useAnnounceWhenChanged } from "#renderer/hooks/announce/useAnnounceWhenChanged.js";
import { useContext, useLayoutEffect, useMemo, useState } from "react";
import {
  AnswerFrame,
  AnswerPress,
  AnsweringCard,
} from "#renderer/services/daemon/answers/press.js";
import { AnswerAccess } from "#renderer/services/daemon/answers/reading.js";
import { useWorkflowCall, type WorkflowCall } from "./useWorkflowCall.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** A recorded workflow answer earns a device label only if this page displayed the open card. */
export function useWorkflowAnswer(
  key: string,
  isWaiting: boolean,
  deviceId: string | undefined,
): {
  readonly press: () => AnswerPress | undefined;
  readonly elsewhere: string | undefined;
} {
  const frame = useContext(AnswerFrame);
  const fromComposer = useContext(AnsweringCard);
  const attempt = useMemo(
    () => ({ key, press: frame ? new AnswerPress(frame) : undefined }),
    [frame, key],
  );
  const [seen, setSeen] = useState<typeof attempt>();
  useLayoutEffect(() => {
    if (isWaiting && attempt.press && !fromComposer) setSeen(attempt);
  }, [attempt, isWaiting, fromComposer]);
  return {
    press: fromComposer ?? (() => attempt.press),
    elsewhere:
      !fromComposer && seen === attempt && deviceId && !attempt.press?.matches(deviceId)
        ? deviceId
        : undefined,
  };
}

/** The press is shared by keyboard and pointer actions, including a form rendered in the composer. */
export function useSubmitAnswer<Request, Result>(
  send: (request: Request) => Promise<DaemonReply<Result>>,
  done: (result: Result, request: Request) => void,
): Pick<WorkflowCall<Request, Result>, "state" | "take"> & { readonly notice: string | undefined } {
  const current = useContext(AnsweringCard);
  const access = useContext(AnswerAccess);
  useAnnounceWhenChanged(access?.notice ?? null, "polite", { isReadSettlement: true });
  const call = useWorkflowCall((request: Request) => {
    const reply = send(request);
    return current?.()?.track(reply) ?? reply;
  }, done);
  return {
    state: call.state,
    notice: access?.notice,
    take: (request: Request) => {
      if (access?.current() !== false && call.state.kind !== "done") call.take(request);
    },
  };
}
