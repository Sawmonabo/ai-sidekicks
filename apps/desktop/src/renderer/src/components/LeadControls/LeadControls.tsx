import { availableLevels, LEVEL_WORDS, PERMISSION_ORDER } from "./levels.js";
import { usePersistent, type AlternativeMenu } from "./usePersistent.js";
import { useLeadMenus, type LeadMenuBinding } from "./useLeadMenus.js";
import {
  LEAD_CONTROL_NAMES,
  useBindComposerControls,
  type ComposerControl,
  type ControlChoice,
  type ControlShortcut,
} from "#renderer/hooks/useComposerControls.js";
import { Menu } from "@base-ui/react/menu";
import { useContext, type ReactNode } from "react";

import { AUTO_EFFORT } from "@ai-sidekicks/contracts/agent/definition";
import type {
  AgentBindingSwitchPending,
  EffortToggleSelection,
} from "@ai-sidekicks/contracts/agent/provider-binding";
import type { LastLeadModel } from "@ai-sidekicks/contracts/machine/settings";
import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type {
  ProviderLeadReadResponse,
  ProviderModelReport,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
import type {
  PermissionLevel,
  SessionMode,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type {
  ObservedProviderOption,
  ProviderOptionSetting,
  ProviderSessionOption,
} from "@ai-sidekicks/contracts/provider/declaration";

import { ComposerChip } from "../ComposerChip/ComposerChip.js";
import { FoldedChipAnchor } from "../ComposerChip/context.js";
import { Glyph } from "../Glyph/Glyph.js";
import { HoverLabel } from "../HoverLabel/HoverLabel.js";
import { Nothing } from "../Nothing/Nothing.js";
import { OverlayMenuPopup } from "../OverlayPopups/OverlayMenuPopup.js";
import { SpeedChip } from "../SpeedChip/SpeedChip.js";
import { effortWord, type EffortHistory } from "#renderer/lib/provider-binding/effort.js";
import { useModelLabel } from "#renderer/hooks/useModelLabel.js";
import { WAITING_CHANGE_LINE } from "#renderer/lib/approval-vocabulary.js";
import { providerSentences, refusedActWords } from "#renderer/lib/code-words.js";
import {
  modelAccountRequirement,
  modelForBinding,
  modelKeyOf,
  modelLabel,
  nativeModelId,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { formatCount } from "#renderer/lib/wire/figures.js";
import type { GlyphName } from "#renderer/styles/glyphs.js";
import { Switch } from "../Switch/Switch.js";

import "./LeadControls.css";

/** The lead read and its current session or draft actions. */
export interface LeadControlsProps {
  readonly pending?: AgentBindingSwitchPending | undefined;
  readonly history: EffortHistory;
  readonly onToggle:
    | ((choice: EffortToggleSelection, level: string, target?: ModelTarget) => SelectionResult)
    | undefined;
  readonly onModel: (model: ModelTarget, isCurrent: boolean) => SelectionResult;
  readonly onEffort: ((level: string) => SelectionResult) | undefined;
  readonly onSpeed: ((speed: string) => void) | undefined;
  readonly onClearSpeed?: (() => void) | undefined;
  readonly onMode: (mode: SessionMode) => SelectionResult;
  readonly onPermission: (level: PermissionLevel) => SelectionResult;
  readonly outputSpeed: string | undefined;
  readonly outputSpeedName?: string | undefined;
  readonly options?: {
    readonly observed: readonly ObservedProviderOption[];
    readonly choose: (setting: ProviderOptionSetting) => SelectionResult;
  };
  readonly isDraft: boolean;
  readonly isSessionModel?: boolean | undefined;
  readonly modelMenu?: LeadMenuBinding;
  readonly isLevelWaiting?: boolean | undefined;
  readonly provider: ProviderId | undefined;
  readonly model: ProviderModel | undefined;
  readonly modelId: string | undefined;
  readonly largerWindow: number | undefined;
  readonly effort: string | null;
  readonly permissionLevel: PermissionLevel | undefined;
  readonly sessionMode: SessionMode | undefined;
  readonly resolved: ProviderLeadReadResponse | undefined;
  readonly catalog: DriverCatalogReading | undefined;
  readonly sectionOf: (provider: ProviderId) => ProviderSection;
  readonly hasFailed: boolean;
  readonly disabled: boolean;
  readonly retryCatalog: (() => void) | undefined;
  readonly manageProviders: (provider?: ProviderId) => void;
}

/** A draft or session's model, effort, speed, mode and permissions as its reads arrive. */
export function LeadControls(props: LeadControlsProps): React.JSX.Element {
  const { onEffort, onSpeed, disabled, permissionLevel, sessionMode, resolved, model } = props;
  const effort = props.effort ?? AUTO_EFFORT;
  const isPlan = sessionMode === "plan";
  const options = props.options;
  const available =
    props.provider === undefined
      ? []
      : props.sectionOf(props.provider).sessionOptions.flatMap((option) => {
          const observed = options?.observed.find((entry) => entry.id === option.id);
          return observed?.isAvailable ? [{ option, observed }] : [];
        });
  const speeds = model?.outputSpeedLevels;
  const standard = speeds?.find(({ kind }) => kind === "standard");
  const fast = speeds?.find(({ kind }) => kind === "fast");
  const speed = props.outputSpeed ?? standard?.id;
  const start = props.isDraft ? undefined : resolved?.sessionStart;
  const initial = start?.lead.providerName === props.provider ? start?.lead : undefined;
  const isSessionEffort =
    (initial !== undefined &&
      initial.effort !== null &&
      props.effort !== null &&
      initial.effort !== props.effort) ||
    available.some(({ observed }) => {
      const original = initial?.options?.find(({ id }) => id === observed.id);
      return original !== undefined && original.value !== observed.value;
    });
  const isSessionSpeed =
    initial?.outputSpeed !== undefined &&
    props.outputSpeed !== undefined &&
    initial.outputSpeed !== props.outputSpeed;
  const isSessionMode = start !== undefined && start.sessionMode !== sessionMode;
  const selectedSpeed = speeds?.find(({ id }) => id === speed);
  const speedWord = selectedSpeed?.name ?? props.outputSpeedName ?? speed ?? "Standard";
  const clearSpeed = selectedSpeed === undefined ? props.onClearSpeed : undefined;
  const nextSpeed = selectedSpeed === undefined || speed === fast?.id ? standard : fast;
  const speedControl = outputSpeedControl(props, standard?.id, fast?.id, speed);
  const persistent = usePersistent(
    props,
    (provider, row) => modelChoice(props, provider, row).target,
  );
  const speedList = clearSpeed === undefined && speeds?.some(({ kind }) => kind === "other");
  const canOpen = {
    model: !(props.hasFailed && props.catalog === undefined),
    effort: onEffort !== undefined && (!!model?.effortLevels?.length || available.length > 0),
    fast:
      clearSpeed !== undefined || (onSpeed !== undefined && (speedList || nextSpeed !== undefined)),
    plan: sessionMode !== undefined,
    level: resolved !== undefined,
  };
  const { menu, openMenu } = useLeadMenus(props.modelMenu, canOpen, disabled || !!persistent.menu);
  const speedMenu = menu("fast");
  const modeMenu = menu("plan");
  useBindComposerControls(
    disabled
      ? {}
      : {
          persistent: persistent.control,
          model: {
            open: openMenu("model"),
            empty: "No models",
            choices: () => modelCompletions(props),
          },
          effort: {
            open: openMenu("effort"),
            ...(onEffort === undefined ? {} : { unlisted: onEffort }),
            choices: () => {
              if (onEffort === undefined) return [];
              const levels: ControlChoice[] =
                model?.effortLevels?.map((level) => ({
                  name: effortWord(level),
                  aliases: [level],
                  choose: () => onEffort(level),
                })) ?? [];
              if (options !== undefined) {
                for (const { option } of available) {
                  if (option.control.control === "switch") {
                    for (const value of [true, false]) {
                      levels.push({
                        name: option.label + (value ? " on" : " off"),
                        choose: () => options.choose({ id: option.id, value }),
                      });
                    }
                  } else {
                    for (const row of option.control.options) {
                      if (row.unavailableReason === undefined)
                        levels.push({
                          name: option.label + " " + row.label,
                          choose: () => options.choose({ id: option.id, value: row.value }),
                        });
                    }
                  }
                }
              }
              return levels;
            },
          },
          level: {
            open: openMenu("level"),
            choices: () =>
              availableLevels(resolved).map((level) => ({
                name: LEVEL_WORDS[level],
                aliases: [level],
                choose: () => props.onPermission(level),
              })),
          },
          plan: {
            open: openMenu("plan"),
            press: (argument) => {
              if (argument !== "" || sessionMode === undefined) return false;
              return props.onMode(isPlan ? "build" : "plan") ?? true;
            },
          },
          fast: { ...speedControl, open: openMenu("fast") },
        },
  );
  const nextEffort = props.pending?.pendingAxes.effort;
  const effortLabel = [
    effortWord(effort),
    ...pendingWords(props.pending, nextEffort === undefined ? undefined : effortWord(nextEffort)),
    ...available.flatMap(({ option, observed }) => {
      if (option.control.control === "switch") {
        return observed.value ? [option.label] : [];
      }
      return option.control.options
        .filter((row) => row.value === observed.value)
        .map((row) => row.label);
    }),
  ].join(" · ");
  return (
    <>
      <ModelControl {...props} modelMenu={menu("model")} alternative={persistent.menu} />
      {onEffort !== undefined && canOpen.effort ? (
        <ChoiceMenu
          name={LEAD_CONTROL_NAMES.effort}
          menu={menu("effort")}
          icon="gauge"
          word={effortLabel}
          isSessionValue={isSessionEffort}
          disabled={disabled}
          value={effort}
          after={
            options === undefined || !available.length ? null : (
              <>
                <Menu.Separator className="meridian-lead-controls__rule" />
                {available.map(({ option, observed }) => (
                  <EffortOption
                    key={option.id}
                    option={option}
                    observed={observed}
                    choose={(setting) => void options.choose(setting)}
                  />
                ))}
              </>
            )
          }
        >
          {model?.effortLevels?.map((level) => (
            <Choice
              key={level}
              value={level}
              word={effortWord(level)}
              choose={() => void onEffort(level)}
            />
          ))}
        </ChoiceMenu>
      ) : null}
      {speedList || speedMenu.open ? (
        <ChoiceMenu
          name={LEAD_CONTROL_NAMES.fast}
          menu={speedMenu}
          isToggle={!speedList}
          icon="bolt"
          word={speedWord}
          isSessionValue={isSessionSpeed}
          value={speed}
          disabled={disabled || !canOpen.fast}
          after={
            clearSpeed === undefined ? null : (
              <Menu.Item className="meridian-lead-controls__choice" onClick={clearSpeed}>
                Clear this output speed
              </Menu.Item>
            )
          }
        >
          {speeds?.map(({ id, name }) => (
            <Choice
              key={id}
              value={id}
              word={name}
              disabled={onSpeed === undefined}
              choose={() => onSpeed?.(id)}
            />
          ))}
        </ChoiceMenu>
      ) : (
        <SpeedChip
          isSessionValue={isSessionSpeed}
          model={model}
          word={speedWord}
          disabled={disabled || (onSpeed === undefined && clearSpeed === undefined)}
          onToggle={
            clearSpeed ?? (nextSpeed === undefined ? undefined : () => onSpeed?.(nextSpeed.id))
          }
          reset={clearSpeed !== undefined}
        />
      )}
      {sessionMode === undefined ? null : modeMenu.open ? (
        <ChoiceMenu
          name={LEAD_CONTROL_NAMES.plan}
          menu={modeMenu}
          isSessionValue={isSessionMode}
          isToggle
          icon={isPlan ? "checklist" : "hammer"}
          word={isPlan ? "Plan" : "Build"}
          value={sessionMode}
          disabled={disabled}
        >
          <Choice value="build" word="Build" choose={() => void props.onMode("build")} />
          <Choice value="plan" word="Plan" choose={() => void props.onMode("plan")} />
        </ChoiceMenu>
      ) : (
        <ComposerChip
          name={LEAD_CONTROL_NAMES.plan}
          icon={isPlan ? "checklist" : "hammer"}
          value={isPlan ? "Plan" : "Build"}
          isSessionValue={isSessionMode}
        >
          {(content) => (
            <button
              type="button"
              className="meridian-composer-chip"
              disabled={disabled}
              onClick={() => void props.onMode(isPlan ? "build" : "plan")}
            >
              {content}
            </button>
          )}
        </ComposerChip>
      )}
      {resolved === undefined ? null : (
        <ChoiceMenu
          name={LEAD_CONTROL_NAMES.level}
          menu={menu("level")}
          isSessionValue={
            start !== undefined &&
            permissionLevel !== undefined &&
            start.permissionLevel !== permissionLevel
          }
          icon="lock"
          word={permissionLevel === undefined ? "Choose level" : LEVEL_WORDS[permissionLevel]}
          value={permissionLevel}
          disabled={disabled}
        >
          {PERMISSION_ORDER.map((level) => {
            const sandbox = level === "sandboxed";
            const reason = sandbox ? resolved.sandboxUnavailableReason : undefined;
            if (reason === undefined && !resolved.modes.includes(level)) {
              return null;
            }
            return (
              <Choice
                key={level}
                value={level}
                word={LEVEL_WORDS[level]}
                disabled={reason !== undefined}
                note={
                  reason ??
                  permissionNote(level, resolved.additionalWritableFolders.length, model?.yoloNote)
                }
                hover={
                  reason ?? (sandbox ? resolved.additionalWritableFolders.join("\n") : undefined)
                }
                hasWaitingChange={level === permissionLevel && props.isLevelWaiting}
                choose={() => void props.onPermission(level)}
              />
            );
          })}
        </ChoiceMenu>
      )}
    </>
  );
}

type ModelTarget = Omit<LastLeadModel, "effort">;
type SelectionResult = void | Promise<boolean>;

function outputSpeedControl(
  props: LeadControlsProps,
  standard: string | undefined,
  fast: string | undefined,
  current: string | undefined,
): ComposerControl {
  const { model, onSpeed, provider } = props;
  if (!onSpeed || !standard || !model || !provider) return {};
  const toggle = (id: string) => onSpeed(current === id ? standard : id);
  const shortcuts: ControlShortcut[] = [];
  if (props.sectionOf(provider).commandRoutes?.["fast"] === "serviceTier") {
    for (const level of model.outputSpeedLevels ?? []) {
      if (level.kind === "standard") continue;
      const { id, name } = level;
      shortcuts.push({
        name:
          /\s/u.test(name) || (level.kind !== "fast" && name.toLowerCase() === "fast")
            ? id
            : name.toLowerCase(),
        aliases: [id],
        description: current === id ? "Use standard output speed" : `Use ${name} output speed`,
        choose: () => toggle(id),
      });
    }
    const unlisted = model.unlistedOutputSpeed;
    if (unlisted !== undefined)
      shortcuts.push({ name: unlisted, unlisted: true, choose: () => toggle(unlisted) });
  }
  if (!fast) return { shortcuts };
  return {
    shortcuts,
    press: (argument) => {
      if (argument === "") toggle(fast);
      else if (argument === "on") onSpeed(fast);
      else if (argument === "off") onSpeed(standard);
      else return false;
      return true;
    },
  };
}

function pendingWords(
  pending: AgentBindingSwitchPending | undefined,
  value: string | undefined,
): string[] {
  if (!pending || value === undefined) return [];
  const when = pending.appliesAt === "turnBoundary" ? "Next turn" : "Next run";
  return [when, value];
}

function EffortOption(props: {
  readonly option: ProviderSessionOption;
  readonly observed: ObservedProviderOption;
  readonly choose: (setting: ProviderOptionSetting) => void;
}): React.JSX.Element {
  const { option, observed, choose } = props;
  if (option.control.control === "switch") {
    return (
      <Menu.CheckboxItem
        className="meridian-lead-controls__choice"
        checked={observed.value === true}
        onCheckedChange={(value) => choose({ id: option.id, value })}
        closeOnClick
      >
        {option.label}
        <span inert>
          <Switch
            checked={observed.value === true}
            onCheckedChange={(value) => choose({ id: option.id, value })}
          />
        </span>
      </Menu.CheckboxItem>
    );
  }
  return (
    <Menu.RadioGroup value={observed.value} aria-label={option.label}>
      <Menu.GroupLabel className="meridian-lead-controls__heading">{option.label}</Menu.GroupLabel>
      {option.control.options.map((row) => (
        <Choice
          key={row.value}
          word={row.label}
          value={row.value}
          note={row.line}
          disabled={row.unavailableReason !== undefined}
          hover={row.unavailableReason}
          choose={() => choose({ id: option.id, value: row.value })}
        />
      ))}
    </Menu.RadioGroup>
  );
}

function modelGroups(props: LeadControlsProps) {
  const providers = props.catalog?.models.providers;
  const current = providers?.find((report) => report.providerName === props.provider);
  const restriction =
    !props.isDraft &&
    current?.models?.length === 1 &&
    current.models[0]?.effortToggle?.requiresOrdinaryUsage
      ? "Other models return when ordinary usage is available again."
      : undefined;
  return providers
    ?.filter((report) => !restriction || report === current)
    .map((report) => {
      const section = props.sectionOf(report.providerName);
      const requirement =
        report.failure === undefined ? undefined : modelAccountRequirement(report.failure);
      const accountAction: ControlChoice | undefined =
        requirement === undefined
          ? undefined
          : {
              name:
                requirement === "register"
                  ? `Sign in to ${section.name}`
                  : `Review ${section.name} login`,
              description: "See available models",
              choose: () => props.manageProviders(report.providerName),
            };
      return { report, section, accountAction, restriction };
    })
    .filter(({ section }) => !props.isDraft || section.availableForNewSessions)
    .sort(
      (a, b) =>
        Number(b.report.providerName === props.provider) -
        Number(a.report.providerName === props.provider),
    );
}

// A completion inserts its words into the line. Keep identically named models addressable.
function modelCompletions(props: LeadControlsProps): ControlChoice[] {
  const choices: ControlChoice[] = [];
  const seen = new Set<string>();
  for (const { report, section, restriction, accountAction } of modelGroups(props) ?? []) {
    if (accountAction) {
      choices.push(accountAction);
      continue;
    }
    for (const row of report.models ?? []) {
      const { name, choose, target } = modelChoice(props, report.providerName, row);
      const key = name.toLowerCase();
      const label = seen.has(key)
        ? [name, section.name, row.id, ...(row.largerWindow ? ["Larger window"] : [])].join(" · ")
        : name;
      seen.add(key);
      choices.push({
        name: label,
        choose,
        aliases: [row.id, target.modelId, row.name],
        description: restriction ?? section.name,
      });
    }
  }
  return choices;
}

// A lead read can supply the selected variant's window before the catalog does.
function modelChoice(props: LeadControlsProps, providerName: ProviderId, row: ProviderModel) {
  const isCurrent = row === props.model;
  const contextWindow =
    row.contextWindow ?? (isCurrent && row.largerWindow ? props.largerWindow : undefined);
  const target = {
    providerName,
    modelId: nativeModelId(row),
    ...(row.largerWindow && contextWindow !== undefined ? { largerWindow: contextWindow } : {}),
  };
  return {
    target,
    name: contextWindow === undefined ? row.name : modelLabel({ name: row.name, contextWindow }),
    choose: () => props.onModel(target, isCurrent),
  };
}

function ModelControl(
  props: LeadControlsProps & { readonly alternative: AlternativeMenu | undefined },
): React.JSX.Element {
  const { model, modelId, provider, alternative } = props;
  const groups = modelGroups(props);
  const showManage =
    groups?.length === 0 ||
    groups?.some(
      ({ report, accountAction }) => accountAction === undefined && !report.models?.length,
    );
  const current = groups?.find(({ report }) => report.providerName === provider)?.report;
  const listedName = useModelLabel(
    provider === undefined || modelId === undefined
      ? undefined
      : modelKeyOf(provider, modelId, props.largerWindow !== undefined),
    model?.name,
  );
  const name = listedName ?? modelId;
  const next = props.pending?.pendingAxes;
  const nextName =
    modelForBinding(props.catalog, provider, next?.modelId, next?.largerWindow ?? undefined)
      ?.name ?? next?.modelId;
  const label =
    name !== undefined && props.largerWindow !== undefined
      ? modelLabel({ name, contextWindow: props.largerWindow })
      : name;
  const needsLogin =
    props.isDraft &&
    groups !== undefined &&
    groups.length > 0 &&
    groups.every(({ accountAction }) => accountAction !== undefined);
  // A partial list can omit the provider's active model. Only flag a formerly listed choice.
  const missing =
    model === undefined &&
    listedName !== undefined &&
    props.resolved !== undefined &&
    props.resolved.modelId !== modelId &&
    current?.models !== undefined;
  const word = needsLogin
    ? "Sign in to send"
    : missing
      ? `${label} · Missing from the current list`
      : (label ?? "Choose model");
  if (alternative && provider) {
    return (
      <ChoiceMenu
        key="persistent"
        isSessionValue={props.isSessionModel}
        name={LEAD_CONTROL_NAMES.model}
        menu={{
          open: true,
          onOpenChange: (open) => {
            if (!open) alternative.cancel();
          },
        }}
        icon="star"
        word={word}
        disabled={props.disabled}
        value={model}
      >
        <Menu.Group>
          <Menu.GroupLabel className="meridian-lead-controls__heading">
            Choose a model for persistent effort
          </Menu.GroupLabel>
          {alternative.rows.map((row) => (
            <Choice
              key={modelKeyOf(provider, row.id, row.largerWindow)}
              value={row}
              word={modelChoice(props, provider, row).name}
              choose={() => alternative.choose(row)}
            />
          ))}
        </Menu.Group>
      </ChoiceMenu>
    );
  }
  return (
    <ChoiceMenu
      name={LEAD_CONTROL_NAMES.model}
      menu={props.modelMenu}
      isSessionValue={props.isSessionModel}
      icon="star"
      word={[word, ...pendingWords(props.pending, nextName)].join(" · ")}
      disabled={props.disabled || (props.hasFailed && groups === undefined)}
      value={model}
    >
      {groups === undefined && !props.hasFailed ? (
        <Nothing kind="not-loaded" title="Models" placement="block" />
      ) : null}
      {groups?.map(({ section, report, accountAction, restriction }) => (
        <Menu.Group key={report.providerName}>
          <Menu.GroupLabel className="meridian-lead-controls__heading">
            {restriction ?? section.name}
          </Menu.GroupLabel>
          {report.failure !== undefined ? (
            <ModelReadFailure
              failure={report.failure}
              retry={props.retryCatalog}
              accountAction={accountAction}
            />
          ) : report.models.length === 0 ? (
            <div className="meridian-lead-controls__note">No models</div>
          ) : (
            report.models.map((row) => {
              const choice = modelChoice(props, report.providerName, row);
              return (
                <Choice
                  key={modelKeyOf(report.providerName, row.id, row.largerWindow)}
                  value={row}
                  word={choice.name}
                  choose={() => void choice.choose()}
                />
              );
            })
          )}
        </Menu.Group>
      ))}
      {groups?.length === 0 ? <div className="meridian-lead-controls__note">No models</div> : null}
      {showManage ? (
        <Menu.Item
          className="meridian-lead-controls__choice"
          onClick={() => props.manageProviders()}
        >
          Manage in Settings
        </Menu.Item>
      ) : null}
    </ChoiceMenu>
  );
}

function ModelReadFailure(props: {
  readonly failure: NonNullable<ProviderModelReport["failure"]>;
  readonly retry: (() => void) | undefined;
  readonly accountAction: ControlChoice | undefined;
}): React.JSX.Element {
  const { failure, retry, accountAction } = props;
  if (accountAction !== undefined) {
    return (
      <>
        {failure.providerFailureDetail !== undefined && (
          <div className="meridian-lead-controls__note">
            {providerSentences(failure.providerFailureDetail)}
          </div>
        )}
        <Menu.Item
          className="meridian-lead-controls__choice"
          onClick={() => void accountAction.choose()}
        >
          {accountAction.name}
        </Menu.Item>
      </>
    );
  }
  return (
    <div className="meridian-lead-controls__note">
      {refusedActWords("load models", failure)}
      {retry === undefined ? null : (
        <Menu.Item className="meridian-clickable-word" onClick={retry} closeOnClick={false}>
          Try again
        </Menu.Item>
      )}
    </div>
  );
}

function ChoiceMenu(props: {
  readonly name: string;
  readonly isToggle?: boolean;
  readonly isSessionValue?: boolean | undefined;
  readonly menu?: LeadControlsProps["modelMenu"];
  readonly icon: GlyphName;
  readonly word: string;
  readonly value: string | ProviderModel | undefined;
  readonly disabled: boolean;
  readonly children: ReactNode;
  readonly after?: ReactNode;
}): React.JSX.Element {
  const anchor = useContext(FoldedChipAnchor);
  return (
    <Menu.Root {...props.menu}>
      <ComposerChip
        name={props.name}
        value={props.word}
        icon={props.icon}
        hasMenu={!props.isToggle}
        isSessionValue={props.isSessionValue}
      >
        {(content) => (
          <Menu.Trigger
            className="meridian-composer-chip"
            aria-label={`${props.name} · ${props.word}${props.isSessionValue ? " · session" : ""}`}
            disabled={props.disabled}
          >
            {content}
          </Menu.Trigger>
        )}
      </ComposerChip>
      <OverlayMenuPopup className="meridian-lead-controls__menu" side="top" anchor={anchor}>
        <Menu.RadioGroup value={props.value ?? null} aria-label={props.name}>
          {props.children}
        </Menu.RadioGroup>
        {props.after}
      </OverlayMenuPopup>
    </Menu.Root>
  );
}

function Choice(props: {
  readonly value: string | ProviderModel;
  readonly word: string;
  readonly note?: string | undefined;
  readonly disabled?: boolean;
  readonly hover?: string | undefined;
  readonly hasWaitingChange?: boolean | undefined;
  readonly choose: () => void;
}): React.JSX.Element {
  return (
    <HoverLabel
      text={props.hover}
      textRole={props.hover === props.note ? "visible-text" : "description"}
    >
      <Menu.RadioItem
        className="meridian-lead-controls__choice"
        label={props.word}
        value={props.value}
        onClick={props.disabled ? undefined : props.choose}
        disabled={props.disabled}
        closeOnClick
      >
        <span>
          {props.word}
          {props.note === undefined ? null : (
            <span className="meridian-lead-controls__note" data-hover-label-overflow="">
              {props.note}
            </span>
          )}
          {props.hasWaitingChange ? (
            <span className="meridian-lead-controls__note">{WAITING_CHANGE_LINE}</span>
          ) : null}
        </span>
        <Menu.RadioItemIndicator>
          <Glyph name="check" />
        </Menu.RadioItemIndicator>
      </Menu.RadioItem>
    </HoverLabel>
  );
}

function permissionNote(
  level: PermissionLevel,
  count: number,
  yoloNote: string | undefined,
): string {
  switch (level) {
    case "readonly":
      return "reads on its own, asks before any change";
    case "ask":
      return "edits files on its own, asks before running commands";
    case "reviewed":
      return "the provider's reviewer approves routine work and blocks the rest";
    case "sandboxed":
      return count === 0
        ? "never asks, writes only inside the worktree and its git folder, no network except allowed hosts"
        : `never asks, writes only inside the worktree, its git folder and ${formatCount(count)} added ${count === 1 ? "folder" : "folders"}, no network except allowed hosts`;
    case "yolo":
      return yoloNote ?? "no limits, asks only before a dangerous delete";
  }
}
