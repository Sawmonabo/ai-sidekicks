import { useId, useState, type ReactNode } from "react";
import type {
  ProviderSection,
  ProviderUpdateRequest,
} from "@ai-sidekicks/contracts/provider/settings";
import type {
  ProviderAccount,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderRow } from "@ai-sidekicks/contracts/provider/declaration";
import type { Place } from "@ai-sidekicks/contracts/place";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useStoppedDistributions } from "#renderer/store/providers/hooks/useProviderSections.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { ProviderDisclosure } from "../components/ProviderDisclosure.js";
import { ReadinessRow } from "../components/ReadinessRow.js";
import { ProviderLimits } from "../components/ProviderLimits.js";
import { VoiceChoice } from "../components/VoiceChoice.js";
import { ProviderRules } from "../components/ProviderRules.js";
import { ProviderImport } from "../import/ProviderImport.js";
import { CommandRow } from "./CommandRow.js";
import {
  commandControlId,
  installationState,
  installationWords,
  placeName,
  placeReading,
} from "./place.js";
import "./ProviderCommands.css";

/** The provider and its commands, one per place in the service's order. */
export function ProviderCommands({
  section,
  accounts,
  readiness,
}: {
  readonly section: ProviderSection;
  readonly accounts: readonly ProviderAccount[];
  readonly readiness: ProviderReadiness | undefined;
}): ReactNode {
  const stopped = useStoppedDistributions();
  const bridge = usePlatformBridge();
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const { name, provider, places } = section;
  const current = accounts.find((account) => account.isDefault);
  // A quota update or a change of compaction bound leaves the rule files untouched.
  const ruleSources = JSON.stringify([
    places.map(({ place, commandPath, installation, checkedAt }) => [
      place,
      commandPath,
      installation?.state,
      checkedAt,
    ]),
    stopped,
    accounts.map(({ accountId, credentialGeneration, homePlaces }) => [
      accountId,
      credentialGeneration,
      homePlaces,
    ]),
  ]);
  const first = places[0];
  const state = installationState(section);
  const unavailableReason =
    state === "notInstalled"
      ? `Install the ${name} command to turn this on.`
      : installationWords(state);
  async function save(request: ProviderUpdateRequest): Promise<void> {
    setFailure(undefined);
    setSaving(true);
    const reply =
      "enabled" in request &&
      section.rows.some(
        (row) => row.kind === "action" && row.isTerminalPlugin && row.id === request.rowId,
      )
        ? await callDaemon(bridge, "provider.terminalPlugin.update", {
            provider,
            ...(request.place === undefined ? {} : { place: request.place }),
            enabled: request.enabled,
          })
        : await callDaemon(bridge, "provider.update", request);
    setSaving(false);
    if (reply.status === "refused") setFailure(reply.refusal);
  }
  const actions = {
    section,
    saving,
    save: (request: ProviderUpdateRequest) => {
      void save(request);
    },
  };
  return (
    <>
      <div className="meridian-provider-command">
        <div className="meridian-provider-command__summary">
          <ReadinessRow
            section={section}
            readiness={readiness}
            hasAccounts={accounts.length > 0}
            state={state}
          />
          <div className="meridian-provider-command__availability">
            <PreferenceToggleRow
              control={{ id: provider + "-available", label: "Available for new sessions" }}
              descriptionLines={state === "installed" ? [] : [unavailableReason]}
              checked={section.availableForNewSessions}
              checkedByDefault
              isPending={state !== "installed" || saving}
              onCheckedChange={(availableForNewSessions) =>
                void save({ provider, availableForNewSessions })
              }
            />
          </div>
        </div>
        {(first.place !== undefined || state !== "noBuildForSystem") && (
          <>
            <p className="meridian-provider-command__hint">
              {first.place === undefined
                ? "The command is checked again when the path changes."
                : "Sessions use the command installed where the project folder lives."}
            </p>
            {first.place !== undefined && (
              <div
                className="meridian-provider-command__columns meridian-form__label"
                aria-hidden="true"
              >
                <span>Location</span>
                <span>Command</span>
                <span>Version</span>
              </div>
            )}
            <div className="meridian-provider-command__places">
              {places.map((reading) => {
                const label = placeName(reading.place);
                const distro = typeof reading.place === "object" ? reading.place.distro : undefined;
                const isStopped =
                  distro !== undefined && stopped.some((item) => item.distro === distro);
                return (
                  <div
                    key={label}
                    role="group"
                    aria-label={label || `${name} command`}
                    {...settingsControlAnchor({
                      id: commandControlId(provider, reading.place),
                      label: name,
                    })}
                  >
                    {reading.installation?.state === "distributionNeedsWsl2" ? (
                      <span className="meridian-settings-page__aside">
                        {label} · {installationWords(reading.installation.state)}
                      </span>
                    ) : (
                      <CommandRow section={section} reading={reading} isStopped={isStopped} />
                    )}
                  </div>
                );
              })}
            </div>
          </>
        )}
      </div>
      <div className="meridian-provider-command__preferences">
        <ProviderDisclosure control={{ id: `${provider}-settings`, label: "Session settings" }}>
          <ProviderLimits section={section} />
          {section.rows.map((row) => (
            <div
              key={row.id}
              className="meridian-provider-command__setting"
              data-inline={row.kind !== "status" && first.place === undefined ? "" : undefined}
            >
              <div>
                <h4>{row.label}</h4>
                {row.line !== undefined && (
                  <p className="meridian-settings-page__aside">{row.line}</p>
                )}
              </div>
              <div className="meridian-provider-command__field">
                <DeclaredSetting {...actions} row={row} />
              </div>
            </div>
          ))}
          {section.voiceKinds.map((kind) => (
            <VoiceChoice
              key={
                kind === "call"
                  ? JSON.stringify([kind, current?.accountId, current?.credentialGeneration])
                  : kind
              }
              section={section}
              kind={kind}
              hasAccounts={accounts.length > 0}
              hasDefault={current !== undefined}
            />
          ))}
        </ProviderDisclosure>
        {failure !== undefined && (
          <InlineRefusal
            code={failure.code}
            attempt={failure}
            isQuiet
            detail={distributionRefusal(failure) ?? refusedActWords("save", failure)}
          />
        )}
        <ProviderDisclosure
          control={{ id: `${provider}-rules`, label: "Standing rules and protected paths" }}
        >
          <ProviderRules key={ruleSources} section={section} />
        </ProviderDisclosure>
        <ProviderImport provider={provider} />
      </div>
    </>
  );
}

interface SettingsActions {
  readonly section: ProviderSection;
  readonly saving: boolean;
  readonly save: (request: ProviderUpdateRequest) => void;
}

function DeclaredSetting(props: SettingsActions & { readonly row: ProviderRow }): ReactNode {
  const { section, row, saving, save } = props;
  const command = { provider: section.provider, rowId: row.id };
  if (row.kind === "status") {
    return <span className="meridian-settings-page__aside">{row.text}</span>;
  }
  if (row.kind === "action") {
    return row.places.map(({ place, isDone, progress }) => {
      const request = { ...command, ...(place === undefined ? {} : { place }) };
      return (
        <div key={placeName(place)} className="meridian-settings-page__actions">
          <PlaceSwitch
            {...props}
            rowLabel={row.label}
            place={place}
            checked={isDone}
            disabled={progress.state === "running"}
            onChange={(enabled) => save({ ...request, enabled })}
          />
          {progress.state === "running" && (
            <>
              <AnnouncedLine
                element="span"
                words={progress.isDoing ? row.words.doing : row.words.undoing}
                politeness="polite"
                isBusy
              />
              {progress.canStop && (
                <button
                  type="button"
                  className="meridian-clickable-word"
                  disabled={saving}
                  onClick={() => save({ ...request, stop: true })}
                >
                  Cancel
                </button>
              )}
            </>
          )}
          {progress.state === "failed" && (
            <div>
              <AnnouncedLine
                element="span"
                politeness="assertive"
                words={`${progress.isDoing ? row.words.doFailed : row.words.undoFailed}: ${progress.reason}`}
              />{" "}
              <button
                type="button"
                className="meridian-clickable-word"
                disabled={
                  saving || placeReading(section, place)?.installation?.state !== "installed"
                }
                onClick={() => save({ ...request, enabled: progress.isDoing })}
              >
                Try again
              </button>
            </div>
          )}
        </div>
      );
    });
  }
  const { control } = row;
  switch (control.control) {
    case "choice": {
      const selected = control.options.find((option) => option.value === control.value);
      const description = selected?.unavailableReason ?? selected?.line;
      return (
        <>
          <select
            className="meridian-form__input"
            aria-label={row.label}
            value={control.value ?? ""}
            disabled={saving}
            onChange={(event) => save({ ...command, value: event.target.value || null })}
          >
            {selected === undefined &&
              (control.value !== null || control.noneLabel === undefined) && (
                <option hidden disabled value={control.value ?? ""}>
                  {control.value}
                </option>
              )}
            {control.options.map((option) => (
              <option
                key={option.value}
                value={option.value}
                title={option.unavailableReason ?? option.line}
                disabled={option.unavailableReason !== undefined}
              >
                {option.label}
              </option>
            ))}
            {control.noneLabel !== undefined && <option value="">{control.noneLabel}</option>}
          </select>
          {description && <p className="meridian-settings-page__aside">{description}</p>}
        </>
      );
    }
    case "text":
      return (
        <input
          key={control.value ?? ""}
          className="meridian-form__input"
          aria-label={row.label}
          type="text"
          defaultValue={control.value ?? ""}
          disabled={saving}
          onBlur={(event) => {
            const value = event.target.value || null;
            if (value !== control.value) save({ ...command, value });
          }}
        />
      );
    case "switch":
      return control.places.map(({ place, enabled }) => (
        <PlaceSwitch
          key={placeName(place)}
          {...props}
          rowLabel={row.label}
          place={place}
          checked={enabled}
          disabled={false}
          onChange={(value) =>
            save({ ...command, ...(place === undefined ? {} : { place }), value })
          }
        />
      ));
  }
}

function PlaceSwitch({
  section,
  saving,
  place,
  rowLabel,
  checked,
  disabled,
  onChange,
}: SettingsActions & {
  readonly place: Place | undefined;
  readonly rowLabel: string;
  readonly checked: boolean;
  readonly disabled: boolean;
  readonly onChange: (enabled: boolean) => void;
}): ReactNode {
  const switchId = useId();
  const label = placeName(place);
  const reading = placeReading(section, place);
  const installation = reading?.installation;
  const canToggle = installation?.state === "installed";
  const where =
    place === undefined ? "" : place === "windows" ? " on Windows" : ` in ${place.distro}`;
  const missing = !reading?.isChecking && installation?.state === "notInstalled";
  const title = missing
    ? `${section.name} is not installed${where}.`
    : canToggle
      ? undefined
      : installationWords(reading?.isChecking ? "checking" : installation?.state);
  const why = missing && place !== undefined ? installationWords(installation.state) : title;
  return (
    <div className="meridian-provider-command__switch" title={title}>
      <label htmlFor={switchId}>
        <span className="meridian-visually-hidden">{rowLabel} </span>
        {label}
      </label>
      {why !== undefined && <span className="meridian-settings-page__aside">{why}</span>}
      <Switch
        id={switchId}
        checked={checked}
        disabled={!canToggle || disabled || saving}
        onCheckedChange={onChange}
      />
    </div>
  );
}
