import { refusedActWords } from "#renderer/lib/code-words.js";
import { useId, useState } from "react";
import { Popover } from "@base-ui/react/popover";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  WorkflowDefinitionId,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import { PackageWarnings } from "../components/PackageWarnings.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { WorkflowRefusal } from "../components/WorkflowRefusal.js";
import { WorkflowPopover } from "../components/WorkflowPopover.js";
import { ActionButton } from "../components/ActionButton.js";
import { ParamLeafField } from "../param-form/ParamLeafField.js";
import { readPickedFolder } from "../param-form/answers.js";
import { useWorkflowQuery } from "../hooks/useWorkflowQuery.js";
import type { WorkflowStart, PartialExecution } from "../hooks/useWorkflowStart.js";
import { RepositoryField } from "#renderer/components/RepositoryField/RepositoryField.js";

/** Partial runs inherit the trigger's repository unless only a parent could supply it. */
export function needsRepositoryChoice(trigger: WorkflowTriggerNode): boolean {
  return trigger.kind === "trigger.chat" || trigger.kind === "trigger.subWorkflow";
}

/** Ask for inputs before starting a saved version. Library rows read the document only on demand. */
export function RunNow(props: StartProps): React.JSX.Element {
  const { start } = props;
  const open = start.panel !== undefined;
  const execution = start.panel === "manual" ? undefined : start.panel;
  const clock = useClock();
  const { bridge, definitionId, saved } = props;
  const query = useWorkflowQuery(
    bridge,
    open && saved === undefined ? props.latestVersionId : undefined,
    async (signal) =>
      unwrapDaemonReply(
        await callDaemon(bridge, "workflow.definition.read", { definitionId }, { signal }),
      ),
  );
  const definition = saved ?? (query.state.kind === "loaded" ? query.state.value : undefined);
  const label =
    execution === undefined
      ? "Run now"
      : execution.scope === "node"
        ? "Run this node"
        : "Run from here";
  return (
    <WorkflowPopover
      open={open}
      onOpenChange={(show) => {
        start.setPanel(show ? (start.panel ?? "manual") : undefined);
      }}
      label={label}
      primary={saved !== undefined && execution === undefined}
      disabled={props.disabled === true}
    >
      {open && definition !== undefined && definition.packageWarnings.length > 0 ? (
        <PackageWarnings definition={definition} />
      ) : open && definition !== undefined ? (
        <RunForm
          key={JSON.stringify([definition.workflowVersionId, execution?.nodeId, execution?.scope])}
          hasPreviousInput={props.hasPreviousInput === true}
          definition={definition}
          bridge={bridge}
          execution={execution}
          label={label}
          start={start}
        />
      ) : query.state.kind === "failed" ? (
        <div role="alert">
          {refusedActWords("load workflow", query.state.refusal)}
          <TryAgainButton onPress={query.retry} />
        </div>
      ) : (
        <LoadingNotice title="Loading…" clock={clock} />
      )}
    </WorkflowPopover>
  );
}

type StartProps = (
  | { readonly saved: WorkflowDefinitionReadResponse; readonly latestVersionId?: never }
  | {
      readonly saved?: never;
      readonly latestVersionId: WorkflowDefinitionReadResponse["workflowVersionId"];
    }
) & {
  readonly bridge: PlatformBridge;
  readonly definitionId: WorkflowDefinitionId;
  readonly disabled?: boolean;
  readonly hasPreviousInput?: boolean;
  readonly start: WorkflowStart;
};

function RunForm(props: {
  readonly definition: WorkflowDefinitionReadResponse;
  readonly bridge: PlatformBridge;
  readonly execution: PartialExecution | undefined;
  readonly hasPreviousInput: boolean;
  readonly label: string;
  readonly start: WorkflowStart;
}): React.JSX.Element {
  const { definition, execution, bridge, start } = props;
  const trigger = definition.document.trigger;
  const fields = trigger.inputs ?? [];
  const asksRepository = execution === undefined || needsRepositoryChoice(trigger);
  const canReuse = execution !== undefined && props.hasPreviousInput && fields.length > 0;
  const [reuse, setReuse] = useState(false);
  const refusedInputs =
    start.state.kind === "refused" ? start.state.refusal.workflowInputs : undefined;
  const reuseInput = canReuse && reuse && refusedInputs === undefined;
  const [repository, setRepository] = useState(
    execution === undefined && typeof trigger.params["project"] === "string"
      ? trigger.params["project"]
      : "",
  );
  const [answers, setAnswers] = useState<Record<string, unknown>>(() =>
    Object.fromEntries(fields.map((field) => [field.name, field.default])),
  );
  const [issues, setIssues] = useState<Record<string, string>>({});
  const prefix = useId();
  function inputNeeded(name: string): string {
    return `${name} is needed before this can run.`;
  }
  function submit(): void {
    const errors: Record<string, string> = {};
    const values = Object.fromEntries(
      (reuseInput ? [] : fields).map((field) => {
        const answer = answers[field.name];
        if (
          field.required === true &&
          (answer === undefined ||
            answer === null ||
            (typeof answer === "string" && answer.trim() === ""))
        ) {
          errors[field.name] = inputNeeded(field.name);
        }
        const picked = field.type === "path" ? readPickedFolder(answer) : undefined;
        return [
          field.name,
          picked === undefined || picked === null ? answer : { workflowFolderRef: picked.ref },
        ];
      }),
    );
    setIssues(errors);
    if (Object.keys(errors).length > 0) return;
    start.take({
      definition,
      execution,
      ...(asksRepository && repository !== "" ? { projectId: repository as ProjectId } : {}),
      ...(reuseInput || fields.length === 0 ? {} : { input: [{ json: values }] }),
    });
  }
  const busy = start.state.kind === "sending";
  return (
    <form
      className="meridian-workflow-fields"
      onSubmit={(event) => {
        event.preventDefault();
        submit();
      }}
    >
      <fieldset disabled={busy} className="meridian-workflow-fields">
        {asksRepository && (
          <RepositoryField
            bridge={bridge}
            value={repository}
            onChange={(next) => {
              start.reset();
              setReuse(false);
              setIssues({});
              setRepository(next);
            }}
          />
        )}
        {canReuse && (
          <label>
            <input
              type="checkbox"
              checked={reuseInput}
              disabled={refusedInputs !== undefined}
              onChange={(event) => {
                start.reset();
                setReuse(event.target.checked);
                setIssues({});
              }}
            />
            Reuse previous input from this repository when available
          </label>
        )}
        {!reuseInput &&
          fields.map((field, index) => (
            <ParamLeafField
              key={field.name}
              controlId={`${prefix}-${index}`}
              field={{
                id: field.name,
                label: field.name,
                required: field.required === true,
                type: field.type,
                ...(field.type === "select"
                  ? { options: field.options.map((value) => ({ label: value, value })) }
                  : {}),
              }}
              answer={answers[field.name]}
              issue={
                issues[field.name] ??
                (refusedInputs?.includes(field.name) ? inputNeeded(field.name) : undefined)
              }
              isDisabled={busy}
              pickFolder={() => bridge.native.showOpenDialog({ purpose: "pickFolder" })}
              onAnswerChange={(value) => {
                setReuse(false);
                start.reset();
                setIssues((previous) => {
                  const refused = (refusedInputs ?? []).map((name) => [name, inputNeeded(name)]);
                  const { [field.name]: _resolved, ...rest } = {
                    ...previous,
                    ...Object.fromEntries(refused),
                  };
                  return rest;
                });
                setAnswers((current) => ({ ...current, [field.name]: value }));
              }}
            />
          ))}
      </fieldset>
      {start.state.kind === "refused" && (
        <WorkflowRefusal
          action="start this run"
          refusal={start.state.refusal}
          nodes={[trigger, ...definition.document.nodes]}
        />
      )}
      <div className="meridian-workflow-line">
        <Popover.Close disabled={busy}>Cancel</Popover.Close>
        <ActionButton tone="primary" type="submit" disabled={busy}>
          {props.label}
        </ActionButton>
      </div>
    </form>
  );
}
