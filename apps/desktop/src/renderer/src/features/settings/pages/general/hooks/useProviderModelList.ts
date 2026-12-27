import type { CommitTextModel } from "@ai-sidekicks/contracts/machine/settings";
import { findProviderModelRow } from "@ai-sidekicks/contracts/provider/driver/model-row";

import { useModelLabel } from "#renderer/hooks/useModelLabel.js";
import type { Clock } from "#renderer/lib/clock.js";
import {
  modelKeyOf,
  modelLabel,
  modelsFor,
  type DriverCatalogReading,
} from "#renderer/lib/provider-binding/driver-catalog.js";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { useDriverCatalog } from "#renderer/services/provider-models/hooks/useDriverCatalog.js";

/** The page's one read and the saved choice's last label if its row disappeared. */
export interface ProviderModelList {
  readonly reading: DriverCatalogReading | undefined;
  readonly hasSettled: boolean;
  readonly heldLabel: string | undefined;
  /** The row selected by the saved model name, when it is still listed. */
  readonly selectedPickerId?: string;
}

/** Read every installed provider's models while General is mounted. Retain only the chosen label. */
export function useProviderModelList(
  bridge: PlatformBridge,
  clock: Clock,
  chosen: CommitTextModel | null,
): ProviderModelList {
  const { state } = useDriverCatalog(bridge, clock).listing;
  const reading = state.kind === "loaded" ? state.value : undefined;
  const key =
    chosen === null ? undefined : modelKeyOf(chosen.provider, chosen.modelId, chosen.largerWindow);
  const row =
    reading === undefined || chosen === null
      ? undefined
      : findProviderModelRow(
          modelsFor(reading, chosen.provider),
          chosen.modelId,
          chosen.largerWindow,
        );
  const label = row === undefined ? undefined : modelLabel(row);
  return {
    reading,
    hasSettled: state.kind !== "not-loaded",
    heldLabel: useModelLabel(key, label),
    ...(row === undefined ? {} : { selectedPickerId: row.id }),
  };
}
