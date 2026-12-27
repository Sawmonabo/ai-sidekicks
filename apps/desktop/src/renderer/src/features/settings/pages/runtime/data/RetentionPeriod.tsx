import { useId, useRef, useState, type ReactNode } from "react";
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
  const canceled = useRef(false);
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
          <div className="meridian-settings-page__actions">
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
              disabled={disabled}
              onBlur={() => {
                if (canceled.current || disabled || !isValid) return;
                setDraft(undefined);
                if (days !== value) onChange(value);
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
                  setDraft(undefined);
                }
                event.currentTarget.blur();
              }}
            />
            days
            {!isValid && (
              <AnnouncedLine
                element="span"
                words="Enter one or more whole days."
                politeness="assertive"
              />
            )}
          </div>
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
        if (choice === "custom") {
          canceled.current = false;
          setDraft(String(days));
        } else onChange(Number(choice));
      }}
    />
  );
}

function period(days: number): PreferenceChoiceOption {
  return { value: String(days), label: formatWholeDuration(days, "day") };
}
