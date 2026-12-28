import { useContext, useMemo, useState } from "react";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import type {
  WorkflowNodeOnError,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useBindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import { ActionButton } from "../../components/ActionButton.js";
import { NodeLink } from "../../components/NodeLink.js";
import { StepPermission } from "../../components/StepPermission.js";
import { MissedFire } from "../../components/MissedFire.js";
import { SkippedFire } from "../../definitions/components/SkippedFire.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useRunTimesNow } from "../../hooks/useRunTimesNow.js";
import { isGoing } from "../../runs/controls.js";
import { nodeExecution } from "../../runs/steps.js";
import { stepTabKey } from "../../runs/page/step/address.js";
import { StepExecution } from "../../runs/page/step/components/StepExecution.js";
import { StepError } from "../../runs/page/step/components/StepError.js";
import { RetryStep } from "../../runs/page/step/components/RetryStep.js";
import { credentialRemedy } from "../../runs/page/step/receipts.js";
import { useWorkflowSecrets } from "../hooks/useWorkflowSecrets.js";
import { NODE_ERROR_WORDS, nodeKindWords } from "../../words.js";
import { kindOf } from "../../canvas/kinds.js";
import { workflowNodes } from "../../canvas/nodes.js";
import { replaceNode } from "../document.js";
import { connectionPorts } from "../graph/connection.js";
import { inspectorInput, type InputFieldChoice, type Inspection } from "./context.js";
import { Parameters } from "./Parameters.js";
import { TriggerInputs } from "./TriggerInputs.js";
import { Webhook } from "./Webhook.js";
import { KeptValues } from "./KeptValues.js";
import { NodeData, pinDraftPath } from "./NodeData.js";

const EDITOR_TABS = ["Parameters", "Settings"] as const;
const TABS = [...EDITOR_TABS, "Input", "Output", "Schema", "Error"] as const;

/** All edits are written to the draft while the selected node still owns focus. */
export function Inspector(props: Inspection): React.JSX.Element {
  const { editing, node, kinds, run, summary } = props;
  const { document, isSelectionToolOnly: toolOnly } = editing;
  const savedTrigger =
    document.trigger?.id === node.id &&
    editing.saved?.document.trigger.id === node.id &&
    editing.saved.document.trigger.kind === node.kind
      ? editing.saved
      : undefined;
  const currentTrigger =
    (node.kind === "trigger.schedule" || node.kind === "trigger.webhook") &&
    summary?.triggerKind === node.kind &&
    summary.latestWorkflowVersionId === savedTrigger?.workflowVersionId
      ? summary
      : undefined;
  const kind = kindOf(kinds, node);
  const tabs = toolOnly ? EDITOR_TABS : TABS;
  const [execution, setExecution] = useState<{ runId: string; index: number }>();
  const index = execution?.runId === run?.workflowRunId ? execution?.index : undefined;
  const { passes, picked, latest, attached } = useMemo(
    () => nodeExecution(run?.steps ?? [], node.id, index, props.runDocument),
    [run?.steps, node.id, index, props.runDocument],
  );
  const step = picked?.step;
  const [schemaOpen, setSchemaOpen] = useState(false);
  const [selectedTab, setTab] = useState<(typeof TABS)[number] | undefined>(() =>
    editing.unfinished.has(pinDraftPath(node.id)) ? "Output" : undefined,
  );
  const [openedLive] = useState(() => run !== undefined && isGoing(run.status));
  const initial =
    step?.error !== undefined
      ? "Error"
      : openedLive || (run !== undefined && isGoing(run.status))
        ? "Output"
        : "Parameters";
  const tab =
    toolOnly && selectedTab !== "Settings"
      ? "Parameters"
      : selectedTab === "Error" && step?.error === undefined
        ? "Output"
        : (selectedTab ?? initial);
  const showsParams = tab === "Parameters" || tab === "Input" || tab === "Schema";
  const [chosen, setChosen] = useState<{ source: string; path: string }>();
  const source = step && showsParams ? stepTabKey(step, "input") : undefined;
  const inputField: InputFieldChoice | undefined =
    source === undefined
      ? undefined
      : {
          path: chosen?.source === source ? chosen.path : undefined,
          choose: (path) => setChosen(path === undefined ? undefined : { source, path }),
        };
  const inspection = { ...props, inputField };
  const ready = useContext(WorkflowServiceReadyContext);
  const bindings = useBindingCatalog(ready && showsParams && kind?.category === "agent");
  const secrets = useWorkflowSecrets(
    props.location.sources.bridge,
    ready && showsParams ? kind?.params : undefined,
  );
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  function edit(next: WorkflowTriggerNode, group?: string): void {
    editing.change(
      replaceNode(document, next),
      undefined,
      group === undefined ? undefined : `${node.id}/${group}`,
    );
  }
  const { retry, ...withoutRetry } = node;
  const path = `${node.id}/settings`;
  const canPin = editing.graph.nodeHandles[node.id]?.canPin === true;
  const parameters =
    kind !== undefined ? (
      <>
        {inputField?.path !== undefined && (
          <div className="meridian-workflow-line">
            <code className="meridian-workflow-chosen-field">{inputField.path}</code>
            <ActionButton onClick={() => setChosen(undefined)}>Cancel</ActionButton>
          </div>
        )}
        <Parameters
          secrets={secrets}
          bindings={bindings}
          inspection={{
            ...inspection,
            previewKey: latest === undefined ? undefined : stepTabKey(latest, "input"),
          }}
          specs={kind.params}
          params={node.params}
          update={(params, key) => {
            edit({ ...node, params }, key);
          }}
        />
      </>
    ) : (
      <StandingContent>
        <AnnouncedLine
          element="p"
          className="meridian-workflow-field-failure"
          words="This node is unavailable"
          politeness="assertive"
        />
      </StandingContent>
    );
  const showExecution = run !== undefined && tab !== "Parameters" && tab !== "Settings";
  const nowMs = useRunTimesNow({
    drawn: showExecution ? [step] : [],
    isTicking: false,
    namesDays: showExecution && step !== undefined,
    isPartOfDayShown: false,
  });
  return (
    <aside className="meridian-workflow-inspector" aria-label="Node inspector">
      <div className="meridian-workflow-line">
        <strong>
          {kind?.displayName ?? nodeKindWords(node.kind)} v
          <WireFigure value={formatCount(node.kindVersion)} />
        </strong>
        {props.stale && step !== undefined && <small>Stale</small>}
        <span className="meridian-workflow-spacer" />
        <ActionButton
          onClick={() => {
            edit({ ...node, disabled: !node.disabled });
          }}
        >
          {node.disabled ? "Enable" : "Disable"}
        </ActionButton>
        <ActionButton onClick={editing.deleteSelection}>Delete</ActionButton>
        <ActionButton
          aria-label="Close inspector"
          onClick={() => {
            editing.setInspectorOpen(false);
          }}
        >
          ×
        </ActionButton>
      </div>
      {step?.permissionLevel !== undefined && <StepPermission step={step} />}
      <input
        aria-label="Node name"
        {...inspectorInput(editing, `${path}/name`, node.name, (name) => {
          edit({ ...node, name }, "name");
        })}
      />
      <div className="meridian-workflow-line">
        {tabs
          .filter((value) => value !== "Error" || step?.error !== undefined)
          .map((value) => (
            <ActionButton
              key={value}
              aria-pressed={tab === value}
              onClick={() => {
                setChosen(undefined);
                setTab(value);
              }}
            >
              {value}
            </ActionButton>
          ))}
      </div>
      <div className="meridian-workflow-scroll meridian-workflow-fields" ref={scroll}>
        {showExecution && (
          <>
            <div className="meridian-workflow-line">
              <StepExecution
                attached={attached}
                picked={picked}
                passes={passes}
                onSelectExecution={(index) => {
                  setChosen(undefined);
                  setExecution(
                    index === undefined ? undefined : { runId: run.workflowRunId, index },
                  );
                }}
              />
              {step?.pinHash !== undefined && <small>Ran with pinned data</small>}
            </div>
            {step !== undefined && (
              <small>
                Started <DayClockFigure at={step.startedAt} nowMs={nowMs} locale={props.locale} />
                {step.finishedAt !== undefined && (
                  <>
                    {" "}
                    · Finished{" "}
                    <DayClockFigure at={step.finishedAt} nowMs={nowMs} locale={props.locale} />
                  </>
                )}
              </small>
            )}
          </>
        )}
        {tab === "Parameters" ? (
          <>
            <small>{kind?.description}</small>
            <Connections editing={editing} node={node} />
            {!toolOnly && step !== undefined && (
              <details
                onToggle={(event) => {
                  setSchemaOpen(event.currentTarget.open);
                }}
              >
                <summary>Input fields</summary>
                {schemaOpen && (
                  <NodeData inspection={inspection} which="Schema" step={step} canPin={false} />
                )}
              </details>
            )}
            {parameters}
            {node.id === document.trigger?.id && (
              <TriggerInputs node={node} editing={editing} change={edit} />
            )}
            {currentTrigger?.lastMissedFire && (
              <fieldset>
                <legend>Last missed fire</legend>
                <small>
                  <MissedFire fire={currentTrigger.lastMissedFire} locale={props.locale} />
                </small>
              </fieldset>
            )}
            {currentTrigger && (
              <SkippedFire definition={currentTrigger} locale={props.locale} inInspector />
            )}
            {node.kind === "flow.setVars" &&
              node.params["keepForLater"] === true &&
              editing.saved !== undefined && (
                <KeptValues inspection={props} definitionId={editing.saved.id} />
              )}
            {ready &&
              node.kind === "trigger.webhook" &&
              (savedTrigger ? (
                <Webhook
                  key={savedTrigger.workflowVersionId}
                  saved={savedTrigger}
                  locale={props.locale}
                  skippedAt={currentTrigger?.lastSkippedFire?.scheduledAt}
                  feed={props.location.sources.feed}
                />
              ) : (
                <small>Save the workflow to get its address and create a token</small>
              ))}
          </>
        ) : tab === "Settings" ? (
          <>
            {!toolOnly && (
              <>
                <label>
                  Order
                  <input
                    type="number"
                    {...inspectorInput(editing, `${path}/order`, node.order, (order) => {
                      edit({ ...node, order: Number(order) }, "order");
                    })}
                  />
                </label>
                <label>
                  On error
                  <select
                    value={node.onError ?? "stop"}
                    onChange={(event) => {
                      edit({ ...node, onError: event.target.value as WorkflowNodeOnError });
                    }}
                  >
                    {Object.entries(NODE_ERROR_WORDS).map(([value, label]) => (
                      <option key={value} value={value}>
                        {label}
                      </option>
                    ))}
                  </select>
                </label>
                <label>
                  <input
                    type="checkbox"
                    checked={retry !== undefined}
                    onChange={(event) => {
                      editing.holdInput(`${path}/tries`, undefined);
                      editing.holdInput(`${path}/wait`, undefined);
                      edit(
                        event.target.checked
                          ? { ...node, retry: { maxTries: 2, waitMs: 0 } }
                          : withoutRetry,
                      );
                    }}
                  />{" "}
                  Retry
                </label>
                {retry !== undefined && (
                  <>
                    <label>
                      Maximum tries
                      <input
                        type="number"
                        min={1}
                        {...inspectorInput(editing, `${path}/tries`, retry.maxTries, (tries) => {
                          edit({ ...node, retry: { ...retry, maxTries: Number(tries) } }, "tries");
                        })}
                      />
                    </label>
                    <label>
                      Wait in milliseconds
                      <input
                        type="number"
                        min={0}
                        {...inspectorInput(editing, `${path}/wait`, retry.waitMs, (wait) => {
                          edit({ ...node, retry: { ...retry, waitMs: Number(wait) } }, "wait");
                        })}
                      />
                    </label>
                  </>
                )}
                <label>
                  <input
                    type="checkbox"
                    checked={node.executeOnce === true}
                    onChange={(event) => {
                      edit({ ...node, executeOnce: event.target.checked });
                    }}
                  />{" "}
                  Execute once
                </label>
                <label>
                  <input
                    type="checkbox"
                    checked={node.alwaysOutputData === true}
                    onChange={(event) => {
                      edit({ ...node, alwaysOutputData: event.target.checked });
                    }}
                  />{" "}
                  Always output data
                </label>
              </>
            )}
            <label>
              <input
                type="checkbox"
                checked={node.disabled === true}
                onChange={(event) => {
                  edit({ ...node, disabled: event.target.checked });
                }}
              />{" "}
              Disabled
            </label>
            <label>
              Notes
              <textarea
                value={node.notes ?? ""}
                onChange={(event) => {
                  edit({ ...node, notes: event.target.value }, "notes");
                }}
              />
            </label>
          </>
        ) : tab === "Error" ? (
          run !== undefined &&
          step !== undefined && (
            <>
              <StepError run={run} step={step} />
              {credentialRemedy(step) !== undefined && (
                <RetryStep
                  key={run.workflowRunId}
                  run={run}
                  step={step}
                  nodeName={node.name}
                  bridge={props.location.sources.bridge}
                  onOpenRun={props.location.openRun}
                />
              )}
            </>
          )
        ) : (
          <>
            <NodeData
              key={
                step === undefined
                  ? tab
                  : `${tab}/${step.workflowRunId}/${String(step.executionIndex)}`
              }
              inspection={inspection}
              step={step}
              which={tab}
              canPin={canPin}
            />
            {showsParams && (
              <>
                <strong>Parameters</strong>
                {parameters}
              </>
            )}
          </>
        )}
      </div>
    </aside>
  );
}

function Connections({ editing, node }: Pick<Inspection, "editing" | "node">): React.ReactNode {
  const { graph, document, select, disconnect } = editing;
  const nodes = new Map(workflowNodes(document).map((entry) => [entry.id, entry]));
  return graph.edges.map((edge) => {
    const incoming = edge.target === node.id;
    if (!incoming && edge.source !== node.id) return null;
    const { input, output } = connectionPorts(graph, edge);
    if (input?.type === "main" && output?.type === "main") return null;
    const peer = nodes.get(incoming ? edge.source : edge.target);
    const label =
      input === undefined || output === undefined ? "Missing port" : incoming ? "Tool" : "Used by";
    return (
      <div className="meridian-workflow-line" key={edge.id}>
        <small>{label}</small>
        {peer !== undefined && <NodeLink node={peer} select={select} />}
        <ActionButton
          aria-label={peer === undefined ? "Disconnect" : `Disconnect ${peer.name}`}
          onClick={() => disconnect(edge.id)}
        >
          Disconnect
        </ActionButton>
      </div>
    );
  });
}
