import { useId, useRef, useState } from "react";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import type { McpRegistryTemplate } from "@ai-sidekicks/contracts/mcp/server";
import type { HeldPairValues, RegistryField } from "../held-pair-values.js";
import { templateText } from "../server-draft.js";

/** The publisher's fixed words and one initially empty field per variable. */
export function RegistryValue(props: {
  readonly field?: RegistryField;
  readonly template?: McpRegistryTemplate;
  readonly values: HeldPairValues;
  readonly pair?: boolean;
}): React.JSX.Element {
  const { field, template, values, pair } = props;
  const label = field?.name ?? (field && "valueHint" in field ? field.valueHint : undefined);
  const variables = template?.variables ?? (field ? [field] : []);
  return (
    <div className="meridian-mcp__pairs">
      {template && (
        <span>
          {label && <WireFigure value={label} />}
          {pair || (field && template.variables.length > 0) ? null : (
            <WireFigure value={templateText(template)} />
          )}
        </span>
      )}
      {variables.map((variable, index) => (
        <ValueField
          key={index}
          variable={variable}
          secret={variable.isSecret || field?.isSecret === true}
          pair={pair === true && (template !== undefined || variable.isRequired)}
          values={values}
        />
      ))}
    </div>
  );
}

function ValueField(props: {
  readonly variable: RegistryField;
  readonly secret: boolean;
  readonly pair: boolean;
  readonly values: HeldPairValues;
}): React.JSX.Element {
  const { variable, values, pair } = props;
  const name =
    variable.name ?? ("valueHint" in variable ? variable.valueHint : undefined) ?? "Argument";
  const fieldId = useId();
  const [missing, setMissing] = useState(false);
  const keepEmpty = useRef(false);
  const register = (
    element: HTMLInputElement | HTMLSelectElement | null,
  ): (() => void) | undefined => {
    if (!element) return undefined;
    return values.watch(variable, {
      element,
      reset: () => {
        keepEmpty.current = false;
      },
      check: () => {
        if (pair && !element.value && !keepEmpty.current) {
          setMissing(true);
          element.focus();
          return false;
        }
        return true;
      },
    });
  };
  const words = [variable.isRequired && "Required", variable.description]
    .filter(Boolean)
    .join(" · ");
  const input = {
    id: fieldId,
    ref: register,
    autoComplete: "off",
    "aria-invalid": missing,
    "aria-describedby": words ? fieldId + "-about" : undefined,
    onChange: () => {
      keepEmpty.current = false;
      setMissing(false);
    },
    className: "meridian-form__input",
  };
  return (
    <div className="meridian-mcp__pair">
      <label htmlFor={fieldId}>
        <WireFigure value={name} />
      </label>
      <span className="meridian-mcp__value">
        {variable.choices?.length ? (
          <select {...input} defaultValue="">
            <option value="">{missing ? "Value missing" : "Value"}</option>
            {variable.choices.map((choice) => (
              <option key={choice}>{choice}</option>
            ))}
          </select>
        ) : (
          <input
            {...input}
            type={props.secret ? "password" : "text"}
            spellCheck={false}
            placeholder={missing ? "Value missing" : "Value"}
          />
        )}
        {missing && (
          <button
            type="button"
            className="meridian-clickable-word"
            onClick={(event) => {
              keepEmpty.current = true;
              setMissing(false);
              event.currentTarget.form?.requestSubmit();
            }}
          >
            Keep it empty
          </button>
        )}
      </span>
      {words && (
        <span
          id={fieldId + "-about"}
          className="meridian-mcp__pair-about meridian-settings-page__aside"
        >
          {words}
        </span>
      )}
    </div>
  );
}
