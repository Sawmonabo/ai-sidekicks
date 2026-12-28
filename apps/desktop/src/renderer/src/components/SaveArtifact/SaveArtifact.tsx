import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import type { ReadRound } from "#renderer/lib/reads/scope.js";
import type { Refusal } from "#renderer/lib/refusal/contract.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";

/** A save belongs to the version the user pressed, even across a change of selection. */
export interface ArtifactSaveAction {
  readonly subject: object;
  readonly key: string;
  readonly save: ((press: ReadRound) => Promise<Refusal | undefined>) | undefined;
}

/** Show progress and the last refusal for this version only. */
export function SaveArtifact({
  action,
}: {
  readonly action: ArtifactSaveAction;
}): React.JSX.Element | null {
  const scope = useReadScope(action.subject, action.key);
  const { value, publish } = useSubjectScopedState<"idle" | "busy" | Refusal>(
    scope,
    undefined,
    () => "idle",
  );
  if (!action.save) return null;

  async function save(): Promise<void> {
    if (value === "busy" || !action.save) return;
    const press = scope.openRound();
    if (!press.isCurrent) return;
    publish("busy");
    const refusal = await action.save(press);
    press.settle(() => publish(refusal ?? "idle"));
  }

  return (
    <>
      <button
        type="button"
        className="meridian-clickable-word"
        aria-disabled={value === "busy"}
        aria-busy={value === "busy"}
        onClick={() => void save()}
      >
        Save a copy
      </button>
      {typeof value === "object" && <InlineRefusal {...value} attempt={value} isQuiet />}
    </>
  );
}
