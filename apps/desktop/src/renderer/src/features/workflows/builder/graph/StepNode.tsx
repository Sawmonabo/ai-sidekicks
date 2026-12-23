import { PACKAGES_NOT_LOCKED } from "../../components/PackageWarnings.js";
import { workflowHandlePlacement } from "../../canvas/handles.js";
import { useEffect, useState } from "react";
import { Handle, useUpdateNodeInternals, type Node, type NodeProps } from "@xyflow/react";
import type { CallbackToolEntry } from "@ai-sidekicks/contracts/callback-tool";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type {
  WorkflowToolBinding,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeHandles } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import type { WorkflowNodeKindSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { callbackToolLabel } from "#renderer/lib/callback-tool-label.js";
import { ItemCount } from "../../canvas/ItemCount.js";
import { workflowKindGlyph } from "../../canvas/kinds.js";
import { nodeKindWords } from "../../words.js";
import { RUN_GRAPH_RESUME_WORDS, type RunGraphNodeView } from "../../runs/page/graph/node-views.js";

/** The graph library's node data carries the node's declared handles and last execution. */
export type StepBox = Node<
  {
    readonly node: WorkflowTriggerNode;
    readonly kind: WorkflowNodeKindSpec | undefined;
    readonly handles: WorkflowNodeHandles | undefined;
    readonly view: RunGraphNodeView | undefined;
    readonly agents: ReadonlyMap<string, AgentDefinitionListEntry> | undefined;
    readonly callbackTools: readonly CallbackToolEntry[] | undefined;
    readonly stale: boolean;
    readonly invalid: boolean;
    readonly pinned: boolean;
    readonly packagesNotLocked: boolean;
    readonly rename: (name: string) => void;
  },
  "step"
>;

/** Draw inputs and outputs from their contract. Tool links run vertically. */
export function StepNode({ data, selected, id }: NodeProps<StepBox>): React.JSX.Element {
  const { node, kind, handles, view } = data;
  const [name, setName] = useState<string>();
  const update = useUpdateNodeInternals();
  const key = JSON.stringify(handles);
  useEffect(() => {
    update(id);
  }, [update, id, key]);
  const summary = kind?.params.flatMap((param) => {
    const value = node.params[param.id];
    if (param.type === "callbackTool") {
      if (typeof value !== "string" || value === "") return ["Choose a tool"];
      const tool = data.callbackTools?.find((entry) => entry.name === value);
      return [callbackToolLabel(value, tool?.label)];
    }
    if (param.type === "mcpTool" && typeof value !== "string") {
      const name = (value as WorkflowToolBinding | undefined)?.toolName;
      return [typeof name === "string" ? callbackToolLabel(name) : "Choose a tool"];
    }
    if (param.type === "agent")
      return [
        typeof value === "string"
          ? data.agents?.get(value)?.name
          : param.required === true || node.params["binding"] === undefined
            ? "Choose a sidekick"
            : "General",
      ];
    if (
      param.type === "collection" ||
      param.type === "project" ||
      param.sensitive === true ||
      param.type === "secret" ||
      typeof value !== "string" ||
      value === ""
    )
      return [];
    return [value.split("\n")[0]];
  })[0];
  const detail = data.packagesNotLocked ? PACKAGES_NOT_LOCKED : summary;
  const kindName = kind?.displayName ?? nodeKindWords(node.kind);
  const [subtitle, remainingKind] = [detail, kindName].filter(
    (line, index, lines) =>
      line !== undefined && line !== "" && line !== node.name && lines.indexOf(line) === index,
  );
  const state = data.pinned ? "Pinned" : (view?.stateWords ?? remainingKind);
  const flags = [data.stale && "Stale", node.disabled && "Disabled"].filter(Boolean).join(" · ");
  return (
    <div
      className="meridian-workflow-node"
      data-status={view?.status}
      data-waiting={view?.isWaitingOnPerson}
      data-selected={selected}
      data-disabled={node.disabled}
      data-invalid={data.invalid}
    >
      <div className="meridian-workflow-node__title" data-workflow-category={kind?.category}>
        <Glyph name={workflowKindGlyph(kind)} />
        {name === undefined ? (
          <strong
            onDoubleClick={(event) => {
              event.stopPropagation();
              setName(node.name);
            }}
          >
            {node.name}
          </strong>
        ) : (
          <input
            className="nodrag"
            aria-label="Node name"
            autoFocus
            value={name}
            onChange={(event) => {
              setName(event.target.value);
            }}
            onBlur={() => {
              if (name.trim() !== "") data.rename(name);
              setName(undefined);
            }}
            onKeyDown={(event) => {
              if (event.key === "Enter") event.currentTarget.blur();
              if (event.key === "Escape") {
                event.preventDefault();
                event.stopPropagation();
                setName(undefined);
              }
            }}
          />
        )}
        {view?.outputCount !== undefined && <ItemCount count={view.outputCount} />}
      </div>
      {subtitle !== undefined && <small>{subtitle}</small>}
      {(state !== undefined || flags !== "") && (
        <small>
          {state}
          {view?.attemptWords !== undefined && (
            <>
              {" · "}
              <FigureSentence parts={view.attemptWords} />
            </>
          )}
          {state !== undefined && flags !== "" ? " · " : ""}
          {flags}
        </small>
      )}
      {view?.errorLine !== undefined && (
        <small>
          <FigureSentence parts={view.errorLine} />
        </small>
      )}
      {view?.resumeFigure !== undefined && (
        <small>
          {RUN_GRAPH_RESUME_WORDS} <DayClockFigure {...view.resumeFigure} />
        </small>
      )}
      {handles !== undefined &&
        (["inputs", "outputs"] as const).flatMap((side) =>
          handles[side].map((handle) => {
            const peers = handles[side].filter((peer) => peer.type === handle.type);
            const { style, position } = workflowHandlePlacement(
              side,
              handle.type,
              peers.findIndex((peer) => peer.id === handle.id),
              peers.length,
            );
            const input = side === "inputs";
            const tool = handle.type === "tool";
            return (
              <Handle
                key={handle.id}
                id={handle.id}
                type={input ? "target" : "source"}
                isConnectableStart={!input || handles.category !== "trigger"}
                position={position}
                title={handle.label}
                data-tool={tool}
                style={style}
              >
                {(tool || peers.length > 1) && <span>{handle.label}</span>}
              </Handle>
            );
          }),
        )}
    </div>
  );
}
