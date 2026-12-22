import { useEffect, useId, useRef, useState, type ReactNode } from "react";

import type { McpRegistryInput } from "@ai-sidekicks/contracts/mcp/server";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { takeWriteOnlyValue } from "#renderer/lib/write-only-field.js";
import type { HeldPairValues } from "../held-pair-values.js";
import { RegistryValue } from "./RegistryValue.js";

/** Registry fields, names kept from a redacted reading and the person's own pairs. */
export function NameValuePairs(props: {
  readonly kind: "environment" | "headers";
  readonly askedNames: readonly McpRegistryInput[];
  readonly addedNames: readonly string[];
  readonly retainedNames: readonly string[];
  readonly heldValues: HeldPairValues;
  readonly onNameAdded: (name: string) => void;
  readonly onRemove: (name: string) => void;
}): ReactNode {
  const { kind, askedNames, addedNames, heldValues } = props;
  const headingId = useId();
  const label = kind === "headers" ? "Header" : "Environment variable";
  const nameInput = useRef<HTMLInputElement>(null);
  const valueInput = useRef<HTMLInputElement>(null);
  const keepEmpty = useRef(false);
  const [missing, markMissing] = useState<"name" | "value">();
  const [hasName, setHasName] = useState(false);
  useEffect(() => {
    const name = nameInput.current!;
    const value = valueInput.current!;
    return heldValues.watchPair(name, value, () => {
      const absent =
        name.value.trim() === ""
          ? value.value
            ? "name"
            : undefined
          : !value.value && !keepEmpty.current
            ? "value"
            : undefined;
      markMissing(absent);
      if (absent !== undefined) {
        (absent === "name" ? name : value).focus();
        return false;
      }
      keepEmpty.current = false;
      setHasName(false);
      return true;
    });
  }, [heldValues]);
  const changed = (): void => {
    markMissing(undefined);
    keepEmpty.current = false;
    setHasName(Boolean(nameInput.current?.value.trim()));
  };
  return (
    <div className="meridian-mcp__pairs" role="group" aria-labelledby={headingId}>
      <span id={headingId} className="meridian-form__label">
        {kind === "headers" ? "Headers" : "Environment variables"}
      </span>
      {askedNames.map((asked) => (
        <RegistryValue
          key={asked.name}
          field={asked}
          {...(asked.template ? { template: asked.template } : {})}
          values={heldValues}
          pair
        />
      ))}
      {[...new Set([...props.retainedNames, ...addedNames])].map((name) => (
        <div className="meridian-mcp__pair" key={name}>
          <WireFigure value={name} />
          <button
            type="button"
            className="meridian-clickable-word"
            aria-label={`Remove ${name}`}
            onClick={() => {
              heldValues.remove(name);
              props.onRemove(name);
            }}
          >
            Remove
          </button>
        </div>
      ))}
      <div className="meridian-mcp__pair">
        <input
          ref={nameInput}
          className="meridian-form__input meridian-form__input--wire"
          type="text"
          placeholder={missing === "name" ? "Name missing" : "Name"}
          aria-label={label + " name"}
          aria-invalid={missing === "name"}
          autoComplete="off"
          spellCheck={false}
          onChange={changed}
        />
        <span className="meridian-mcp__value">
          <input
            ref={valueInput}
            className="meridian-form__input"
            type="password"
            placeholder={missing === "value" ? "Value missing" : "Value"}
            aria-label={label + " value"}
            aria-invalid={missing === "value"}
            autoComplete="off"
            spellCheck={false}
            onChange={changed}
          />
          {missing === "value" && (
            <button
              type="button"
              className="meridian-clickable-word"
              onClick={(event) => {
                keepEmpty.current = true;
                event.currentTarget.form?.requestSubmit();
              }}
            >
              Keep it empty
            </button>
          )}
        </span>
        <button
          type="button"
          className="meridian-settings-page__action meridian-action-button"
          disabled={!hasName}
          onClick={() => {
            const name = takeWriteOnlyValue(nameInput.current).trim();
            heldValues.add(name, takeWriteOnlyValue(valueInput.current));
            props.onNameAdded(name);
            changed();
          }}
        >
          Add
        </button>
      </div>
    </div>
  );
}
