import { useState } from "react";

import { useSubjectRead } from "#renderer/hooks/useSubjectRead.js";
import type { DaemonReply } from "../reply.js";

const CLOSED = {};

/** Bind a cancelable view read to its stable request. An absent request clears the answer. */
export function useDaemonRead<Value>(
  read: ((signal: AbortSignal) => Promise<DaemonReply<Value>>) | undefined,
  revision = 0,
): { readonly reply: DaemonReply<Value> | undefined; readonly retry: () => void } {
  const [attempt, setAttempt] = useState(0);
  const { value } = useSubjectRead<DaemonReply<Value>, DaemonReply<Value> | undefined>(
    read ?? CLOSED,
    String(attempt),
    (_key, signal) => read?.(signal),
    { unsettled: () => undefined, settled: (reply) => reply },
    revision,
  );
  return { reply: value, retry: () => setAttempt((current) => current + 1) };
}
