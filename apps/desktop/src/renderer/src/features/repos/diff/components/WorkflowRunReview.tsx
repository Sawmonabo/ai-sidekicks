// Review over a workflow run: the file list and diff of what the run changed between the two
// snapshot points its address names, and nothing of the session's own Review around them (no
// scope row, base picker, notes or ship strip). Split from `DiffPane.tsx` so its read runs only for
// a run's address.

import { ComparisonChanges } from "./ComparisonChanges.js";
import type { ReviewView } from "../history.js";
import { useWorkflowRunDiff, type WorkflowRunDiffRequest } from "../hooks/useWorkflowRunDiff.js";

/** The loading line of a run's Review, drawn once its read has run past the short delay. */
export const RUN_DIFF_LOADING_TITLE = "Loading…";

/** What the run's Review is drawn from: the daemon and the comparison to read. */
export interface WorkflowRunReviewProps {
  readonly view: ReviewView;
  readonly request: WorkflowRunDiffRequest;
}

/**
 * What one run changed: loading, the daemon's refusal with `Try again`, `This run changed no
 * files`, or the change set with each file marked by the step that changed it.
 */
export function WorkflowRunReview(props: WorkflowRunReviewProps): React.JSX.Element {
  const { state, readAgain } = useWorkflowRunDiff(
    props.view.bridge,
    props.request,
    props.view.restoredReview,
  );
  return (
    <ComparisonChanges
      state={state}
      view={props.view}
      source={props.request}
      readAgain={readAgain}
      empty="This run changed no files"
    />
  );
}
