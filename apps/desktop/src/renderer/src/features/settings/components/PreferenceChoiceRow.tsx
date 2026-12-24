// One preference and one choice, in the settings row. Written once for the settings pages that
// share it: a native select, so the keyboard, the label, a group's label and an option that cannot
// be picked come from the platform. The row never decides whether a setting may change; `value`
// and `isPending` come from the page.

import { HoverLabel } from "#renderer/components/HoverLabel/HoverLabel.js";
import { useId, type ReactNode } from "react";

import type { SettingsControl } from "../types.js";
import { PreferenceRow } from "./PreferenceRow.js";

/** One entry of a choice: the value it picks and the words it reads. */
export interface PreferenceChoiceOption {
  readonly value: string;
  readonly label: string;
  /** Drawn in its place but cannot be picked. */
  readonly isDisabled?: boolean | undefined;
  /** Never listed, so it can only stand as the value already held; it reads blank there. */
  readonly isHidden?: boolean | undefined;
}

/** Options listed together under a label the choice draws above them and that cannot be picked. */
export interface PreferenceChoiceGroup {
  readonly label: string;
  readonly options: readonly PreferenceChoiceOption[];
}

/** One entry of a choice's list: an option, or a group of options under its label. */
export type PreferenceChoiceEntry = PreferenceChoiceOption | PreferenceChoiceGroup;

/** Props for {@link PreferenceChoiceRow}. */
export interface PreferenceChoiceRowProps {
  /** The findable control the row draws, whose label it shows. */
  readonly control: SettingsControl;
  /** The lines under the label, each its own paragraph, tied to the choice as its description. */
  readonly descriptionLines?: readonly ReactNode[] | undefined;
  /** Every entry, in the order the choice lists them. */
  readonly options: readonly PreferenceChoiceEntry[];
  /** The value picked now; one of the options `options` lists, in a group or not. */
  readonly value: string;
  /**
   * The entry the setting ships with, one of the options `options` lists, in a group or not; any
   * other value draws the changed mark.
   */
  readonly defaultOption: PreferenceChoiceOption;
  /** True while a write for this key is in flight. The choice stops taking picks. */
  readonly isPending?: boolean | undefined;
  /** Extra guidance that belongs on the choice itself. */
  readonly tooltip?: string;
  readonly onChoose: (value: string) => void;
}

/** A labeled choice for one preference; picks are ignored while `isPending`. */
export function PreferenceChoiceRow(props: PreferenceChoiceRowProps): React.JSX.Element {
  const selectId = useId();
  return (
    <PreferenceRow
      control={props.control}
      controlElementId={selectId}
      descriptionLines={props.descriptionLines ?? []}
      changedFromDefault={
        props.value === props.defaultOption.value
          ? undefined
          : { defaultDescription: `${props.defaultOption.label} by default` }
      }
      renderControl={(describedBy) => (
        <HoverLabel text={props.tooltip} textRole="description">
          <select
            id={selectId}
            className="meridian-form__input meridian-settings-row__choice"
            aria-describedby={describedBy}
            value={props.value}
            disabled={props.isPending ?? false}
            onChange={(event) => {
              props.onChoose(event.currentTarget.value);
            }}
          >
            {props.options.map((entry, index) =>
              "options" in entry ? (
                // Keyed by place, since two groups may read alike.
                <optgroup key={`group:${index}`} label={entry.label}>
                  {entry.options.map(choiceOptionElement)}
                </optgroup>
              ) : (
                choiceOptionElement(entry)
              ),
            )}
          </select>
        </HoverLabel>
      )}
    />
  );
}

function choiceOptionElement(option: PreferenceChoiceOption): React.JSX.Element {
  return (
    <option
      key={option.value}
      value={option.value}
      disabled={option.isDisabled ?? false}
      hidden={option.isHidden ?? false}
    >
      {option.label}
    </option>
  );
}
