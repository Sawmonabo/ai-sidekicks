import { EnabledSwitch } from "./EnabledSwitch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import "./DefinitionListItem.css";
import { Popover } from "@base-ui/react/popover";
import type { WorkflowDefinitionSummary } from "@ai-sidekicks/contracts/workflow/definition/methods";
import {
  formatCount,
  formatRelativeTime,
  formatClockTime,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { ActionButton } from "../../components/ActionButton.js";
import { RunStatusChip } from "../../components/RunStatusChip.js";
import { useWorkflowStart } from "../../hooks/useWorkflowStart.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { nodeKindWords } from "../../words.js";
import { RunNow } from "../../start/RunNow.js";
import { scheduledFire, workflowCopyName } from "../rows.js";
import type { WorkflowFiles } from "../hooks/useWorkflowFiles.js";

/** Edit the definition or operate on its current saved version. */
export function DefinitionListItem(props: {
  readonly definition: WorkflowDefinitionSummary;
  readonly definitions: readonly WorkflowDefinitionSummary[];
  readonly now: number;
  readonly bridge: PlatformBridge;
  readonly files: WorkflowFiles;
  readonly openRun: (id: string) => void;
  readonly edit: (id: string) => void;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { definition, bridge, edit, refresh, now } = props;
  const { id, name, schedule, lastSkippedFire: skip, lastRun, runCount } = definition;
  const locale = useClockLocale();
  const start = useWorkflowStart(bridge, props.openRun);
  const duplicate = useWorkflowCall(
    async () => {
      const latest = await callDaemon(bridge, "workflow.definition.read", { definitionId: id });
      if (latest.status === "refused") return latest;
      return callDaemon(bridge, "workflow.definition.create", {
        document: { ...latest.value.document, name: workflowCopyName(name, props.definitions) },
        origin: { kind: "duplicate", copiedVersionId: latest.value.workflowVersionId },
      });
    },
    (created) => {
      refresh();
      edit(created.definitionId);
    },
  );
  const remove = useWorkflowCall(
    () => callDaemon(bridge, "workflow.definition.delete", { definitionId: id }),
    refresh,
  );

  return (
    <tr>
      <th scope="row" className="meridian-definition-row__name">
        <button
          type="button"
          className="meridian-definition-row__open"
          onClick={() => {
            edit(id);
          }}
        >
          {name}
        </button>
        <div className="meridian-workflow-line">
          {definition.tags.map((tag) => (
            <span key={tag} className="meridian-workflow-tag">
              {tag}
            </span>
          ))}
        </div>
      </th>
      <td>{nodeKindWords(definition.triggerKind)}</td>
      <td>
        {schedule === undefined ? (
          "—"
        ) : (
          <>
            {schedule.expression} · {schedule.timeZone}
            {schedule.nextFireAt !== undefined && (
              <small>Next {scheduledFire(schedule.nextFireAt, locale, schedule.timeZone)}</small>
            )}
          </>
        )}
        {skip !== undefined && (
          <small>
            {formatClockTime(skip.scheduledAt, locale)} skipped · the{" "}
            {formatClockTime(skip.runningSince, locale)} run was still going
          </small>
        )}
      </td>
      <td>
        <EnabledSwitch bridge={bridge} definition={definition} refresh={refresh} />
      </td>
      <td>
        {lastRun === undefined ? (
          "—"
        ) : (
          <button
            type="button"
            className="meridian-definition-row__open"
            onClick={() => {
              props.openRun(lastRun.workflowRunId);
            }}
          >
            <RunStatusChip status={lastRun.status} />
            <small>{formatRelativeTime(lastRun.startedAt, now)}</small>
          </button>
        )}
      </td>
      <td>
        <WireFigure value={formatCount(runCount)} />
      </td>
      <td>
        <WireFigure
          value={formatRelativeTime(definition.updatedAt, now)}
          hoverLabel={formatZonedDateTime(definition.updatedAt, locale)}
        />
      </td>
      <td>
        <div className="meridian-workflow-line">
          <RunNow
            bridge={bridge}
            definitionId={id}
            latestVersionId={definition.latestWorkflowVersionId}
            start={start}
          />
          <WorkflowPopover label="Actions" title={name}>
            <ActionButton
              onClick={() => {
                edit(id);
              }}
            >
              Edit
            </ActionButton>
            <ActionButton
              disabled={duplicate.state.kind === "sending"}
              onClick={() => {
                duplicate.take(undefined);
              }}
            >
              Duplicate
            </ActionButton>
            {duplicate.state.kind === "refused" && (
              <small role="alert">
                {refusedActWords("duplicate this workflow", duplicate.state.refusal)}
              </small>
            )}
            <ActionButton
              disabled={props.files.busy}
              onClick={() => {
                props.files.exportWorkflow(id, name);
              }}
            >
              Export…
            </ActionButton>
            <WorkflowPopover label="Delete" title={`Delete ${name}?`}>
              <p>
                This cannot be undone. {formatCount(runCount)}{" "}
                {runCount === 1
                  ? "run keeps its pinned version"
                  : "runs keep their pinned versions"}
                .
              </p>
              <div className="meridian-workflow-line">
                <Popover.Close>Cancel</Popover.Close>
                <ActionButton
                  disabled={remove.state.kind === "sending"}
                  onClick={() => {
                    remove.take(undefined);
                  }}
                >
                  Delete
                </ActionButton>
              </div>
              {remove.state.kind === "refused" && (
                <small role="alert">
                  {refusedActWords("delete this workflow", remove.state.refusal)}
                </small>
              )}
            </WorkflowPopover>
          </WorkflowPopover>
        </div>
      </td>
    </tr>
  );
}
