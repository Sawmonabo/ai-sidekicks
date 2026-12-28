import { useFolderPicker } from "#renderer/services/daemon/hooks/useFolderPicker.js";
import { useReadScope } from "#renderer/hooks/useReadScope.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { CatalogFailure } from "#renderer/components/CatalogFailure/CatalogFailure.js";
import { useContext, useId, useState } from "react";
import { WorkflowServiceReadyContext } from "../service-ready.js";
import { deriveWorkflowHandles } from "@ai-sidekicks/contracts/workflow/definition/check";
import { useKindList } from "../hooks/useKindList.js";
import { useWorkflowChecks } from "../param-form/hooks/useWorkflowChecks.js";
import { workflowNodes } from "../canvas/nodes.js";
import { kindOf } from "../canvas/kinds.js";
import { Popover } from "@base-ui/react/popover";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type { WorkflowDefinitionId } from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowRunId } from "@ai-sidekicks/contracts/workflow/run/id";
import { PackageWarnings } from "../components/PackageWarnings.js";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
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
import { useRepositoryChoices } from "#renderer/services/daemon/hooks/useRepositoryChoices.js";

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
      glyph={saved === undefined ? undefined : "play"}
      disabled={props.disabled === true}
    >
      {open && definition !== undefined && definition.packageWarnings.length > 0 ? (
        <PackageWarnings definition={definition} />
      ) : open && definition !== undefined && props.saved === undefined ? (
        <LibraryRunForm
          key={definition.workflowVersionId}
          definition={definition}
          bridge={bridge}
          label={label}
          start={start}
        />
      ) : open && props.saved !== undefined ? (
        <RunForm
          key={JSON.stringify([props.saved.workflowVersionId, execution?.nodeId, execution?.scope])}
          previousRunId={props.previousRunId}
          disabled={props.disabled === true}
          definition={props.saved}
          repositoryParam={props.repositoryParam}
          bridge={bridge}
          execution={execution}
          label={label}
          start={start}
        />
      ) : query.state.kind === "failed" ? (
        <WorkflowRefusal
          action="load workflow"
          refusal={query.state.refusal}
          onTryAgain={query.retry}
        />
      ) : (
        <LoadingNotice title="Loading…" clock={clock} />
      )}
    </WorkflowPopover>
  );
}

type StartProps = (
  | {
      readonly saved: WorkflowDefinitionReadResponse;
      readonly previousRunId: WorkflowRunId | undefined;
      readonly repositoryParam: string | undefined;
      readonly latestVersionId?: never;
    }
  | {
      readonly saved?: never;
      readonly latestVersionId: WorkflowDefinitionReadResponse["workflowVersionId"];
    }
) & {
  readonly bridge: PlatformBridge;
  readonly definitionId: WorkflowDefinitionId;
  readonly disabled?: boolean;
  readonly start: WorkflowStart;
};

interface RunFormProps {
  readonly definition: WorkflowDefinitionReadResponse;
  readonly bridge: PlatformBridge;
  readonly execution: PartialExecution | undefined;
  readonly previousRunId: WorkflowRunId | undefined;
  readonly disabled: boolean;
  readonly label: string;
  readonly start: WorkflowStart;
  readonly repositoryParam: string | undefined;
}

// A Library row has no open graph. Load the same trigger capabilities only while its form is open.
function LibraryRunForm(
  props: Pick<RunFormProps, "definition" | "bridge" | "label" | "start">,
): React.JSX.Element {
  const catalog = useKindList(props.bridge);
  const checks = useWorkflowChecks(true);
  const clock = useClock();
  if (catalog.state.kind === "failed")
    return (
      <WorkflowRefusal
        action="load workflow steps"
        refusal={catalog.state.refusal}
        onTryAgain={catalog.retry}
      />
    );
  if (checks.state === "failed")
    return <CatalogFailure words="Couldn’t load workflow checks" retry={checks.loadAgain} />;
  if (catalog.state.kind !== "loaded" || checks.state !== "ready")
    return <LoadingNotice title="Loading…" clock={clock} />;
  const { trigger } = props.definition.document;
  const spec = kindOf(catalog.state.value.kinds, trigger);
  const repositoryParam =
    spec === undefined ? undefined : deriveWorkflowHandles(spec, trigger).repositoryParam;
  return (
    <RunForm
      {...props}
      repositoryParam={repositoryParam}
      execution={undefined}
      previousRunId={undefined}
      disabled={false}
    />
  );
}

function RunForm(props: RunFormProps): React.JSX.Element {
  const { definition, execution, bridge, start, repositoryParam, previousRunId } = props;
  const picker = useFolderPicker(bridge);
  const ready = useContext(WorkflowServiceReadyContext);
  const folders = useReadScope(bridge, ready ? "folder" : undefined);
  const trigger = definition.document.trigger;
  const fields = trigger.inputs ?? [];
  const asksRepository = execution === undefined || repositoryParam === undefined;
  const repositories = useRepositoryChoices(bridge, ready && asksRepository);
  // A reconnect can leave the previous run unread or replace it while this form stays open.
  const [reuseRun, setReuseRun] = useState<WorkflowRunId>();
  const reuseInput = reuseRun !== undefined;
  const previousUnavailable = reuseInput && reuseRun !== previousRunId;
  const refusedInputs =
    start.state.kind === "refused" ? start.state.refusal.workflowInputs : undefined;
  const initialProject =
    repositoryParam === undefined ? undefined : trigger.params[repositoryParam];
  const [repository, setRepository] = useState(
    typeof initialProject === "string" ? initialProject : "",
  );
  const [answers, setAnswers] = useState<Record<string, unknown>>(() =>
    Object.fromEntries(fields.map((field) => [field.name, field.default])),
  );
  const [issues, setIssues] = useState<ReadonlySet<string>>(() => new Set());
  const prefix = useId();
  function inputNeeded(name: string): string {
    return `${name} is needed before this can run.`;
  }
  function submit(): void {
    if (submitDisabled) return;
    const errors = new Set<string>();
    const values = Object.fromEntries(
      (reuseInput ? [] : fields).map((field) => {
        const answer = answers[field.name];
        if (
          field.required === true &&
          (answer === undefined || answer === null || (typeof answer === "string" && answer === ""))
        ) {
          errors.add(field.name);
        }
        const picked = field.type === "path" ? readPickedFolder(answer) : undefined;
        return [
          field.name,
          picked === undefined
            ? answer
            : "ref" in picked
              ? { workflowFolderRef: picked.ref }
              : picked.path,
        ];
      }),
    );
    setIssues(errors);
    if (errors.size > 0) return;
    start.take({
      definition,
      execution,
      reuseRun,
      ...(asksRepository && repository !== "" ? { projectId: repository as ProjectId } : {}),
      ...(reuseInput || fields.length === 0 ? {} : { input: [{ json: values }] }),
    });
  }
  const busy = !ready || props.disabled || start.state.kind === "sending";
  const submitDisabled = busy || previousUnavailable || (reuseInput && refusedInputs !== undefined);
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
            choices={repositories}
            value={repository}
            onChange={(next) => {
              start.reset();
              setReuseRun(undefined);
              setIssues(new Set());
              setRepository(next);
            }}
          />
        )}
        {execution !== undefined &&
          fields.length > 0 &&
          (previousRunId !== undefined || reuseInput) && (
            <label>
              <input
                type="checkbox"
                checked={reuseInput}
                disabled={!reuseInput && refusedInputs !== undefined}
                onChange={(event) => {
                  start.reset();
                  setReuseRun(event.target.checked ? previousRunId : undefined);
                  setIssues(new Set(refusedInputs));
                }}
              />
              {ready && previousUnavailable ? (
                <AnnouncedLine
                  element="span"
                  words={
                    previousRunId === undefined
                      ? "Reuse previous input · Run unavailable"
                      : "Reuse previous input · Run changed"
                  }
                  politeness="polite"
                />
              ) : (
                "Reuse previous input from this repository when available"
              )}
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
                issues.has(field.name) || refusedInputs?.includes(field.name)
                  ? inputNeeded(field.name)
                  : undefined
              }
              isDisabled={busy}
              pickFolder={async () => {
                if (busy || folders.isAbandoned) return null;
                const round = folders.openRound();
                const folder = await picker.choose();
                return round.isCurrent ? folder : null;
              }}
              onAnswerChange={(value) => {
                start.reset();
                setIssues((previous) => {
                  const remaining = new Set([...previous, ...(refusedInputs ?? [])]);
                  remaining.delete(field.name);
                  return remaining;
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
          nodes={workflowNodes(definition.document)}
        />
      )}
      <div className="meridian-workflow-line">
        <Popover.Close disabled={!ready || start.state.kind === "sending"} onClick={start.reset}>
          Cancel
        </Popover.Close>
        <ActionButton tone="primary" type="submit" disabled={submitDisabled}>
          {props.label}
        </ActionButton>
      </div>
    </form>
  );
}
