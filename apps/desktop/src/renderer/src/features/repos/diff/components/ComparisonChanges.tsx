import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { ReviewAnnotations } from "../review.js";
import type { DiffModel } from "../model.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { DiffChangeSet } from "./DiffChangeSet.js";

/** The read-only change set for a pinned comparison, with its own retry and empty wording. */
export function ComparisonChanges({
  state,
  readAgain,
  empty,
  review,
}: {
  readonly state: PushDrivenReadState<DiffModel>;
  readonly readAgain: () => void;
  readonly empty: string;
  readonly review?: ReviewAnnotations;
}): React.JSX.Element {
  const clock = useClock();
  if (state.kind === "not-loaded") {
    return (
      <div className="meridian-diff-pane__empty-state">
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      </div>
    );
  }
  if (state.kind === "failed") {
    return (
      <div className="meridian-diff-pane__empty-state">
        <Nothing
          kind="error"
          placement="block"
          title={review ? "Couldn't load working folder" : "Couldn't load changes"}
          action={<TryAgainButton onPress={readAgain} />}
          attempt={state.refusal}
        />
      </div>
    );
  }
  return <DiffChangeSet diff={state.value} review={review} empty={empty} />;
}
