import { useContext, useId, useMemo, useState, type ReactNode } from "react";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type {
  ProviderAccount,
  ProviderReadiness,
} from "@ai-sidekicks/contracts/provider/account/record";
import type {
  ProviderRow,
  ProviderChoiceOption,
  ProviderSettingControl,
  ProviderActionProgress,
} from "@ai-sidekicks/contracts/provider/declaration";
import type { VoiceListTarget } from "@ai-sidekicks/contracts/voice";
import type { Place } from "@ai-sidekicks/contracts/place";
import { TryAgainButton } from "#renderer/components/TryAgainButton/TryAgainButton.js";
import { AnnouncedLine } from "#renderer/components/AnnouncedLine/AnnouncedLine.js";
import { InlineRefusal } from "#renderer/components/Refusal/InlineRefusal.js";
import { Switch } from "#renderer/components/Switch/Switch.js";
import { refusedActWords } from "#renderer/lib/code-words.js";
import { distributionRefusal } from "#renderer/lib/place.js";
import { useRowEdit } from "#renderer/services/daemon/hooks/useRowEdit.js";
import { settingsSelection, voiceSettingsTarget } from "#renderer/routing/readers.js";
import { agentListFeedFor } from "#renderer/services/daemon/agent-list.js";
import { callDaemon } from "#renderer/services/daemon/reply.js";
import { readSessionId } from "#renderer/services/daemon/wire/identifiers.js";
import { usePlatformBridge } from "#renderer/services/platform/hooks/usePlatformBridge.js";
import { useOpenSessionStore } from "#renderer/store/session/hooks/useOpenSessionStore.js";
import { useSessionAgentList } from "#renderer/store/agents/hooks/useSessionAgentList.js";
import { findSessionLead } from "#renderer/store/agents/list.js";
import type { SettingsPageContext } from "#renderer/features/settings/types.js";
import {
  ProviderSectionsContext,
  useStoppedDistributions,
} from "#renderer/store/providers/hooks/useProviderSections.js";
import { PreferenceToggleRow } from "#renderer/features/settings/components/PreferenceToggleRow.js";
import { settingsControlAnchor } from "#renderer/features/settings/control/anchor.js";
import { SettingsRouteContext } from "#renderer/features/settings/hooks/useSettingsControlLanding.js";
import { ReadVisibilityContext } from "#renderer/components/LoadingNotice/context.js";
import { ProviderDisclosure } from "../components/ProviderDisclosure.js";
import { ReadinessRow } from "../components/ReadinessRow.js";
import { ProviderLimits } from "../components/ProviderLimits.js";
import { VoiceChoice } from "../components/VoiceChoice.js";
import { ProviderRules } from "../components/ProviderRules.js";
import { ProviderImport } from "../import/ProviderImport.js";
import { CommandRow } from "./CommandRow.js";
import { placeName } from "#renderer/lib/place.js";
import { installationState, installationWords, placeReading } from "./place.js";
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
  const providers = useContext(ProviderSectionsContext);
  const isCurrent = () => providers?.state.status === "served" && providers.isCurrent?.() !== false;
  const bridge = usePlatformBridge();
  const [settingsOpen, setSettingsOpen] = useState(false);
  const [rulesOpen, setRulesOpen] = useState(false);
  const { name, provider, places } = section;
  const controls = sectionControls(section);
  const route = useContext(SettingsRouteContext);
  const visible = useContext(ReadVisibilityContext);
  const voice = voiceSettingsTarget(route && settingsSelection(route), section);
  const scoped = voice?.kind === "call";
  const session = visible && settingsOpen && scoped ? readSessionId(voice.sessionId) : undefined;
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
  const availability = useRowEdit({
    bridge,
    key: JSON.stringify(["availability", provider]),
    saved: section.availableForNewSessions,
    isCurrent,
  });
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
              isPending={state !== "installed" || availability.pending}
              onCheckedChange={(availableForNewSessions) =>
                availability.submit(() =>
                  callDaemon(bridge, "provider.update", { provider, availableForNewSessions }),
                )
              }
            />
            <WriteFailure edit={availability} disabled={state !== "installed"} />
          </div>
        </div>
        {showsCommands(section) && (
          <>
            {first.place !== undefined && (
              <>
                <p className="meridian-settings-page__aside">
                  {commandControl(section, first.place).hint}
                </p>
                <div
                  className="meridian-provider-command__columns meridian-form__label"
                  aria-hidden="true"
                >
                  <span>Location</span>
                  <span>Command</span>
                  <span>Version</span>
                </div>
              </>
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
                      <CommandRow
                        isCurrent={isCurrent}
                        section={section}
                        reading={reading}
                        isStopped={isStopped}
                      />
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
                <DeclaredSetting section={section} row={row} isCurrent={isCurrent} />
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
        <ProviderDisclosure control={controls.rules} onOpenChange={setRulesOpen}>
          <ReadVisibilityContext.Provider value={visible && rulesOpen}>
            <ProviderRules key={ruleSources} section={section} />
          </ReadVisibilityContext.Provider>
        </ProviderDisclosure>
        <ProviderImport provider={provider} />
      </div>
    </>
  );
}

interface Declaration {
  readonly section: ProviderSection;
  readonly isCurrent: () => boolean;
  readonly row: ProviderRow;
}

function DeclaredSetting(props: Declaration): ReactNode {
  const { row } = props;
  if (row.kind === "status") {
    return <span className="meridian-settings-page__aside">{row.text}</span>;
  }
  if (row.kind === "action") {
    return row.places.map(({ place, isDone, progress }) => (
      <PlaceSwitch
        key={placeName(place)}
        {...props}
        place={place}
        checked={isDone}
        progress={progress}
      />
    ));
  }
  if (row.control.control === "switch") {
    return row.control.places.map(({ place, enabled }) => (
      <PlaceSwitch key={placeName(place)} {...props} place={place} checked={enabled} />
    ));
  }
  return <ValueField {...props} control={row.control} />;
}

function ValueField({
  section,
  row,
  isCurrent,
  control,
}: Declaration & {
  readonly control: Exclude<ProviderSettingControl, { control: "switch" }>;
}): ReactNode {
  const bridge = usePlatformBridge();
  const descriptionId = useId();
  const { provider } = section;
  const edit = useRowEdit({
    bridge,
    isCurrent,
    key: JSON.stringify(["declared", provider, row.id, control.control]),
    saved: control.value,
  });
  const save = (value: string | null) => {
    if (value === control.value) edit.clear();
    else
      edit.submit(() => callDaemon(bridge, "provider.update", { provider, rowId: row.id, value }));
  };
  if (control.control === "choice") {
    const choiceDetail = (option: ProviderChoiceOption) => {
      const detail = option.unavailableReason ?? option.line;
      return detail === option.label || detail === row.line ? undefined : detail;
    };
    const selected = control.options.find((option) => option.value === control.value);
    const description = selected && choiceDetail(selected);
    return (
      <>
        <select
          className="meridian-form__input"
          aria-label={row.label}
          aria-describedby={description ? descriptionId : undefined}
          value={control.value ?? ""}
          disabled={edit.pending}
          onChange={(event) => save(event.target.value || null)}
        >
          {selected === undefined &&
            (control.value !== null || control.noneLabel === undefined) && (
              <option hidden disabled value={control.value ?? ""}>
                {control.value}
              </option>
            )}
          {control.options.map((option) => {
            const detail = option === selected ? undefined : choiceDetail(option);
            return (
              <option
                key={option.value}
                value={option.value}
                disabled={option.unavailableReason !== undefined}
              >
                {option.label}
                {detail ? ` · ${detail}` : null}
              </option>
            );
          })}
          {control.noneLabel !== undefined && <option value="">{control.noneLabel}</option>}
        </select>
        {description && (
          <p id={descriptionId} className="meridian-settings-page__aside">
            {description}
          </p>
        )}
        <WriteFailure edit={edit} />
      </>
    );
  }
  return (
    <>
      <input
        className="meridian-form__input"
        aria-label={row.label}
        type="text"
        value={edit.draft ?? control.value ?? ""}
        disabled={edit.pending}
        onChange={(event) => edit.setDraft(event.currentTarget.value)}
        onBlur={() => {
          if (edit.draft !== undefined) save(edit.draft || null);
        }}
        onKeyDown={(event) => {
          if (event.nativeEvent.isComposing) return;
          if (event.key === "Escape" && edit.draft !== undefined) {
            event.preventDefault();
            event.stopPropagation();
            edit.clear();
          } else if (event.key === "Enter") {
            event.preventDefault();
            event.currentTarget.blur();
          }
        }}
      />
      <WriteFailure edit={edit} />
    </>
  );
}

function PlaceSwitch({
  section,
  isCurrent,
  place,
  row,
  checked,
  progress,
}: Declaration & {
  readonly place: Place | undefined;
  readonly checked: boolean;
  readonly progress?: ProviderActionProgress;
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
  const bridge = usePlatformBridge();
  const { provider } = section;
  const target = { provider, ...(place === undefined ? {} : { place }) };
  const request = { ...target, rowId: row.id };
  const edit = useRowEdit({
    bridge,
    isCurrent,
    key: JSON.stringify(["declared", provider, row.id, row.kind, place]),
    saved: row.kind === "action" ? [checked, row.isTerminalPlugin, progress] : checked,
  });
  const change = (enabled: boolean) => {
    if (row.kind !== "action") {
      edit.submit(() => callDaemon(bridge, "provider.update", { ...request, value: enabled }));
    } else if (row.isTerminalPlugin) {
      edit.submit(() =>
        callDaemon(bridge, "provider.terminalPlugin.update", { ...target, enabled }),
      );
    } else {
      edit.submit(() => callDaemon(bridge, "provider.update", { ...request, enabled }));
    }
  };
  const toggle = (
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
        disabled={!canToggle || progress?.state === "running" || edit.pending}
        onCheckedChange={change}
      />
    </div>
  );
  return (
    <>
      {row.kind !== "action" ? (
        toggle
      ) : (
        <div className="meridian-settings-page__actions">
          {toggle}
          {progress?.state === "running" && (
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
                  disabled={edit.pending}
                  onClick={() =>
                    edit.submit(() =>
                      callDaemon(bridge, "provider.update", { ...request, stop: true }),
                    )
                  }
                >
                  Cancel
                </button>
              )}
            </>
          )}
          {progress?.state === "failed" && !edit.refusal && (
            <div>
              <AnnouncedLine
                element="span"
                politeness="assertive"
                words={`${progress.isDoing ? row.words.doFailed : row.words.undoFailed}: ${progress.reason}`}
              />{" "}
              <TryAgainButton
                disabled={edit.pending || !canToggle}
                onPress={() => change(progress.isDoing)}
              />
            </div>
          )}
        </div>
      )}
      <WriteFailure edit={edit} disabled={!canToggle || progress?.state === "running"} />
    </>
  );
}

function WriteFailure({
  edit,
  disabled,
}: {
  readonly edit: ReturnType<typeof useRowEdit>;
  readonly disabled?: boolean;
}): ReactNode {
  const failure = edit.refusal;
  if (!failure) return null;
  return (
    <InlineRefusal
      code={failure.code}
      attempt={failure}
      detail={distributionRefusal(failure) ?? refusedActWords("save", failure)}
      onTryAgain={disabled ? undefined : edit.retry}
    />
  );
}
