import { useState } from "react";
import type {
  WorkflowNodeOnError,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { ActionButton } from "../../components/ActionButton.js";
import { isLaterStep } from "../../runs/steps.js";
import { nodeKindWords } from "../../words.js";
import { kindOf } from "../../canvas/kinds.js";
import { replaceNode } from "../document.js";
import type { Inspection } from "./context.js";
import { Parameters } from "./Parameters.js";
import { TriggerInputs } from "./TriggerInputs.js";
import { Webhook } from "./Webhook.js";
import { KeptValues } from "./KeptValues.js";
import { NodeData } from "./NodeData.js";

const EDITOR_TABS = ["Parameters", "Settings"] as const;
const TABS = [...EDITOR_TABS, "Input", "Output", "Schema", "Error"] as const;

/** All edits are written to the draft while the selected node still owns focus. */
export function Inspector(props: Inspection): React.JSX.Element {
  const { editing, node, kinds, run } = props;
  const { document, isSelectionToolOnly: toolOnly } = editing;
  const kind = kindOf(kinds, node);
  const tabs = toolOnly ? EDITOR_TABS : TABS;
  let step: import("@ai-sidekicks/contracts/workflow/run/step/record").WorkflowStep | undefined;
  for (const candidate of run?.steps ?? [])
    if (candidate.nodeId === node.id && isLaterStep(candidate, step)) step = candidate;
  const [schemaOpen, setSchemaOpen] = useState(false);
  const [selectedTab, setTab] = useState<(typeof TABS)[number]>(
    !toolOnly && step?.status === "failed" ? "Error" : "Parameters",
  );
  const tab = toolOnly && selectedTab !== "Settings" ? "Parameters" : selectedTab;
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  function edit(next: WorkflowTriggerNode, group?: string): void {
    editing.change(
      replaceNode(document, next),
      undefined,
      group === undefined ? undefined : `${node.id}/${group}`,
    );
  }
  const { retry, ...withoutRetry } = node;
  const count = editing.graph.nodeHandles[node.id]?.outputs.filter(
    (handle) => handle.type === "main",
  ).length;
  return (
    <aside className="meridian-workflow-inspector" aria-label="Node inspector">
      <div className="meridian-workflow-line">
        <strong>{kind?.displayName ?? nodeKindWords(node.kind)}</strong>
        <span className="meridian-workflow-spacer" />
        <ActionButton
          aria-label="Close inspector"
          onClick={() => {
            editing.select(undefined);
          }}
        >
          ×
        </ActionButton>
      </div>
      <input
        aria-label="Node name"
        value={node.name}
        onChange={(event) => {
          edit({ ...node, name: event.target.value }, "name");
        }}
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
            {node.id === document.trigger?.id && <TriggerInputs node={node} change={edit} />}
            {node.kind === "flow.setVars" &&
              node.params["keepForLater"] === true &&
              editing.saved !== undefined && (
                <KeptValues inspection={props} definitionId={editing.saved.id} />
              )}
            {node.kind === "trigger.webhook" && <Webhook inspection={props} />}
          </>
        ) : tab === "Settings" ? (
          <>
            {!toolOnly && (
              <>
                <label>
                  Branch order
                  <input
                    type="number"
                    value={node.order}
                    onChange={(event) => {
                      edit({ ...node, order: Number(event.target.value) }, "order");
                    }}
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
                        value={retry.maxTries}
                        onChange={(event) => {
                          edit(
                            { ...node, retry: { ...retry, maxTries: Number(event.target.value) } },
                            "tries",
                          );
                        }}
                      />
                    </label>
                    <label>
                      Wait in milliseconds
                      <input
                        type="number"
                        min={0}
                        value={retry.waitMs}
                        onChange={(event) => {
                          edit(
                            { ...node, retry: { ...retry, waitMs: Number(event.target.value) } },
                            "wait",
                          );
                        }}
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
          <p role="alert">{step?.error?.message ?? "This node has no error."}</p>
        ) : (
          <NodeData key={tab} inspection={props} step={step} which={tab} canPin={count === 1} />
        )}
      </div>
    </aside>
  );
}
