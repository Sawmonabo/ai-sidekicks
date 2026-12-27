import { workflowExpressionBindings } from "@ai-sidekicks/contracts/workflow/definition/check";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { useEffect, useMemo, useState } from "react";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";
import { workflowNodes } from "../../canvas/nodes.js";
import type { Inspection } from "./context.js";

/** Debounce expression keystrokes. Every result belongs to one exact input and item. */
export function ExpressionPreview({
  inspection,
  value,
}: {
  readonly inspection: Inspection;
  readonly value: string;
}): React.JSX.Element {
  const { bridge, clock } = inspection.location.sources;
  const [expression, setExpression] = useState("");
  const [item, setItem] = useState(0);
  const definitionId = inspection.editing.saved?.id;
  const { node, editing } = inspection;
  const references = useMemo(() => {
    if (expression === "" || expression !== value || node.expressionBindings === undefined)
      return [];
    const nodes = workflowNodes(editing.document);
    const [indexed] = workflowExpressionBindings(
      [{ ...node, params: { preview: expression } }],
      nodes,
    );
    const targets = new Set(Object.values(indexed?.bindings ?? {}));
    return nodes.filter(({ id }) => targets.has(id)).map(({ id, name }) => ({ id, name }));
  }, [editing.document, expression, node, value]);
  useEffect(() => {
    const handle = clock.scheduleTimeout(() => {
      setExpression(value);
    }, 240);
    return () => {
      clock.cancel(handle);
    };
  }, [clock, value]);
  const { state } = useWorkflowQuery(
    bridge,
    expression === "" || expression !== value
      ? undefined
      : JSON.stringify([
          definitionId,
          inspection.summary?.lastRun?.workflowRunId,
          inspection.summary?.lastRun?.status,
          inspection.run?.workflowRunId,
          inspection.run?.status,
          inspection.previewKey,
          node.id,
          item,
          expression,
          references,
        ]),
    async (signal) => {
      if (!(await inspection.editing.flush()))
        return { ok: false as const, reason: "Save the draft to preview this expression." };
      return unwrapDaemonReply(
        await callDaemon(
          bridge,
          "workflow.expression.preview",
          {
            ...(definitionId === undefined ? {} : { definitionId }),
            nodeId: node.id,
            expression,
            itemIndex: item,
          },
          { signal },
        ),
      );
    },
  );
  return (
    <div>
      <label>
        Preview item
        <input
          type="number"
          value={item}
          min={0}
          onChange={(event) => {
            setItem(Number(event.target.value));
          }}
        />
      </label>
      {references.length > 0 && (
        <small>Reads {references.map(({ name }) => name).join(", ")}</small>
      )}
      {state.kind === "loaded" &&
        (state.value.ok ? (
          <pre>{JSON.stringify(state.value.value, null, 2)}</pre>
        ) : (
          <small>{state.value.reason}</small>
        ))}
      {state.kind === "failed" && (
        <small className="meridian-workflow-field-failure">
          <AnnouncedLine
            element="span"
            words={refusedActWords("preview the expression", state.refusal)}
            politeness="assertive"
          />
        </small>
      )}
    </div>
  );
}
