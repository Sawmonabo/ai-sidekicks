import { useLayoutEffect } from "react";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { ReviewAnnotations } from "../review.js";
import type { DiffModel } from "../model.js";
import { comparisonKey, type ReviewSource, type ReviewView } from "../history.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";
import { actionFailure } from "../../acts/failure.js";
import { useLineNotes } from "../hooks/useLineNotes.js";
import { DiffChangeSet } from "./DiffChangeSet.js";
import { ReviewDraft } from "./ReviewDraft.js";

/** The read-only change set for a pinned comparison, with its own retry and empty wording. */
export function ComparisonChanges({
  state,
  paused = false,
  readAgain,
  empty,
  review,
  source,
  view,
  foldSlot,
}: {
  readonly state: PushDrivenReadState<DiffModel>;
  readonly paused?: boolean;
  readonly readAgain: () => void;
  readonly empty: string | ((model: DiffModel) => string);
  readonly review?: ReviewAnnotations;
  readonly source: ReviewSource;
  readonly view: ReviewView;
  readonly foldSlot?: HTMLSpanElement | null;
}): React.JSX.Element {
  const clock = useClock();
  // A workflow snapshot can be reread in place. A failed refresh must not
  // discard the last successful model, mounted editor or measured window.
  const { value: previous, publish } = useSubjectScopedState<DiffModel | undefined>(
    view.history ?? view.bridge,
    JSON.stringify(source),
    () => undefined,
  );
  const loaded = state.kind === "loaded" ? state.value : undefined;
  useLayoutEffect(() => {
    if (!review && loaded && loaded !== previous) publish(loaded);
  }, [review, loaded, previous, publish]);
  let model: DiffModel;
  if (loaded) model = loaded;
  else if (previous) model = previous;
  else if (state.kind !== "failed") {
    return (
      <div className="meridian-diff-pane__empty-state">
        <LoadingNotice clock={clock} placement="block" title="Loading…" />
      </div>
    );
  } else {
    return (
      <div className="meridian-diff-pane__empty-state">
        <Nothing
          kind="error"
          placement="block"
          title={
            review?.comparison.scope === "changeRequest"
              ? "Couldn't load request files"
              : review
                ? "Couldn't load working folder"
                : "Couldn't load changes"
          }
          {...(review?.comparison.scope === "changeRequest" && {
            detail: actionFailure(
              state.refusal,
              "Check repository access or open the request on its host",
            ),
          })}
          action={<TryAgainButton onPress={readAgain} />}
          attempt={state.refusal}
        />
        {review && <UnavailableReviewDraft review={review} />}
      </div>
    );
  }
  return (
    <>
      {state.kind === "failed" && (
        <div>
          <AnnouncedLine
            element="span"
            politeness="assertive"
            words="Couldn't reload changes"
            attempt={state.refusal}
          />{" "}
          <TryAgainButton onPress={readAgain} />
        </div>
      )}
      <DiffChangeSet
        key={comparisonKey(model, source)}
        paused={paused}
        reload={review?.reload ?? readAgain}
        view={view}
        source={source}
        foldSlot={foldSlot}
        diff={model}
        review={review}
        empty={typeof empty === "string" ? empty : empty(model)}
      />
    </>
  );
}

function UnavailableReviewDraft({
  review,
}: {
  readonly review: ReviewAnnotations;
}): React.JSX.Element {
  const editor = useLineNotes(undefined, review);
  return <ReviewDraft editor={editor} />;
}
