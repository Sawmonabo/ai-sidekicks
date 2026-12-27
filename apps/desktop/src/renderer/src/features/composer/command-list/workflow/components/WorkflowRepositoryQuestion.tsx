import { useState, useSyncExternalStore } from "react";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import { RepositoryField } from "#renderer/components/RepositoryField/RepositoryField.js";
import { useRepositoryChoices } from "#renderer/services/daemon/hooks/useRepositoryChoices.js";
import type { SessionStore } from "#renderer/store/session/store.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { heldIdAsWireId } from "#renderer/services/daemon/wire/identifiers.js";
import { repositoryChoiceFor } from "../repository.js";
import { useDismissCompletionOnCard } from "#renderer/hooks/useComposerControls.js";
import "./WorkflowStartPrefillQuestion.css";

/** Resolve a workflow start that needs a checkout in addition to the asking chat. */
export function WorkflowRepositoryQuestion(props: {
  readonly session: SessionStore;
  readonly bridge: PlatformBridge;
}): React.JSX.Element | null {
  const choice = repositoryChoiceFor(props.session);
  const question = useSyncExternalStore(choice.subscribe, choice.question);
  useDismissCompletionOnCard(question && "repository");
  const repositories = useRepositoryChoices(props.bridge, question !== undefined);
  const [project, setProject] = useState("");
  if (question === undefined) return null;
  const finish = (id: ProjectId | undefined): void => {
    setProject("");
    question.answer(id);
  };
  return (
    <div role="group" aria-label="Run workflow" className="meridian-workflow-start-prefill">
      <RepositoryField choices={repositories} value={project} onChange={setProject} />
      <button
        type="button"
        className="meridian-action-button meridian-action-button--small meridian-action-button--outline"
        onClick={() => finish(undefined)}
      >
        Cancel
      </button>
      <button
        type="button"
        className="meridian-action-button meridian-action-button--small"
        disabled={project === ""}
        onClick={() => finish(heldIdAsWireId<ProjectId>(project))}
      >
        Run now
      </button>
    </div>
  );
}
