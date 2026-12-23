import { useEffect, useId, useRef, useState, type ReactNode } from "react";
import type {
  ProviderPlaceRequest,
  ProviderSection,
  ProviderUpdateRequest,
} from "@ai-sidekicks/contracts/provider/settings";
import type { ProviderAccount } from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderRow } from "@ai-sidekicks/contracts/provider/declaration";
import type { Place } from "@ai-sidekicks/contracts/place";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { scrollingAncestorOf } from "#renderer/lib/clipping-ancestors.js";
import { revealInColumn } from "#renderer/lib/scroll/chokepoint.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { WireFigure } from "#renderer/components/WireFigure/WireFigure.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useStoppedDistributions } from "#renderer/store/providers/hooks/useProviderSections.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { ProviderLimits } from "../components/ProviderLimits.js";
import { VoiceChoice } from "../components/VoiceChoice.js";
import { ProviderRules } from "../components/ProviderRules.js";
import { CommandRow } from "./CommandRow.js";
import { placeName, placeReading } from "./place.js";
import "./ProviderCommands.css";

/** The provider and its commands, one per place in the service's order. */
export function ProviderCommands({
  section,
  accounts,
  isSignedIn,
  target,
}: {
  readonly section: ProviderSection;
  readonly accounts: readonly ProviderAccount[];
  readonly isSignedIn: boolean;
  readonly target: ProviderPlaceRequest | undefined;
}): ReactNode {
  const stopped = useStoppedDistributions();
  const bridge = usePlatformBridge();
  const [saving, setSaving] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const focus = useRef<HTMLDivElement>(null);
  const { name, provider, places } = section;
  const available = places.some(({ installation }) => installation?.state === "installed");
  const providerAccounts = accounts.filter((account) => account.provider === provider);
  const current = providerAccounts.find((account) => account.isDefault);
  // A quota update or a change of compaction bound leaves the rule files untouched.
  const ruleSources = JSON.stringify([
    places.map(({ place, commandPath, installation, checkedAt }) => [
      place,
      commandPath,
      installation?.state,
      checkedAt,
    ]),
    stopped,
    providerAccounts.map(({ accountId, credentialGeneration, homePlaces }) => [
      accountId,
      credentialGeneration,
      homePlaces,
    ]),
  ]);
  const first = places[0];
  const version =
    first.place === undefined && first.installation?.state === "installed"
      ? first.installation.rawVersion
      : undefined;
  useEffect(() => {
    if (target?.provider === provider && focus.current !== null) {
      const container = scrollingAncestorOf(focus.current);
      if (container !== undefined) revealInColumn(container, focus.current, "row-reveal");
      focus.current
        .querySelector<HTMLElement>("button:not(:disabled), input:not(:disabled)")
        ?.focus({ preventScroll: true });
    }
  }, [target, provider]);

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
    <section
      className="meridian-settings-page__block meridian-provider-command"
      data-provider={provider}
    >
      <h3 className="meridian-settings-page__section-head">
        {name}
        {version !== undefined && (
          <span className="meridian-provider-command__version">
            {" "}
            <WireFigure value={version} />
          </span>
        )}
        {available ? ` · installed${isSignedIn ? " · signed in" : ""}` : ""}
      </h3>
      <h4>Command</h4>
      <p className="meridian-settings-page__aside">
        {first.place === undefined
          ? "Where this provider's command lives. It is checked again when the path changes."
          : "Where this provider's command lives. A session uses the one where its project folder is."}
      </p>
      {places.map((reading) => {
        const label = placeName(reading.place);
        const distro = typeof reading.place === "object" ? reading.place.distro : undefined;
        const isStopped = distro !== undefined && stopped.some((item) => item.distro === distro);
        return (
          <div
            key={label}
            {...(reading === first ? settingsControlAnchor({ id: provider, label: name }) : {})}
            ref={
              target?.provider === provider && placeName(target.place) === label ? focus : undefined
            }
          >
            {reading.installation?.state === "distributionNeedsWsl2" ? (
              <span className="meridian-settings-page__aside">{label} · Needs WSL 2</span>
            ) : (
              <CommandRow section={section} reading={reading} isStopped={isStopped} />
            )}
          </div>
        );
      })}
      <PreferenceToggleRow
        control={{ id: provider + "-available", label: "Available for new sessions" }}
        descriptionLines={available ? [] : [`Install the ${name} command to turn this on.`]}
        checked={section.availableForNewSessions}
        checkedByDefault
        isPending={!available || saving}
        onCheckedChange={(availableForNewSessions) =>
          void save({ provider, availableForNewSessions })
        }
      />
      <ProviderLimits section={section} />
      <ProviderRules key={ruleSources} section={section} />
      {section.rows.map((row) => (
        <div key={row.id} className="meridian-provider-command__setting">
          <h4>{row.label}</h4>
          {row.line !== undefined && <p className="meridian-settings-page__aside">{row.line}</p>}
          <DeclaredSetting {...actions} row={row} />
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
          hasAccounts={providerAccounts.length > 0}
          hasDefault={current !== undefined}
        />
      ))}
      {failure !== undefined && (
        <InlineRefusal
          code={failure.code}
          attempt={failure}
          isQuiet
          detail={distributionRefusal(failure) ?? refusedActWords("save", failure)}
        />
      )}
    </section>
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
  const installation = placeReading(section, place)?.installation;
  const canToggle = installation?.state === "installed";
  const where =
    place === undefined ? "" : place === "windows" ? " on Windows" : ` in ${place.distro}`;
  const why = canToggle
    ? undefined
    : installation == null
      ? "Not checked yet"
      : installation.state === "distributionNeedsWsl2"
        ? "Needs WSL 2"
        : installation.state === "indeterminate"
          ? "Cannot tell right now."
          : place === undefined
            ? `${section.name} is not installed.`
            : "Not installed.";
  const title = why === "Not installed." ? `${section.name} is not installed${where}.` : why;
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
