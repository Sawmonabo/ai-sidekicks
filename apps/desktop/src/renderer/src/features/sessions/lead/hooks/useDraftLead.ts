import { createElement, useSyncExternalStore, type ReactNode } from "react";

import type { ProviderAccountListResponse } from "@ai-sidekicks/contracts/provider/account/record";
import type {
  ProviderLeadReadRequest,
  ProviderLeadReadResponse,
} from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";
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
  modelsFor,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import { useMachineSettings } from "#renderer/services/machine-settings/hooks/useMachineSettings.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useClock } from "#renderer/services/platform/hooks/useClock.js";
import { createProviderAccountRead } from "#renderer/services/provider-accounts/reading.js";
import { createDriverCatalogRead } from "#renderer/services/provider-models/catalog.js";
import { useProviderSections } from "#renderer/store/providers/hooks/useProviderSections.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";
import type { HeldValues } from "#renderer/store/session/held-values.js";
import type { WindowStore } from "#renderer/store/window/store.js";

import type { NewSessionProject } from "../../new-session/control-contract.js";
import { LeadControls } from "#renderer/components/LeadControls/LeadControls.js";
import { failedRead, readLeadControls } from "#renderer/store/providers/lead.js";
import { DRAFT_LEAD, DraftLeadSelection } from "../selection.js";
import { createLeadRead } from "#renderer/services/provider-models/lead.js";

/** A sendable lead and the controls that choose it, both from the same driver reading. */
export function useDraftLead(input: DraftLeadInput): DraftLead {
  const { bridge, frameStore, project, held, disabled } = input;
  const clock = useClock();
  const sections = useProviderSections();
  const preferences = useMachineSettings(bridge);
  const settings = preferences.snapshot.reading?.settings;
  const selection = held.valueOf(DRAFT_LEAD, () => new DraftLeadSelection());
  const chosen = useSyncExternalStore(selection.subscribe, selection.snapshot);
  const accounts = useWindowTriggeredRead(bridge.transportReconnect, bridge, undefined, () =>
    createProviderAccountRead(bridge, clock),
  );
  const registry = accounts.state.kind === "loaded" ? accounts.state.value : undefined;
  // A change of current account invalidates its catalog. Quota updates and renames do not.
  const accountKey = registry === undefined ? undefined : accountIdentity(registry);
  const listing = useWindowTriggeredRead(bridge.transportReconnect, bridge, accountKey, () =>
    registry === undefined ? undefined : createDriverCatalogRead(bridge, clock),
  );
  const catalog = listing.state.kind === "loaded" ? listing.state.value : undefined;
  const remembered = settings?.newSessionCarriesLastModel ? settings.lastLeadModel : null;
  const saved = chosen.model ?? remembered;
  const available = sections.filter((section) => section.availableForNewSessions);
  const requested = available.some((section) => section.provider === saved?.providerName)
    ? saved
    : null;
  const provider =
    requested?.providerName ??
    (chosen.model === undefined &&
    settings !== undefined &&
    registry !== undefined &&
    catalog !== undefined
      ? firstProvider(available, registry, catalog)
      : undefined);
  const request: ProviderLeadReadRequest | undefined =
    provider === undefined || registry === undefined || settings === undefined
      ? undefined
      : {
          provider,
          ...(project === undefined ? {} : { projectId: project.projectId }),
          ...(requested === null ? {} : { modelId: requested.modelId }),
          ...(requested?.largerWindow === undefined
            ? {}
            : { largerWindow: requested.largerWindow }),
        };
  const account = registry?.readiness.find((entry) => entry.provider === provider);
  const defaults = useWindowTriggeredRead(
    bridge.transportReconnect,
    bridge,
    JSON.stringify([request, account?.resolvedAccountId, account?.state]),
    () => (request === undefined ? undefined : createLeadRead(bridge, clock, request)),
  );
  const resolved = defaults.state.kind === "loaded" ? defaults.state.value : undefined;
  const modelId = requested?.modelId ?? resolved?.modelId;
  const largerWindow = requested?.largerWindow ?? resolved?.largerWindow;
  const controls = readLeadControls({
    listing,
    settings: defaults,
    sections,
    provider,
    modelId,
    largerWindow,
  });
  const permissionLevel = permittedLevel(chosen.permissionLevel, resolved);
  const sessionMode = chosen.sessionMode ?? resolved?.sessionMode;
  const effort = requested === null ? (resolved?.effort ?? null) : requested.effort;
  const lead: SessionLead | undefined =
    permissionLevel === undefined || provider === undefined || modelId === undefined
      ? undefined
      : {
          providerName: provider,
          modelId,
          effort,
          ...(largerWindow === undefined ? {} : { largerWindow }),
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
    explicitControls: {
      ...(chosen.permissionLevel === undefined || permissionLevel === undefined
        ? {}
        : { permissionLevel }),
      ...(chosen.sessionMode === undefined ? {} : { sessionMode: chosen.sessionMode }),
    },
    defaultCheckout: settings?.defaultCheckout,
    boundPercent: controls.boundPercent,
    notice:
      failure !== undefined
        ? createElement(InlineRefusal, { ...failure, isQuiet: true })
        : catalog === undefined ||
            settings === undefined ||
            (request !== undefined && resolved === undefined)
          ? createElement(LoadingNotice, { clock, title: "Loading models…" })
          : resolved?.providerWarning === undefined
            ? null
            : createElement("div", { role: "status" }, resolved.providerWarning),
    chips: createElement(LeadControls, {
      provider,
      model: controls.model,
      modelId,
      largerWindow,
      effort,
      speedLevels: controls.speedLevels,
      sessionMode,
      permissionLevel,
      resolved,
      disabled,
      hasFailed: failure !== undefined,
      sectionOf: controls.sectionOf,
      catalog,
      retryCatalog: controls.retryCatalog,
      isDraft: true,
      outputSpeed: lead?.outputSpeed,
      onModel: (name, row) => {
        if (row !== controls.model) {
          selection.chooseModel(name, row, requested?.effort ?? null);
        }
      },
      onEffort:
        lead === undefined
          ? undefined
          : (level) => selection.choose({ model: { ...lead, effort: level } }),
      onSpeed: (outputSpeed) => {
        if (lead !== undefined) {
          selection.choose({ model: lead, outputSpeed });
        }
      },
      onMode: (mode) => selection.choose({ sessionMode: mode }),
      onPermission: (level) => selection.choose({ permissionLevel: level }),
      manageProviders: () => {
        frameStore.navigate({ kind: "settings", page: "providers" });
      },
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
  readonly lead: SessionLead | undefined;
  readonly explicitControls: {
    readonly permissionLevel?: PermissionLevel;
    readonly sessionMode?: SessionMode;
  };
  readonly defaultCheckout: ExecutionMode | undefined;
  readonly boundPercent: number | undefined;
  readonly chips: ReactNode;
  readonly notice: ReactNode;
}

function accountIdentity(registry: ProviderAccountListResponse): string {
  return JSON.stringify(
    registry.readiness.map(({ provider, resolvedAccountId, state }) => [
      provider,
      resolvedAccountId,
      state,
    ]),
  );
}

// Readiness chooses the initial provider. A stored observation never vetoes a manual pick.
function firstProvider(
  sections: readonly ProviderSection[],
  registry: ProviderAccountListResponse,
  catalog: DriverCatalogReading,
) {
  const usable = registry.readiness.filter(
    (entry) =>
      sections.some((section) => section.provider === entry.provider) &&
      modelsFor(catalog, entry.provider).length > 0,
  );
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
  if (chosen === "sandboxed" && resolved.sandboxUnavailableReason !== undefined) {
    return undefined;
  }
  if (resolved.modes.includes(chosen)) {
    return chosen;
  }
  return chosen === "reviewed" && resolved.modes.includes("ask") ? "ask" : undefined;
}
