import { useFolderPicker } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { useContext, useId } from "react";

import type {
  WorkflowStepKey,
  WorkflowStepResolution,
} from "@ai-sidekicks/contracts/workflow/run/step/record";

import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { WorkflowRefusal } from "#renderer/features/workflows/components/WorkflowRefusal.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { ParamForm } from "#renderer/features/workflows/param-form/ParamForm.js";
import { useWorkflowCommandTarget } from "#renderer/features/workflows/hooks/useWorkflowCommandTarget.js";
import { WorkflowCommandTargetsContext } from "#renderer/features/workflows/command-target.js";
import { useStepForm } from "../hooks/useStepForm.js";
import { stepKeyText } from "../address.js";
import { ActionButton } from "#renderer/features/workflows/components/ActionButton.js";

/**
 * A step blocked on a form, answered in the step panel: the node's prompt over one field per
 * entry of its input, and `Submit`, which is what `Answer this run` presses. Until the form is
 * read it reads `Loading…`; a read that fails reads `Couldn't load form` with
 * `Try again`. A press the field checks hold is sent once they answer, under the form's own line.
 */
export function StepForm(props: {
  readonly bridge: PlatformBridge;
  readonly stepKey: WorkflowStepKey;
  readonly onAnswered: (answer: WorkflowStepResolution) => void;
}): React.JSX.Element {
  const idPrefix = useId();
  const picker = useFolderPicker(props.bridge);
  const clock = useClock();
  const form = useStepForm(props.bridge, props.stepKey, props.onAnswered);
  const { read } = form;
  // The form is offered only once it has been read, so a press made while it loads waits for it.
  const commandTargets = useContext(WorkflowCommandTargetsContext);
  useWorkflowCommandTarget(
    commandTargets?.answerThisRun,
    { subject: stepKeyText(props.stepKey), unavailable: () => undefined, take: form.submit },
    "control",
    read.kind === "read" && !form.notice,
  );
  if (form.notice)
    return (
      <div className="meridian-workflow-step__form">
        {read.kind === "read" && (
          <p className="meridian-workflow-step__prompt">{read.form.prompt}</p>
        )}
        <p role="status">{form.notice}</p>
      </div>
    );
  if (read.kind === "reading") {
    return <LoadingNotice clock={clock} placement="block" title="Loading…" />;
  }
  if (read.kind === "failed") {
    return (
      <Nothing
        kind="error"
        placement="block"
        title={refusedActWords("load form", read.refusal)}
        action={<TryAgainButton onPress={form.readAgain} />}
        attempt={read.refusal}
      />
    );
  }
  const isSending = form.submitState.kind === "sending";
  return (
    <form
      className="meridian-workflow-step__form"
      onSubmit={(event) => {
        event.preventDefault();
        form.submit();
      }}
    >
      <p className="meridian-workflow-step__prompt">{read.form.prompt}</p>
      <ParamForm
        fields={read.form.fields}
        answers={form.answers}
        onAnswersChange={form.changeAnswers}
        issues={form.issues}
        isDisabled={isSending}
        idPrefix={idPrefix}
        pickFolder={picker.choose}
      />
      {form.draftRefusal === undefined ? null : (
        <WorkflowRefusal action="save draft" refusal={form.draftRefusal} />
      )}
      <div className="meridian-workflow-step__answer">
        <ActionButton type="submit" tone="primary" disabled={isSending}>
          Submit
        </ActionButton>
        {form.submitState.kind === "refused" ? (
          <WorkflowRefusal action="submit form" refusal={form.submitState.refusal} />
        ) : null}
      </div>
    </form>
  );
}
