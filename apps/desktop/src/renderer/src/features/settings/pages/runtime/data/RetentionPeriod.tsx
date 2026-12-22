import { useId, useState, type ReactNode } from "react";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import {
  PreferenceChoiceRow,
  type PreferenceChoiceOption,
} from "#renderer/features/settings/components/PreferenceChoiceRow.js";
import { PreferenceRow } from "#renderer/features/settings/components/PreferenceRow.js";
import type { SettingsControl } from "#renderer/features/settings/types.js";
import { formatWholeDuration } from "#renderer/lib/wire/figures.js";

/** Offers common periods and accepts any positive whole number of days the service can store. */
export function RetentionPeriod(props: {
  readonly control: SettingsControl;
  readonly days: number | undefined;
  readonly defaultDays: number;
  readonly periods: readonly number[];
  readonly description?: string;
  readonly disabled: boolean;
  readonly onChange: (days: number) => void;
}): ReactNode {
  const { control, days, defaultDays, disabled, onChange } = props;
  const id = useId();
  const [draft, setDraft] = useState<string>();
  const lines = props.description === undefined ? [] : [props.description];
  const loading = { value: "", label: "", isHidden: true };
  if (draft !== undefined) {
    const value = Number(draft);
    const isValid = Number.isSafeInteger(value) && value >= 1;
    return (
      <PreferenceRow
        control={control}
        controlElementId={id}
        changedFromDefault={undefined}
        descriptionLines={lines}
        renderControl={(describedBy) => (
          <form
            className="meridian-settings-page__actions"
            onSubmit={(event) => {
              event.preventDefault();
              if (!isValid || disabled) return;
              setDraft(undefined);
              if (days !== value) onChange(value);
            }}
          >
            <input
              id={id}
              className="meridian-form__input"
              type="number"
              inputMode="numeric"
              min={1}
              step={1}
              value={draft}
              aria-describedby={describedBy}
              aria-invalid={!isValid}
              onChange={(event) => setDraft(event.currentTarget.value)}
              onKeyDown={(event) => {
                if (event.key === "Escape") {
                  event.stopPropagation();
                  setDraft(undefined);
                }
              }}
            />
            days
            <button
              className="meridian-clickable-word"
              type="submit"
              disabled={!isValid || disabled}
            >
              Save
            </button>
            <button
              className="meridian-clickable-word"
              type="button"
              onClick={() => setDraft(undefined)}
            >
              Cancel
            </button>
            {!isValid && (
              <AnnouncedLine
                element="span"
                words="Enter one or more whole days."
                politeness="assertive"
              />
            )}
          </form>
        )}
      />
    );
  }
  const options = props.periods.map(period);
  if (days === undefined) {
    options.unshift(loading);
  } else if (!props.periods.includes(days)) {
    options.push(period(days));
  }
  options.push({ value: "custom", label: "Custom…" });
  return (
    <PreferenceChoiceRow
      control={control}
      descriptionLines={lines}
      defaultOption={days === undefined ? loading : period(defaultDays)}
      value={days === undefined ? "" : String(days)}
      options={options}
      isPending={disabled || days === undefined}
      onChoose={(choice) => {
        if (choice === "custom") setDraft(String(days));
        else onChange(Number(choice));
      }}
    />
  );
}

function period(days: number): PreferenceChoiceOption {
  return { value: String(days), label: formatWholeDuration(days, "day") };
}
