import type { InlineRefusalProps } from "#renderer/components/Refusal/InlineRefusal.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";

/** Keep the failure beside the pressed file. A recycled row drops its pending press and words. */
export function useWorkspaceOpen(
  subject: object,
  path: string | undefined,
): {
  readonly run: (open: (signal: AbortSignal) => Promise<Refusal | undefined>) => void;
  readonly refusal: InlineRefusalProps | undefined;
} {
  const scope = useReadScope(subject, path);
  const { value, publish } = useSubjectScopedState<Refusal | undefined>(
    subject,
    path,
    () => undefined,
  );
  return {
    refusal: value && {
      code: value.code,
      detail: refusedActWords(path === undefined ? "open Review" : "open file", value),
      attempt: value,
      isQuiet: true,
    },
    run(open) {
      const round = scope.openRound();
      publish(undefined);
      void open(round.signal).then((answer) => round.settle(() => publish(answer)));
    },
  };
}
