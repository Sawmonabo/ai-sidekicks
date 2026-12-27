import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { LEVEL_WORDS } from "#renderer/components/LeadControls/levels.js";

/** Only the recorded level establishes what this step used. */
export function StepPermission({
  step,
}: {
  readonly step: WorkflowStep;
}): React.JSX.Element | null {
  const level = step.permissionLevel;
  return level === undefined ? null : <small>This step used {LEVEL_WORDS[level]}.</small>;
}
