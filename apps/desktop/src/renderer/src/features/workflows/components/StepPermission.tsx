import type { WorkflowDocument } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowStep } from "@ai-sidekicks/contracts/workflow/run/step/record";
import { LEVEL_WORDS } from "#renderer/components/LeadControls/levels.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { reviewedUnavailableWords } from "../words.js";

/** Show the level the agent used, reading General's provider from the run's own version. */
export function StepPermission(props: {
  readonly step: WorkflowStep;
  readonly document: WorkflowDocument | undefined;
}): React.JSX.Element | null {
  const providers = useProviderSections();
  const { step, document } = props;
  const level = step.permissionLevel;
  if (level === undefined) return null;
  const node = document?.nodes.find((node) => node.id === step.nodeId);
  const binding = node?.params["binding"] as Record<string, unknown> | undefined;
  const provider =
    step.resolvedConfiguration?.resolvedBinding.providerName ?? binding?.["providerName"];
  const name = providers.find((section) => section.provider === provider)?.name;
  return (
    <small>
      {level === "ask" && `${reviewedUnavailableWords(name)}. `}
      This step used {LEVEL_WORDS[level]}.
    </small>
  );
}
