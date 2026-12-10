// The appearance page: light, dark, or whatever this machine is doing.
//
// It chooses through the window's scheme act and reads the scheme applied on the document
// root, holding no scheme of its own, so it cannot disagree with what the window paints
// (including after the palette's `Color scheme` row moves it). `"system"` is the attribute's
// absence, as the window writes it. A scheme main could not save stays in force, and the one line
// that says so is drawn under the tiles for as long as main holds the failure.

import "./AppearancePage.css";

import { useCallback, useSyncExternalStore } from "react";
import type { ReactNode } from "react";

import { RadioGroup } from "@base-ui/react/radio-group";
import { Radio } from "@base-ui/react/radio";

import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import type { AppearanceMembers } from "#renderer/services/window/appearance-client.js";
import { ChangedFromDefaultMark } from "../../components/ChangedFromDefaultMark.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import type { SettingsControl } from "../../types.js";
import { APPEARANCE_CONTROLS, COLOR_SCHEME_HEADING, COLOR_SCHEME_HINT } from "./controls.js";
import { useSchemeSaveFailure } from "./hooks/useSchemeSaveFailure.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { SCHEME_ATTRIBUTE, type SchemeSaveFailure } from "#shared/appearance.js";
import {
  SYSTEM_SCHEME_PREFERENCE,
  isSchemePreference,
  type SchemePreference,
} from "#renderer/styles/tokens.js";

/** One option: the preference it chooses, and the control that names it. */
interface SchemeOption {
  readonly preference: SchemePreference;
  readonly control: SettingsControl;
}

const SCHEME_OPTIONS: readonly SchemeOption[] = [
  { preference: SYSTEM_SCHEME_PREFERENCE, control: APPEARANCE_CONTROLS.system },
  { preference: "light", control: APPEARANCE_CONTROLS.light },
  { preference: "dark", control: APPEARANCE_CONTROLS.dark },
];

/** What the appearance page is handed. */
export interface AppearancePageProps {
  /** This window's act for choosing a color scheme. */
  readonly chooseScheme: (preference: SchemePreference) => void;
  /** The `window` members that hear why main could not save the scheme in force. */
  readonly appearanceMembers: AppearanceMembers;
}

/** The appearance settings page: the color-scheme choice, read from its window's root. */
export function AppearancePage(props: AppearancePageProps): ReactNode {
  const root = useOwnerWindow().document.documentElement;
  const subscribe = useCallback(
    (onSchemeChange: () => void) => subscribeToAppliedScheme(root, onSchemeChange),
    [root],
  );
  const read = useCallback(() => readAppliedScheme(root), [root]);
  const appliedScheme = useSyncExternalStore(subscribe, read, read);
  const schemeSave = useSchemeSaveFailure(props.appearanceMembers);

  return (
    <div className="meridian-settings-page">
      <section className="meridian-settings-page__block" aria-label={COLOR_SCHEME_HEADING}>
        <div className="meridian-scheme-choice__head">
          <h3 className="meridian-settings-page__section-head">{COLOR_SCHEME_HEADING}</h3>
          {appliedScheme === undefined || appliedScheme === SYSTEM_SCHEME_PREFERENCE ? null : (
            <ChangedFromDefaultMark
              defaultDescription={`${APPEARANCE_CONTROLS.system.label} by default`}
            />
          )}
        </div>
        <RadioGroup
          className="meridian-scheme-choice"
          aria-label={COLOR_SCHEME_HEADING}
          value={appliedScheme ?? null}
          onValueChange={(value: unknown) => {
            if (isSchemePreference(value)) {
              props.chooseScheme(value);
            }
          }}
        >
          {SCHEME_OPTIONS.map((option) => (
            <label
              key={option.preference}
              className="meridian-scheme-choice__option"
              {...settingsControlAnchor(option.control)}
            >
              <Radio.Root value={option.preference} className="meridian-scheme-choice__control">
                <Radio.Indicator className="meridian-scheme-choice__indicator" />
              </Radio.Root>
              <span className="meridian-scheme-choice__label">{option.control.label}</span>
            </label>
          ))}
        </RadioGroup>
        {schemeSave.failure === null ? null : (
          <InlineRefusal
            code="scheme-not-saved"
            detail={SCHEME_SAVE_FAILURE_LINES[schemeSave.failure]}
            isStanding={schemeSave.isStanding}
          />
        )}
        <p className="meridian-settings-page__aside">{COLOR_SCHEME_HINT}</p>
        {appliedScheme === undefined ? (
          <Nothing
            kind="error"
            placement="inline"
            title="This window is carrying a scheme this app does not define."
            detail={
              "No option is shown as current, because none of them is. " +
              "Choosing one below replaces it."
            }
          />
        ) : null}
      </section>
    </div>
  );
}

/**
 * Watch the applied scheme attribute.
 *
 * A `MutationObserver` rather than a poll: the attribute changes exactly when something
 * writes it.
 */
function subscribeToAppliedScheme(root: HTMLElement, onSchemeChange: () => void): () => void {
  const observer = new MutationObserver(onSchemeChange);
  observer.observe(root, {
    attributes: true,
    attributeFilter: [SCHEME_ATTRIBUTE],
  });
  return () => {
    observer.disconnect();
  };
}

/**
 * What the document is carrying, or `undefined` for a scheme this app does not define.
 *
 * The absent attribute is `"system"`, the frame's own encoding in `app/token-installation.ts`.
 * An unrecognized value is neither a preference nor the system choice, so the page says so
 * instead of lighting up an option nobody chose.
 */
function readAppliedScheme(root: HTMLElement): SchemePreference | undefined {
  const applied = root.getAttribute(SCHEME_ATTRIBUTE);
  if (applied === null) {
    return SYSTEM_SCHEME_PREFERENCE;
  }
  return isSchemePreference(applied) ? applied : undefined;
}

/** The line under the tiles for each reason main could not save the scheme. */
const SCHEME_SAVE_FAILURE_LINES: Readonly<Record<SchemeSaveFailure, string>> = {
  noPermission: "Couldn't save color scheme · No permission to write",
  unexplained: "Couldn't save color scheme",
};
