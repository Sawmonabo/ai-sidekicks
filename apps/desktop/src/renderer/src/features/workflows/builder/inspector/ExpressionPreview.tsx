import { refusedActWords } from "#renderer/lib/code-words.js";
import { useEffect, useState } from "react";
import { callDaemon, unwrapDaemonReply } from "#renderer/services/daemon/reply.js";
import { useWorkflowQuery } from "../../hooks/useWorkflowQuery.js";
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
      : JSON.stringify([definitionId, item, expression]),
    async (signal) => {
      if (!(await inspection.editing.flush()))
        return { ok: false as const, reason: "Save the draft to preview this expression." };
      return unwrapDaemonReply(
        await callDaemon(
          bridge,
          "workflow.expression.preview",
          {
            ...(definitionId === undefined ? {} : { definitionId }),
            nodeId: inspection.node.id,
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
      {state.kind === "loaded" &&
        (state.value.ok ? (
          <pre>{JSON.stringify(state.value.value, null, 2)}</pre>
        ) : (
          <small>{state.value.reason}</small>
        ))}
      {state.kind === "failed" && (
        <small role="alert">{refusedActWords("preview the expression", state.refusal)}</small>
      )}
    </div>
  );
}
