// The address field's state, held for the tab it was typed for. What the field means lives in
// `address-field-model.ts`; this module owns whose it is, which a reused component instance
// gets wrong.
import type { PreviewPageId } from "@ai-sidekicks/contracts/preview/methods";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";
import { FOLLOWING_ADDRESS_FIELD, type AddressFieldState } from "../address-field-model.js";
import { useSubjectScopedState } from "#renderer/hooks/subject-scoped/useSubjectScopedState.js";

/** The field's state and its writer, for the pane this render is for. */
export interface PaneAddressField {
  readonly addressField: AddressFieldState;
  readonly setAddressField: (field: AddressFieldState) => void;
}

/**
 * Hold the address field's state for one tab. The subject is `(bridge, paneId, pageId)`, resolved during
 * render rather than in an effect, since the first pass is the one an Enter can reach. A
 * different tab reads the seed, so it has nothing of the previous tab to submit.
 */
export function usePaneAddressField(
  bridge: PlatformBridge,
  paneId: string,
  pageId: PreviewPageId | undefined,
): PaneAddressField {
  const { value: addressField, publish: setAddressField } = useSubjectScopedState(
    bridge,
    JSON.stringify([paneId, pageId]),
    () => FOLLOWING_ADDRESS_FIELD,
  );
  return { addressField, setAddressField };
}
