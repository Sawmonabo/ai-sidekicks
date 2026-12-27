import { isWorkflowField, scheduleIsOff, visibleParameter } from "../parameters.js";
import { PACKAGES_NOT_LOCKED } from "../../components/PackageWarnings.js";
import { workflowHandlePlacement } from "../../canvas/handles.js";
import { useEffect, useMemo, useState } from "react";
import { Handle, useUpdateNodeInternals, type Node, type NodeProps } from "@xyflow/react";
import type { AgentDefinitionListEntry } from "@ai-sidekicks/contracts/agent/definition";
import type {
  WorkflowToolBinding,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowNodeHandles } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import { formatCount, formatUnitDuration, quantity } from "#renderer/lib/wire/figures.js";
import type {
  WorkflowNodeKindSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import { FigureSentence } from "#renderer/components/FigureSentence/FigureSentence.js";
import { DayClockFigure } from "#renderer/components/DayClockFigure/DayClockFigure.js";
import { Glyph } from "#renderer/components/Glyph/Glyph.js";
import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { mcpBindingKeyOf } from "#renderer/lib/mcp/binding.js";
import { savedToolLabel } from "#renderer/lib/tool-labels.js";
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
    readonly callbackTools: ReadonlyMap<string, string>;
    readonly servers: ReadonlyMap<string, ReadonlyMap<string, string>>;
    readonly stale: boolean;
    readonly invalid: boolean;
    readonly pinned: boolean;
    readonly packagesNotLocked: boolean;
    readonly versionMark?: string;
    readonly rename?: (node: WorkflowTriggerNode, name: string) => void;
  },
  "step"
>;

/** Draw inputs and outputs from their contract. Tool links run vertically. */
export function StepNode({
  data,
  selected,
  id,
  isConnectable,
}: NodeProps<StepBox>): React.JSX.Element {
  const { node, kind, handles, view } = data;
  const [name, setName] = useState<string>();
  const update = useUpdateNodeInternals();
  useEffect(() => {
    update(id);
  }, [update, id, handles]);
  const { agents, callbackTools, servers } = data;
  const summary = useMemo(
    () => stepSummary({ node, kind, agents, callbackTools, servers }),
    [node, kind, agents, callbackTools, servers],
  );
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
      {data.versionMark !== undefined && (
        <small className="meridian-workflow-version-mark">{data.versionMark}</small>
      )}
      <div className="meridian-workflow-node__title" data-workflow-category={kind?.category}>
        <Glyph name={workflowKindGlyph(kind)} />
        {name === undefined || data.rename === undefined ? (
          <strong
            onDoubleClick={
              data.rename === undefined
                ? undefined
                : (event) => {
                    event.stopPropagation();
                    setName(node.name);
                  }
            }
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
              if (name.trim() !== "") data.rename?.(node, name);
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
        {view?.outputCount !== undefined && (
          <small>
            <ItemCount count={view.outputCount} />
          </small>
        )}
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
            const showLabel = tool || peers.length > 1;
            return (
              <HoverLabel
                key={handle.id}
                text={showLabel ? undefined : handle.label}
                textRole="spoken"
              >
                <Handle
                  aria-label={handle.label}
                  id={handle.id}
                  type={input ? "target" : "source"}
                  isConnectable={isConnectable}
                  isConnectableStart={isConnectable && (!input || handles.category !== "trigger")}
                  position={position}
                  data-tool={tool}
                  style={style}
                >
                  {showLabel && <span>{handle.label}</span>}
                </Handle>
              </HoverLabel>
            );
          }),
        )}
    </div>
  );
}

function stepSummary({
  node,
  kind,
  agents,
  callbackTools,
  servers,
}: Pick<StepBox["data"], "node" | "kind" | "agents" | "callbackTools" | "servers">):
  | string
  | undefined {
  if (scheduleIsOff(node.kind, node.params)) return "Schedule off";
  if (kind === undefined) return undefined;
  const specs = kind.params;
  function display(field: WorkflowParamSpec): string | undefined {
    if (field.type === "collection") {
      const entries = node.params[field.id];
      if (!Array.isArray(entries)) return undefined;
      if (node.kind === "agent.multiAgent") return quantity(entries.length, "sidekick");
      if (node.kind === "flow.setVars") return quantity(entries.length, "assignment");
      return undefined;
    }
    if (field.type === "project" || field.sensitive === true || field.type === "secret")
      return undefined;
    const parameter = visibleParameter(node.kind, field, node.params, specs);
    if (parameter === undefined) return undefined;
    const { value, mode } = parameter;
    if (mode === "expression") return "Expression";
    if (field.type === "select" || isWorkflowField(field)) {
      const label = field.options?.find((option) => option.value === value)?.label;
      if (label !== undefined || field.type === "select") return label;
      if (value === undefined) return "Choose a workflow";
      return field.options === undefined ? "Saved workflow" : "Unavailable workflow";
    }
    if (field.type === "multiselect" && Array.isArray(value)) {
      return field.options
        ?.filter((option) => value.includes(option.value))
        .map((option) => option.label)
        .join(", ");
    }
    if (field.type === "number" && typeof value === "number") {
      if (field.id === "durationMs") return formatUnitDuration(value);
      if (field.id === "numberInputs") return quantity(value, "input");
      return `${field.label} ${formatCount(value)}`;
    }
    if (field.type === "boolean" && node.kind === "browser.screenshot")
      return value === true ? field.label : "Visible area";
    if (field.id === "url" && typeof value === "string") {
      // Only the destination host belongs on the canvas, never credentials or a query string.
      return URL.canParse(value) ? new URL(value).host : undefined;
    }
    if (field.type === "callbackTool") {
      if (typeof value !== "string" || value === "") return "Choose a tool";
      return callbackTools.get(value) ?? savedToolLabel(value);
    }
    if (field.type === "mcpTool" && typeof value !== "string") {
      const tool = value as WorkflowToolBinding | undefined;
      if (typeof tool?.toolName !== "string" || !tool.toolName) return "Choose a tool";
      const labels = tool.binding && servers.get(mcpBindingKeyOf(tool.binding));
      return labels?.get(tool.toolName) ?? savedToolLabel(tool.toolName);
    }
    if (field.type === "agent")
      return typeof value === "string"
        ? agents?.get(value)?.name
        : field.required === true || node.params["binding"] === undefined
          ? "Choose a sidekick"
          : "General";
    if (typeof value === "string" && value !== "") return value.split("\n", 1)[0];
    return undefined;
  }
  function fields(separator: string, ...ids: string[]): string {
    return ids
      .map((id) => {
        const field = specs.find((field) => field.id === id);
        return field === undefined ? undefined : display(field);
      })
      .filter(Boolean)
      .join(separator);
  }
  switch (node.kind) {
    case "trigger.schedule":
      return fields(" ", "cron", "every", "unit", "timeZone");
    case "trigger.fileWatch":
    case "files.read":
      return fields(" · ", "path", "globs");
    case "files.parse":
      return fields(" · ", "format", "field");
    case "browser.act":
      return fields(" ", "action", "selector");
    case "developer.http":
      return fields(" ", "method", "url");
    case "developer.git":
      return fields(" · ", "operation", "name");
    case "developer.code":
      return fields(" · ", "tier", "language");
    case "developer.repoDiff":
      return fields(" · ", "ref", "against");
    case "flow.if":
      return fields(" ", "left", "operator", "right");
    case "flow.switch":
      return fields(" · ", "field", "rules");
    case "flow.merge":
      return fields(" · ", "mode", "field", "input", "numberInputs");
    case "flow.wait":
      return fields(" ", "durationMs", "instant");
    case "output.saveArtifact":
      return fields(" · ", "kind", "name");
    default:
      for (const field of specs) {
        const value = display(field);
        if (value) return value;
      }
      return undefined;
  }
}
