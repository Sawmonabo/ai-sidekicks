import { refusedActWords } from "#renderer/lib/code-words.js";
import { useContext, useId, useState } from "react";
import { Popover } from "@base-ui/react/popover";
import type { ProjectId } from "@ai-sidekicks/contracts/project";
import type {
  WorkflowDefinitionId,
  WorkflowNodeId,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowDefinitionReadResponse } from "@ai-sidekicks/contracts/workflow/definition/methods";
import type { WorkflowNodeExecuteScope } from "@ai-sidekicks/contracts/workflow/run/control";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { HeldStartContext } from "./held.js";
import { WorkflowPopover } from "../components/WorkflowPopover.js";
import { ActionButton } from "../components/ActionButton.js";
import { ParamLeafField } from "../param-form/ParamLeafField.js";
import { readPickedFolder } from "../param-form/answers.js";
import { useWorkflowQuery } from "../hooks/useWorkflowQuery.js";
import { useWorkflowCall } from "../hooks/useWorkflowCall.js";
import { RepositoryField } from "#renderer/components/RepositoryField/RepositoryField.js";

/** A partial execution and the nodes whose prior output is stale. */
export interface PartialExecution {
  readonly nodeId: WorkflowNodeId;
  readonly scope: WorkflowNodeExecuteScope;
  readonly dirtyNodeIds?: WorkflowNodeId[];
}

/** Ask for inputs before starting a saved version. Library rows read the document only on demand. */
export function RunNow(props: StartProps): React.JSX.Element {
  const [show, setShow] = useState(false);
  const open = props.open ?? show;
  const change = props.onOpenChange ?? setShow;
  const clock = useClock();
  const { bridge, definitionId, saved } = props;
  const query = useWorkflowQuery(
    bridge,
    open && saved === undefined ? definitionId : undefined,
    async (signal) =>
      unwrapDaemonReply(
        await callDaemon(bridge, "workflow.definition.read", { definitionId }, { signal }),
      ),
  );
  const definition = saved ?? (query.state.kind === "loaded" ? query.state.value : undefined);
  const label =
    props.execution === undefined
      ? "Run now"
      : props.execution.scope === "node"
        ? "Run this node"
        : "Run from here";
  return (
    <WorkflowPopover
      open={open}
      onOpenChange={change}
      label={label}
      primary={saved !== undefined && props.execution === undefined}
    >
      {open && definition !== undefined ? (
        <RunForm
          key={definition.workflowVersionId}
          definition={definition}
          bridge={bridge}
          execution={props.execution}
          label={label}
          onStarted={(id) => {
            change(false);
            props.onStarted(id);
          }}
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

interface StartProps {
  readonly bridge: PlatformBridge;
  readonly definitionId: WorkflowDefinitionId;
  readonly saved?: WorkflowDefinitionReadResponse;
  readonly execution?: PartialExecution;
  readonly onStarted: (id: string) => void;
  readonly open?: boolean;
  readonly onOpenChange?: (open: boolean) => void;
}

function RunForm(props: {
  readonly definition: WorkflowDefinitionReadResponse;
  readonly bridge: PlatformBridge;
  readonly execution: PartialExecution | undefined;
  readonly label: string;
  readonly onStarted: (id: string) => void;
}): React.JSX.Element {
  const { definition, execution, bridge } = props;
  const followHeldStart = useContext(HeldStartContext);
  const trigger = definition.document.trigger;
  const fields = trigger.inputs ?? [];
  const asksRepository =
    execution === undefined ||
    trigger.kind === "trigger.chat" ||
    trigger.kind === "trigger.subWorkflow";
  const [repository, setRepository] = useState(
    typeof trigger.params["project"] === "string" ? trigger.params["project"] : "",
  );
  const [answers, setAnswers] = useState<Record<string, unknown>>(() =>
    Object.fromEntries(fields.map((field) => [field.name, field.default])),
  );
  const [issues, setIssues] = useState<Record<string, string>>({});
  const prefix = useId();
  const start = useWorkflowCall(
    (values: Record<string, unknown>) => {
      const common = {
        clientIdempotencyKey: crypto.randomUUID(),
        workflowVersionId: definition.workflowVersionId,
        ...(repository === "" ? {} : { projectId: repository as ProjectId }),
        ...(fields.length === 0 ? {} : { input: [{ json: values }] }),
      };
      const reply =
        execution === undefined
          ? callDaemon(bridge, "workflow.run.start", { ...common, mode: "manual" })
          : callDaemon(bridge, "workflow.node.execute", { ...common, ...execution });
      followHeldStart?.(definition.document.name, reply);
      return reply;
    },
    (result: { workflowRunId: string }) => {
      props.onStarted(result.workflowRunId);
    },
  );
  function submit(): void {
    const errors: Record<string, string> = {};
    const values = Object.fromEntries(
      fields.map((field) => {
        const answer = answers[field.name];
        if (
          field.required === true &&
          (answer === undefined ||
            answer === null ||
            (typeof answer === "string" && answer.trim() === ""))
        ) {
          errors[field.name] = `${field.name} is needed before this can run.`;
        }
        const picked = field.type === "path" ? readPickedFolder(answer) : undefined;
        return [
          field.name,
          picked === undefined || picked === null ? answer : { workflowFolderRef: picked.ref },
        ];
      }),
    );
    setIssues(errors);
    if (Object.keys(errors).length === 0) start.take(values);
  }
  const busy = start.state.kind === "sending";
  const failedNodes =
    start.state.kind === "refused" ? start.state.refusal.workflowNodes : undefined;
  const names = [trigger, ...definition.document.nodes]
    .filter((node) => failedNodes?.includes(node.id))
    .map((node) => node.name);
  return (
    <form
      className="meridian-workflow-fields"
      onSubmit={(event) => {
        event.preventDefault();
        submit();
      }}
    >
      {asksRepository && (
        <RepositoryField bridge={bridge} value={repository} onChange={setRepository} />
      )}
      {fields.map((field, index) => (
        <ParamLeafField
          key={field.name}
          controlId={`${prefix}-${index}`}
          field={{
            id: field.name,
            label: field.name + (field.required === true ? "" : " (optional)"),
            type: field.type,
            ...(field.type === "select"
              ? { options: field.options.map((value) => ({ label: value, value })) }
              : {}),
          }}
          answer={answers[field.name]}
          issue={issues[field.name]}
          isDisabled={busy}
          pickFolder={() => bridge.native.showOpenDialog({ purpose: "pickFolder" })}
          onAnswerChange={(value) => {
            setAnswers({ ...answers, [field.name]: value });
          }}
        />
      ))}
      {start.state.kind === "refused" && (
        <p role="alert">
          {refusedActWords("start this run", start.state.refusal)} {names.join(", ")}
        </p>
      )}
      <div className="meridian-workflow-line">
        <Popover.Close>Cancel</Popover.Close>
        <ActionButton tone="primary" type="submit" disabled={busy}>
          {props.label}
        </ActionButton>
      </div>
    </form>
  );
}
