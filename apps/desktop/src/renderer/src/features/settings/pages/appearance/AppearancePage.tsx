import "./AppearancePage.css";

import { useCallback, useState, useSyncExternalStore } from "react";
import { RadioGroup } from "@base-ui/react/radio-group";
import { Radio } from "@base-ui/react/radio";

import { Nothing } from "#renderer/components/Nothing/Nothing.js";
import { NumberSlider } from "#renderer/components/NumberSlider/NumberSlider.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import {
  COLOR_SCHEMES,
  SYSTEM_SCHEME_PREFERENCE,
  isSchemePreference,
  type SchemePreference,
} from "#renderer/styles/tokens.js";
import {
  DEFAULT_APPEARANCE_RECORD,
  SCHEME_ATTRIBUTE,
  TEXT_SIZES,
  TRANSCRIPT_WIDTH_CEILING,
  TRANSCRIPT_WIDTH_FLOOR,
  type SchemeSaveFailure,
  type TextSize,
} from "#shared/appearance.js";
import { APPEARANCE_THEMES, type AppearanceTheme } from "#shared/theme/registry.js";
import { ChangedFromDefaultMark } from "../../components/ChangedFromDefaultMark.js";
import { MachineSettingSwitchRow } from "../../components/MachineSettingSwitchRow.js";
import { PreferenceRow } from "../../components/PreferenceRow.js";
import { settingsControlAnchor } from "../../control/anchor.js";
import { useSettingsFileLoadingDelay } from "../../hooks/useSettingsFileLoadingDelay.js";
import type { SettingsPageContext } from "../../types.js";
import { APPEARANCE_CONTROLS, COLOR_SCHEME_HEADING, THEME_HEADING } from "./controls.js";
import { useAppearanceChoices, type AppearanceChoices } from "./hooks/useAppearanceChoices.js";
import { Swatch } from "./Swatch.js";

/** Appearance applies to every open window. The screen reader switch also reaches the service. */
export function AppearancePage({ appearance, bridge }: SettingsPageContext): React.JSX.Element {
  const root = useOwnerWindow().document.documentElement;
  const subscribe = useCallback(
    (onSchemeChange: () => void) => subscribeToAppliedScheme(root, onSchemeChange),
    [root],
  );
  const read = useCallback(() => readAppliedScheme(root), [root]);
  const appliedScheme = useSyncExternalStore(subscribe, read, read);
  const choices = useAppearanceChoices(appearance);
  const { record, save } = choices;
  const preferences = useMachineSettings(bridge);
  const isPastLoadingDelay = useSettingsFileLoadingDelay(preferences.snapshot, useClock());
  const { textSize, screenReaderMode } = APPEARANCE_CONTROLS;
  const defaultTheme = APPEARANCE_CONTROLS[DEFAULT_APPEARANCE_RECORD.theme];

  return (
    <div className="meridian-settings-page">
      <section className="meridian-settings-page__block" aria-label={THEME_HEADING}>
        <div className="meridian-settings-appearance__head">
          <h3 className="meridian-settings-page__section-head">{THEME_HEADING}</h3>
          {record.theme !== DEFAULT_APPEARANCE_RECORD.theme && (
            <ChangedFromDefaultMark defaultDescription={`${defaultTheme.label} by default`} />
          )}
        </div>
        <RadioGroup<AppearanceTheme>
          className="meridian-settings-appearance__tiles"
          aria-label={THEME_HEADING}
          value={record.theme}
          onValueChange={(theme) => void save({ theme })}
        >
          {APPEARANCE_THEMES.map((theme) => (
            <label key={theme} {...settingsControlAnchor(APPEARANCE_CONTROLS[theme])}>
              <Radio.Root value={theme} className="meridian-settings-appearance__tile">
                <Swatch theme={theme} />
                <span className="meridian-settings-appearance__caption">
                  {APPEARANCE_CONTROLS[theme].label}
                  {theme === DEFAULT_APPEARANCE_RECORD.theme && (
                    <span className="meridian-settings-appearance__default">Default</span>
                  )}
                </span>
              </Radio.Root>
            </label>
          ))}
        </RadioGroup>
        <p className="meridian-settings-page__aside">
          A theme changes colors only. Every screen, every word and every control stays where it is.
        </p>
        <SaveRefusal choices={choices} member="theme" />
      </section>
      <section className="meridian-settings-page__block" aria-label={COLOR_SCHEME_HEADING}>
        <div className="meridian-settings-appearance__head">
          <h3 className="meridian-settings-page__section-head">{COLOR_SCHEME_HEADING}</h3>
          {appliedScheme !== undefined && appliedScheme !== SYSTEM_SCHEME_PREFERENCE && (
            <ChangedFromDefaultMark
              defaultDescription={`${APPEARANCE_CONTROLS.system.label} by default`}
            />
          )}
        </div>
        <RadioGroup<SchemePreference | null>
          className="meridian-settings-appearance__tiles"
          aria-label={COLOR_SCHEME_HEADING}
          value={appliedScheme ?? null}
          onValueChange={(scheme) => {
            if (scheme !== null) {
              appearance.chooseScheme(scheme);
            }
          }}
        >
          {SCHEME_OPTIONS.map((scheme) => (
            <label key={scheme} {...settingsControlAnchor(APPEARANCE_CONTROLS[scheme])}>
              <Radio.Root value={scheme} className="meridian-settings-appearance__tile">
                <Swatch theme={record.theme} scheme={scheme} />
                <span className="meridian-settings-appearance__caption">
                  {APPEARANCE_CONTROLS[scheme].label}
                </span>
              </Radio.Root>
            </label>
          ))}
        </RadioGroup>
        <p className="meridian-settings-page__aside">
          System is the default. It follows whatever this {bridge.app.hostWords.device} is set to,
          and each theme ships both.
        </p>
        {choices.schemeFailure !== null && (
          <InlineRefusal
            code="scheme-not-saved"
            detail={SCHEME_SAVE_FAILURE_LINES[choices.schemeFailure]}
            isStanding={choices.isStanding}
          />
        )}
        {appliedScheme === undefined && (
          <Nothing
            kind="error"
            placement="inline"
            title="This window is carrying a scheme this app does not define."
          />
        )}
      </section>
      <div className="meridian-settings-page__block">
        <PreferenceRow
          control={textSize}
          controlElementId={undefined}
          descriptionLines={[textSize.hint]}
          changedFromDefault={
            record.textSize === DEFAULT_APPEARANCE_RECORD.textSize
              ? undefined
              : { defaultDescription: "Default text size" }
          }
          renderControl={(describedBy) => (
            <RadioGroup<TextSize>
              className="meridian-settings-appearance__sizes"
              aria-label={textSize.label}
              aria-describedby={describedBy}
              value={record.textSize}
              onValueChange={(size) => void save({ textSize: size })}
            >
              {TEXT_SIZES.map((size, index) => (
                <Radio.Root key={size} value={size} className="meridian-settings-appearance__size">
                  {TEXT_SIZE_LABELS[index]}
                </Radio.Root>
              ))}
            </RadioGroup>
          )}
        />
        <SaveRefusal choices={choices} member="textSize" />
        <TranscriptWidth choices={choices} />
        <SaveRefusal choices={choices} member="transcriptWidth" />
        <MachineSettingSwitchRow
          preferences={preferences}
          member="screenReaderMode"
          control={screenReaderMode}
          descriptionLines={[screenReaderMode.hint]}
          isPastLoadingDelay={isPastLoadingDelay}
        />
      </div>
    </div>
  );
}

const SCHEME_OPTIONS: readonly SchemePreference[] = [SYSTEM_SCHEME_PREFERENCE, ...COLOR_SCHEMES];
const TEXT_SIZE_LABELS = ["Small", "Default", "Large", "Larger"] as const;

function TranscriptWidth({ choices }: { readonly choices: AppearanceChoices }): React.JSX.Element {
  const { record, save } = choices;
  const [preview, setPreview] = useState<number>();
  const control = APPEARANCE_CONTROLS.transcriptWidth;
  const width = preview ?? record.transcriptWidth;
  const defaultWidth = DEFAULT_APPEARANCE_RECORD.transcriptWidth;
  const widthText = (value: number): string =>
    `${formatCount(Math.round(value * record.textSize))} px`;
  const valueText = widthText(width);
  const commit = (transcriptWidth: number): void => {
    setPreview(transcriptWidth);
    void save({ transcriptWidth }).then(() => {
      setPreview((current) => (current === transcriptWidth ? undefined : current));
    });
  };
  return (
    <PreferenceRow
      control={control}
      controlElementId={undefined}
      descriptionLines={[control.hint]}
      changedFromDefault={
        record.transcriptWidth === defaultWidth
          ? undefined
          : { defaultDescription: `${widthText(defaultWidth)} by default` }
      }
      renderControl={(describedBy) => (
        <div className="meridian-settings-appearance__width">
          <NumberSlider
            label={control.label}
            describedBy={describedBy}
            minimum={TRANSCRIPT_WIDTH_FLOOR}
            maximum={TRANSCRIPT_WIDTH_CEILING}
            step={1}
            value={width}
            valueText={valueText}
            onPreview={setPreview}
            onCommit={commit}
            onReset={() => commit(defaultWidth)}
          />
          <span aria-hidden="true" className="meridian-settings-appearance__pixels">
            {valueText}
          </span>
        </div>
      )}
    />
  );
}

function SaveRefusal({
  choices,
  member,
}: {
  readonly choices: AppearanceChoices;
  readonly member: keyof NonNullable<AppearanceChoices["refusedChange"]>;
}): React.JSX.Element | null {
  const { refusedChange, save } = choices;
  if (refusedChange?.[member] === undefined) {
    return null;
  }
  const name = member === "theme" ? THEME_HEADING : APPEARANCE_CONTROLS[member].label;
  return (
    <InlineRefusal
      code="appearance-not-saved"
      detail={`Couldn't save ${name.toLowerCase()}`}
      onTryAgain={() => void save(refusedChange)}
    />
  );
}

function subscribeToAppliedScheme(root: HTMLElement, onSchemeChange: () => void): () => void {
  const observer = new MutationObserver(onSchemeChange);
  observer.observe(root, { attributes: true, attributeFilter: [SCHEME_ATTRIBUTE] });
  return () => observer.disconnect();
}

function readAppliedScheme(root: HTMLElement): SchemePreference | undefined {
  const applied = root.getAttribute(SCHEME_ATTRIBUTE) ?? SYSTEM_SCHEME_PREFERENCE;
  return isSchemePreference(applied) ? applied : undefined;
}

const SCHEME_SAVE_FAILURE_LINES: Readonly<Record<SchemeSaveFailure, string>> = {
  noPermission: "Couldn't save color scheme · No permission to write",
  unexplained: "Couldn't save color scheme",
};
