import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderLeadReadResponse } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";

import type { InlineRefusalProps } from "#renderer/components/Refusal/InlineRefusal.js";
import { EffortHistory } from "#renderer/lib/provider-binding/effort.js";
import { HeldValueKey, type HeldValues } from "../session/held-values.js";
import {
  modelForBinding,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import type { WindowTriggeredReadHold } from "../reads/hooks/useWindowTriggeredRead.js";
import type { PushDrivenRead, PushDrivenReadState } from "../reads/push-driven.js";
import { providerSectionOf } from "./name.js";

const EFFORT_HISTORY = new HeldValueKey<EffortHistory>();

/** All views of a draft or promoted session share the same conversation choices. */
export function effortHistoryFor(held: HeldValues, draft?: HeldValues): EffortHistory {
  return held.valueOf(EFFORT_HISTORY, () =>
    draft === undefined ? new EffortHistory() : effortHistoryFor(draft),
  );
}

/** Resolve the displayed model, its speeds and its bound from one catalog and one lead reading. */
export function readLeadControls(input: LeadReading): LeadControlsReading {
  const { listing, settings, provider, sections } = input;
  const catalog = listing.state.kind === "loaded" ? listing.state.value : undefined;
  const resolved = settings.state.kind === "loaded" ? settings.state.value : undefined;
  // A draft pick is explicit. After promotion only the service knows whether the
  // saved binding is still a preview or the provider has settled on a model.
  const selected = "draft" in input ? (input.draft ?? resolved) : (resolved ?? input.binding);
  const modelId = selected?.modelId;
  const largerWindow =
    selected?.largerWindow ?? (modelId === resolved?.modelId ? resolved?.largerWindow : undefined);
  const model = modelForBinding(catalog, provider, modelId, largerWindow);
  return {
    catalog,
    resolved,
    modelId,
    largerWindow: largerWindow ?? (model?.largerWindow ? model.contextWindow : undefined),
    model,
    sectionOf: (name) => providerSectionOf(sections, name),
    failure:
      failedRead(listing, "Couldn't load models") ??
      failedRead(settings, "Couldn't load model settings"),
    retryCatalog: retryAfterTries(listing),
  };
}

/** A quiet failure while the app retries and an action once the retries have run out. */
export function failedRead<TValue>(
  hold: RetryableRead<TValue>,
  detail: string,
): InlineRefusalProps | undefined {
  return hold.state.kind === "failed"
    ? { code: hold.state.refusal.code, detail, isQuiet: true, onTryAgain: retryAfterTries(hold) }
    : undefined;
}

type LeadModel = Pick<ProviderLeadReadResponse, "modelId" | "largerWindow">;

type LeadReading = {
  readonly provider: ProviderId | undefined;
  readonly sections: readonly ProviderSection[];
  readonly listing: WindowTriggeredReadHold<DriverCatalogReading>;
  readonly settings: WindowTriggeredReadHold<ProviderLeadReadResponse>;
} & ({ readonly draft: LeadModel | null } | { readonly binding: LeadModel | undefined });

interface LeadControlsReading {
  readonly catalog: DriverCatalogReading | undefined;
  readonly resolved: ProviderLeadReadResponse | undefined;
  readonly modelId: string | undefined;
  readonly largerWindow: number | undefined;
  readonly sectionOf: (provider: ProviderId) => ProviderSection;
  readonly model: ProviderModel | undefined;
  readonly failure: InlineRefusalProps | undefined;
  readonly retryCatalog: (() => void) | undefined;
}

interface RetryableRead<TValue> {
  readonly state: PushDrivenReadState<TValue>;
  readonly read: Pick<PushDrivenRead<TValue>, "refresh"> | undefined;
}

function retryAfterTries<TValue>(hold: RetryableRead<TValue>): (() => void) | undefined {
  return hold.state.kind !== "not-loaded" && hold.state.retryStanding === "spent"
    ? () => hold.read?.refresh("user-request")
    : undefined;
}
