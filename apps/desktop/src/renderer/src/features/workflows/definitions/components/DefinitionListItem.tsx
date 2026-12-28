import { EnabledSwitch } from "./EnabledSwitch.js";
import { MissedFire } from "../../components/MissedFire.js";
import { SkippedFire } from "./SkippedFire.js";
import { useState } from "react";
import { useAnnounce } from "#renderer/hooks/announce/useAnnounce.js";
import { announceWorkflowSave } from "../../components/PackageWarnings.js";
import { WINDOWED_ROW_INDEX_ATTRIBUTE } from "#renderer/lib/windowed-row-markers.js";
import "./DefinitionListItem.css";
import { Popover } from "@base-ui/react/popover";
import type {
  WorkflowDefinitionCreateResponse,
  WorkflowDefinitionSummary,
} from "@ai-sidekicks/contracts/workflow/definition/methods";
import {
  formatCount,
  formatRelativeTime,
  formatZonedDateTime,
} from "#renderer/lib/wire/figures.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { useClockLocale } from "#renderer/services/platform/hooks/useClockLocale.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import {
  abandonedReadRefusal,
  callDaemon,
  type DaemonReply,
} from "#renderer/services/daemon/reply.js";
import { WorkflowRefusal } from "../../components/WorkflowRefusal.js";
import { useHeldDefinition, type HoldDefinition } from "../hooks/useDefinitionWindow.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";
import { ActionButton } from "../../components/ActionButton.js";
import { RunStatusChip } from "../../components/RunStatusChip.js";
import { useWorkflowStart } from "../../hooks/useWorkflowStart.js";
import { useWorkflowCall } from "../../hooks/useWorkflowCall.js";
import { nodeKindWords } from "../../words.js";
import { RunNow } from "../../start/RunNow.js";
import { scheduledFire } from "../rows.js";
import type { WorkflowFiles } from "../hooks/useWorkflowFiles.js";

/** Edit the definition or operate on its current saved version. */
export function DefinitionListItem(props: {
  readonly index: number;
  readonly measure: React.RefCallback<HTMLTableRowElement>;
  readonly hold: HoldDefinition;
  readonly definition: WorkflowDefinitionSummary;
  readonly now: number;
  readonly bridge: PlatformBridge;
  readonly files: WorkflowFiles;
  readonly openRun: (id: string) => void;
  readonly edit: (id: string) => void;
  readonly refresh: () => void;
}): React.JSX.Element {
  const { definition, bridge, edit, refresh, now } = props;
  const { exportWorkflow } = props.files;
  const { id, name, schedule, lastRun, runCount } = definition;
  const [focused, setFocused] = useState(false);
  const [actionsOpen, setActionsOpen] = useState(false);
  const locale = useClockLocale();
  const announce = useAnnounce();
  const start = useWorkflowStart(bridge, props.openRun);
  const duplicate = useWorkflowCall(
    async (connection: symbol): Promise<DaemonReply<WorkflowDefinitionCreateResponse>> => {
      const latest = await callDaemon(bridge, "workflow.definition.read", { definitionId: id });
      if (connection !== bridge.transportReconnect.connection)
        return { status: "refused", refusal: abandonedReadRefusal() };
      if (latest.status === "refused") return latest;
      return callDaemon(bridge, "workflow.definition.create", {
        document: latest.value.document,
        origin: { kind: "duplicate", copiedVersionId: latest.value.workflowVersionId },
      });
    },
    (created, connection) => {
      if (connection !== bridge.transportReconnect.connection) return;
      announceWorkflowSave(announce, created);
      refresh();
      edit(created.definitionId);
    },
  );
  const remove = useWorkflowCall(
    () => callDaemon(bridge, "workflow.definition.delete", { definitionId: id }),
    refresh,
  );

  useHeldDefinition(
    props.hold,
    id,
    focused ||
      actionsOpen ||
      start.panel !== undefined ||
      duplicate.state.kind === "sending" ||
      remove.state.kind === "sending",
  );

  return (
    <tr
      ref={props.measure}
      aria-rowindex={props.index + 1}
      {...{ [WINDOWED_ROW_INDEX_ATTRIBUTE]: props.index }}
      onFocus={() => setFocused(true)}
      onBlur={() => setFocused(false)}
    >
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
        {definition.triggerKind !== "trigger.schedule" ? (
          "—"
        ) : schedule === undefined ? (
          "Off"
        ) : (
          <>
            {schedule.expression} · {schedule.timeZone}
            <small>
              {schedule.nextFireAt === undefined ? (
                "Off"
              ) : (
                <>
                  Next{" "}
                  <WireFigure
                    value={scheduledFire(schedule.nextFireAt, locale, schedule.timeZone)}
                    hoverLabel={formatZonedDateTime(schedule.nextFireAt, locale)}
                  />
                </>
              )}
            </small>
          </>
        )}
        {definition.lastMissedFire && (
          <small>
            Missed <MissedFire fire={definition.lastMissedFire} locale={locale} />
          </small>
        )}
        <SkippedFire definition={definition} locale={locale} />
      </td>
      <td>
        <EnabledSwitch
          hold={props.hold}
          bridge={bridge}
          definition={definition}
          refresh={refresh}
        />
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
          <WorkflowPopover label="Actions" title={name} onOpenChange={setActionsOpen}>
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
                duplicate.take(bridge.transportReconnect.connection);
              }}
            >
              Duplicate
            </ActionButton>
            {duplicate.state.kind === "refused" && (
              <WorkflowRefusal action="duplicate this workflow" refusal={duplicate.state.refusal} />
            )}
            {exportWorkflow && (
              <ActionButton
                disabled={props.files.busy}
                onClick={() => {
                  exportWorkflow(id, name);
                }}
              >
                Export…
              </ActionButton>
            )}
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
                <WorkflowRefusal action="delete this workflow" refusal={remove.state.refusal} />
              )}
            </WorkflowPopover>
          </WorkflowPopover>
        </div>
      </td>
    </tr>
  );
}
