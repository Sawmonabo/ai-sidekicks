import { useState } from "react";
import type {
  WorkflowNodeOnError,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { useBindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import { ActionButton } from "../../components/ActionButton.js";
import { NodeLink } from "../../components/NodeLink.js";
import { StepPermission } from "../../components/StepPermission.js";
import { SkippedFire } from "../../definitions/components/SkippedFire.js";
import { latestStepByNode } from "../../runs/page/graph/node-views.js";
import { StepError } from "../../runs/page/step/components/StepError.js";
import { RetryStep } from "../../runs/page/step/components/RetryStep.js";
import { credentialRemedy } from "../../runs/page/step/receipts.js";
import { useWorkflowSecrets } from "../hooks/useWorkflowSecrets.js";
import { nodeKindWords } from "../../words.js";
import { kindOf } from "../../canvas/kinds.js";
import { workflowNodes } from "../../canvas/nodes.js";
import { replaceNode } from "../document.js";
import { connectionPorts } from "../graph/connection.js";
import { inspectorInput, type Inspection } from "./context.js";
import { Parameters } from "./Parameters.js";
import { TriggerInputs } from "./TriggerInputs.js";
import { Webhook } from "./Webhook.js";
import { KeptValues } from "./KeptValues.js";
import { NodeData } from "./NodeData.js";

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
  const step = run === undefined ? undefined : latestStepByNode(run.steps).get(node.id);
  const [schemaOpen, setSchemaOpen] = useState(false);
  const [selectedTab, setTab] = useState<(typeof TABS)[number]>();
  const tab =
    toolOnly && selectedTab !== "Settings"
      ? "Parameters"
      : selectedTab === "Error" && step?.error === undefined
        ? "Output"
        : (selectedTab ?? (step?.error === undefined ? "Parameters" : "Error"));
  const bindings = useBindingCatalog(tab === "Parameters" && kind?.category === "agent");
  const secrets = useWorkflowSecrets(
    props.location.sources.bridge,
    tab === "Parameters" ? kind?.params : undefined,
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
  return (
    <aside className="meridian-workflow-inspector" aria-label="Node inspector">
      <div className="meridian-workflow-line">
        <strong>{kind?.displayName ?? nodeKindWords(node.kind)}</strong>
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
      {step?.permissionLevel !== undefined && (
        <StepPermission step={step} document={props.runDocument} />
      )}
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
                setTab(value);
              }}
            >
              {value}
            </ActionButton>
          ))}
      </div>
      <div className="meridian-workflow-scroll meridian-workflow-fields" ref={scroll}>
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
                <small>Drag a field onto a parameter to use its value.</small>
                {schemaOpen && (
                  <NodeData inspection={props} which="Schema" step={step} canPin={false} />
                )}
              </details>
            )}
            {kind !== undefined ? (
              <Parameters
                secrets={secrets}
                bindings={bindings}
                inspection={props}
                specs={kind.params}
                params={node.params}
                update={(params, key) => {
                  edit({ ...node, params }, key);
                }}
              />
            ) : (
              <p role="alert">This node is unavailable.</p>
            )}
            {node.id === document.trigger?.id && (
              <TriggerInputs node={node} editing={editing} change={edit} />
            )}
            {currentTrigger && (
              <SkippedFire definition={currentTrigger} locale={props.locale} inInspector />
            )}
            {node.kind === "flow.setVars" &&
              node.params["keepForLater"] === true &&
              editing.saved !== undefined && (
                <KeptValues inspection={props} definitionId={editing.saved.id} />
              )}
            {node.kind === "trigger.webhook" &&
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
                    <option value="stop">Stop</option>
                    <option value="continue">Continue</option>
                    <option value="continueErrorOutput">Continue on error output</option>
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
          step !== undefined && (
            <>
              <StepError step={step} />
              {run !== undefined && credentialRemedy(step) !== undefined && (
                <RetryStep
                  key={run.workflowRunId}
                  run={run}
                  step={step}
                  bridge={props.location.sources.bridge}
                  onOpenRun={props.location.openRun}
                />
              )}
            </>
          )
        ) : (
          <NodeData key={tab} inspection={props} step={step} which={tab} canPin={canPin} />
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
