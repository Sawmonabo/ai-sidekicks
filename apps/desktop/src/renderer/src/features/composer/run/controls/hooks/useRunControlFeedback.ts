import { useCallback } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { SessionStore } from "#renderer/store/session/store.js";

/** Only a new admitted act clears the line. A late reply cannot override a newer control. */
export function useRunControlFeedback(
  session: SessionStore,
  run: string | undefined,
): {
  readonly failure: string | undefined;
  readonly beginFeedback: () => (failure: string) => void;
} {
  const { value, publish } = useSubjectScopedState<Attempt>(session, run, () => ({}));
  const beginFeedback = useCallback(() => {
    const attempt: Attempt = {};
    publish(attempt);
    return (failure: string) => {
      publish((current) => (current === attempt ? { failure } : current));
    };
  }, [publish]);
  return { failure: value.failure, beginFeedback };
}

interface Attempt {
  readonly failure?: string;
}
