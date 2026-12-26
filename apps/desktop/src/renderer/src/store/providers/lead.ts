import type { ProviderModel } from "@ai-sidekicks/contracts/provider/driver/capabilities";
import type { ProviderLeadReadResponse } from "@ai-sidekicks/contracts/provider/driver/methods";
import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";
import type { ProviderSection } from "@ai-sidekicks/contracts/provider/settings";

import type { InlineRefusalProps } from "#renderer/components/Refusal/InlineRefusal.js";
import {
  modelForBinding,
  outputSpeedLevelsFor,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import type { WindowTriggeredReadHold } from "../reads/hooks/useWindowTriggeredRead.js";
import type { PushDrivenRead, PushDrivenReadState } from "../reads/push-driven.js";
import { providerSectionOf } from "./name.js";

/** Resolve the displayed model, its speeds and its bound from one catalog and one lead reading. */
export function readLeadControls(input: LeadReading): LeadControlsReading {
  const { listing, settings, provider, modelId, largerWindow, sections } = input;
  const catalog = listing.state.kind === "loaded" ? listing.state.value : undefined;
  const resolved = settings.state.kind === "loaded" ? settings.state.value : undefined;
  const model = modelForBinding(catalog, provider, modelId, largerWindow);
  const speedLevels =
    catalog === undefined || model === undefined
      ? undefined
      : outputSpeedLevelsFor(catalog, sections, provider, {
          modelId: model.id,
          largerWindow: model.largerWindow,
        });
  return {
    catalog,
    resolved,
    model,
    speedLevels,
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

interface LeadReading {
  readonly provider: ProviderId | undefined;
  readonly modelId: string | undefined;
  readonly largerWindow: number | undefined;
  readonly sections: readonly ProviderSection[];
  readonly listing: WindowTriggeredReadHold<DriverCatalogReading>;
  readonly settings: WindowTriggeredReadHold<ProviderLeadReadResponse>;
}

interface LeadControlsReading {
  readonly catalog: DriverCatalogReading | undefined;
  readonly resolved: ProviderLeadReadResponse | undefined;
  readonly sectionOf: (provider: ProviderId) => ProviderSection;
  readonly model: ProviderModel | undefined;
  readonly speedLevels: readonly string[] | undefined;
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
