// Each installed provider's models, read with no session for the General page's rows that name a
// model. The list is read on mount and again when the window regains focus or the transport comes
// back, and a reply in which a provider's models could not be read is read again by itself; nothing
// is kept past the mount but the names this mount has read, so a chosen model a later read leaves
// out is still named.

import { useState } from "react";

import type { ProviderId } from "@ai-sidekicks/contracts/provider/id";

import type { Clock } from "#renderer/lib/clock.js";
import type { DriverCatalogReading } from "#renderer/lib/provider-binding/driver-catalog.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { createDriverCatalogRead } from "#renderer/services/provider-models/catalog.js";
import { useWindowTriggeredRead } from "#renderer/store/reads/hooks/useWindowTriggeredRead.js";

/** The providers' models as this mount last read them, and the model names it has read. */
export interface ProviderModelList {
  /** The newest reply, or `undefined` while none is read or the newest call was refused. */
  readonly reading: DriverCatalogReading | undefined;
  /** Whether a reply or a refusal has come back in this mount, so a model it left out is known. */
  readonly hasSettled: boolean;
  /** The name a read of this mount listed the model under, or `undefined` where none did. */
  readonly modelNameReadBefore: (provider: ProviderId, modelId: string) => string | undefined;
}

/** Read every installed provider's models while the caller is mounted, on the window's `clock`. */
export function useProviderModelList(bridge: PlatformBridge, clock: Clock): ProviderModelList {
  const { state } = useWindowTriggeredRead(bridge.transportReconnect, bridge, undefined, () =>
    createDriverCatalogRead(bridge, clock),
  );
  const reading = state.kind === "loaded" ? state.value : undefined;
  const [namesRead, setNamesRead] = useState<NamesRead>(() => ({
    from: undefined,
    names: new Map(),
  }));
  // Taken in as each reply lands, during the render that first sees it.
  if (reading !== undefined && namesRead.from !== reading) {
    setNamesRead({ from: reading, names: withNamesOf(namesRead.names, reading) });
  }
  return {
    reading,
    hasSettled: state.kind !== "not-loaded",
    modelNameReadBefore: (provider, modelId) => namesRead.names.get(modelKeyOf(provider, modelId)),
  };
}

/** The model names read in this mount, and the reply they were last taken from. */
interface NamesRead {
  readonly from: DriverCatalogReading | undefined;
  readonly names: ReadonlyMap<string, string>;
}

// The names `reading` lists added to `names`, a model's first row naming it.
function withNamesOf(
  names: ReadonlyMap<string, string>,
  reading: DriverCatalogReading,
): ReadonlyMap<string, string> {
  const next = new Map(names);
  const keysTaken = new Set<string>();
  for (const report of reading.models.providers) {
    for (const model of report.models ?? []) {
      const key = modelKeyOf(report.providerName, model.id);
      if (!keysTaken.has(key)) {
        keysTaken.add(key);
        next.set(key, model.name);
      }
    }
  }
  return next;
}

function modelKeyOf(provider: ProviderId, modelId: string): string {
  return JSON.stringify([provider, modelId]);
}
