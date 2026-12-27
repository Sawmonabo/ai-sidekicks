import { Fragment, useContext, useId, useRef, useState } from "react";
import { WorkflowServiceReadyContext } from "../../service-ready.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { StandingContent } from "#renderer/components/LiveAnnouncer/StandingContent.js";
import type { BindingCatalog } from "#renderer/services/provider-models/hooks/useBindingCatalog.js";
import {
  isWorkflowField,
  scheduleIsOff,
  visibleParameter,
  type VisibleParameter,
} from "../parameters.js";
import type {
  WorkflowLeafParamSpec,
  WorkflowParamSpec,
} from "@ai-sidekicks/contracts/workflow/kind";
import { ActionButton } from "../../components/ActionButton.js";
import { RepositoryField } from "#renderer/components/RepositoryField/RepositoryField.js";
import { useRepositoryChoices } from "#renderer/services/daemon/hooks/useRepositoryChoices.js";
import { EXPRESSION_FORMAT, inputExpression, type Inspection } from "./context.js";
import { AgentField } from "./AgentField.js";
import { CallbackToolField } from "./CallbackToolField.js";
import { ExpressionPreview } from "./ExpressionPreview.js";
import { McpToolField } from "./McpToolField.js";
import { SecretField } from "./SecretField.js";
import { isSecretField, type WorkflowSecrets } from "../hooks/useWorkflowSecrets.js";

/** Conditional parameters are checked against their current siblings, including nested rows. */
export function Parameters(props: ParameterProps): React.JSX.Element {
  const { specs, params, update, inspection } = props;
  const ready = useContext(WorkflowServiceReadyContext);
  return (
    <>
      {specs.map((field) => {
        const path = `${props.path ?? inspection.node.id}/${field.id}`;
        const parameter = visibleParameter(inspection.node.kind, field, params, specs);
        if (parameter === undefined) return null;
        const { value } = parameter;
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
                    secrets={props.secrets}
                    bindings={props.bindings}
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
        if (field.type === "agent")
          return ready ? (
            <AgentField
              reading={props.bindings}
              key={field.id}
              inspection={inspection}
              field={field}
              update={update}
              params={params}
            />
          ) : null;
        if (field.type === "callbackTool")
          return (
            <CallbackToolField
              key={field.id}
              inspection={inspection}
              field={field}
              value={value}
              set={set}
            />
          );
        const control = (
          <Parameter
            path={path}
            key={field.id}
            inspection={inspection}
            field={field}
            parameter={parameter}
            set={set}
          />
        );
        if (!isSecretField(field)) return control;
        // A sensitive string can also hold ordinary text or an expression.
        const reference = typeof value === "string" && value.startsWith("secret://");
        const showText = field.type !== "secret" && !reference;
        return (
          <Fragment key={field.id}>
            {showText && control}
            <SecretField
              secrets={props.secrets}
              inspection={inspection}
              label={
                showText ? "Or use a secret" : field.label + (field.required === true ? " *" : "")
              }
              help={showText ? undefined : field.help}
              value={reference ? value : undefined}
              set={set}
            />
          </Fragment>
        );
      })}
    </>
  );
}
type Params = Record<string, unknown>;

interface ParameterProps {
  readonly secrets: WorkflowSecrets;
  readonly bindings: BindingCatalog;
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
  parameter,
  set,
}: {
  readonly inspection: Inspection;
  readonly field: WorkflowLeafParamSpec;
  readonly path: string;
  readonly parameter: VisibleParameter;
  readonly set: (value: unknown) => void;
}): React.JSX.Element {
  const controlId = useId();
  const failureId = useId();
  const [fixed, setFixed] = useState<unknown>();
  const focusExpression = useRef(false);
  const [source, setSource] = useState<{ raw: string; parsed: unknown }>();
  const invalid = inspection.editing.unfinished.get(path);
  const { value, mode } = parameter;
  const literal = mode === "literal";
  const canUseExpression = !literal && invalid === undefined;
  const expression = mode === "expression";
  const text = typeof value === "string" ? value : typeof value === "number" ? String(value) : "";
  const input = inspection.inputField;
  function applyExpression(next: string): void {
    if (!canUseExpression) return;
    if (!expression) setFixed(value);
    set(next);
    input?.choose(undefined);
  }
  const choices = field.options ?? [];
  const required = field.required === true ? " *" : "";
  const label = field.label + required;
  const heading = field.type === "mcpTool" && !expression ? "Server" + required : label;
  function control(): React.ReactNode {
    if (expression)
      return (
        <>
          <textarea
            ref={(editor) => {
              if (editor === null || !focusExpression.current) return;
              focusExpression.current = false;
              editor.focus();
              const cursor = text === "=" ? text.length : text.indexOf("}}") - 1;
              editor.setSelectionRange(cursor, cursor);
            }}
            aria-label={label}
            value={text}
            onChange={(event) => {
              set(event.target.value);
            }}
          />
          <ExpressionPreview inspection={inspection} value={text} />
        </>
      );
    if (field.type === "mcpTool")
      return (
        <McpToolField
          inspection={inspection}
          serverLabel={heading}
          toolLabel={label}
          value={value}
          set={set}
        />
      );
    if (field.type === "project")
      return (
        <RepositoryParameter controlId={controlId} inspection={inspection} value={text} set={set} />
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
    const workflow = isWorkflowField(field);
    if (field.type === "select" || workflow) {
      const { definitionsFailure } = inspection.location;
      if (workflow && definitionsFailure !== undefined)
        return <InlineRefusal {...definitionsFailure} />;
      const off =
        field.id === "mode" && scheduleIsOff(inspection.node.kind, inspection.node.params);
      const selected = choices.findIndex((choice) => choice.value === value);
      const missing = workflow && text !== "" && selected === -1;
      const loading = workflow && field.options === undefined;
      const empty = workflow && choices.length === 0;
      return (
        <select
          aria-label={label}
          disabled={loading || (empty && !missing)}
          value={missing ? "missing" : selected}
          onChange={(event) => {
            set(choices[Number(event.target.value)]?.value);
          }}
        >
          <option value={-1} disabled={off}>
            {off ? "Off" : loading ? "Loading…" : empty ? "No matching workflows" : "Choose…"}
          </option>
          {missing && (
            <option value="missing" disabled>
              {loading ? "Saved workflow" : "Unavailable workflow"}
            </option>
          )}
          {choices.map((choice, i) => (
            <option key={i} value={i}>
              {choice.label}
            </option>
          ))}
        </select>
      );
    }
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
    if (field.type === "json")
      return (
        <textarea
          aria-label={label}
          aria-invalid={invalid !== undefined}
          aria-describedby={invalid !== undefined ? failureId : undefined}
          className="meridian-workflow-code"
          placeholder={field.help}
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
          placeholder={field.help}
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
        placeholder={field.type === "number" ? undefined : field.help}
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
        if (canUseExpression && event.key === "=" && (value === undefined || value === "")) {
          event.preventDefault();
          focusExpression.current = true;
          setFixed(value);
          set("=");
        }
      }}
      onDragOver={(event) => {
        if (event.dataTransfer.types.includes(EXPRESSION_FORMAT)) {
          event.preventDefault();
          event.dataTransfer.dropEffect = canUseExpression ? "copy" : "none";
        }
      }}
      onDrop={(event) => {
        const next = event.dataTransfer.getData(EXPRESSION_FORMAT);
        if (next === "") return;
        event.preventDefault();
        applyExpression(next);
      }}
    >
      <div className="meridian-workflow-line">
        {field.type === "project" && !expression ? (
          <label htmlFor={controlId}>{heading}</label>
        ) : (
          <span>{heading}</span>
        )}
        {canUseExpression && input?.path !== undefined && (
          <ActionButton
            aria-label={`Use field ${input.path} for ${heading}`}
            onClick={() => {
              if (input.path === undefined) return;
              focusExpression.current = true;
              applyExpression(inputExpression(input.path));
            }}
          >
            Use field
          </ActionButton>
        )}
        {!literal && (
          <ActionButton
            disabled={!canUseExpression}
            aria-pressed={expression}
            onClick={() => {
              if (expression) set(fixed);
              else {
                focusExpression.current = true;
                setFixed(value);
                set("={{  }}");
              }
            }}
          >
            {expression ? "Expression" : "Fixed"}
          </ActionButton>
        )}
      </div>
      {control()}
      {field.help !== undefined && <small>{field.help}</small>}
      <StandingContent>
        {invalid !== undefined && (
          <small className="meridian-workflow-field-failure">
            <AnnouncedLine
              id={failureId}
              element="span"
              words="Enter valid JSON"
              politeness="assertive"
            />
          </small>
        )}
      </StandingContent>
    </div>
  );
}

function RepositoryParameter(props: {
  readonly inspection: Inspection;
  readonly controlId: string;
  readonly value: string;
  readonly set: (value: unknown) => void;
}): React.JSX.Element {
  const ready = useContext(WorkflowServiceReadyContext);
  const choices = useRepositoryChoices(props.inspection.location.sources.bridge, ready);
  return (
    <RepositoryField
      controlId={props.controlId}
      choices={choices}
      value={props.value}
      onChange={(next) => {
        props.set(next === "" ? undefined : next);
      }}
    />
  );
}
