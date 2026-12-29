import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useCallback, useState } from "react";

import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import { ReadRetries } from "#renderer/lib/reads/refresh/retries.js";
import { keepStandingRefusal } from "#renderer/lib/reads/refresh/standing-refusal.js";
import { structuralKey } from "#renderer/lib/structural-key.js";
import { useClock } from "../../platform/hooks/useClock.js";
import type { DaemonReply } from "../reply.js";

const CLOSED = {};
const PAUSED = {};

/** Bind an automatic read to its request or a stable address. A paused revision keeps the
 * same subject's reply, stops its round and retries, and reads again when resumed. */
export function useDaemonRead<Value>(
  read: ((signal: AbortSignal) => Promise<DaemonReply<Value>>) | undefined,
  revision: number | object | "paused" = 0,
  address?: { readonly subject: object; readonly key: string },
): {
  readonly reply: DaemonReply<Value> | undefined;
  /** User retry after the automatic attempts have run out. */
  readonly retry: (() => void) | undefined;
  /** An edit or focus change can call for a fresh read at any time. */
  readonly refresh: () => void;
  /** A write that returned the entire resource can replace this visit's reading. */
  readonly publish: (answer: Extract<DaemonReply<Value>, { status: "served" }>) => void;
} {
  const clock = useClock();
  const [attempt, setAttempt] = useState(0);
  const refresh = useCallback(() => setAttempt((current) => current + 1), []);
  const subject = read === undefined ? CLOSED : (address?.subject ?? read);
  const key = structuralKey([address?.key ?? "", String(attempt)]);
  const { value: attempts } = useSubjectScopedState(subject, key, () => new ReadRetries(clock));
  const { value, publish } = useSubjectRead<DaemonReply<Value>, DaemonReply<Value> | undefined>(
    subject,
    key,
    (_key, signal) => (revision === "paused" ? undefined : read?.(signal)),
    {
      unsettled: () => undefined,
      retry: { attempts, failed: (reply) => reply.status === "refused" },
      settled: (reply, prior) =>
        reply.status === "refused" && prior?.status === "refused"
          ? { status: "refused", refusal: keepStandingRefusal(prior.refusal, reply.refusal, []) }
          : reply,
    },
    revision === "paused" ? PAUSED : revision,
  );
  return {
    reply: value,
    retry: attempts.standing === "spent" ? refresh : undefined,
    refresh,
    publish,
  };
}
