import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { useId, useRef, useState, type ReactNode } from "react";

import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import type { SettingsControl } from "#renderer/features/settings/types.js";
import { BYTE_UNIT_LABELS, BYTE_UNIT_STEP } from "#renderer/lib/wire/figures.js";
import {
  limitInput,
  limitRequirement,
  readSessionLimit,
  type SettingsLimitKind,
} from "#renderer/lib/wire/limits.js";

/** Edits a nullable bound. Invalid drafts stay available for correction. */
export function LimitField(props: {
  readonly kind: SettingsLimitKind | "size";
  readonly control: SettingsControl;
  readonly value: number | null;
  readonly disabled: boolean;
  readonly hint?: string;
  readonly isRequired?: boolean;
  readonly placeholder?: string;
  /** A caller retaining the refused edit for retry shows the saved value until the next edit. */
  readonly discardRefusal?: (() => void) | undefined;
  readonly save: (value: number | null) => Promise<boolean>;
}): ReactNode {
  const owner = useOwnerWindow();
  const { kind, control, value, disabled, hint = control.hint, isRequired, save } = props;
  const id = useId();
  const placeholder = props.placeholder ?? (isRequired ? "Size" : "Unlimited");
  const [draft, setDraft] = useState<string>();
  const [error, setError] = useState<string>();
  const canceled = useRef(false);
  if (props.discardRefusal && draft !== undefined) {
    setDraft(undefined);
    setError(undefined);
  }
  const text = kind === "size" ? sizeInput(value) : limitInput(kind, value);
  const commit = async (): Promise<void> => {
    if (canceled.current || draft === undefined) return;
    const next = kind === "size" ? readSize(draft) : readSessionLimit(kind, draft);
    if (next === undefined || (next === null && isRequired)) {
      setError(kind === "size" ? "That is not a size." : limitRequirement(kind));
      return;
    }
    setError(undefined);
    if (next === value || (await pendingSaves.setting(save(next), Boolean, owner)))
      setDraft(undefined);
  };
  return (
    <PreferenceRow
      control={control}
      controlElementId={id}
      descriptionLines={hint ? [hint] : []}
      changedFromDefault={
        value === null || isRequired
          ? undefined
          : { defaultDescription: placeholder + " by default" }
      }
      renderControl={(description) => (
        <div className="meridian-settings-row__limit">
          <input
            className="meridian-form__input"
            id={id}
            type="text"
            inputMode={kind === "size" ? "text" : kind === "spend" ? "decimal" : "numeric"}
            disabled={disabled}
            required={isRequired}
            aria-describedby={description}
            aria-invalid={error !== undefined}
            aria-errormessage={error ? id + "-error" : undefined}
            placeholder={placeholder}
            value={draft ?? text}
            onFocus={() => {
              canceled.current = false;
            }}
            onChange={(event) => {
              props.discardRefusal?.();
              setDraft(event.currentTarget.value);
              setError(undefined);
            }}
            onKeyDown={(event) => {
              if (
                event.nativeEvent.isComposing ||
                (event.key !== "Escape" && event.key !== "Enter")
              )
                return;
              event.preventDefault();
              event.stopPropagation();
              if (event.key === "Escape") {
                canceled.current = true;
                props.discardRefusal?.();
                setDraft(undefined);
                setError(undefined);
              }
              event.currentTarget.blur();
            }}
            onBlur={() => {
              void commit();
            }}
          />
          {error && (
            <AnnouncedLine
              element="div"
              className="meridian-settings-page__state meridian-settings-page__state--failed"
              id={id + "-error"}
              words={error}
              politeness="assertive"
            />
          )}
        </div>
      )}
    />
  );
}

// Prefer the largest exact unit. Rounded usage figures are never saved as limits.
function sizeInput(bytes: number | null): string {
  if (bytes === null) return "";
  let index = 0;
  let quantity = bytes;
  while (index < BYTE_UNIT_LABELS.length - 1 && quantity % BYTE_UNIT_STEP === 0) {
    index++;
    quantity /= BYTE_UNIT_STEP;
  }
  return String(quantity) + " " + BYTE_UNIT_LABELS[index];
}

function readSize(input: string): number | null | undefined {
  const text = input.trim();
  if (!text) return null;
  const parts = /^(\d+(?:\.\d+)?|\.\d+)\s*([a-z]+)?$/iu.exec(text);
  if (!parts) return undefined;
  const unit = parts[2]?.toLowerCase() ?? "b";
  const binary = unit.includes("i");
  const power = BYTE_UNIT_LABELS.findIndex(
    (label) => (binary ? label : label.replace("i", "")).toLowerCase() === unit,
  );
  if (power < 0) return undefined;
  const bytes = Number(parts[1]) * (binary ? BYTE_UNIT_STEP : 1000) ** power;
  return Number.isSafeInteger(bytes) && bytes > 0 ? bytes : undefined;
}
