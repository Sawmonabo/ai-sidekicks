// Finding the catalog row a model choice names.
import type { ProviderModel } from "../../generated/provider/driver/capabilities.js";

/**
 * Prefer the model's native slug, then a picker id, within the selected window.
 */
export function findProviderModelRow<
  Row extends Pick<ProviderModel, "id" | "largerWindow" | "effortToggle">,
>(rows: readonly Row[], modelId: string, largerWindow: boolean): Row | undefined {
  return (
    rows.find((row) => row.largerWindow === largerWindow && row.effortToggle?.model === modelId) ??
    rows.find((row) => row.largerWindow === largerWindow && row.id === modelId)
  );
}
