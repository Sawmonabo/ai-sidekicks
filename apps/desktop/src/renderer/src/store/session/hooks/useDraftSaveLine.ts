import { useSubjectScopedResource } from "#renderer/hooks/subject-scoped/useSubjectScopedResource.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import type { DraftSaveOwner } from "../composer-requests.js";

/** The holder chooses a single line and clears it when the draft reaches the service. */
export function useDraftSaveLine(
  session: object,
  key: string | undefined,
): { readonly owner: DraftSaveOwner; readonly refusal: ExtendedRefusal | undefined } {
  const { value } = useSubjectScopedResource(session, key, () => new AbortController(), {
    dispose: (controller) => controller.abort(),
    isClosed: (controller) => controller.signal.aborted,
  });
  const { value: refusal, publish } = useSubjectScopedState<ExtendedRefusal | undefined>(
    session,
    key,
    () => undefined,
  );
  return { owner: { signal: value.signal, publish }, refusal };
}
