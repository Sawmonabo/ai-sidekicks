import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";

/** Keep the failure beside the pressed file. A recycled row drops its pending press and words. */
export function useWorkspaceOpen(
  subject: object,
  path: string | undefined,
): {
  readonly run: (open: (signal: AbortSignal) => Promise<Refusal | undefined>) => void;
  readonly refusal: Refusal | undefined;
} {
  const scope = useReadScope(subject, path);
  const { value, publish } = useSubjectScopedState<Refusal | undefined>(
    subject,
    path,
    () => undefined,
  );
  return {
    refusal: value,
    run(open) {
      const round = scope.openRound();
      publish(undefined);
      void open(round.signal).then((answer) => round.settle(() => publish(answer)));
    },
  };
}
