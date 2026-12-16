import { createContext, useContext } from "react";
import { workflowSession } from "#renderer/registries/workflows.js";
import type { WindowStore } from "#renderer/store/window/store.js";
import type { WorkflowMessage } from "#renderer/store/session/entities/vocabulary.js";

/** The pane's window, used by the workflow row's Open run action. */
export const WorkflowWindow: React.Context<WindowStore | undefined> = createContext<
  WindowStore | undefined
>(undefined);

/** Keep the run's controls beside the original message across progress and results. */
export function WorkflowRow({
  activity,
}: {
  readonly activity: WorkflowMessage;
}): React.JSX.Element {
  const frameStore = useContext(WorkflowWindow);
  const SessionActivity = workflowSession.renderer();
  if (frameStore === undefined || SessionActivity === undefined)
    throw new Error("No workflow activity view is registered for this window.");
  return <SessionActivity frameStore={frameStore} activity={activity} />;
}
