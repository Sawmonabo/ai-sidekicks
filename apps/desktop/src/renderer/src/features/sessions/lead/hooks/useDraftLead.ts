import type { EffortToggleSelection } from "@ai-sidekicks/contracts/agent/provider-binding";
import type { SessionCompactionBound } from "@ai-sidekicks/contracts/session/inspector";
import { createElement, useState, useSyncExternalStore, type ReactNode } from "react";

import type { ProviderAccountListResponse } from "@ai-sidekicks/contracts/provider/account/record";
import type {
  ProviderLeadReadRequest,
  ProviderLeadReadResponse,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import {
  PROVIDER_COMMAND_PATH_NOT_RUNNABLE_CODE,
  type ProviderSection,
} from "@ai-sidekicks/contracts/provider/settings";
import type { ExecutionMode } from "@ai-sidekicks/contracts/repo/mount";
import type {
  PermissionLevel,
  SessionMode,
} from "@ai-sidekicks/contracts/session/controls/methods";
import type { SessionLead } from "@ai-sidekicks/contracts/session/directory";

import { LoadingNotice } from "#renderer/components/LoadingNotice/LoadingNotice.js";
import {
  InlineRefusal,
  type InlineRefusalProps,
} from "#renderer/components/Refusal/InlineRefusal.js";
import { ACCOUNT_LIST_READ_WORDS } from "#renderer/lib/provider-accounts/sentences.js";
import {
  modelAccountRequirement,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { providerAccountsRoute } from "#renderer/routing/readers.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { useDriverCatalog } from "#renderer/services/provider-models/hooks/useDriverCatalog.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { HeldValues } from "#renderer/store/session/held-values.js";
import type { WindowStore } from "#renderer/store/window/store.js";

import type { NewSessionProject } from "../../new-session/control-contract.js";
import {
  availableLevels,
  nearestAvailableLevel,
} from "#renderer/components/LeadControls/levels.js";
import { LeadControls } from "#renderer/components/LeadControls/LeadControls.js";
import { effortHistoryFor, failedRead, readLeadControls } from "#renderer/store/providers/lead.js";
import { DRAFT_LEAD, DraftLeadSelection } from "../selection.js";
import { createLeadRead } from "#renderer/services/provider-models/lead.js";

/** A sendable lead and the controls that choose it, both from the same driver reading. */
export function useDraftLead(input: DraftLeadInput): DraftLead {
  const { bridge, frameStore, project, held, disabled } = input;
  const clock = useClock();
  const [modelMenuOpen, setModelMenuOpen] = useState(false);
  const sections = useProviderSections();
  const preferences = useMachineSettings(bridge);
  const settings = preferences.snapshot.reading?.settings;
  const selection = held.valueOf(DRAFT_LEAD, () => new DraftLeadSelection());
  const chosen = useSyncExternalStore(selection.subscribe, selection.snapshot);
  const { accounts, registry, identities, listing } = useDriverCatalog(bridge, clock);
  const catalog = listing.state.kind === "loaded" ? listing.state.value : undefined;
  const remembered = settings?.newSessionCarriesLastModel ? settings.lastLeadModel : null;
  const saved = chosen.model ?? remembered;
  const available = sections.filter((section) => section.availableForNewSessions);
  const active = available.some((section) => section.provider === saved?.providerName)
    ? saved
    : null;
  const requested = active?.modelId === undefined ? null : active;
  const provider =
    active?.providerName ??
    (chosen.model === undefined && settings !== undefined && registry !== undefined
      ? firstProvider(available, registry, catalog)
      : undefined);
  const account = identities?.find((entry) => entry.provider === provider);
  const request: ProviderLeadReadRequest | undefined =
    provider === undefined ||
    registry === undefined ||
    settings === undefined ||
    account?.needsLogin
      ? undefined
      : {
          provider,
          ...(project === undefined ? {} : { projectId: project.projectId }),
          ...(requested === null ? {} : { modelId: requested.modelId }),
          ...(requested?.largerWindow === undefined
            ? {}
            : { largerWindow: requested.largerWindow }),
        };
  const defaults = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([request, account]),
    () => (request === undefined ? undefined : createLeadRead(bridge, clock, request)),
  );
  const controls = readLeadControls({
    listing,
    settings: defaults,
    sections,
    provider,
    draft: requested,
  });
  const { resolved, modelId, largerWindow } = controls;
  const permissionLevel = permittedLevel(chosen.permissionLevel, resolved);
  const sessionMode = chosen.sessionMode ?? resolved?.sessionMode;
  // A displayed default is not a saved choice, even after changing model or speed.
  const effort = active?.effort ?? null;
  const choice =
    requested ?? (provider === undefined ? undefined : { providerName: provider, effort });
  const lead: SessionLead | undefined =
    permissionLevel === undefined || provider === undefined || modelId === undefined
      ? undefined
      : {
          providerName: provider,
          modelId,
          effort,
          ...(requested === null || largerWindow === undefined ? {} : { largerWindow }),
          ...(chosen.outputSpeed === undefined ? {} : { outputSpeed: chosen.outputSpeed }),
        };

  let failure: InlineRefusalProps | undefined;
  if (preferences.snapshot.readRefusal !== undefined) {
    failure = {
      code: preferences.snapshot.readRefusal.code,
      detail: "Couldn't load settings",
      onTryAgain:
        preferences.snapshot.readRetryStanding === "spent" ? preferences.readAgain : undefined,
    };
  } else {
    failure = failedRead(accounts, ACCOUNT_LIST_READ_WORDS.refused) ?? controls.failure;
  }
  return {
    lead,
    effortToggle:
      chosen.effortToggle && sessionMode
        ? { ...chosen.effortToggle, mode: sessionMode }
        : chosen.effortToggle,
    useProviderModel: requested === null,
    chooseModel:
      !disabled && catalog !== undefined && settings !== undefined && request === undefined
        ? () => setModelMenuOpen(true)
        : undefined,
    explicitControls: {
      ...(chosen.permissionLevel === undefined || permissionLevel === undefined
        ? {}
        : {
            permissionLevel:
              chosen.permissionLevel === "reviewed" ? chosen.permissionLevel : permissionLevel,
          }),
      ...(chosen.sessionMode === undefined ? {} : { sessionMode: chosen.sessionMode }),
    },
    defaultCheckout: settings?.defaultCheckout,
    compaction: controls.resolved?.compaction ?? undefined,
    notice:
      failure !== undefined
        ? createElement(InlineRefusal, { ...failure, isQuiet: true })
        : settings === undefined ||
            (request === undefined ? catalog === undefined : resolved === undefined)
          ? createElement(LoadingNotice, { clock, title: "Loading models…" })
          : resolved?.providerWarning === undefined
            ? null
            : createElement("div", { role: "status" }, resolved.providerWarning),
    chips: createElement(LeadControls, {
      history: effortHistoryFor(held),
      modelMenu: { open: modelMenuOpen, onOpenChange: setModelMenuOpen },
      provider,
      model: controls.model,
      modelId,
      largerWindow,
      effort: effort ?? resolved?.effort ?? null,
      sessionMode,
      permissionLevel,
      resolved,
      disabled,
      hasFailed: failure !== undefined,
      sectionOf: controls.sectionOf,
      catalog,
      retryCatalog: controls.retryCatalog,
      isDraft: true,
      outputSpeed: chosen.outputSpeed,
      // A click on the remembered row pins it here even if the preference later changes.
      onModel: (model, isCurrent) =>
        selection.chooseModel(
          { ...model, effort: chosen.effortToggle && !isCurrent ? null : effort },
          isCurrent ? chosen.outputSpeed : undefined,
          isCurrent ? chosen.effortToggle : undefined,
        ),
      onToggle: (effortToggle, level, target) => {
        if (!choice) return;
        selection.chooseModel(
          { ...(target ?? choice), effort: level },
          target === undefined ? chosen.outputSpeed : undefined,
          effortToggle,
        );
      },
      onEffort:
        lead === undefined || choice === undefined
          ? undefined
          : (level) =>
              selection.choose({ model: { ...choice, effort: level }, effortToggle: undefined }),
      onClearSpeed:
        chosen.outputSpeed === undefined || choice === undefined
          ? undefined
          : () => selection.chooseModel({ ...choice, effort }, undefined, chosen.effortToggle),
      onSpeed: (outputSpeed) => {
        if (lead !== undefined && choice !== undefined) {
          selection.choose({ model: choice, outputSpeed });
        }
      },
      onMode: (mode) => selection.choose({ sessionMode: mode }),
      onPermission: (level) => selection.choose({ permissionLevel: level }),
      manageProviders: (target) => frameStore.navigate(providerAccountsRoute(target)),
    }),
  };
}

/** A draft can take input before its account, models or starting permissions have arrived. */
interface DraftLeadInput {
  readonly bridge: PlatformBridge;
  readonly frameStore: WindowStore;
  readonly project: NewSessionProject | undefined;
  readonly held: HeldValues;
  readonly disabled: boolean;
}

interface DraftLead {
  readonly effortToggle: EffortToggleSelection | undefined;
  readonly chooseModel: (() => void) | undefined;
  readonly lead: SessionLead | undefined;
  readonly useProviderModel: boolean;
  readonly explicitControls: {
    readonly permissionLevel?: PermissionLevel;
    readonly sessionMode?: SessionMode;
  };
  readonly defaultCheckout: ExecutionMode | undefined;
  readonly compaction: SessionCompactionBound | undefined;
  readonly chips: ReactNode;
  readonly notice: ReactNode;
}

// An unusable installation or login rules a provider out. An unread catalog can still
// have a usable lead, which the driver resolves independently.
function firstProvider(
  sections: readonly ProviderSection[],
  registry: ProviderAccountListResponse,
  catalog: DriverCatalogReading | undefined,
) {
  const usable = registry.readiness.filter(({ provider }) => {
    if (!sections.some((section) => section.provider === provider)) return false;
    if (catalog === undefined) return true;
    const report = catalog.models.providers.find((entry) => entry.providerName === provider);
    if (report === undefined) return false;
    const { failure } = report;
    return (
      failure === undefined ||
      (failure.code !== PROVIDER_COMMAND_PATH_NOT_RUNNABLE_CODE &&
        modelAccountRequirement(failure) === undefined)
    );
  });
  return (
    usable.find((entry) => entry.state === "authenticated") ??
    usable.find((entry) => entry.state === "indeterminate")
  )?.provider;
}

// Never silently widen a chosen permission when switching to a model without that level.
function permittedLevel(
  chosen: PermissionLevel | undefined,
  resolved: ProviderLeadReadResponse | undefined,
): PermissionLevel | undefined {
  if (resolved === undefined || chosen === undefined) {
    return resolved?.permissionLevel;
  }
  return nearestAvailableLevel(chosen, availableLevels(resolved));
}
