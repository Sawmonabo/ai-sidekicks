import type {
  WorkflowTriggerInput,
  WorkflowTriggerNode,
} from "@ai-sidekicks/contracts/workflow/definition/document";
import type {
  WorkflowNodeKindSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import { useDrawOverlayScrollbar } from "#renderer/hooks/useDrawOverlayScrollbar.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { kindOf } from "../../canvas/kinds.js";
import { NODE_ERROR_WORDS, TRIGGER_INPUT_WORDS, nodeKindWords } from "../../words.js";
import { isSecretField } from "../hooks/useWorkflowSecrets.js";
import { isWorkflowField } from "../parameters.js";
import type { VersionComparison } from "./useVersions.js";

/** The same selected node on both sides of the service's structural comparison. */
export function NodeChanges({
  comparison,
  kinds,
}: {
  readonly comparison: VersionComparison;
  readonly kinds: readonly WorkflowNodeKindSpec[];
}): React.JSX.Element | null {
  const scroll = useDrawOverlayScrollbar<HTMLDivElement>();
  const pair = comparison.pairs.get(comparison.selected);
  if (pair === undefined) return null;
  const { before, after } = pair;
  const oldKind = before === undefined ? undefined : kindOf(kinds, before);
  const newKind = after === undefined ? undefined : kindOf(kinds, after);
  const inputs = pairedFields(inputValues(before), inputValues(after));
  const params = pairedFields(parameters(before, oldKind), parameters(after, newKind));
  const settings = pairedFields(nodeSettings(before, oldKind), nodeSettings(after, newKind));
  return (
    <aside className="meridian-workflow-inspector" aria-label="Node inspector">
      <strong>
        {after?.name ?? before?.name} · {pair.mark ?? "Unchanged"}
      </strong>
      <div className="meridian-workflow-scroll" ref={scroll}>
        <table className="meridian-workflow-changes">
          <thead>
            <tr>
              <th scope="col">v{formatCount(comparison.source.versionNumber)}</th>
              <th scope="col">v{formatCount(comparison.current)}</th>
            </tr>
          </thead>
          {inputs.length > 0 && <FieldGroup title="Inputs" rows={inputs} />}
          <FieldGroup title="Parameters" rows={params} />
          <FieldGroup title="Settings" rows={settings} />
        </table>
      </div>
    </aside>
  );
}

interface FieldValue {
  readonly label: string;
  readonly text: string;
}
interface FieldPair {
  readonly key: string;
  readonly before: FieldValue | undefined;
  readonly after: FieldValue | undefined;
}

function FieldGroup({
  title,
  rows,
}: {
  readonly title: string;
  readonly rows: FieldPair[];
}): React.JSX.Element {
  return (
    <tbody>
      <tr>
        <th scope="rowgroup" colSpan={2}>
          {title}
        </th>
      </tr>
      {rows.length === 0 ? (
        <tr>
          <td colSpan={2}>None</td>
        </tr>
      ) : (
        rows.map(({ key, before, after }) => (
          <tr key={key}>
            {[before, after].map((field, index) => (
              <td key={index}>
                <small>{field?.label ?? before?.label ?? after?.label}</small>
                {field?.text ?? "—"}
              </td>
            ))}
          </tr>
        ))
      )}
    </tbody>
  );
}

function pairedFields(
  before: ReadonlyMap<string, FieldValue>,
  after: ReadonlyMap<string, FieldValue>,
): FieldPair[] {
  return [...new Set([...before.keys(), ...after.keys()])].map((key) => ({
    key,
    before: before.get(key),
    after: after.get(key),
  }));
}

function inputValues(node: WorkflowTriggerNode | undefined): Map<string, FieldValue> {
  return new Map(
    node?.inputs?.map(
      (input: WorkflowTriggerInput, index) =>
        [
          input.name,
          {
            label: `${formatCount(index + 1)}. ${input.name}`,
            text: [
              TRIGGER_INPUT_WORDS[input.type],
              input.required === true ? "Required" : "Optional",
              `Starts on · ${valueText(input.default)}`,
              ...(input.type === "select" ? [`Choices · ${input.options.join(", ")}`] : []),
            ].join("\n"),
          },
        ] as const,
    ),
  );
}

function parameters(
  node: WorkflowTriggerNode | undefined,
  kind: WorkflowNodeKindSpec | undefined,
): Map<string, FieldValue> {
  const fields = new Map<string, FieldValue>();
  for (const [key, value] of Object.entries(node?.params ?? {})) {
    const field = kind?.params.find((entry) => entry.id === key);
    fields.set(key, { label: field?.label ?? key, text: valueText(value, field) });
  }
  return fields;
}

// Never resolve a secret for comparison or expose a credential typed in a sensitive field.
function valueText(value: unknown, field?: WorkflowParamSpec): string {
  if (field !== undefined && field.type !== "collection") {
    if (isSecretField(field))
      return typeof value === "string" && value.startsWith("secret://") ? value : "Hidden";
    const option = field.options?.find((entry) => entry.value === value);
    if (option !== undefined) return option.label;
    if (isWorkflowField(field) && typeof value === "string" && !value.startsWith("="))
      return field.options === undefined ? "Saved workflow" : "Unavailable workflow";
  }
  if (typeof value === "string") return value === "" ? "Empty text" : value;
  if (typeof value === "boolean") return value ? "Yes" : "No";
  if (Array.isArray(value))
    return value.length === 0
      ? "Empty list"
      : value
          .map((item, index) => `${formatCount(index + 1)}. ${valueText(item, field)}`)
          .join("\n");
  if (value !== null && typeof value === "object") {
    const children = field?.type === "collection" ? field.fields : undefined;
    return (
      Object.entries(value)
        .map(([key, entry]) => {
          const part = children?.find((child) => child.id === key);
          return `${part?.label ?? key} · ${valueText(entry, part)}`;
        })
        .join("\n") || "Empty object"
    );
  }
  return String(value);
}

function nodeSettings(
  node: WorkflowTriggerNode | undefined,
  kind: WorkflowNodeKindSpec | undefined,
): Map<string, FieldValue> {
  const fields = new Map<string, FieldValue>();
  if (node === undefined) return fields;
  function add(label: string, value: unknown): void {
    if (value !== undefined) fields.set(label, { label, text: valueText(value) });
  }
  add("Name", node.name);
  add("Kind", `${kind?.displayName ?? nodeKindWords(node.kind)} v${formatCount(node.kindVersion)}`);
  add("Order", formatCount(node.order));
  add("Disabled", node.disabled);
  add("On error", node.onError === undefined ? undefined : NODE_ERROR_WORDS[node.onError]);
  if (node.retry !== undefined) {
    add("Maximum tries", formatCount(node.retry.maxTries));
    add("Wait in milliseconds", formatCount(node.retry.waitMs));
  }
  add("Execute once", node.executeOnce);
  add("Always output data", node.alwaysOutputData);
  add("Notes", node.notes);
  add(
    "Expression targets",
    node.expressionBindings === undefined ? undefined : Object.values(node.expressionBindings),
  );
  return fields;
}
