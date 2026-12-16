import { useState } from "react";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";

/** Show the requested position until the write settles and the new library row arrives. */
export function EnabledSwitch(props: {
  readonly definition: WorkflowDefinitionSummary;
  readonly bridge: PlatformBridge;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { definition, bridge, refresh } = props;
  const [pending, setPending] = useState<boolean>();
  const { state, take } = useWorkflowCall(
    (enabled: boolean) =>
      callDaemon(bridge, "workflow.enabled.update", { definitionId: definition.id, enabled }),
    refresh,
  );
  if (
    pending !== undefined &&
    (state.kind === "refused" ||
      (state.kind === "done" && state.result.enabled === definition.enabled))
  )
    setPending(undefined);
  return (
    <>
      <input
        aria-label={`Enable ${definition.name}`}
        type="checkbox"
        role="switch"
        checked={pending ?? definition.enabled}
        disabled={state.kind === "sending"}
        onChange={(event) => {
          setPending(event.target.checked);
          take(event.target.checked);
        }}
      />
      {state.kind === "refused" && (
        <small role="alert">{refusedActWords("change the enabled setting", state.refusal)}</small>
      )}
    </>
  );
}
