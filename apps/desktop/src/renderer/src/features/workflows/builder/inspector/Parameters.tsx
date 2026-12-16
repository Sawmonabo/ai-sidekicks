import { useState } from "react";
import { isWorkflowConditionMet } from "@ai-sidekicks/contracts/workflow/definition/check";
import type {
  WorkflowLeafParamSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import { ActionButton } from "../../components/ActionButton.js";
import { RepositoryField } from "#renderer/components/RepositoryField/RepositoryField.js";
import { EXPRESSION_FORMAT, type Inspection } from "./context.js";
import { AgentField } from "./AgentField.js";
import { ExpressionPreview } from "./ExpressionPreview.js";
import { SecretField } from "./SecretField.js";

/** Conditional parameters are checked against their current siblings, including nested rows. */
export function Parameters(props: ParameterProps): React.JSX.Element {
  const { specs, params, update, inspection } = props;
  return (
    <>
      {specs.map((field) => {
        const path = `${props.path ?? inspection.node.id}/${field.id}`;
        const value = params[field.id] ?? (field.type === "collection" ? undefined : field.default);
        function set(next: unknown, key?: string): void {
          const changed = { ...params, [field.id]: next };
          if (next === undefined) delete changed[field.id];
          update(changed, key === undefined ? field.id : `${field.id}/${key}`);
        }
        if (field.type === "collection") {
          const rows: Params[] =
            field.multiple === true
              ? Array.isArray(value)
                ? value
                : []
              : [(value ?? {}) as Params];
          return (
            <fieldset key={field.id}>
              <legend>
                {field.label}
                {field.required === true ? " *" : ""}
              </legend>
              {rows.map((row, i) => (
                <div key={i} className="meridian-workflow-fields">
                  <Parameters
                    inspection={inspection}
                    path={`${path}/${i}`}
                    specs={field.fields}
                    params={row}
                    update={(next, key) => {
                      set(field.multiple === true ? rows.with(i, next) : next, `${i}/${key ?? ""}`);
                    }}
                  />
                  {field.multiple === true && (
                    <ActionButton
                      disabled={inspection.editing.unfinished.size > 0}
                      onClick={() => {
                        set(rows.filter((_, index) => index !== i));
                      }}
                    >
                      Remove
                    </ActionButton>
                  )}
                </div>
              ))}
              {field.multiple === true && (
                <ActionButton
                  onClick={() => {
                    set([...rows, {}]);
                  }}
                >
                  Add row
                </ActionButton>
              )}
            </fieldset>
          );
        }
        if (
          field.showWhen !== undefined &&
          !isWorkflowConditionMet({ condition: field.showWhen, params, specs })
        )
          return null;
        if (field.type === "agent")
          return (
            <AgentField
              key={field.id}
              inspection={inspection}
              field={field}
              value={value}
              update={update}
              params={params}
            />
          );
        if (field.id === "binding" && specs.some((candidate) => candidate.type === "agent"))
          return null;
        if (field.sensitive === true || field.type === "secret")
          return (
            <SecretField
              key={field.id}
              inspection={inspection}
              label={field.label}
              value={value}
              set={set}
            />
          );
        return (
          <Parameter
            path={path}
            key={field.id}
            inspection={inspection}
            field={field}
            value={value}
            set={set}
          />
        );
      })}
    </>
  );
}
type Params = Record<string, unknown>;

interface ParameterProps {
  readonly inspection: Inspection;
  readonly path?: string;
  readonly specs: WorkflowParamSpec[];
  readonly params: Params;
  readonly update: (params: Params, key?: string) => void;
}

function Parameter({
  path,
  inspection,
  field,
  value,
  set,
}: {
  readonly inspection: Inspection;
  readonly field: WorkflowLeafParamSpec;
  readonly path: string;
  readonly value: unknown;
  readonly set: (value: unknown) => void;
}): React.JSX.Element {
  const [fixed, setFixed] = useState<unknown>(value);
  const [mode, setMode] = useState(
    field.type === "expression" || (typeof value === "string" && value.startsWith("=")),
  );
  const [source, setSource] = useState<{ raw: string; parsed: unknown }>();
  const invalid = inspection.editing.unfinished.get(path);
  const expression = mode || (typeof value === "string" && value.startsWith("="));
  const text = typeof value === "string" ? value : typeof value === "number" ? String(value) : "";
  const choices = field.options ?? [];
  const label = field.label + (field.required === true ? " *" : "");
  const object = field.type === "json" || field.type === "mcpTool" || field.type === "callbackTool";
  function control(): React.ReactNode {
    if (expression)
      return (
        <>
          <textarea
            aria-label={label}
            value={text}
            onChange={(event) => {
              set(event.target.value);
            }}
          />
          <ExpressionPreview inspection={inspection} value={text} />
        </>
      );
    if (field.type === "project")
      return (
        <RepositoryField
          label={field.label}
          bridge={inspection.location.sources.bridge}
          value={text}
          onChange={(next) => {
            set(next === "" ? undefined : next);
          }}
        />
      );
    if (field.type === "boolean")
      return (
        <input
          aria-label={label}
          type="checkbox"
          checked={value === true}
          onChange={(event) => {
            set(event.target.checked);
          }}
        />
      );
    if (field.type === "select")
      return (
        <select
          aria-label={label}
          value={choices.findIndex((choice) => choice.value === value)}
          onChange={(event) => {
            set(choices[Number(event.target.value)]?.value);
          }}
        >
          <option value={-1}>Choose…</option>
          {choices.map((choice, i) => (
            <option key={i} value={i}>
              {choice.label}
            </option>
          ))}
        </select>
      );
    if (field.type === "multiselect")
      return choices.map((choice, i) => {
        const values: unknown[] = Array.isArray(value) ? value : [];
        return (
          <label key={i}>
            <input
              type="checkbox"
              checked={values.includes(choice.value)}
              onChange={(event) => {
                set(
                  event.target.checked
                    ? [...values, choice.value]
                    : values.filter((item) => item !== choice.value),
                );
              }}
            />
            {choice.label}
          </label>
        );
      });
    if (object)
      return (
        <textarea
          aria-label={label}
          className="meridian-workflow-code"
          value={
            invalid ??
            (source?.parsed === value ? source?.raw : undefined) ??
            JSON.stringify(value, null, 2) ??
            ""
          }
          onChange={(event) => {
            const next = event.target.value;
            let parsed: unknown;
            try {
              parsed = next.trim() === "" ? undefined : JSON.parse(next);
            } catch (error: unknown) {
              if (!(error instanceof SyntaxError)) throw error;
              inspection.editing.holdInput(path, next);
              return;
            }
            inspection.editing.holdInput(path, undefined);
            setSource({ raw: next, parsed });
            set(parsed);
          }}
        />
      );
    if (field.type === "text")
      return (
        <textarea
          aria-label={label}
          className="meridian-workflow-code"
          value={text}
          onChange={(event) => {
            set(event.target.value);
          }}
        />
      );
    return (
      <input
        aria-label={label}
        type={field.type === "number" ? "number" : "text"}
        value={text}
        onChange={(event) => {
          const next = event.target.value;
          set(next === "" ? undefined : field.type === "number" ? Number(next) : next);
        }}
      />
    );
  }
  return (
    <div
      className="meridian-workflow-fields"
      onKeyDown={(event) => {
        if (event.key === "=" && !expression && text === "") {
          event.preventDefault();
          setFixed(value);
          setMode(true);
          set("=");
        }
      }}
      onDragOver={(event) => {
        if (event.dataTransfer.types.includes(EXPRESSION_FORMAT)) event.preventDefault();
      }}
      onDrop={(event) => {
        const next = event.dataTransfer.getData(EXPRESSION_FORMAT);
        if (next === "") return;
        event.preventDefault();
        setFixed(value);
        setMode(true);
        set(next);
      }}
    >
      <div className="meridian-workflow-line">
        <span>{label}</span>
        <ActionButton
          disabled={invalid !== undefined}
          aria-pressed={expression}
          onClick={() => {
            if (expression) {
              setMode(false);
              set(fixed === value ? undefined : fixed);
            } else {
              setFixed(value);
              setMode(true);
              set("={{  }}");
            }
          }}
        >
          {expression ? "Expression" : "Fixed"}
        </ActionButton>
      </div>
      {control()}
      {field.help !== undefined && <small>{field.help}</small>}
      {invalid !== undefined && <small role="alert">Enter valid JSON.</small>}
    </div>
  );
}
