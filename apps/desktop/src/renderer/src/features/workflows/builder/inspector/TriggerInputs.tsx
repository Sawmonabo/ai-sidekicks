import type {
  WorkflowTriggerInput,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { TRIGGER_INPUT_WORDS } from "../../words.js";
import { ActionButton } from "../../components/ActionButton.js";
import type { WorkflowEditing } from "../hooks/useEditing.js";
import { inspectorInput } from "./context.js";

/** Declare the fields a manual start asks for, including their initial values. */
export function TriggerInputs(props: {
  readonly node: WorkflowTriggerNode;
  readonly editing: WorkflowEditing;
  readonly change: (node: WorkflowTriggerNode) => void;
}): React.JSX.Element {
  const inputs = props.node.inputs ?? [];
  const { editing } = props;
  const path = `${props.node.id}/inputs`;
  function update(index: number, row: WorkflowTriggerInput): void {
    props.change({ ...props.node, inputs: inputs.map((input, i) => (i === index ? row : input)) });
  }
  return (
    <fieldset>
      <legend>Inputs</legend>
      {inputs.map((field, index) => (
        <div className="meridian-workflow-fields" key={index}>
          <label>
            Name
            <input
              {...inspectorInput(
                editing,
                `${path}/${index}/name`,
                field.name,
                (name) => update(index, { ...field, name }),
                (name) => !inputs.some((item, i) => i !== index && item.name === name),
              )}
            />
            {editing.unfinished.has(`${path}/${index}/name`) && (
              <small>Give each input a unique name.</small>
            )}
          </label>
          <label>
            Type
            <select
              value={field.type}
              onChange={(event) => {
                const type = event.target.value as WorkflowTriggerInput["type"];
                editing.holdInput(`${path}/${index}/options`, undefined);
                const shared = { name: field.name, required: field.required === true };
                update(
                  index,
                  type === "boolean"
                    ? { ...shared, type, default: false }
                    : type === "select"
                      ? { ...shared, type, options: ["Choice"], default: "Choice" }
                      : { ...shared, type, default: "" },
                );
              }}
            >
              {Object.entries(TRIGGER_INPUT_WORDS).map(([value, label]) => (
                <option key={value} value={value}>
                  {label}
                </option>
              ))}
            </select>
          </label>
          {field.type === "select" && (
            <label>
              Choices, one per line
              <textarea
                {...inspectorInput(
                  editing,
                  `${path}/${index}/options`,
                  field.options.join("\n"),
                  (text) => {
                    const [first = "", ...others] = text.split("\n");
                    const options: [string, ...string[]] = [first, ...others];
                    update(index, {
                      ...field,
                      options,
                      default: options.includes(field.default) ? field.default : first,
                    });
                  },
                  (text) => text.split("\n").every((word) => word.trim() !== ""),
                )}
              />
            </label>
          )}
          <label>
            Starts on
            {field.type === "boolean" ? (
              <input
                type="checkbox"
                checked={field.default}
                onChange={(event) => {
                  update(index, { ...field, default: event.target.checked });
                }}
              />
            ) : field.type === "select" ? (
              <select
                value={field.default}
                onChange={(event) => {
                  update(index, { ...field, default: event.target.value });
                }}
              >
                {field.options.map((option, i) => (
                  <option key={i}>{option}</option>
                ))}
              </select>
            ) : (
              <input
                value={field.default}
                onChange={(event) => {
                  update(index, { ...field, default: event.target.value });
                }}
              />
            )}
          </label>
          <label>
            <input
              type="checkbox"
              checked={field.required === true}
              onChange={(event) => {
                update(index, { ...field, required: event.target.checked });
              }}
            />
            Required
          </label>
          <ActionButton
            disabled={editing.unfinished.size > 0}
            onClick={() => {
              props.change({ ...props.node, inputs: inputs.filter((_, i) => i !== index) });
            }}
          >
            Remove input
          </ActionButton>
        </div>
      ))}
      <ActionButton
        onClick={() => {
          const names = new Set(inputs.map((input) => input.name));
          let next = inputs.length + 1;
          while (names.has(`input${next}`)) next++;
          props.change({
            ...props.node,
            inputs: [...inputs, { name: `input${next}`, type: "string", default: "" }],
          });
        }}
      >
        Add input
      </ActionButton>
      <small>Run now asks for these before it starts.</small>
    </fieldset>
  );
}
