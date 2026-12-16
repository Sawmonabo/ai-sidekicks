import type {
  WorkflowTriggerInput,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import { ActionButton } from "../../components/ActionButton.js";

/** Declare the fields a manual start asks for, including their initial values. */
export function TriggerInputs(props: {
  readonly node: WorkflowTriggerNode;
  readonly change: (node: WorkflowTriggerNode) => void;
}): React.JSX.Element {
  const inputs = props.node.inputs ?? [];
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
              value={field.name}
              onChange={(event) => {
                update(index, { ...field, name: event.target.value });
              }}
            />
          </label>
          <label>
            Type
            <select
              value={field.type}
              onChange={(event) => {
                const type = event.target.value as WorkflowTriggerInput["type"];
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
              <option value="string">Text</option>
              <option value="boolean">Checkbox</option>
              <option value="select">Choice</option>
              <option value="path">Folder</option>
            </select>
          </label>
          {field.type === "select" && (
            <label>
              Choices, one per line
              <textarea
                value={field.options.join("\n")}
                onChange={(event) => {
                  const [first = "", ...others] = event.target.value.split("\n");
                  const options: [string, ...string[]] = [first, ...others];
                  update(index, {
                    ...field,
                    options,
                    default: options.includes(field.default) ? field.default : first,
                  });
                }}
              />
            </label>
          )}
          <label>
            Default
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
          props.change({
            ...props.node,
            inputs: [...inputs, { name: `input${inputs.length + 1}`, type: "string", default: "" }],
          });
        }}
      >
        Add input
      </ActionButton>
    </fieldset>
  );
}
