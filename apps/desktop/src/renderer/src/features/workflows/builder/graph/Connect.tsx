import { useState } from "react";
import type { Connection } from "@xyflow/react";
import type {
  WorkflowEdge,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type { WorkflowGraphCheckInput } from "@ai-sidekicks/contracts/workflow/definition/refusals";
import { ActionButton } from "../../components/ActionButton.js";
import { WorkflowPopover } from "../../components/WorkflowPopover.js";

/** Pressing a node connects its output. Selecting an edge can change either end. */
export function Connect(props: ConnectProps): React.JSX.Element | null {
  const [open, setOpen] = useState(false);
  if (!props.replace && !props.graph.nodeHandles[props.source.id]?.outputs.length) return null;
  return (
    <WorkflowPopover
      label={props.replace ? "Reconnect…" : "Connect to…"}
      open={open}
      onOpenChange={setOpen}
    >
      {open && <ConnectionFields {...props} close={() => setOpen(false)} />}
    </WorkflowPopover>
  );
}

interface ConnectProps {
  readonly source: WorkflowTriggerNode;
  readonly replace?: WorkflowEdge;
  readonly nodes: readonly WorkflowTriggerNode[];
  readonly graph: WorkflowGraphCheckInput;
  readonly connect: (link: Connection, replace?: string) => boolean;
  readonly add: (port: Pick<WorkflowEdge, "source" | "sourceHandle">) => void;
}

function ConnectionFields({
  source,
  replace,
  nodes,
  graph,
  connect,
  add,
  close,
}: ConnectProps & { readonly close: () => void }): React.JSX.Element {
  const [fromId, setFromId] = useState<string>(source.id);
  const [outputId, setOutputId] = useState<string | undefined>(replace?.sourceHandle);
  const [targetId, setTargetId] = useState<string | undefined>(replace?.target);
  const [inputId, setInputId] = useState<string | undefined>(replace?.targetHandle);
  const from = nodes.find((row) => row.id === fromId);
  const outputs = graph.nodeHandles[fromId]?.outputs ?? [];
  const output = outputId === undefined ? outputs[0] : outputs.find((port) => port.id === outputId);
  const targets = nodes.filter(
    (row) =>
      row.id !== fromId &&
      graph.nodeHandles[row.id]?.inputs.some((port) => port.type === output?.type),
  );
  const target = targets.find((row) => row.id === targetId);
  const inputs =
    target && graph.nodeHandles[target.id]?.inputs.filter((port) => port.type === output?.type);
  const input = inputId === undefined ? inputs?.[0] : inputs?.find((port) => port.id === inputId);
  function changeOutput(id?: string): void {
    setOutputId(id);
    setTargetId(undefined);
    setInputId(undefined);
  }
  return (
    <>
      {replace !== undefined && (
        <label>
          From
          <select
            value={fromId}
            onChange={(event) => {
              setFromId(event.target.value);
              changeOutput();
            }}
          >
            {nodes.map((node) =>
              graph.nodeHandles[node.id]?.outputs.length ? (
                <option key={node.id} value={node.id}>
                  {node.name}
                </option>
              ) : null,
            )}
          </select>
        </label>
      )}
      {outputs.length > 1 || output === undefined ? (
        <label>
          Output
          <select value={output?.id ?? ""} onChange={(event) => changeOutput(event.target.value)}>
            {output === undefined && (
              <option value="" disabled>
                Choose an output
              </option>
            )}
            {outputs.map((port) => (
              <option key={port.id} value={port.id}>
                {port.label}
              </option>
            ))}
          </select>
        </label>
      ) : (
        <small>{output.label}</small>
      )}
      {targets.length > 0 ? (
        <label>
          To
          <select
            value={target?.id ?? ""}
            onChange={(event) => {
              setTargetId(event.target.value);
              setInputId(undefined);
            }}
          >
            <option value="" disabled>
              Choose a node
            </option>
            {targets.map((node) => (
              <option key={node.id} value={node.id}>
                {node.name}
              </option>
            ))}
          </select>
        </label>
      ) : (
        output !== undefined && <small>No matching inputs on this canvas.</small>
      )}
      {inputs !== undefined && (inputs.length > 1 || input === undefined) && (
        <label>
          Input
          <select value={input?.id ?? ""} onChange={(event) => setInputId(event.target.value)}>
            {input === undefined && (
              <option value="" disabled>
                Choose an input
              </option>
            )}
            {inputs.map((port) => (
              <option key={port.id} value={port.id}>
                {port.label}
              </option>
            ))}
          </select>
        </label>
      )}
      <div className="meridian-workflow-line">
        {replace === undefined && output && (
          <ActionButton
            onClick={() => {
              close();
              add({ source: source.id, sourceHandle: output.id });
            }}
          >
            New node…
          </ActionButton>
        )}
        {targets.length > 0 && (
          <ActionButton
            tone="primary"
            disabled={!from || !output || !target || !input}
            onClick={() => {
              if (
                from &&
                output &&
                target &&
                input &&
                connect(
                  {
                    source: from.id,
                    sourceHandle: output.id,
                    target: target.id,
                    targetHandle: input.id,
                  },
                  replace?.id,
                )
              )
                close();
            }}
          >
            {replace ? "Reconnect" : "Connect"}
          </ActionButton>
        )}
      </div>
    </>
  );
}
