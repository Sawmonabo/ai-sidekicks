import { useOwnerWindow } from "#renderer/hooks/useOwnerWindow.js";
import { pendingSaves } from "#renderer/store/persistence/flush.js";
import { useContext, useId, useMemo, useState, type ReactNode } from "react";
import type {
  ProviderSection,
  ProviderUpdateRequest,
} from "@ai-sidekicks/contracts/provider/settings";
import type {
  ProviderAccount,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";
import type { ProviderRow } from "@ai-sidekicks/contracts/provider/declaration";
import type { VoiceListTarget } from "@ai-sidekicks/contracts/voice";
import type { Place } from "@ai-sidekicks/contracts/place";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import type { ExtendedRefusal } from "#renderer/lib/refusal/extensions.js";
import { settingsSelection, voiceSettingsTarget } from "#renderer/routing/readers.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useOpenSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead } from "#renderer/store/agents/list.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import { useStoppedDistributions } from "#renderer/store/providers/hooks/useProviderSections.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { SettingsRouteContext } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { ProviderDisclosure } from "../components/ProviderDisclosure.js";
import { ReadinessRow } from "../components/ReadinessRow.js";
import { ProviderLimits } from "../components/ProviderLimits.js";
import { VoiceChoice } from "../components/VoiceChoice.js";
import { ProviderRules } from "../components/ProviderRules.js";
import { ProviderImport } from "../import/ProviderImport.js";
import { CommandRow } from "./CommandRow.js";
import { installationState, installationWords, placeName, placeReading } from "./place.js";
import {
  commandControl,
  declaredControl,
  declaredPlaces,
  sectionControls,
  showsCommands,
} from "../targets.js";
import "./ProviderCommands.css";

/** The provider and its commands, one per place in the service's order. */
export function ProviderCommands({
  section,
  accounts,
  readiness,
  openSessions,
}: {
  readonly openSessions: SettingsPageContext["openSessions"] | undefined;
  readonly section: ProviderSection;
  readonly accounts: readonly ProviderAccount[];
  readonly readiness: ProviderReadiness | undefined;
}): ReactNode {
  const stopped = useStoppedDistributions();
  const owner = useOwnerWindow();
  const bridge = usePlatformBridge();
  const [saving, setSaving] = useState(false);
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [failure, setFailure] = useState<ExtendedRefusal>();
  const { name, provider, places } = section;
  const controls = sectionControls(section);
  const route = useContext(SettingsRouteContext);
  const voice = voiceSettingsTarget(route && settingsSelection(route), section);
  const scoped = voice?.kind === "call";
  const session = settingsOpen && scoped ? readSessionId(voice.sessionId) : undefined;
  const store = useOpenSessionStore(openSessions, session);
  const agents = useSessionAgentList(agentListFeedFor(bridge), session);
  const lead = findSessionLead(agents);
  const account = accounts.find((row) => row.isDefault)?.accountId;
  // The daemon resolves a conversation's actual payer, which can differ from the default.
  const target = useMemo<VoiceListTarget | undefined>(() => {
    if (!settingsOpen) return undefined;
    if (scoped) return session && lead?.binding.providerName === provider ? { session } : undefined;
    return account ? { account } : undefined;
  }, [settingsOpen, scoped, session, lead?.binding.providerName, provider, account]);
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
        : await pendingSaves.setting(
            callDaemon(bridge, "provider.update", request),
            (reply) => reply.status === "served",
            owner,
          );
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
              control={controls.available}
              descriptionLines={controls.available.hint ? [controls.available.hint] : []}
              checked={section.availableForNewSessions}
              checkedByDefault
              isPending={state !== "installed" || saving}
              onCheckedChange={(availableForNewSessions) =>
                void save({ provider, availableForNewSessions })
              }
            />
          </div>
        </div>
        {showsCommands(section) && (
          <>
            <p className="meridian-provider-command__hint">
              {commandControl(section, first.place).hint}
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
                    tabIndex={-1}
                    {...settingsControlAnchor(commandControl(section, reading.place))}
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
        <ProviderDisclosure control={controls.settings} onOpenChange={setSettingsOpen}>
          <ProviderLimits section={section} />
          {section.rows.map((row) => (
            <div
              key={row.id}
              tabIndex={row.kind === "status" ? -1 : undefined}
              {...(declaredPlaces(row) === undefined
                ? settingsControlAnchor(declaredControl(section, row))
                : {})}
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
                  ? JSON.stringify([
                      voice?.id,
                      store?.sessionId,
                      lead?.binding.providerAccountId,
                      lead?.pendingSwitch,
                      accounts.map(({ accountId, credentialGeneration, isDefault }) => [
                        accountId,
                        credentialGeneration,
                        isDefault,
                      ]),
                    ])
                  : kind
              }
              section={section}
              kind={kind}
              destination={voice?.kind === kind ? voice.id : undefined}
              target={target}
              sessionStore={store}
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
        <ProviderDisclosure control={controls.rules}>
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
            row={row}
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
              <TryAgainButton
                disabled={
                  saving || placeReading(section, place)?.installation?.state !== "installed"
                }
                onPress={() => save({ ...request, enabled: progress.isDoing })}
              />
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
          row={row}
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
  row,
  checked,
  disabled,
  onChange,
}: SettingsActions & {
  readonly place: Place | undefined;
  readonly row: ProviderRow;
  readonly checked: boolean;
  readonly disabled: boolean;
  readonly onChange: (enabled: boolean) => void;
}): ReactNode {
  const switchId = useId();
  const label = placeName(place);
  const reading = placeReading(section, place);
  const installation = reading?.installation;
  const canToggle = installation?.state === "installed";
  const why = canToggle
    ? undefined
    : installationWords(reading?.isChecking ? "checking" : installation?.state);
  const reasonId = useId();
  return (
    <div
      className="meridian-provider-command__switch"
      tabIndex={-1}
      {...settingsControlAnchor(declaredControl(section, row, place))}
    >
      <label htmlFor={switchId}>
        <span className="meridian-visually-hidden">{row.label} </span>
        {label}
      </label>
      {why !== undefined && (
        <span id={reasonId} className="meridian-settings-page__aside">
          {why}
        </span>
      )}
      <Switch
        id={switchId}
        aria-describedby={why === undefined ? undefined : reasonId}
        checked={checked}
        disabled={!canToggle || disabled || saving}
        onCheckedChange={onChange}
      />
    </div>
  );
}
