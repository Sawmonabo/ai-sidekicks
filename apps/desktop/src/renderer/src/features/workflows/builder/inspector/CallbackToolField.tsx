import type { WorkflowLeafParamSpec } from "@ai-sidekicks/contracts/workflow/kind";
import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { callbackToolLabel } from "#renderer/lib/callback-tool-label.js";
import type { Inspection } from "./context.js";
import { toolLabels } from "./tool-labels.js";

/** An app tool is attached by name. Its label and description come from the current catalog. */
export function CallbackToolField(props: {
  readonly inspection: Inspection;
  readonly field: WorkflowLeafParamSpec;
  readonly value: unknown;
  readonly set: (name: string | undefined) => void;
}): React.JSX.Element {
  const { inspection, field, value, set } = props;
  const { state, retry } = inspection.editing.callbackTools;
  const name = typeof value === "string" ? value : "";
  const tools = state.kind === "loaded" ? state.value : [];
  const labels = toolLabels(tools);
  const selected = tools.find((tool) => tool.name === name);
  return (
    <div className="meridian-workflow-fields">
      <label>
        {field.label}
        {field.required === true ? " *" : ""}
        <select
          value={name}
          aria-invalid={state.kind === "loaded" && name !== "" && selected === undefined}
          disabled={tools.length === 0}
          onChange={(event) => set(event.currentTarget.value || undefined)}
        >
          <option value="">
            {state.kind === "loaded" && tools.length === 0 ? "No app tools" : "Choose a tool"}
          </option>
          {name !== "" && selected === undefined && (
            <option value={name} disabled>
              {callbackToolLabel(name)}
              {state.kind === "loaded" && " · Unavailable"}
            </option>
          )}
          {tools.map((tool) => (
            <option key={tool.name} value={tool.name}>
              {labels.get(tool.name)}
            </option>
          ))}
        </select>
      </label>
      {state.kind === "not-loaded" && (
        <LoadingNotice clock={inspection.location.sources.clock} title="Loading…" />
      )}
      {state.kind === "failed" && (
        <InlineRefusal
          isQuiet
          code={state.refusal.code}
          detail="Couldn't load app tools"
          attempt={state.refusal}
          onTryAgain={state.retryStanding === "spent" ? retry : undefined}
        />
      )}
      {selected && <small>{selected.description}</small>}
    </div>
  );
}
