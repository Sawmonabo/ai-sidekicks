// What a mounted view is, and how a tier finds it, for every feature mount module.

import { within } from "@testing-library/react";
import type { PlatformBridge } from "#renderer/services/platform/bridge.js";

/** The element a tier reads, and the bridge it was mounted against. */
export interface MountedView {
  readonly element: HTMLElement;
  readonly bridge: PlatformBridge;
}

/** Find the view by the name a screen reader announces for its region. */
export function requireLabeledRegion(container: HTMLElement, accessibleName: string): HTMLElement {
  return within(container).getByRole("region", { name: accessibleName });
}
