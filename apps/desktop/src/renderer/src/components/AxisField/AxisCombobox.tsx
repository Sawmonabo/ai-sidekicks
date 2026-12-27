// One provider axis as a combobox over a provider-published vocabulary, built on
// `@base-ui/react`'s combobox primitives.
// A vocabulary that does not exist gets no control: a disabled one would assert the
// capability exists but is momentarily unavailable, and the daemon refuses an unsettable axis.

import "./AxisField.css";

import { useId } from "react";
import { Combobox } from "@base-ui/react/combobox";

import { OverlayComboboxPopup } from "../OverlayPopups/OverlayComboboxPopup.js";

/** What the axis combobox shows and hands back. */
export interface AxisComboboxProps {
  /** The field label a person reads, e.g. "Effort". */
  readonly label: string;
  /** The provider-published choices. `undefined` or empty renders nothing (see the header). */
  readonly options: readonly string[] | undefined;
  /** The words for a choice when its stored value is an id or a provider spelling. */
  readonly labelOf?: (value: string) => string;
  /** An option can include identifying details beyond its searchable name. */
  readonly renderOption?: (value: string) => React.ReactNode;
  /** Keep the option’s identifying details in the trigger after the popup closes. */
  readonly showSelectedOption?: boolean;
  /** Keep an unavailable value and its reason in the list, including a saved selection. */
  readonly disabledReason?: (value: string) => string | undefined;
  readonly value: string | undefined;
  readonly onValueChange: (value: string | undefined) => void;
  /** Where popups portal. The frame's overlay root; `undefined` is its own window's body. */
  readonly overlayContainer?: HTMLElement | null | undefined;
  /** Shown under the control, for an advisory the caller wants beside the field. */
  readonly advisory?: string | undefined;
  /** Remove just this override and return to the inherited value. */
  readonly onReset?: (() => void) | undefined;
}

/** A provider axis as a combobox; renders nothing when the vocabulary is absent or empty. */
export function AxisCombobox(props: AxisComboboxProps): React.JSX.Element | null {
  const selectionId = useId();
  const { options } = props;
  if (options === undefined || options.length === 0) {
    return null;
  }
  const labelOf = props.labelOf ?? ((value: string) => value);
  const selected =
    props.showSelectedOption && props.value !== undefined
      ? props.renderOption?.(props.value)
      : undefined;
  return (
    <div className="meridian-axis-field meridian-form__field">
      <span className="meridian-form__label">
        {props.label}
        {props.onReset !== undefined && (
          <>
            <span className="meridian-axis-field__overridden meridian-form__label-note">you</span>
            <button
              className="meridian-axis-field__clear"
              type="button"
              aria-label={`Reset ${props.label.toLowerCase()}`}
              onClick={props.onReset}
            >
              Reset
            </button>
          </>
        )}
      </span>
      <Combobox.Root
        autoHighlight
        items={options as string[]}
        value={props.value ?? null}
        itemToStringLabel={labelOf}
        onValueChange={(next: string | null) => {
          if (next === null || props.disabledReason?.(next) === undefined)
            props.onValueChange(next ?? undefined);
        }}
      >
        <Combobox.Trigger
          className="meridian-axis-field__trigger meridian-form__input"
          aria-label={props.label}
          aria-describedby={selected == null ? undefined : selectionId}
        >
          <Combobox.Value>
            {selected == null ? undefined : <span id={selectionId}>{selected}</span>}
          </Combobox.Value>
        </Combobox.Trigger>
        {/* The primitive's anchored part keeps this list in the window's airspace; a field
            mounting its own portal would be painted over by the Preview pane's native view. */}
        <OverlayComboboxPopup
          container={props.overlayContainer}
          className="meridian-axis-field__popup"
        >
          <Combobox.Input
            className="meridian-axis-field__input meridian-form__input"
            aria-label={`Filter ${props.label.toLowerCase()}`}
          />
          <Combobox.Empty className="meridian-axis-field__empty">No value matches</Combobox.Empty>
          <Combobox.List className="meridian-axis-field__list">
            {(option: string) => {
              const reason = props.disabledReason?.(option);
              return (
                <Combobox.Item
                  key={option}
                  value={option}
                  className="meridian-axis-field__option"
                  disabled={reason !== undefined}
                >
                  {props.renderOption?.(option) ?? labelOf(option)}
                  {reason !== undefined && (
                    <span className="meridian-axis-field__advisory">{reason}</span>
                  )}
                </Combobox.Item>
              );
            }}
          </Combobox.List>
        </OverlayComboboxPopup>
      </Combobox.Root>
      {props.advisory === undefined ? null : (
        <span className="meridian-axis-field__advisory">{props.advisory}</span>
      )}
    </div>
  );
}
