import { useContext, useLayoutEffect, useMemo, useState } from "react";
import { AnswerFrame, AnswerPress, AnsweringCard } from "#renderer/components/AnsweredOn/press.js";
import type { DaemonReply } from "#renderer/services/daemon/reply.js";

/** A recorded workflow answer earns a device label only if this page displayed the open card. */
export function useWorkflowAnswer(key: string, isWaiting: boolean, deviceId: string | undefined) {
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
export function useSubmitAnswer() {
  const current = useContext(AnsweringCard);
  return <T>(reply: Promise<DaemonReply<T>>): Promise<DaemonReply<T>> =>
    current?.()?.track(reply) ?? reply;
}
