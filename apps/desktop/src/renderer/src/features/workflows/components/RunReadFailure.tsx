import type { WorkflowRunReadResponse } from "@ai-sidekicks/contracts/workflow/run/records";

import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { PushDrivenReadState } from "#renderer/store/reads/push-driven.js";

/** A run that cannot load offers another read only once its automatic retries have ended. */
export function RunReadFailure(props: {
  readonly state: Extract<PushDrivenReadState<WorkflowRunReadResponse>, { kind: "failed" }>;
  readonly retry: () => void;
}): React.JSX.Element {
  const { refusal, retryStanding } = props.state;
  return (
    <InlineRefusal
      isQuiet
      code={refusal.code}
      detail="Couldn't load run"
      attempt={refusal}
      onTryAgain={retryStanding === "spent" ? props.retry : undefined}
    />
  );
}
